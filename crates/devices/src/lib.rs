mod bpf;
mod context;
mod db;
mod devfs;
mod numa;
mod protection;
mod sandbox;
mod system;
mod telemetry;
mod vendor;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::context::{Context, Roots};
use crate::system::{Fs, Metrics, ProcMetrics, RealEnv, RealFs, RealRunner, Runner};

pub struct Devices {
    inner: Arc<Context>,
}

impl Devices {
    pub fn new(db: &Path) -> anyhow::Result<Self> {
        let fs: Arc<dyn Fs> = Arc::new(RealFs);
        let env: Arc<dyn crate::system::EnvProvider> = Arc::new(RealEnv);
        let cfg = Roots::from_env(env.as_ref());
        let metrics: Arc<dyn Metrics> = Arc::new(ProcMetrics {
            fs: fs.clone(),
            proc_root: cfg.proc_root.clone(),
        });
        let runner: Arc<dyn Runner> = Arc::new(RealRunner);
        let inner = Context::new(db, cfg, fs, env, runner, metrics, None);
        Ok(Self { inner })
    }

    pub fn load_bpf(&self) -> anyhow::Result<()> {
        sandbox::load_bpf(&self.inner)
    }

    pub fn policy_args(&self) -> anyhow::Result<Vec<String>> {
        sandbox::policy_args(&self.inner)
    }

    pub fn managed(&self) -> Vec<String> {
        devfs::discover_nodes(&self.inner)
    }

    pub fn free(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.probe_free()?.unwrap_or_default())
    }

    /// Keep an unavailable probe distinct from a confirmed all-busy node.
    pub fn probe_free(&self) -> anyhow::Result<Option<Vec<String>>> {
        let Some(external) = devfs::external_busy(&self.inner) else {
            return Ok(None);
        };
        let allocated: HashSet<String> = db::all_sandbox_devices(&self.inner.db_path)?
            .into_iter()
            .collect();
        let managed: HashSet<String> = devfs::discover_nodes(&self.inner).into_iter().collect();
        let mut free: Vec<String> = managed
            .into_iter()
            .filter(|device| !allocated.contains(device) && !external.contains(device))
            .collect();
        sort_devices(&mut free);
        Ok(Some(free))
    }

    /// Devices a shared task may join.  Cards allocated by exclusive tasks are
    /// always excluded; cards already allocated only by shared tasks remain
    /// available even if vendor telemetry reports them busy because of those
    /// shared tasks.  Unallocated cards still honor external-busy evidence.
    pub fn free_for_shared(&self) -> anyhow::Result<Vec<String>> {
        let Some(external) = devfs::external_busy(&self.inner) else {
            return Ok(Vec::new());
        };
        let (exclusive_allocated, shared_allocated) =
            db::allocated_devices_by_scope(&self.inner.db_path)?;
        let managed: HashSet<String> = devfs::discover_nodes(&self.inner).into_iter().collect();
        let mut free: Vec<String> = managed
            .into_iter()
            .filter(|device| {
                !exclusive_allocated.contains(device)
                    && (shared_allocated.contains(device) || !external.contains(device))
            })
            .collect();
        sort_devices(&mut free);
        Ok(free)
    }

    pub fn topology(&self, devices: &[String]) -> HashMap<String, i64> {
        telemetry::topology_map(&self.inner, devices)
    }

    pub fn snapshot(&self, force: bool) -> Value {
        telemetry::get_snapshot(&self.inner, force)
    }

    pub fn utilization_snapshot(&self) -> Value {
        telemetry::get_utilization_snapshot(&self.inner)
    }

    pub fn status(&self) -> Value {
        status_snapshot(&self.inner)
    }

    pub fn device_paths(&self, assigned: &[String]) -> anyhow::Result<Vec<String>> {
        device_paths_impl(&self.inner, assigned)
    }
}

fn sort_devices(devices: &mut [String]) {
    devices.sort_by_key(|device| {
        device
            .split_once(':')
            .and_then(|(_, minor)| minor.parse::<i64>().ok())
            .unwrap_or(i64::MAX)
    });
}

fn parse_minor_identity(device: &str) -> Result<i64> {
    let Some((_, minor_text)) = device.split_once(':') else {
        bail!("非法设备号: {:?}", device);
    };
    minor_text
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("非法设备号: {:?}", device))
}

fn device_paths_impl(ctx: &Context, assigned: &[String]) -> Result<Vec<String>> {
    if assigned.is_empty() {
        return Ok(Vec::new());
    }
    let nodes = devfs::scan_nodes(ctx);
    let all_managed_paths: HashSet<String> =
        nodes.iter().map(|(path, _device)| path.clone()).collect();
    let mut selected_paths: Vec<String> = Vec::new();
    for requested in assigned {
        let requested_minor = parse_minor_identity(requested)?;
        let matching: Vec<&(String, String)> = nodes
            .iter()
            .filter(|(_path, device)| {
                device
                    .split_once(':')
                    .and_then(|(_, minor)| minor.parse::<i64>().ok())
                    == Some(requested_minor)
            })
            .collect();
        if matching.is_empty() {
            bail!("受管设备中不存在指定设备: {:?}", requested);
        }
        let chosen =
            if let Some(exact) = matching.iter().find(|(_path, device)| device == requested) {
                *exact
            } else if matching.len() == 1 {
                matching[0]
            } else {
                bail!(
                    "指定设备 minor 对应多个 major，无法确定路径: {:?}",
                    requested
                );
            };
        if !selected_paths.contains(&chosen.0) {
            selected_paths.push(chosen.0.clone());
        }
    }
    for path in devfs::auxiliary_node_paths(ctx) {
        if all_managed_paths.contains(&path) {
            continue;
        }
        if !selected_paths.contains(&path) {
            selected_paths.push(path);
        }
    }
    Ok(selected_paths)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn value_to_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).ok()
            } else {
                let value = number.as_f64()?;
                if value.is_finite() {
                    Some(value.trunc() as i64)
                } else {
                    None
                }
            }
        }
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn allocated_minors(ctx: &Context) -> Result<BTreeSet<i64>> {
    let devices = db::all_sandbox_devices(&ctx.db_path)?;
    let mut minors = BTreeSet::new();
    for device in devices {
        let Some((_, minor_text)) = device.split_once(':') else {
            bail!("沙盒设备号非法: {:?}", device);
        };
        let minor = minor_text
            .parse::<i64>()
            .map_err(|_| anyhow::anyhow!("沙盒设备号非法: {:?}", device))?;
        minors.insert(minor);
    }
    Ok(minors)
}

fn device_info(ctx: &Context, telemetry_info: &Value) -> Value {
    let managed = devfs::discover_nodes(ctx);
    let minors: BTreeSet<i64> = managed
        .iter()
        .filter_map(|device| {
            device
                .split(':')
                .nth(1)
                .and_then(|minor| minor.parse::<i64>().ok())
        })
        .collect();
    if minors.is_empty() {
        return serde_json::json!({
            "total": 0,
            "idle": 0,
            "dev_status": Map::<String, Value>::new(),
        });
    }
    let (allocated, allocations_known) = match allocated_minors(ctx) {
        Ok(allocated) => (allocated, true),
        Err(_) => (BTreeSet::new(), false),
    };
    let snapshot = telemetry_info.clone();
    let mut cards: HashMap<i64, Value> = HashMap::new();
    if let Some(Value::Array(devices)) = snapshot.get("devices") {
        for card in devices {
            let Some(minor) = card.get("minor").and_then(value_to_int) else {
                continue;
            };
            cards.insert(minor, card.clone());
        }
    }
    let conservative = !allocations_known
        || snapshot.get("available") != Some(&Value::Bool(true))
        || snapshot.get("stale").map(truthy).unwrap_or(false);
    let mut dev_status = Map::new();
    let mut idle = 0i64;
    for minor in &minors {
        let busy = if !allocations_known
            || allocated.contains(minor)
            || conservative
            || !cards.contains_key(minor)
        {
            1
        } else if cards.get(minor).and_then(|card| card.get("scheduler_free"))
            == Some(&Value::Bool(true))
        {
            0
        } else {
            1
        };
        if busy == 0 {
            idle += 1;
        }
        dev_status.insert(minor.to_string(), Value::from(busy));
    }
    serde_json::json!({
        "total": minors.len(),
        "idle": idle,
        "dev_status": Value::Object(dev_status),
    })
}

fn status_snapshot(ctx: &Context) -> Value {
    let (total_cpu, idle_cpu) = ctx.metrics.cpu_info();
    let (total_mem, idle_mem) = ctx.metrics.mem_info();
    let telemetry_info = telemetry::get_snapshot(ctx, false);
    let node_devices = device_info(ctx, &telemetry_info);
    let active_sandboxes = sandbox::active_sandbox_count(ctx);
    serde_json::json!({
        "status": "online",
        "total_cpu": total_cpu,
        "idle_cpu": telemetry::round1_public(idle_cpu.max(0.0)),
        "total_mem": total_mem,
        "idle_mem": idle_mem,
        "total_devices": node_devices.get("total").cloned().unwrap_or(Value::from(0)),
        "idle_devices": node_devices.get("idle").cloned().unwrap_or(Value::from(0)),
        "dev_status": node_devices.get("dev_status").cloned().unwrap_or(Value::Object(Map::new())),
        "device_telemetry": telemetry_info,
        "active_sandboxes": active_sandboxes,
        "api_version": 2,
    })
}

#[cfg(test)]
impl Devices {
    pub(crate) fn from_context(inner: Arc<Context>) -> Self {
        Self { inner }
    }
}

impl Devices {
    pub const MAX_PROTECTED: usize = bpf::MAX_PROTECTED_DEVICES;

    pub fn protected(&self) -> Result<Vec<String>> {
        protection::protected_devices(&self.inner)
    }

    pub fn startup_pool(&self) -> Result<Vec<String>> {
        protection::startup_pool(&self.inner)
    }

    pub fn resolve_pool(&self, minors: &[i64]) -> Result<Vec<String>> {
        if minors.iter().collect::<HashSet<_>>().len() != minors.len() {
            bail!("保护卡编号重复")
        }
        protection::resolve_explicit(&self.inner, minors)
    }

    pub fn verified_idle(&self) -> Result<Vec<String>> {
        let (ids, _) = protection::verified_idle(&self.inner)?;
        let allocated = db::all_sandbox_devices(&self.inner.db_path)?;
        Ok(self
            .managed()
            .into_iter()
            .filter(|id| {
                !allocated.contains(id) && parse_minor_identity(id).is_ok_and(|n| ids.contains(&n))
            })
            .collect())
    }

    pub fn pinned_pool(&self) -> Result<Vec<String>> {
        sandbox::protection_command(&self.inner, None)
    }

    pub fn set_active_pool(&self, active: Vec<String>) -> Result<()> {
        let ids = active
            .iter()
            .map(|id| parse_minor_identity(id))
            .collect::<Result<Vec<_>>>()?;
        if self.resolve_pool(&ids)? != active {
            bail!("保护卡物理设备标识已改变")
        }
        *self.inner.runtime_pool.lock().unwrap() = Some(active);
        self.inner.telemetry.lock().unwrap().snapshot = None;
        Ok(())
    }

    pub fn change_protection(&self, id: &str, add: bool) -> Result<()> {
        sandbox::protection_command(&self.inner, Some((id, add)))?;
        Ok(())
    }
}

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::bpf;
use crate::context::Context;
use crate::db;
use crate::devfs::{discover_nodes, external_busy, info_script_data};
use crate::system::{dev_major, dev_minor, strip_env_text};

pub(crate) use crate::bpf::PROTECTED_DEVICES_ENV;
const CGROUP_PREFIX: &str = "sandbox_";
const STATE_PREFIX: &str = "cgroup_id_";
const MAX_ID: i64 = 0xFFFF_FFFF;

#[derive(Debug)]
pub(crate) struct ProtectionEvidenceError(pub String);

impl ProtectionEvidenceError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ProtectionEvidenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ProtectionEvidenceError {}

pub(crate) type ReservationLookupResult = std::result::Result<HashSet<String>, String>;
pub(crate) type ReservationLookupFn<'a> = &'a dyn Fn(&str, u64) -> ReservationLookupResult;
pub(crate) type ReservationLookup<'a> = Option<ReservationLookupFn<'a>>;

fn raw_config(ctx: &Context) -> Option<String> {
    ctx.env
        .get(PROTECTED_DEVICES_ENV)
        .map(|raw| strip_env_text(&raw))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Disabled,
    Auto,
    Explicit,
}

pub(crate) fn configured_mode(ctx: &Context) -> Mode {
    let Some(raw) = raw_config(ctx) else {
        return Mode::Disabled;
    };
    if raw.is_empty() {
        return Mode::Disabled;
    }
    if raw.trim().eq_ignore_ascii_case("auto") {
        return Mode::Auto;
    }
    Mode::Explicit
}

pub(crate) fn parse_minors(text: &str) -> Result<Option<Vec<i64>>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let mut minors = Vec::new();
    let mut seen = BTreeSet::new();
    for token in text.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if !token.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!(
                "{} 只接受十进制物理 minor，非法值: {:?}",
                PROTECTED_DEVICES_ENV,
                token
            );
        }
        let minor = token.parse::<i64>().map_err(|_| {
            anyhow::anyhow!(
                "{} 只接受十进制物理 minor，非法值: {:?}",
                PROTECTED_DEVICES_ENV,
                token
            )
        })?;
        if !seen.insert(minor) {
            bail!("{} 含有重复 minor: {}", PROTECTED_DEVICES_ENV, minor);
        }
        minors.push(minor);
    }
    if minors.is_empty() {
        Ok(None)
    } else {
        Ok(Some(minors))
    }
}

pub(crate) fn configured_minors(ctx: &Context) -> Result<Option<Vec<i64>>> {
    if configured_mode(ctx) != Mode::Explicit {
        return Ok(None);
    }
    let raw = raw_config(ctx).unwrap_or_default();
    parse_minors(&raw)
}

fn managed_by_minor(ctx: &Context) -> BTreeMap<i64, Vec<String>> {
    let mut result: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for device in discover_nodes(ctx) {
        if let Some((_, minor_text)) = device.split_once(':')
            && let Ok(minor) = minor_text.parse::<i64>()
        {
            result.entry(minor).or_default().push(device);
        }
    }
    result
}

fn device_parts(device: &str) -> Result<(u32, u32)> {
    let Some((major_text, minor_text)) = device.split_once(':') else {
        bail!("非法设备号: {:?}", device);
    };
    let major = major_text
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("非法设备号: {:?}", device))?;
    let minor = minor_text
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("非法设备号: {:?}", device))?;
    Ok((major, minor))
}

fn discovered_major(ctx: &Context) -> Option<u32> {
    let majors: BTreeSet<u32> = discover_nodes(ctx)
        .into_iter()
        .filter_map(|device| {
            device
                .split_once(':')
                .and_then(|(major, _)| major.parse::<u32>().ok())
        })
        .collect();
    if majors.len() == 1 {
        majors.into_iter().next()
    } else {
        None
    }
}

fn validate_chosen(ctx: &Context, chosen: Vec<String>) -> Result<Vec<String>> {
    let major = discovered_major(ctx);
    let (_majors, shared) = bpf::policy(ctx, major)?;
    let chosen_set: BTreeSet<String> = chosen.iter().cloned().collect();
    let shared_set: BTreeSet<String> = shared
        .iter()
        .map(|(major, minor)| format!("{major}:{minor}"))
        .collect();
    let conflict: Vec<String> = chosen_set.intersection(&shared_set).cloned().collect();
    if !conflict.is_empty() {
        bail!(
            "{} 与 {} 冲突（共享设备会绕过保护）: {:?}",
            PROTECTED_DEVICES_ENV,
            bpf::SHARED_DEVICES_ENV,
            conflict
        );
    }
    let mut protected_tuples = Vec::new();
    for device in &chosen {
        protected_tuples.push(device_parts(device)?);
    }
    bpf::full_policy(ctx, major, protected_tuples)?;
    Ok(chosen)
}

pub(crate) fn resolve_explicit(ctx: &Context, minors: &[i64]) -> Result<Vec<String>> {
    let managed = managed_by_minor(ctx);
    let missing: Vec<i64> = minors
        .iter()
        .copied()
        .filter(|minor| !managed.contains_key(minor))
        .collect();
    if !missing.is_empty() {
        let available: Vec<i64> = managed.keys().copied().collect();
        bail!(
            "{} 配置了不存在的物理 minor: {:?}; 当前受管卡: {:?}",
            PROTECTED_DEVICES_ENV,
            missing,
            available
        );
    }
    let ambiguous: Vec<(i64, Vec<String>)> = minors
        .iter()
        .copied()
        .filter_map(|minor| {
            let devices = managed.get(&minor)?;
            if devices.len() > 1 {
                Some((minor, devices.clone()))
            } else {
                None
            }
        })
        .collect();
    if !ambiguous.is_empty() {
        bail!(
            "{} 的 minor 对应多个 major，无法确定: {:?}",
            PROTECTED_DEVICES_ENV,
            ambiguous
        );
    }
    let chosen: Vec<String> = minors
        .iter()
        .filter_map(|minor| managed.get(minor).and_then(|items| items.first()).cloned())
        .collect();
    validate_chosen(ctx, chosen)
}

fn vendor_id(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(_) | Value::Null => None,
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                if (0..=MAX_ID).contains(&value) {
                    Some(value)
                } else {
                    None
                }
            } else if let Some(value) = number.as_u64() {
                if value <= MAX_ID as u64 {
                    Some(value as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let value = trimmed.parse::<u64>().ok()?;
            if value <= MAX_ID as u64 {
                Some(value as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn vendor_rows(data: &Value, minors: &BTreeSet<i64>) -> BTreeMap<i64, Value> {
    let wanted = minors;
    let mut by_minor: BTreeMap<i64, Value> = BTreeMap::new();
    let mut ambiguous: BTreeSet<i64> = BTreeSet::new();
    let Some(entries) = data.get("devices").and_then(Value::as_array) else {
        return BTreeMap::new();
    };
    for entry in entries {
        if !entry.is_object() {
            continue;
        }
        let mut ids = Vec::new();
        let mut malformed = false;
        for key in ["minor", "npu_id"] {
            let Some(value) = entry.get(key) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            let Some(number) = vendor_id(value) else {
                malformed = true;
                break;
            };
            ids.push(number);
        }
        if malformed {
            continue;
        }
        let unique: BTreeSet<i64> = ids.iter().copied().collect();
        if ids.is_empty() || unique.len() > 1 {
            continue;
        }
        let minor = ids[0];
        if wanted.contains(&minor) {
            if let std::collections::btree_map::Entry::Vacant(e) = by_minor.entry(minor) {
                e.insert(entry.clone());
            } else {
                ambiguous.insert(minor);
            }
        }
    }
    for minor in ambiguous {
        by_minor.remove(&minor);
    }
    by_minor
}

fn auto_protected_pool(ctx: &Context) -> Result<Vec<String>> {
    let mut cache = ctx.auto_cache.lock().unwrap();
    if let Some(cached) = cache.as_ref() {
        return Ok(cached.clone());
    }
    let managed = managed_by_minor(ctx);
    let total = managed.len();
    if total == 0 {
        bail!("{}=auto 找不到受管物理卡", PROTECTED_DEVICES_ENV);
    }
    let required = total.div_ceil(2);
    let (free_minors, reasons) = verified_idle(ctx)?;
    if free_minors.len() < required {
        bail!(
            "{}=auto 需要 {required} 张空闲卡（总卡 {total} 的 ceil(50%)），\
             当前仅有 {} 张可验证空闲 {:?}; 明细: {}; 不抢占外部工作",
            PROTECTED_DEVICES_ENV,
            free_minors.len(),
            free_minors,
            reasons.join("; ")
        );
    }
    let chosen: Vec<String> = free_minors
        .iter()
        .take(required)
        .filter_map(|minor| managed.get(minor).and_then(|items| items.first()).cloned())
        .collect();
    let chosen = validate_chosen(ctx, chosen)?;
    *cache = Some(chosen.clone());
    Ok(chosen)
}

pub(crate) fn verified_idle(ctx: &Context) -> Result<(Vec<i64>, Vec<String>)> {
    let managed = managed_by_minor(ctx);
    let data = match info_script_data(ctx, 10.0, true) {
        Some(data) => data,
        None => bail!(
            "{}=auto 需要可读的厂商明细；设备信息脚本失败或不可用",
            PROTECTED_DEVICES_ENV
        ),
    };
    let raw_busy = match data.get("busy_ids") {
        Some(Value::Array(items)) => items,
        _ => bail!("{}=auto 厂商 busy_ids 不可用", PROTECTED_DEVICES_ENV),
    };
    let mut busy_ids: BTreeSet<i64> = BTreeSet::new();
    for item in raw_busy {
        let Some(number) = vendor_id(item) else {
            bail!(
                "{}=auto 厂商 busy_ids 非法: {}",
                PROTECTED_DEVICES_ENV,
                Value::Array(raw_busy.clone())
            );
        };
        busy_ids.insert(number);
    }
    let wanted: BTreeSet<i64> = managed.keys().copied().collect();
    let rows = vendor_rows(&data, &wanted);
    let mut free_minors: Vec<i64> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    for minor in managed.keys().copied() {
        let devices = &managed[&minor];
        if devices.len() != 1 {
            reasons.push(format!("{minor}:ambiguous-major"));
            continue;
        }
        let Some(entry) = rows.get(&minor) else {
            reasons.push(format!("{minor}:vendor-unknown"));
            continue;
        };
        if entry.get("visible") != Some(&Value::Bool(true)) {
            reasons.push(format!("{minor}:vendor-hidden"));
            continue;
        }
        if entry.get("busy") != Some(&Value::Bool(false)) || busy_ids.contains(&minor) {
            reasons.push(format!("{minor}:busy-or-unknown"));
            continue;
        }
        if entry.get("mapping_certain") != Some(&Value::Bool(true)) {
            reasons.push(format!("{minor}:mapping-uncertain"));
            continue;
        }
        if entry.get("processes_known") != Some(&Value::Bool(true)) {
            reasons.push(format!("{minor}:process-unknown"));
            continue;
        }
        let Some(processes) = entry.get("processes") else {
            reasons.push(format!("{minor}:process-missing"));
            continue;
        };
        let Some(processes) = processes.as_array() else {
            reasons.push(format!("{minor}:process-missing"));
            continue;
        };
        if !processes.is_empty() {
            reasons.push(format!("{minor}:vendor-process"));
            continue;
        }
        free_minors.push(minor);
    }
    let device_keys: BTreeSet<String> = free_minors
        .iter()
        .filter_map(|minor| managed.get(minor).and_then(|items| items.first()).cloned())
        .collect();
    let holders = fd_holders(ctx, &device_keys).map_err(|error| {
        anyhow::anyhow!(
            "{}=auto 无法确认预打开 FD: {}",
            PROTECTED_DEVICES_ENV,
            error
        )
    })?;
    let held: BTreeSet<i64> = holders
        .iter()
        .filter_map(|(_pid, device)| {
            device
                .split_once(':')
                .and_then(|(_, minor)| minor.parse::<i64>().ok())
        })
        .collect();
    free_minors.retain(|minor| !held.contains(minor));
    Ok((free_minors, reasons))
}

pub(crate) fn protected_devices(ctx: &Context) -> Result<Vec<String>> {
    if let Some(active) = ctx.runtime_pool.lock().unwrap().clone() {
        return Ok(active);
    }
    startup_pool(ctx)
}

pub(crate) fn startup_pool(ctx: &Context) -> Result<Vec<String>> {
    match configured_mode(ctx) {
        Mode::Disabled => Ok(Vec::new()),
        Mode::Auto => auto_protected_pool(ctx),
        Mode::Explicit => {
            let minors = configured_minors(ctx)?.unwrap_or_default();
            resolve_explicit(ctx, &minors)
        }
    }
}

fn cgroup_path(ctx: &Context, name: &str) -> std::path::PathBuf {
    ctx.cfg.cgroup_root.join(format!("{CGROUP_PREFIX}{name}"))
}

fn stored_cgroup_id(
    ctx: &Context,
    name: &str,
) -> std::result::Result<i128, ProtectionEvidenceError> {
    let path = ctx.cfg.state_dir.join(format!("{STATE_PREFIX}{name}"));
    let raw = ctx.fs.read(&path).map_err(|error| {
        ProtectionEvidenceError::new(format!("无法读取沙盒 {name} 的 native owner 状态: {error}"))
    })?;
    let text = String::from_utf8(raw).map_err(|error| {
        ProtectionEvidenceError::new(format!("无法读取沙盒 {name} 的 native owner 状态: {error}"))
    })?;
    let value = text.trim().parse::<i128>().map_err(|error| {
        ProtectionEvidenceError::new(format!("无法读取沙盒 {name} 的 native owner 状态: {error}"))
    })?;
    if value <= 0 {
        return Err(ProtectionEvidenceError::new(format!(
            "沙盒 {name} 的 native owner 状态无效"
        )));
    }
    Ok(value)
}

fn live_cgroup_id(ctx: &Context, name: &str) -> std::result::Result<i128, ProtectionEvidenceError> {
    let path = cgroup_path(ctx, name);
    let stat = ctx.fs.stat(&path).map_err(|error| {
        ProtectionEvidenceError::new(format!("无法读取沙盒 {name} 的实际 cgroup 身份: {error}"))
    })?;
    Ok(stat.ino as i128)
}

fn legitimate_owners(
    ctx: &Context,
    protected: &BTreeSet<String>,
    reservation_lookup: ReservationLookup<'_>,
) -> std::result::Result<BTreeMap<String, BTreeSet<String>>, ProtectionEvidenceError> {
    let records = db::sandboxes_with_device_strings(&ctx.db_path).map_err(|error| {
        ProtectionEvidenceError::new(format!(
            "无法读取沙盒账本，拒绝在身份不明时启用保护池: {error}"
        ))
    })?;
    let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, devices) in records {
        let Some(name) = name.filter(|name| !name.is_empty()) else {
            continue;
        };
        let record_set: BTreeSet<String> = devices.into_iter().collect();
        let assigned: BTreeSet<String> = protected.intersection(&record_set).cloned().collect();
        if assigned.is_empty() {
            continue;
        }
        let path = cgroup_path(ctx, &name);
        match ctx.fs.stat(&path) {
            Ok(stat) if stat.is_dir() => {}
            _ => continue,
        }
        let stored = stored_cgroup_id(ctx, &name)?;
        let live = live_cgroup_id(ctx, &name)?;
        if stored != live {
            return Err(ProtectionEvidenceError::new(format!(
                "沙盒 {name} 的 native owner {stored} 与实际 cgroup {live} 不一致"
            )));
        }
        let Some(lookup) = reservation_lookup else {
            return Err(ProtectionEvidenceError::new(format!(
                "没有可用的 reserved_devices 只读检查，无法确认沙盒 {name}"
            )));
        };
        let actual_raw = lookup(&name, live as u64).map_err(|error| {
            ProtectionEvidenceError::new(format!("无法读取沙盒 {name} 的实际设备预留: {error}"))
        })?;
        let actual: BTreeSet<String> = actual_raw.into_iter().collect();
        let expected = record_set;
        if actual != expected {
            let actual_list: Vec<String> = actual.into_iter().collect();
            let expected_list: Vec<String> = expected.into_iter().collect();
            return Err(ProtectionEvidenceError::new(format!(
                "沙盒 {name} 的 reserved_devices 与账本不一致: 实际 {:?}，账本 {:?}",
                actual_list, expected_list
            )));
        }
        owners.insert(name, assigned);
    }
    Ok(owners)
}

fn python_int_for_pid(value: &Value) -> Option<i64> {
    match value {
        Value::Null => None,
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
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let cleaned: String = trimmed
                .strip_prefix('+')
                .unwrap_or(trimmed)
                .chars()
                .filter(|ch| *ch != '_')
                .collect();
            cleaned.parse::<i64>().ok()
        }
        _ => None,
    }
}

fn vendor_process_pids(ctx: &Context, protected: &BTreeSet<String>) -> BTreeMap<String, Vec<i64>> {
    let Some(data) = info_script_data(ctx, 10.0, true) else {
        return BTreeMap::new();
    };
    let mut by_minor: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    let empty_entries: Vec<Value> = Vec::new();
    let entries = data
        .get("devices")
        .and_then(Value::as_array)
        .unwrap_or(&empty_entries);
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let mut ids: Vec<i64> = Vec::new();
        let mut malformed = false;
        for key in ["minor", "npu_id"] {
            let Some(value) = entry.get(key) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            let Some(number) = python_int_for_pid(value) else {
                ids.clear();
                malformed = true;
                break;
            };
            ids.push(number);
        }
        if malformed {
            continue;
        }
        let unique: BTreeSet<i64> = ids.iter().copied().collect();
        if ids.is_empty() || unique.len() > 1 {
            continue;
        }
        let minor = ids[0];
        let pids = by_minor.entry(minor).or_default();
        let Some(processes) = entry.get("processes").and_then(Value::as_array) else {
            continue;
        };
        for process in processes {
            let Some(process) = process.as_object() else {
                continue;
            };
            let Some(pid_value) = process.get("pid") else {
                continue;
            };
            let Some(pid) = python_int_for_pid(pid_value) else {
                continue;
            };
            if pid > 0 {
                pids.insert(pid);
            }
        }
    }
    let mut result = BTreeMap::new();
    for device in protected {
        let Some((_, minor_text)) = device.split_once(':') else {
            continue;
        };
        let Ok(minor) = minor_text.parse::<i64>() else {
            continue;
        };
        result.insert(
            device.clone(),
            by_minor
                .get(&minor)
                .map(|pids| pids.iter().copied().collect())
                .unwrap_or_default(),
        );
    }
    result
}

fn pid_cgroup(
    ctx: &Context,
    pid: i64,
) -> std::result::Result<Option<String>, ProtectionEvidenceError> {
    let path = ctx.cfg.proc_root.join(pid.to_string()).join("cgroup");
    let raw = match ctx.fs.read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ProtectionEvidenceError::new(format!(
                "无法读取 PID {pid} 的 cgroup 身份: {error}"
            )));
        }
    };
    let text = String::from_utf8(raw).map_err(|error| {
        ProtectionEvidenceError::new(format!("无法读取 PID {pid} 的 cgroup 身份: {error}"))
    })?;
    for line in text.lines() {
        let fields: Vec<&str> = line.splitn(3, ':').collect();
        if fields.len() < 3 {
            return Err(ProtectionEvidenceError::new(format!(
                "无法读取 PID {pid} 的 cgroup 身份: 格式错误"
            )));
        }
        if fields[0] == "0" {
            let path = fields[2].trim_end_matches('/');
            return Ok(Some(if path.is_empty() {
                "/".to_string()
            } else {
                path.to_string()
            }));
        }
    }
    Ok(None)
}

fn owner_for_cgroup(
    path: Option<&str>,
    owners: &BTreeMap<String, BTreeSet<String>>,
) -> Option<String> {
    let path = path?;
    if path.is_empty() {
        return None;
    }
    for name in owners.keys() {
        let expected = format!("/{CGROUP_PREFIX}{name}");
        if path == expected || path.starts_with(&format!("{expected}/")) {
            return Some(name.clone());
        }
    }
    None
}

fn fd_holders(
    ctx: &Context,
    protected: &BTreeSet<String>,
) -> std::result::Result<Vec<(i64, String)>, ProtectionEvidenceError> {
    let mut wanted: HashMap<(i64, i64), String> = HashMap::new();
    for device in protected {
        let Some((major_text, minor_text)) = device.split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major_text.parse::<i64>(), minor_text.parse::<i64>()) else {
            continue;
        };
        wanted.insert((major, minor), device.clone());
    }
    let proc_root = &ctx.cfg.proc_root;
    let entries = ctx.fs.read_dir(proc_root).map_err(|error| {
        ProtectionEvidenceError::new(format!(
            "无法读取 {}，不能确认保护卡是否已被打开: {error}",
            proc_root.display()
        ))
    })?;
    let mut holders = Vec::new();
    for entry in entries {
        if entry.is_empty() || !entry.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let pid = match entry.parse::<i64>() {
            Ok(pid) => pid,
            Err(_) => continue,
        };
        let fd_dir = proc_root.join(&entry).join("fd");
        let fds = match ctx.fs.read_dir(&fd_dir) {
            Ok(fds) => fds,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(ProtectionEvidenceError::new(format!(
                    "无法读取 PID {pid} 的 fd 清单: {error}"
                )));
            }
        };
        for fd in fds {
            let fd_path = fd_dir.join(&fd);
            let stat = match ctx.fs.stat(&fd_path) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(ProtectionEvidenceError::new(format!(
                        "无法读取 PID {pid} fd {fd} 的设备身份: {error}"
                    )));
                }
            };
            if !stat.is_char() {
                continue;
            }
            let key = (dev_major(stat.rdev) as i64, dev_minor(stat.rdev) as i64);
            if let Some(device) = wanted.get(&key) {
                holders.push((pid, device.clone()));
            }
        }
    }
    Ok(holders)
}

fn inner_violations(
    ctx: &Context,
    protected: &BTreeSet<String>,
    reservation_lookup: ReservationLookup<'_>,
) -> std::result::Result<Vec<String>, ProtectionEvidenceError> {
    let owners = legitimate_owners(ctx, protected, reservation_lookup)?;
    let mut violations = Vec::new();
    let mut attributed: BTreeSet<String> = BTreeSet::new();
    for (pid, device) in fd_holders(ctx, protected)? {
        let cgroup = pid_cgroup(ctx, pid)?;
        let owner = owner_for_cgroup(cgroup.as_deref(), &owners);
        let legal = owner
            .as_ref()
            .map(|owner| {
                owners
                    .get(owner)
                    .map(|devices| devices.contains(&device))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if legal {
            attributed.insert(device);
        } else {
            let label = cgroup
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            violations.push(format!(
                "{device} 已被 PID {pid} 预先打开（cgroup={label}，不属于合法的恢复沙盒）"
            ));
        }
    }
    for (device, pids) in vendor_process_pids(ctx, protected) {
        for pid in pids {
            let cgroup = pid_cgroup(ctx, pid)?;
            let owner = owner_for_cgroup(cgroup.as_deref(), &owners);
            let legal = owner
                .as_ref()
                .map(|owner| {
                    owners
                        .get(owner)
                        .map(|devices| devices.contains(&device))
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if legal {
                attributed.insert(device.clone());
            } else {
                let label = cgroup
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "unknown".to_string());
                violations.push(format!(
                    "{device} 被厂商报给外部 PID {pid}（cgroup={label}，不属于合法的恢复沙盒）"
                ));
            }
        }
    }
    let busy = external_busy(ctx);
    match busy {
        None => violations.push("设备状态脚本不可读，无法确认保护卡是否被外部作业占用".to_string()),
        Some(busy) => {
            let intersection: BTreeSet<String> = protected
                .iter()
                .filter(|device| busy.contains(*device))
                .cloned()
                .collect();
            for device in intersection {
                if !attributed.contains(&device) {
                    violations.push(format!(
                        "{device} 被外部作业报为 busy，但没有可归属到合法沙盒的实际 FD/进程证据"
                    ));
                }
            }
        }
    }
    Ok(violations)
}

pub(crate) fn preexisting_access_violations(
    ctx: &Context,
    protected: &[String],
    reservation_lookup: ReservationLookup<'_>,
) -> Vec<String> {
    let protected_set: BTreeSet<String> = protected.iter().cloned().collect();
    if protected_set.is_empty() {
        return Vec::new();
    }
    match inner_violations(ctx, &protected_set, reservation_lookup) {
        Ok(violations) => violations,
        Err(error) => vec![error.to_string()],
    }
}

pub(crate) fn verify_protected_pool(
    ctx: &Context,
    protected: &[String],
    phase: &str,
    reservation_lookup: ReservationLookup<'_>,
) -> Result<()> {
    let violations = preexisting_access_violations(ctx, protected, reservation_lookup);
    if !violations.is_empty() {
        bail!(
            "保护池启动检查失败（{phase}）：{}。未杀死任何外部作业；请先释放这些卡，\
             再执行维护重载（neubox node pause && neubox node setup）。",
            violations.join("；")
        );
    }
    Ok(())
}

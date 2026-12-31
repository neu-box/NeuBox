//! Glue between the scheduler and the privileged node services. The scheduler
//! never receives a raw device path or a handle to the sandbox command.
use anyhow::{Result, ensure};
use neubox_devices::Devices;
use neubox_executor::{self as executor, Sandbox};
use neubox_isolation::Isolation;
use neubox_queue::backend::Backend;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicU8},
    thread,
    time::Duration,
};

pub struct Node {
    pub admin: crate::admin::Admin,
    pub devices: Arc<Devices>,
    pub isolation: Isolation,
    db: PathBuf,
    identities: Mutex<HashMap<String, String>>,
}

impl Node {
    pub fn database_version(&self) -> Result<u32> {
        neubox_control::database_version(&self.db)
    }

    pub fn new(db: &Path, test_root: Option<&Path>) -> Result<Self> {
        let devices = Arc::new(Devices::new(db)?);
        let provider = devices.clone();
        let paths = move || provider.device_paths(&provider.managed());
        let isolation = match test_root {
            None => Isolation::with_device_paths(db, paths)?,
            #[cfg(debug_assertions)]
            Some(root) => Isolation::with_test_roots(db, paths, root)?,
            #[cfg(not(debug_assertions))]
            Some(_) => anyhow::bail!("发布构建不支持模拟节点"),
        };
        Ok(Self {
            admin: crate::admin::Admin::new(db, &devices)?,
            devices,
            isolation,
            db: db.into(),
            identities: Mutex::default(),
        })
    }

    pub fn start_reaper(self: &Arc<Self>, interval: Duration) -> Result<()> {
        let node = Arc::clone(self);
        thread::Builder::new()
            .name("sandbox-reaper".into())
            .spawn(move || {
                loop {
                    thread::sleep(interval);
                    if let Err(e) = node.isolation.reap() {
                        eprintln!("沙盒回收失败: {e:#}");
                    }
                }
            })?;
        Ok(())
    }
}

impl Sandbox for Node {
    fn join(&self, name: &str, pid: i32) -> Result<()> {
        self.isolation.join(name, pid)
    }

    fn hard_kill(&self, name: &str) -> Result<()> {
        self.isolation.hard_kill(name)
    }

    fn release_container(&self, mnt: u64) -> Result<()> {
        self.isolation.release_container(mnt)
    }
}

impl Backend for Node {
    fn managed(&self) -> Vec<String> {
        self.devices.managed()
    }

    fn free(&self) -> Result<Vec<String>> {
        self.devices
            .probe_free()?
            .ok_or_else(|| anyhow::anyhow!("设备占用未知"))
    }

    fn topology(&self, devices: &[String]) -> HashMap<String, i64> {
        self.devices.topology(devices)
    }

    fn normalize_target(&self, raw: &Value) -> Result<Value> {
        executor::normalize_target(raw)
    }

    fn create(&self, name: &str, cpu: i64, mem: &str, devices: &[String]) -> Result<()> {
        self.create_with_sharing(name, cpu, mem, devices, false)
    }

    fn create_with_sharing(
        &self,
        name: &str,
        cpu: i64,
        mem: &str,
        devices: &[String],
        shared: bool,
    ) -> Result<()> {
        if !devices.is_empty() {
            let available = if shared {
                self.devices.free_for_shared()?
            } else {
                self.devices.free()?
            };
            ensure!(
                devices.iter().all(|id| available.contains(id)),
                "任务所需设备已不可用"
            );
        }
        // A CPU-only sandbox also needs the deny policy for managed majors.
        self.isolation
            .create(name, cpu, mem, devices, &self.devices.policy_args()?)
    }

    fn destroy(&self, name: &str) -> Result<()> {
        let result = self.isolation.destroy(name);
        self.admin.wake();
        result
    }

    fn hard_kill(&self, name: &str) -> Result<()> {
        self.isolation.hard_kill(name)
    }

    fn lifecycle_status(&self) -> Value {
        self.isolation.lifecycle_status()
    }

    fn release_session(&self, name: &str, host_pid: Option<i32>) -> Result<()> {
        let (status, result) = self.isolation.http(
            "POST",
            "/sandbox/release",
            &json!({}),
            &json!({"sandbox_name": name, "host_pid": host_pid}),
        );
        ensure!(status == 200, "释放旧会话失败 ({status}): {result}");
        Ok(())
    }

    fn utilization(&self) -> Result<HashMap<String, f64>> {
        let snapshot = self.devices.utilization_snapshot();
        let mut identities = self
            .identities
            .lock()
            .map_err(|_| anyhow::anyhow!("设备标识不可用"))?;
        utilization(&snapshot, &mut identities)
    }

    fn run(
        &self,
        task: &Value,
        name: &str,
        log: &Path,
        stop: &AtomicU8,
        started: &(dyn Fn() + Sync),
    ) -> Result<Value> {
        let paths = if task["target"]["type"] == "docker" {
            // Match the existing Docker contract. The registered sandbox and
            // BPF policy determine which mounted nodes the process can open.
            self.devices.device_paths(&self.devices.managed())?
        } else {
            Vec::new()
        };
        executor::run(task, name, &paths, &self.db, log, self, stop, started)
    }
}

// A missing sample interrupts consecutive idle observations. Never turn a
// malformed, stale or ambiguous vendor reading into a zero.
fn utilization(
    snapshot: &Value,
    identities: &mut HashMap<String, String>,
) -> Result<HashMap<String, f64>> {
    ensure!(
        snapshot["available"] == true && snapshot["stale"] != true,
        "设备监控不可用或已过期"
    );
    let cards = snapshot["devices"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("设备列表无效"))?;
    let mut result = HashMap::new();
    let mut seen = HashSet::new();
    for card in cards {
        let Some(id) = card["device"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(id) {
            result.remove(id);
            continue;
        }
        if card["mapping_certain"] != true
            || card["metrics_available"] != true
            || card["vendor_visible"] != true
            || card["identity_ambiguous"] == true
        {
            continue;
        }
        let Some(value) = card["utilization_percent"]
            .as_f64()
            .filter(|n| (0.0..=100.0).contains(n))
        else {
            continue;
        };
        if let Some(key) = ["uuid", "pci_bus_id"].iter().find_map(|&key| {
            card[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| format!("{key}:{s}"))
        }) {
            let previous = identities.insert(id.to_owned(), key.clone());
            if previous.is_some_and(|old| old != key) {
                continue;
            }
        }
        result.insert(id.to_owned(), value);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Value {
        json!({"available":true,"stale":false,"devices":[{"device":"234:4","uuid":"first",
            "mapping_certain":true,"vendor_visible":true,"metrics_available":true,"utilization_percent":0}]})
    }

    #[test]
    fn watchdog_requires_reliable_evidence() {
        let mut known = HashMap::new();
        let mut s = sample();
        assert_eq!(utilization(&s, &mut known).unwrap()["234:4"], 0.);
        for (key, value) in [
            ("mapping_certain", json!(false)),
            ("metrics_available", Value::Null),
            ("vendor_visible", json!(false)),
            ("identity_ambiguous", json!(true)),
            ("utilization_percent", json!(false)),
            ("utilization_percent", json!(101)),
        ] {
            let mut invalid = sample();
            invalid["devices"][0][key] = value;
            assert!(utilization(&invalid, &mut known).unwrap().is_empty());
        }
        s["devices"][0]["uuid"] = json!("replacement");
        assert!(utilization(&s, &mut known).unwrap().is_empty());
        assert_eq!(utilization(&s, &mut known).unwrap()["234:4"], 0.);
        s["devices"]
            .as_array_mut()
            .unwrap()
            .push(sample()["devices"][0].take());
        assert!(utilization(&s, &mut known).unwrap().is_empty());
        s["stale"] = json!(true);
        assert!(utilization(&s, &mut known).is_err());
    }
}

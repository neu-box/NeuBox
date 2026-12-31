use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::context::{Context, Roots};
use crate::system::fake::{FakeEnv, FakeFs, FakeMetrics, FakeRunner};
use crate::system::{NATIVE_PRIVATE_LIBRARY_DIR, RunError};

struct Harness {
    _tmp: TempDir,
    db_path: PathBuf,
    fs: Arc<FakeFs>,
    env: Arc<FakeEnv>,
    runner: Arc<FakeRunner>,
    metrics: Arc<FakeMetrics>,
    ctx: Arc<Context>,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("worker.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sandboxes (
                 name TEXT PRIMARY KEY,
                 devices TEXT DEFAULT '[]',
                 created_at REAL
             );
             CREATE TABLE tasks (
                 task_id TEXT PRIMARY KEY,
                 user_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 priority INTEGER DEFAULT 0,
                 created_at REAL,
                 share_mode TEXT NOT NULL DEFAULT 'exclusive'
             );",
        )
        .unwrap();
        drop(conn);

        let fs = FakeFs::new();
        for path in [
            "/dev",
            "/proc",
            "/sys",
            "/sys/fs/cgroup",
            "/run/neu-box/sandbox-state",
            "/usr/share/neu-box",
        ] {
            fs.add_dir(path);
        }
        let env = FakeEnv::new();
        let runner = FakeRunner::new();
        let metrics = FakeMetrics::new(4, 99.0, 1_000_000, 500_000);
        let ctx = Context::new(
            &db_path,
            Roots::default(),
            fs.clone(),
            env.clone(),
            runner.clone(),
            metrics.clone(),
            Some(vec![NATIVE_PRIVATE_LIBRARY_DIR.to_string()]),
        );
        Self {
            _tmp: tmp,
            db_path,
            fs,
            env,
            runner,
            metrics,
            ctx,
        }
    }

    fn devices(&self) -> Devices {
        Devices::from_context(self.ctx.clone())
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.db_path).unwrap()
    }

    fn add_sandbox(&self, name: &str, devices: &[&str]) {
        let devices_json = serde_json::to_string(&devices.to_vec()).unwrap();
        self.conn()
            .execute(
                "INSERT OR REPLACE INTO sandboxes (name, devices, created_at) VALUES (?1, ?2, ?3)",
                rusqlite::params![name, devices_json, 123.5f64],
            )
            .unwrap();
    }

    fn add_task(&self, task_id: &str, user_id: &str, status: &str) {
        self.conn()
            .execute(
                "INSERT OR REPLACE INTO tasks (task_id, user_id, status, priority, created_at) \
                 VALUES (?1, ?2, ?3, 0, 42.0)",
                rusqlite::params![task_id, user_id, status],
            )
            .unwrap();
    }

    fn set_task_share_mode(&self, task_id: &str, share_mode: &str) {
        self.conn()
            .execute(
                "UPDATE tasks SET share_mode=?1 WHERE task_id=?2",
                rusqlite::params![share_mode, task_id],
            )
            .unwrap();
    }

    fn add_card(&self, name: &str, major: u64, minor: u64) -> String {
        self.fs.add_char(format!("/dev/{name}"), major, minor);
        format!("{major}:{minor}")
    }

    fn set_filter(&self, pattern: &str) {
        self.env.set("NEU_BOX_DEVICE_FILTER", pattern);
    }

    fn queue_script(&self, data: &Value, details: bool) -> String {
        let _ = details;
        self.runner.push_output(0, &data.to_string(), "");
        data.to_string()
    }

    fn queue_script_raw(&self, status: i32, stdout: &str, stderr: &str) {
        self.runner.push_output(status, stdout, stderr);
    }

    fn set_metrics(&self, cpu: (i64, f64), mem: (i64, i64)) {
        *self.metrics.cpu.lock().unwrap() = cpu;
        *self.metrics.mem.lock().unwrap() = mem;
    }
}

fn script_device(minor: i64, extra: Value) -> Value {
    let mut base = json!({
        "minor": minor,
        "visible": true,
        "busy": false,
        "mapping_certain": true,
        "processes_known": true,
        "processes": [],
    });
    if let (Some(map), Some(extra_map)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra_map {
            map.insert(key.clone(), value.clone());
        }
    }
    base
}

fn collect_ok(
    ctx: &Context,
    script_data: Option<Option<Value>>,
    managed: Option<Vec<(String, String)>>,
    reservations: Option<(Vec<Value>, bool)>,
    proc_identity: Option<&dyn Fn(i64) -> Value>,
    collected_at: Option<f64>,
) -> Value {
    telemetry::collect_for_test(
        ctx,
        script_data,
        managed,
        reservations,
        proc_identity,
        collected_at,
    )
    .ok()
    .expect("collect snapshot")
}

#[test]
fn devices_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Devices>();
}

#[test]
fn managed_filter_and_auxiliary_discovery() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia12", 195, 12);
    h.add_card("nvidia0", 195, 0);
    // Regular files matching the filter are not character devices.
    h.fs.add_file("/dev/nvidia3", b"not a device");
    h.add_card("other4", 236, 4);
    h.fs.add_char("/dev/nvidia4", 195, 4);

    let devices = h.devices();
    assert_eq!(
        devices.managed(),
        vec![
            "195:0".to_string(),
            "195:4".to_string(),
            "195:12".to_string()
        ]
    );

    h.runner.clear();
    h.env.remove("NEU_BOX_DEVICE_FILTER");
    assert!(devices.managed().is_empty());

    // Auxiliary name parsing and packaged-default fallback.
    h.set_filter("nvidia[0-9]+");
    h.env
        .set("NEU_BOX_AUXILIARY_DEVICES", "  'manager,hdc  devmm_svm' ");
    h.fs.add_char("/dev/manager", 234, 0);
    h.fs.add_char("/dev/hdc", 235, 0);
    h.fs.add_file("/dev/devmm_svm", b"regular");
    let names = devfs::auxiliary_device_names(&h.ctx);
    assert_eq!(names, vec!["manager", "hdc", "devmm_svm"]);
    let aux_paths = devfs::auxiliary_node_paths(&h.ctx);
    assert_eq!(aux_paths, vec!["/dev/manager", "/dev/hdc"]);

    h.env.set("NEU_BOX_AUXILIARY_DEVICES", "");
    assert!(devfs::auxiliary_device_names(&h.ctx).is_empty());

    h.env.remove("NEU_BOX_AUXILIARY_DEVICES");
    h.fs.add_file(
        "/usr/share/neu-box/worker.env.example",
        b"# comment\nNEU_BOX_AUXILIARY_DEVICES=\"hdc, manager\"\n",
    );
    assert_eq!(
        devfs::auxiliary_device_names(&h.ctx),
        vec!["hdc", "manager"]
    );
}

#[test]
fn device_paths_by_minor_and_shared_aux() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 1);
    h.add_card("nvidia1", 195, 0);
    h.fs.add_char("/dev/manager", 234, 0);
    h.fs.add_file("/dev/hdc", b"not char");
    h.env
        .set("NEU_BOX_AUXILIARY_DEVICES", "nvidia0,manager,hdc");

    let devices = h.devices();
    // Identity is matched by minor: even a differing major resolves the card.
    let paths = devices.device_paths(&["999:0".to_string()]).unwrap();
    assert_eq!(paths, vec!["/dev/nvidia1", "/dev/manager"]);
    // Auxiliary nvidia0 is a managed card and must not leak an unassigned card.
    let paths = devices.device_paths(&["195:1".to_string()]).unwrap();
    assert_eq!(paths, vec!["/dev/nvidia0", "/dev/manager"]);
    assert!(devices.device_paths(&[]).unwrap().is_empty());
    assert!(devices.device_paths(&["195:9".to_string()]).is_err());
}

#[test]
fn info_script_cli_env_and_external_busy_parsing() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info-script");
    h.env
        .set("LD_LIBRARY_PATH", "/usr/libexec/neu-box/lib:/opt/lib::");
    h.env.set("NEU_BOX_DEVICE_INFO_DETAILS", "1");
    let fixture = ScriptFixture {
        total: 1,
        busy_ids: &[0],
        devices: vec![],
    };
    h.runner
        .push_output(0, &serde_json::to_string(&fixture).unwrap(), "");
    let busy = devfs::external_busy(&h.ctx).unwrap();
    assert!(busy.contains("195:0"));
    let calls = h.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, PathBuf::from("/fake/info-script"));
    assert!(calls[0].1.is_empty());
    assert_eq!(
        calls[0]
            .2
            .get("NEU_BOX_DEVICE_INFO_DETAILS")
            .map(String::as_str),
        Some("0")
    );
    assert_eq!(
        calls[0].2.get("LD_LIBRARY_PATH").map(String::as_str),
        Some("/opt/lib::")
    );

    // details=true sets detail flag.
    h.queue_script(&json!({"total": 1, "busy_ids": [0], "devices": []}), true);
    assert!(devfs::info_script_data(&h.ctx, 4.0, true).is_some());
    assert_eq!(
        h.runner.calls()[1]
            .2
            .get("NEU_BOX_DEVICE_INFO_DETAILS")
            .map(String::as_str),
        Some("1")
    );

    // total=0 with managed cards is treated as query failure.
    h.queue_script(&json!({"total": 0, "busy_ids": []}), false);
    assert!(devfs::external_busy(&h.ctx).is_none());

    // Nonzero status, invalid JSON, or non-object output fail closed.
    h.queue_script_raw(1, "{}", "err");
    assert!(devfs::external_busy(&h.ctx).is_none());
    h.queue_script_raw(0, "not-json", "");
    assert!(devfs::external_busy(&h.ctx).is_none());
    h.queue_script_raw(0, "[]", "");
    assert!(devfs::external_busy(&h.ctx).is_none());

    // Invalid busy_ids fails closed.
    h.queue_script(&json!({"total": 1, "busy_ids": ["bad"]}), false);
    assert!(devfs::external_busy(&h.ctx).is_none());

    // Timeout/runner failures also return None.
    h.runner.push_error(RunError::Timeout);
    assert!(devfs::info_script_data(&h.ctx, 3.0, true).is_none());

    // Missing script returns None without running anything.
    h.env.remove("NEU_BOX_DEVICE_INFO_SCRIPT");
    let before = h.runner.calls().len();
    assert!(devfs::info_script_data(&h.ctx, 3.0, true).is_none());
    assert_eq!(h.runner.calls().len(), before);
}

#[test]
fn free_orders_subtracts_and_fails_closed() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia10", 195, 10);
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia2", 195, 2);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.add_sandbox("sbx_a_1.slice", &["195:10"]);
    h.queue_script(&json!({"total": 3, "busy_ids": [2], "devices": []}), false);

    let devices = h.devices();
    assert_eq!(devices.free().unwrap(), vec!["195:0".to_string()]);

    // Fresh sampling: next call gets a different busy set.
    h.queue_script(&json!({"total": 3, "busy_ids": [0], "devices": []}), false);
    assert_eq!(devices.free().unwrap(), vec!["195:2".to_string()]);

    h.queue_script(
        &json!({"total": 3, "busy_ids": [0, 2], "devices": []}),
        false,
    );
    assert_eq!(devices.probe_free().unwrap(), Some(vec![]));

    // Fail closed when script is unavailable: empty, and DB is not required.
    h.env.remove("NEU_BOX_DEVICE_INFO_SCRIPT");
    assert!(devices.free().unwrap().is_empty());
    assert!(devices.probe_free().unwrap().is_none());

    // DB read failure with an available sample is an error, not a free card.
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.queue_script(&json!({"total": 3, "busy_ids": [0], "devices": []}), false);
    h.conn().execute_batch("DROP TABLE sandboxes").unwrap();
    assert!(devices.free().is_err());
}

#[test]
fn free_for_shared_allows_shared_members_but_keeps_exclusive_isolated() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    for minor in 0..4 {
        h.add_card(&format!("nvidia{minor}"), 195, minor);
    }
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.add_task("shareda", "alice", "running");
    h.set_task_share_mode("shareda", "shared");
    h.add_sandbox("sbx_alice_shareda.slice", &["195:0"]);
    h.add_task("sharedb", "bob", "running");
    h.set_task_share_mode("sharedb", "shared");
    h.add_sandbox("sbx_bob_sharedb.slice", &["195:3"]);
    h.add_task("exclusive", "carol", "running");
    h.add_sandbox("sbx_carol_exclusive.slice", &["195:2"]);
    // Vendor reports cards 0 and 3 busy because our shared tasks are using them.
    h.queue_script(
        &json!({"total": 4, "busy_ids": [0, 3], "devices": []}),
        false,
    );
    let devices = h.devices();
    // Exclusive admission only sees the truly unallocated/unbusy card.
    assert_eq!(devices.free().unwrap(), vec!["195:1".to_string()]);
    // Shared admission may join shared-held cards, but not exclusive card 2.
    h.queue_script(
        &json!({"total": 4, "busy_ids": [0, 3], "devices": []}),
        false,
    );
    assert_eq!(
        devices.free_for_shared().unwrap(),
        vec![
            "195:0".to_string(),
            "195:1".to_string(),
            "195:3".to_string()
        ]
    );
}

#[test]
fn bpf_policy_defaults_and_validation() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 236, 0);
    let devices = h.devices();
    assert_eq!(
        devices.policy_args().unwrap(),
        vec!["--managed-majors", "195,236", "--shared-devices", "195:255"]
    );

    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "236,195,236");
    h.env
        .set("NEU_BOX_BPF_SHARED_DEVICES", "236:0 195:255,236:0");
    assert_eq!(
        devices.policy_args().unwrap(),
        vec![
            "--managed-majors",
            "195,236",
            "--shared-devices",
            "195:255,236:0"
        ]
    );

    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "");
    h.env.set("NEU_BOX_BPF_SHARED_DEVICES", "");
    assert_eq!(
        devices.policy_args().unwrap(),
        vec!["--managed-majors", "236", "--shared-devices", ""]
    );

    // Validation errors.
    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "0");
    assert!(devices.policy_args().is_err());
    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "-1");
    assert!(devices.policy_args().is_err());
    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "4294967296");
    assert!(devices.policy_args().is_err());
    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "");
    h.env.set("NEU_BOX_BPF_SHARED_DEVICES", "195:*");
    assert!(devices.policy_args().is_err());
    h.env.set("NEU_BOX_BPF_SHARED_DEVICES", "195");
    assert!(devices.policy_args().is_err());
    h.env.set("NEU_BOX_BPF_SHARED_DEVICES", "0:1");
    assert!(devices.policy_args().is_err());

    // Capacity check is on normalized distinct entries.
    let many = (1..=17)
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(",");
    h.env.set("NEU_BOX_BPF_EXTRA_MAJORS", &many);
    h.env.set("NEU_BOX_BPF_SHARED_DEVICES", "");
    assert!(devices.policy_args().is_err());

    // Protected device checks on a single-major harness.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    h2.add_card("nvidia255", 195, 255);
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "255");
    // default shared 195:255 conflicts
    assert!(h2.devices().policy_args().is_err());
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "2");
    assert!(h2.devices().policy_args().is_err()); // no managed minor 2
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "255");
    h2.env.set("NEU_BOX_BPF_SHARED_DEVICES", "");
    assert_eq!(
        h2.devices().policy_args().unwrap(),
        vec![
            "--managed-majors",
            "195",
            "--shared-devices",
            "",
            "--protected-devices",
            "195:255"
        ]
    );
    h2.env.set("NEU_BOX_BPF_EXTRA_MAJORS", "236");
    h2.env.set("NEU_BOX_BPF_SHARED_DEVICES", "195:255");
    assert!(h2.devices().policy_args().is_err()); // protected major 195 not managed? no, still in managed; shared conflict
}

#[test]
fn multiplatform_majors_and_no_device_load() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia1", 236, 0);
    let devices = h.devices();
    assert!(devices.policy_args().is_err());

    let h2 = Harness::new();
    h2.env.set("NEU_BOX_SANDBOX_EXECUTABLE", "/fake/native");
    let d2 = h2.devices();
    assert_eq!(d2.managed(), Vec::<String>::new());
    assert_eq!(
        d2.policy_args().unwrap(),
        vec!["--managed-majors", "195", "--shared-devices", "195:255"]
    );
    assert!(d2.load_bpf().is_ok());
    assert!(h2.runner.calls().is_empty());
}

#[test]
fn numa_bdf_and_vendor_mapping_with_cache_and_fallback() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia1", 195, 1);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");

    // sysfs direct identity for card 0.
    h.fs.add_dir("/sys/bus/pci/devices/0000:01:00.0");
    h.fs.add_file("/sys/bus/pci/devices/0000:01:00.0/numa_node", b"3\n");
    h.fs.add_symlink(
        "/sys/dev/char/195:0/device",
        "/sys/bus/pci/devices/0000:01:00.0",
    );
    // Vendor fallback for card 1.
    h.fs.add_file("/sys/bus/pci/devices/0000:02:00.0/numa_node", b"5\n");

    let data = json!({
        "total": 2,
        "devices": [
            {"minor": 0, "pci_bus_id": "01:00.0", "mapping_certain": true},
            {"minor": 1, "pci_bus_id": "00000000:02:00.0", "mapping_certain": true}
        ]
    });
    h.queue_script(&data, true);
    let mapping = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(
        mapping.get("195:0").map(String::as_str),
        Some("0000:01:00.0")
    );
    assert_eq!(
        mapping.get("195:1").map(String::as_str),
        Some("0000:02:00.0")
    );
    assert_eq!(h.runner.calls().len(), 1);
    // Complete, conflict-free mapping is cached.
    let mapping2 = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(mapping, mapping2);
    assert_eq!(h.runner.calls().len(), 1);

    let devices = h.devices();
    let topo = devices.topology(&[
        "195:0".to_string(),
        "195:1".to_string(),
        "195:9".to_string(),
    ]);
    assert_eq!(topo.get("195:0"), Some(&3));
    assert_eq!(topo.get("195:1"), Some(&5));
    assert_eq!(topo.get("195:9").copied().unwrap_or(-1), -1);

    assert_eq!(
        numa::normalize_bdf(Some(" 01:00.0 ")).as_deref(),
        Some("0000:01:00.0")
    );
    assert_eq!(
        numa::normalize_bdf(Some("00000000:0000:AB:0c.7")).as_deref(),
        Some("0000:ab:0c.7")
    );
    assert!(numa::normalize_bdf(Some("1:00.0")).is_none());
    assert!(numa::normalize_bdf(Some("0000:01:00.8")).is_none());
}

#[test]
fn vendor_conflicts_npu_certainty_and_partial_cache() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia1", 195, 1);
    h.add_card("nvidia2", 195, 2);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");

    // Partial mapping is returned but not cached.
    h.queue_script(
        &json!({"total": 3, "devices": [
            {"minor": 0, "pci_bus_id": "01:00.0", "mapping_certain": true}
        ]}),
        true,
    );
    let partial = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(partial.len(), 1);
    assert_eq!(h.runner.calls().len(), 1);

    // npu_id is accepted only with explicit certainty; conflicts are dropped.
    h.queue_script(
        &json!({"total": 3, "devices": [
            {"npu_id": 0, "pci_bus_id": "01:00.0", "mapping_certain": true},
            {"npu_id": 1, "pci_bus_id": "02:00.0", "mapping_certain": false},
            {"minor": 2, "pci_bus_id": "03:00.0"},
            {"minor": 2, "pci_bus_id": "04:00.0"}
        ]}),
        true,
    );
    let conflicting = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(conflicting.len(), 1);
    assert_eq!(
        conflicting.get("195:0").map(String::as_str),
        Some("0000:01:00.0")
    );
    // Not complete / had conflicts, so not cached.
    assert_eq!(h.runner.calls().len(), 2);

    // Same BDF claimed by two minors conflicts both.
    h.queue_script(
        &json!({"total": 3, "devices": [
            {"minor": 0, "pci_bus_id": "01:00.0"},
            {"minor": 1, "pci_bus_id": "01:00.0"},
            {"minor": 2, "pci_bus_id": "03:00.0"}
        ]}),
        true,
    );
    let bdf_conflict = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(bdf_conflict.len(), 1);
    assert_eq!(
        bdf_conflict.get("195:2").map(String::as_str),
        Some("0000:03:00.0")
    );

    // Complete conflict-free mapping is cached.
    h.queue_script(
        &json!({"total": 3, "devices": [
            {"minor": 0, "pci_bus_id": "01:00.0"},
            {"minor": 1, "pci_bus_id": "02:00.0"},
            {"minor": 2, "pci_bus_id": "03:00.0"}
        ]}),
        true,
    );
    let complete = vendor::pci_bus_ids(&h.ctx);
    assert_eq!(complete.len(), 3);
    let calls_before = h.runner.calls().len();
    assert_eq!(vendor::pci_bus_ids(&h.ctx), complete);
    assert_eq!(h.runner.calls().len(), calls_before);
}

#[test]
fn numa_unknown_is_not_cached_and_minus_one_is_unknown() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.fs.add_file("/sys/bus/pci/devices/0000:01:00.0/numa_node", b"-1\n");
    h.fs.add_symlink(
        "/sys/dev/char/195:0/device",
        "/sys/bus/pci/devices/0000:01:00.0",
    );
    let devices = h.devices();
    let topo = devices.topology(&["195:0".to_string()]);
    assert_eq!(topo.get("195:0").copied().unwrap_or(-1), -1);

    // Fix sysfs later: unknown was not cached so it becomes resolvable.
    h.fs.add_file("/sys/bus/pci/devices/0000:01:00.0/numa_node", b"7\n");
    let topo = devices.topology(&["195:0".to_string()]);
    assert_eq!(topo.get("195:0"), Some(&7));
}

#[derive(serde::Serialize)]
struct ScriptFixture<'a> {
    total: i64,
    busy_ids: &'a [i64],
    devices: Vec<Value>,
}

fn test_identity(pid: i64, user: Option<&str>) -> Value {
    json!({
        "pid": pid,
        "uid": if user.is_some() { Value::from(1000) } else { Value::Null },
        "user": match user { Some(name) => Value::String(name.to_string()), None => Value::Null },
        "user_available": user.is_some(),
        "name": "worker",
        "name_available": true,
        "alive": true,
    })
}

#[test]
fn telemetry_snapshot_fields_identity_memory_and_numa_fallback() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    // sysfs mapping for card 0
    h.fs.add_dir("/sys/bus/pci/devices/0000:01:00.0");
    h.fs.add_file("/sys/bus/pci/devices/0000:01:00.0/numa_node", b"3\n");
    h.fs.add_symlink(
        "/sys/dev/char/195:0/device",
        "/sys/bus/pci/devices/0000:01:00.0",
    );
    // vendor BDF fallback for card 1
    h.fs.add_file("/sys/bus/pci/devices/0000:02:00.0/numa_node", b"5\n");

    let managed = Some(vec![
        ("/dev/nvidia0".to_string(), "195:0".to_string()),
        ("/dev/nvidia1".to_string(), "195:1".to_string()),
    ]);
    let data = json!({
        "vendor": "nvidia",
        "total": 2,
        "busy_ids": [11],
        "devices": [
            {
                "minor": 0,
                "pci_bus_id": "01:00.0",
                "uuid": "GPU-0",
                "visible": true,
                "busy": false,
                "mapping_certain": true,
                "memory_total_mb": "8192",
                "memory_used_mb": "2048",
                "utilization_percent": "25.5",
                "processes_known": true,
                "processes_coverage": "complete",
                "processes": [
                    {"pid": 123, "memory_mb": 100, "chip_id": 2},
                    {"pid": 123, "memory_mb": 999},
                    {"pid": 0},
                    {"pid": 124, "memory_mb": "N/A"}
                ]
            },
            {
                "minor": 1,
                "pci_bus_id": "02:00.0",
                "visible": true,
                "busy": false,
                "mapping_certain": false,
                "memory_total_mb": 1000,
                "memory_used_mb": 2000,
                "processes_known": true,
                "processes": []
            }
        ]
    });
    let reservations = vec![json!({
        "sandbox": "sbx_alice_1.slice",
        "owner": "alice",
        "kind": "task",
        "task_id": "task1",
        "created_at": 12.0,
        "devices": ["195:0"]
    })];
    let proc = |pid: i64| -> Value {
        if pid == 123 {
            test_identity(123, Some("alice"))
        } else {
            test_identity(pid, None)
        }
    };
    let snapshot = collect_ok(
        &h.ctx,
        Some(Some(data)),
        managed,
        Some((reservations, true)),
        Some(&proc),
        Some(100.0),
    );
    assert_eq!(snapshot["available"], true);
    assert_eq!(snapshot["reason"], Value::Null);
    assert_eq!(snapshot["vendor"], "nvidia");
    assert_eq!(snapshot["collected_at"].as_f64(), Some(100.0));
    assert_eq!(snapshot["reservations_known"], true);
    assert_eq!(snapshot["protected_pool_known"], true);
    assert_eq!(snapshot["protected_devices"], json!([]));
    let cards = snapshot["devices"].as_array().unwrap();
    assert_eq!(cards.len(), 2);

    let card0 = &cards[0];
    assert_eq!(card0["minor"], 0);
    assert_eq!(card0["path"], "/dev/nvidia0");
    assert_eq!(card0["device"], "195:0");
    assert_eq!(card0["vendor"], "nvidia");
    assert_eq!(card0["pci_bus_id"], "01:00.0");
    assert_eq!(card0["uuid"], "GPU-0");
    assert_eq!(card0["numa_node"], 3);
    assert_eq!(card0["protected"], false);
    assert_eq!(card0["vendor_visible"], true);
    assert_eq!(card0["busy"], false);
    assert_eq!(card0["scheduler_free"], false);
    assert_eq!(card0["memory_total_mb"], 8192);
    assert_eq!(card0["memory_used_mb"], 2048);
    assert!((card0["memory_used_percent"].as_f64().unwrap() - 25.0).abs() < 1e-9);
    assert_eq!(card0["utilization_percent"], 25.5);
    assert_eq!(card0["metrics_available"], true);
    assert_eq!(card0["mapping_certain"], true);
    assert_eq!(card0["identity_ambiguous"], false);
    assert_eq!(card0["processes_known"], true);
    assert_eq!(card0["processes_coverage"], "complete");
    assert_eq!(card0["users"], json!(["alice"]));
    assert_eq!(card0["reservations"].as_array().unwrap().len(), 1);
    let processes = card0["processes"].as_array().unwrap();
    assert_eq!(processes.len(), 2);
    assert_eq!(processes[0]["pid"], 123);
    assert_eq!(processes[0]["memory_mb"], 100);
    assert_eq!(processes[0]["chip_id"], 2);
    assert_eq!(processes[1]["pid"], 124);
    assert_eq!(processes[1]["memory_mb"], Value::Null);

    let card1 = &cards[1];
    assert_eq!(card1["vendor"], "nvidia");
    assert_eq!(card1["numa_node"], 5);
    assert_eq!(card1["mapping_certain"], false);
    assert_eq!(card1["memory_total_mb"], Value::Null);
    assert_eq!(card1["memory_used_mb"], Value::Null);
    assert_eq!(card1["memory_used_percent"], Value::Null);
    assert_eq!(card1["metrics_available"], false);
    assert_eq!(card1["processes_known"], false);
    assert_eq!(card1["busy"], Value::Null);
    assert_eq!(card1["scheduler_free"], Value::Null);
}

#[test]
fn telemetry_busy_ids_fallback_ambiguity_and_unavailable() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    let managed = Some(vec![
        ("/dev/nvidia0".to_string(), "195:0".to_string()),
        ("/dev/nvidia1".to_string(), "195:1".to_string()),
    ]);
    // Duplicate minor rows are ambiguous; missing entry uses busy_ids.
    let data = json!({
        "total": 2,
        "busy_ids": [0],
        "devices": [
            {"minor": 0, "busy": false, "processes_known": true, "processes": []},
            {"minor": 0, "busy": true, "processes_known": true, "processes": []}
        ]
    });
    let snapshot = collect_ok(
        &h.ctx,
        Some(Some(data)),
        managed.clone(),
        Some((Vec::new(), true)),
        None,
        Some(1.0),
    );
    let cards = snapshot["devices"].as_array().unwrap();
    assert_eq!(cards[0]["identity_ambiguous"], true);
    assert_eq!(cards[0]["busy"], Value::Null);
    assert_eq!(cards[0]["metrics_available"], false);
    assert_eq!(cards[0]["processes_known"], false);
    assert_eq!(cards[0]["scheduler_free"], Value::Null);
    assert_eq!(cards[1]["identity_ambiguous"], false);
    assert_eq!(cards[1]["busy"], false);
    assert_eq!(cards[1]["scheduler_free"], true);

    // Vendor total=0 with managed cards is unavailable and clears busy_ids.
    let data = json!({
        "total": 0,
        "busy_ids": [0],
        "devices": []
    });
    let snapshot = collect_ok(
        &h.ctx,
        Some(Some(data)),
        managed,
        Some((Vec::new(), true)),
        None,
        Some(2.0),
    );
    assert_eq!(snapshot["available"], false);
    assert_eq!(snapshot["reason"], "vendor_unavailable");
    let cards = snapshot["devices"].as_array().unwrap();
    for card in cards {
        assert_eq!(card["busy"], Value::Null);
        assert_eq!(card["scheduler_free"], Value::Null);
        assert_eq!(card["metrics_available"], false);
    }
}

#[test]
fn telemetry_public_cache_fresh_reservations_force_and_stale() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let data = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({"memory_total_mb": 1000, "memory_used_mb": 100}))]
    });
    h.queue_script(&data, true);
    let devices = h.devices();

    let snap = devices.snapshot(false);
    assert_eq!(snap["available"], true);
    assert_eq!(snap["stale"], false);
    assert!(snap["age_seconds"].as_f64().unwrap() >= 0.0);
    assert!(snap["reservations_at"].is_number());
    assert_eq!(snap["devices"][0]["scheduler_free"], true);
    assert_eq!(snap["devices"][0]["memory_total_mb"], 1000);
    assert_eq!(h.runner.calls().len(), 1);

    // Cache hit does not rerun the script, but reservations are fresh per view.
    h.add_sandbox("sbx_a_1.slice", &["195:0"]);
    let snap = devices.snapshot(false);
    assert_eq!(h.runner.calls().len(), 1);
    assert_eq!(snap["devices"][0]["scheduler_free"], false);
    assert_eq!(
        snap["devices"][0]["reservations"].as_array().unwrap().len(),
        1
    );

    // Force refreshes even inside TTL.
    h.queue_script(&json!({"total": 1, "busy_ids": [0], "devices": []}), true);
    let snap = devices.snapshot(true);
    assert_eq!(h.runner.calls().len(), 2);
    assert_eq!(snap["devices"][0]["busy"], true);
    assert_eq!(snap["devices"][0]["scheduler_free"], false);

    // Expired cache is refreshed on non-force read.
    {
        let mut state = h.ctx.telemetry.lock().unwrap();
        state.snapshot_at = Some(Instant::now() - Duration::from_secs(9));
    }
    h.queue_script(&data, true);
    let snap = devices.snapshot(false);
    assert_eq!(h.runner.calls().len(), 3);
    assert_eq!(snap["stale"], false);
    assert_eq!(snap["devices"][0]["busy"], false);

    // Stale view marks scheduler_free unknown unless reserved.
    let stale = telemetry::fresh_view_for_test(&h.ctx, &snap, 12.0, true);
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["age_seconds"], 12.0);
    assert_eq!(stale["devices"][0]["scheduler_free"], false); // reserved in DB
    h.conn()
        .execute("DELETE FROM sandboxes WHERE name='sbx_a_1.slice'", [])
        .unwrap();
    let stale = telemetry::fresh_view_for_test(&h.ctx, &snap, 12.0, true);
    assert_eq!(stale["devices"][0]["scheduler_free"], Value::Null);
    assert_eq!(stale["reservations_known"], true);
}

#[test]
fn telemetry_config_invalid_and_reservation_unknown_fail_closed() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.env
        .set("NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT", "not-a-number");
    let devices = h.devices();
    let snap = devices.snapshot(false);
    assert_eq!(snap["available"], false);
    assert_eq!(snap["reason"], "vendor_config_invalid");
    assert_eq!(snap["stale"], true);
    assert_eq!(snap["age_seconds"], 0.0);
    assert!(snap["reservations_at"].is_number());
    assert!(h.runner.calls().is_empty());

    h.env.set("NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT", "0.5");
    let snap = devices.snapshot(false);
    assert_eq!(snap["reason"], "vendor_config_invalid");

    // A cached snapshot with reservations unknown cannot claim free cards.
    h.env.set("NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT", "3");
    let data = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({}))]
    });
    let managed = Some(vec![("/dev/nvidia0".to_string(), "195:0".to_string())]);
    let base = collect_ok(
        &h.ctx,
        Some(Some(data)),
        managed,
        Some((Vec::new(), false)),
        None,
        Some(1.0),
    );
    assert_eq!(base["reservations_known"], false);
    assert_eq!(base["devices"][0]["scheduler_free"], Value::Null);
    assert_eq!(base["devices"][0]["protected_idle"], Value::Null);
}

#[test]
fn db_reservation_kinds_and_running_task_owner() {
    let h = Harness::new();
    h.add_sandbox("sbx_alice_task1.slice", &["195:0"]);
    h.add_sandbox("sbx_bob_42.slice", &["195:1"]);
    h.add_sandbox("plain_box", &["195:2"]);
    h.add_sandbox("weird.slice", &["195:3"]);
    h.add_task("task1", "alice", "running");
    h.add_task("task2", "carol", "queued");
    h.add_sandbox("sbx_carol_task2.slice", &["195:4"]);

    let (reservations, known) = db::load_reservations(&h.db_path).unwrap();
    assert!(known);
    assert_eq!(reservations.len(), 5);
    let by_name: HashMap<String, Value> = reservations
        .into_iter()
        .map(|record| (record["sandbox"].as_str().unwrap().to_string(), record))
        .collect();
    let task = &by_name["sbx_alice_task1.slice"];
    assert_eq!(task["kind"], "task");
    assert_eq!(task["owner"], "alice");
    assert_eq!(task["task_id"], "task1");
    assert_eq!(task["created_at"], 123.5);

    let session = &by_name["sbx_bob_42.slice"];
    assert_eq!(session["kind"], "session");
    assert_eq!(session["owner"], "bob");
    assert_eq!(session["task_id"], Value::Null);

    let ordinary = &by_name["plain_box"];
    assert_eq!(ordinary["kind"], "sandbox");
    assert_eq!(ordinary["owner"], Value::Null);

    assert_eq!(by_name["weird.slice"]["kind"], "session");
    // Queued tasks do not match as running task owners.
    let queued_sandbox = &by_name["sbx_carol_task2.slice"];
    assert_eq!(queued_sandbox["kind"], "session");
    assert_eq!(queued_sandbox["owner"], "carol");
    assert_eq!(queued_sandbox["task_id"], Value::Null);

    // Malformed reservation evidence fails closed.
    h.conn()
        .execute(
            "UPDATE sandboxes SET devices='not-json' WHERE name='plain_box'",
            [],
        )
        .unwrap();
    assert!(db::load_reservations(&h.db_path).is_err());
    assert!(db::all_sandbox_devices(&h.db_path).is_err());
}

#[test]
fn protection_auto_half_pool_fd_holders_cache_and_npu_certainty() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    for index in 0..3 {
        h.add_card(&format!("nvidia{index}"), 195, index);
    }
    h.env.set("NEU_BOX_PROTECTED_DEVICES", "auto");
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let data = json!({
        "total": 3,
        "busy_ids": [],
        "devices": [
            script_device(0, json!({"pci_bus_id": "01:00.0"})),
            script_device(1, json!({"pci_bus_id": "02:00.0"})),
            script_device(2, json!({"pci_bus_id": "03:00.0"}))
        ]
    });
    // Minor 0 is held open by a foreign FD; required = ceil(3/2) = 2.
    h.fs.add_char("/proc/555/fd/9", 195, 0);
    h.queue_script(&data, true);
    let chosen = protection::protected_devices(&h.ctx).unwrap();
    assert_eq!(chosen, vec!["195:1".to_string(), "195:2".to_string()]);
    assert_eq!(h.runner.calls().len(), 1);
    // Cached for Worker lifetime; no second script call.
    assert_eq!(
        protection::protected_devices(&h.ctx).unwrap(),
        vec!["195:1".to_string(), "195:2".to_string()]
    );
    assert_eq!(h.runner.calls().len(), 1);

    // Insufficient verified idle cards fails strictly and is not cached.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    for index in 0..3 {
        h2.add_card(&format!("nvidia{index}"), 195, index);
    }
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "auto");
    h2.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let poor = json!({
        "total": 3,
        "busy_ids": [],
        "devices": [
            script_device(0, json!({"busy": true})),
            script_device(1, json!({"processes": [{"pid": 77}]})),
            script_device(2, json!({}))
        ]
    });
    h2.queue_script(&poor, true);
    let error = protection::protected_devices(&h2.ctx)
        .unwrap_err()
        .to_string();
    assert!(error.contains("需要 2 张空闲卡"), "{error}");
    assert!(error.contains("当前仅有 1 张可验证空闲"), "{error}");
    assert!(error.contains("0:busy-or-unknown"), "{error}");
    assert!(error.contains("1:vendor-process"), "{error}");
    assert_eq!(h2.runner.calls().len(), 1);

    // A later retry can succeed because failures are not cached.
    let good = json!({
        "total": 3,
        "busy_ids": [],
        "devices": [
            script_device(0, json!({})),
            script_device(1, json!({})),
            script_device(2, json!({}))
        ]
    });
    h2.queue_script(&good, true);
    assert_eq!(
        protection::protected_devices(&h2.ctx).unwrap(),
        vec!["195:0".to_string(), "195:1".to_string()]
    );
    assert_eq!(h2.runner.calls().len(), 2);

    // npu_id ordering requires explicit mapping_certain=true.
    let h3 = Harness::new();
    h3.set_filter("nvidia[0-9]+");
    h3.add_card("nvidia0", 195, 0);
    h3.add_card("nvidia1", 195, 1);
    h3.env.set("NEU_BOX_PROTECTED_DEVICES", "auto");
    h3.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h3.queue_script(
        &json!({
            "total": 2,
            "busy_ids": [],
            "devices": [
                {
                    "npu_id": 0, "visible": true, "busy": false,
                    "mapping_certain": true, "processes_known": true,
                    "processes": [], "pci_bus_id": "01:00.0"
                },
                {
                    "npu_id": 1, "visible": true, "busy": false,
                    "mapping_certain": false, "processes_known": true,
                    "processes": [], "pci_bus_id": "02:00.0"
                }
            ]
        }),
        true,
    );
    assert_eq!(
        protection::protected_devices(&h3.ctx).unwrap(),
        vec!["195:0".to_string()]
    );
}

#[test]
fn protection_recovered_owner_evidence_and_ledger_mismatch() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.add_sandbox("sbx_alice_1.slice", &["195:0"]);
    h.fs.set_dir_ino("/sys/fs/cgroup/sandbox_sbx_alice_1.slice", 777);
    h.fs.add_file(
        "/run/neu-box/sandbox-state/cgroup_id_sbx_alice_1.slice",
        b"777\n",
    );
    h.fs.add_file("/proc/200/cgroup", b"0::/sandbox_sbx_alice_1.slice\n");
    h.fs.add_char("/proc/200/fd/3", 195, 0);

    let data = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [{"minor": 0, "processes": [{"pid": 200}]}]
    });
    h.queue_script(&data, true);
    h.queue_script(&data, false);
    let lookup = |name: &str, cgroup: u64| -> Result<HashSet<String>, String> {
        assert_eq!(name, "sbx_alice_1.slice");
        assert_eq!(cgroup, 777);
        Ok(HashSet::from(["195:0".to_string()]))
    };
    let violations =
        protection::preexisting_access_violations(&h.ctx, &["195:0".to_string()], Some(&lookup));
    assert!(violations.is_empty(), "{violations:?}");
    assert_eq!(h.runner.calls().len(), 2);

    // Reservation ledger mismatch is rejected without killing the workload.
    let mismatch = |_name: &str, _cgroup: u64| -> Result<HashSet<String>, String> {
        Ok(HashSet::from(["195:0".to_string(), "195:1".to_string()]))
    };
    let violations =
        protection::preexisting_access_violations(&h.ctx, &["195:0".to_string()], Some(&mismatch));
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("reserved_devices 与账本不一致"),
        "{violations:?}"
    );

    // Stored cgroup identity must match the live inode.
    h.fs.add_file(
        "/run/neu-box/sandbox-state/cgroup_id_sbx_alice_1.slice",
        b"778\n",
    );
    let violations =
        protection::preexisting_access_violations(&h.ctx, &["195:0".to_string()], Some(&lookup));
    assert_eq!(violations.len(), 1);
    assert!(
        violations[0].contains("native owner 778 与实际 cgroup 777 不一致"),
        "{violations:?}"
    );

    // Missing evidence file fails closed.
    h.fs.add_file(
        "/run/neu-box/sandbox-state/cgroup_id_sbx_alice_1.slice",
        b"",
    );
    let violations =
        protection::preexisting_access_violations(&h.ctx, &["195:0".to_string()], Some(&lookup));
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("native owner"), "{violations:?}");
}

#[test]
fn protection_foreign_fd_vendor_busy_and_proc_failure() {
    // Foreign FD holder.
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.fs.add_file("/proc/201/cgroup", b"0::/sandbox_sbx_other.slice\n");
    h.fs.add_char("/proc/201/fd/5", 195, 0);
    let data = json!({"total": 1, "busy_ids": [], "devices": []});
    h.queue_script(&data, true);
    h.queue_script(&data, false);
    let violations =
        protection::preexisting_access_violations(&h.ctx, &["195:0".to_string()], None);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("PID 201"), "{violations:?}");
    assert!(violations[0].contains("预先打开"), "{violations:?}");

    // Vendor-reported foreign PID.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    h2.add_card("nvidia0", 195, 0);
    h2.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h2.fs
        .add_file("/proc/202/cgroup", b"0::/sandbox_sbx_foreign.slice\n");
    h2.queue_script(
        &json!({
            "total": 1,
            "busy_ids": [],
            "devices": [{"minor": 0, "processes": [{"pid": 202}]}]
        }),
        true,
    );
    h2.queue_script(&json!({"total": 1, "busy_ids": [], "devices": []}), false);
    let violations =
        protection::preexisting_access_violations(&h2.ctx, &["195:0".to_string()], None);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("厂商报给外部 PID 202"),
        "{violations:?}"
    );

    // Busy report without attributable holder is a violation.
    let h3 = Harness::new();
    h3.set_filter("nvidia[0-9]+");
    h3.add_card("nvidia0", 195, 0);
    h3.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h3.queue_script(&json!({"total": 1, "busy_ids": [], "devices": []}), true);
    h3.queue_script(&json!({"total": 1, "busy_ids": [0], "devices": []}), false);
    let violations =
        protection::preexisting_access_violations(&h3.ctx, &["195:0".to_string()], None);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(
        violations[0].contains("被外部作业报为 busy"),
        "{violations:?}"
    );

    // Unreadable /proc fails closed.
    let h4 = Harness::new();
    h4.set_filter("nvidia[0-9]+");
    h4.add_card("nvidia0", 195, 0);
    h4.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h4.fs.fail_read_dir("/proc");
    let violations =
        protection::preexisting_access_violations(&h4.ctx, &["195:0".to_string()], None);
    assert_eq!(violations.len(), 1);
    assert!(violations[0].contains("无法读取 /proc"), "{violations:?}");
}

#[test]
fn load_bpf_cli_args_object_verification_and_failures() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_PROTECTED_DEVICES", "0");
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info-script");
    h.env.set("NEU_BOX_SANDBOX_EXECUTABLE", "/fake/nexus");
    h.env
        .set("LD_LIBRARY_PATH", "/usr/libexec/neu-box/lib:/opt/keep");
    h.fs.add_file("/fake/device_block.o", b"obj");
    let empty_script = json!({"total": 1, "busy_ids": [], "devices": []});
    h.queue_script(&empty_script, true); // pre vendor processes
    h.queue_script(&empty_script, false); // pre external busy
    h.queue_script_raw(0, "", ""); // native load
    h.queue_script(&empty_script, true); // post vendor processes
    h.queue_script(&empty_script, false); // post external busy
    h.devices().load_bpf().unwrap();
    let calls = h.runner.calls();
    assert_eq!(calls.len(), 5);
    let native = &calls[2];
    assert_eq!(native.0, PathBuf::from("/fake/nexus"));
    assert_eq!(native.3, Duration::from_secs_f64(30.0));
    assert_eq!(
        native.1,
        vec![
            "--bpf-object".to_string(),
            "/fake/device_block.o".to_string(),
            "--managed-majors".to_string(),
            "195".to_string(),
            "--shared-devices".to_string(),
            "195:255".to_string(),
            "--protected-devices".to_string(),
            "195:0".to_string(),
            "load".to_string(),
        ]
    );
    assert_eq!(
        native.2.get("LD_LIBRARY_PATH").map(String::as_str),
        Some("/opt/keep")
    );

    // Native load failure propagates stderr and stops before post-check.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    h2.add_card("nvidia0", 195, 0);
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "0");
    h2.env
        .set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info-script");
    h2.env.set("NEU_BOX_SANDBOX_EXECUTABLE", "/fake/nexus");
    h2.queue_script(&empty_script, true);
    h2.queue_script(&empty_script, false);
    h2.queue_script_raw(1, "", "boom\n");
    let error = h2.devices().load_bpf().unwrap_err().to_string();
    assert!(error.contains("加载 sandbox BPF 失败: boom"), "{error}");
    assert_eq!(h2.runner.calls().len(), 3);

    // Pre-verification detects a foreign holder and never loads BPF.
    let h3 = Harness::new();
    h3.set_filter("nvidia[0-9]+");
    h3.add_card("nvidia0", 195, 0);
    h3.env.set("NEU_BOX_PROTECTED_DEVICES", "0");
    h3.env
        .set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info-script");
    h3.env.set("NEU_BOX_SANDBOX_EXECUTABLE", "/fake/nexus");
    h3.fs
        .add_file("/proc/9/cgroup", b"0::/sandbox_foreign.slice\n");
    h3.fs.add_char("/proc/9/fd/1", 195, 0);
    let error = h3.devices().load_bpf().unwrap_err().to_string();
    assert!(
        error.contains("保护池启动检查失败（加载保护池前）"),
        "{error}"
    );
    let calls = h3.runner.calls();
    assert!(
        calls
            .iter()
            .all(|call| !call.1.iter().any(|arg| arg == "load"))
    );

    // Post-verification catches a card opened during load/attach.
    let h4 = Harness::new();
    h4.set_filter("nvidia[0-9]+");
    h4.add_card("nvidia0", 195, 0);
    h4.env.set("NEU_BOX_PROTECTED_DEVICES", "0");
    h4.env
        .set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info-script");
    h4.env.set("NEU_BOX_SANDBOX_EXECUTABLE", "/fake/nexus");
    h4.queue_script(&empty_script, true);
    h4.queue_script(&empty_script, false);
    h4.queue_script_raw(0, "", "");
    h4.queue_script(
        &json!({
            "total": 1,
            "busy_ids": [],
            "devices": [{"minor": 0, "processes": [{"pid": 999}]}]
        }),
        true,
    );
    h4.queue_script(&empty_script, false);
    let error = h4.devices().load_bpf().unwrap_err().to_string();
    assert!(
        error.contains("保护池启动检查失败（保护池生效后）"),
        "{error}"
    );
    assert!(error.contains("PID 999"), "{error}");
    assert_eq!(h4.runner.calls().len(), 5);
}

#[test]
fn status_reports_online_devices_metrics_and_active_sandboxes() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia1", 195, 1);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.set_metrics((8, 87.34), (16_000_000, 9_000_000));
    h.add_sandbox("sbx_a_1.slice", &["195:1"]);
    let data = json!({
        "vendor": "nvidia",
        "total": 2,
        "busy_ids": [],
        "devices": [script_device(0, json!({})), script_device(1, json!({}))]
    });
    h.queue_script(&data, true);
    h.queue_script_raw(0, "sbx_alive_1.slice\n", "");
    let status = h.devices().status();

    assert_eq!(status["status"], "online");
    assert_eq!(status["total_cpu"], 8);
    assert!((status["idle_cpu"].as_f64().unwrap() - 87.3).abs() < 1e-9);
    assert_eq!(status["total_mem"], 16_000_000);
    assert_eq!(status["idle_mem"], 9_000_000);
    assert_eq!(status["total_devices"], 2);
    assert_eq!(status["idle_devices"], 1);
    assert_eq!(status["dev_status"]["0"], 0);
    assert_eq!(status["dev_status"]["1"], 1);
    assert_eq!(status["device_telemetry"]["available"], true);
    assert_eq!(status["active_sandboxes"], 1);
    assert_eq!(status["api_version"], json!(2));
    assert!(status.get("maintenance").is_none());
    assert_eq!(h.runner.calls().len(), 2);

    // Conservative when vendor telemetry is unavailable and cgroup fallback lists sandboxes.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    h2.add_card("nvidia0", 195, 0);
    h2.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h2.set_metrics((2, 50.0), (100, 50));
    h2.fs.add_dir("/sys/fs/cgroup/sandbox_sbx_live.slice");
    let status = h2.devices().status();
    assert_eq!(status["device_telemetry"]["available"], false);
    assert_eq!(status["dev_status"]["0"], 1);
    assert_eq!(status["idle_devices"], 0);
    assert_eq!(status["active_sandboxes"], 1);

    // DB failure marks allocations unknown and therefore all cards busy.
    let h3 = Harness::new();
    h3.set_filter("nvidia[0-9]+");
    h3.add_card("nvidia0", 195, 0);
    h3.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let data1 = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({}))]
    });
    h3.conn().execute_batch("DROP TABLE sandboxes").unwrap();
    h3.queue_script(&data1, true);
    h3.queue_script_raw(0, "", "");
    let status = h3.devices().status();
    assert_eq!(status["device_telemetry"]["available"], true);
    assert_eq!(status["dev_status"]["0"], 1);
    assert_eq!(status["idle_devices"], 0);
}

#[test]
fn snapshot_explicit_and_auto_protected_pool_fields() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.add_card("nvidia1", 195, 1);
    h.env.set("NEU_BOX_PROTECTED_DEVICES", "1");
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let data = json!({
        "vendor": "nvidia",
        "total": 2,
        "busy_ids": [],
        "devices": [script_device(0, json!({})), script_device(1, json!({}))]
    });
    h.queue_script(&data, true);
    let snapshot = h.devices().snapshot(false);
    assert_eq!(snapshot["protected_pool_known"], true);
    assert_eq!(snapshot["protected_devices"], json!([1]));
    let cards = snapshot["devices"].as_array().unwrap();
    assert_eq!(cards[0]["protected"], false);
    assert_eq!(cards[0]["protected_idle"], Value::Null);
    assert_eq!(cards[1]["protected"], true);
    assert_eq!(cards[1]["protected_idle"], true);

    // Auto pool selection is reflected in snapshot and cached.
    let h2 = Harness::new();
    h2.set_filter("nvidia[0-9]+");
    for index in 0..3 {
        h2.add_card(&format!("nvidia{index}"), 195, index);
    }
    h2.env.set("NEU_BOX_PROTECTED_DEVICES", "auto");
    h2.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let data3 = json!({
        "vendor": "nvidia",
        "total": 3,
        "busy_ids": [],
        "devices": [
            script_device(0, json!({})),
            script_device(1, json!({})),
            script_device(2, json!({}))
        ]
    });
    h2.queue_script(&data3, true); // collection sample
    h2.queue_script(&data3, true); // auto pool probe
    let snapshot = h2.devices().snapshot(false);
    assert_eq!(snapshot["protected_pool_known"], true);
    assert_eq!(snapshot["protected_devices"], json!([0, 1]));
    let cards = snapshot["devices"].as_array().unwrap();
    assert_eq!(cards[0]["protected"], true);
    assert_eq!(cards[0]["protected_idle"], true);
    assert_eq!(cards[1]["protected"], true);
    assert_eq!(cards[2]["protected"], false);

    // Auto failure marks the pool unknown rather than pretending it is empty.
    let h3 = Harness::new();
    h3.set_filter("nvidia[0-9]+");
    h3.add_card("nvidia0", 195, 0);
    h3.env.set("NEU_BOX_PROTECTED_DEVICES", "auto");
    h3.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let busy_data = json!({
        "vendor": "nvidia",
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({"busy": true}))]
    });
    h3.queue_script(&busy_data, true);
    h3.queue_script(&busy_data, true);
    let snapshot = h3.devices().snapshot(false);
    assert_eq!(snapshot["protected_pool_known"], false);
    assert_eq!(snapshot["protected_devices"], Value::Null);
    let cards = snapshot["devices"].as_array().unwrap();
    assert_eq!(cards[0]["protected"], Value::Null);
    assert_eq!(cards[0]["protected_idle"], Value::Null);
}

#[test]
fn utilization_snapshot_bypasses_cache_and_in_progress_refresh() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let cached_data = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({}))]
    });
    h.queue_script(&cached_data, true);
    let devices = h.devices();
    let cached = devices.snapshot(false);
    assert_eq!(cached["available"], true);
    assert_eq!(cached["devices"][0]["busy"], false);
    assert_eq!(cached["devices"][0]["scheduler_free"], true);
    assert_eq!(h.runner.calls().len(), 1);

    // Simulate another refresh currently in progress with a cached sample.
    {
        let mut state = h.ctx.telemetry.lock().unwrap();
        state.collecting = true;
    }
    h.queue_script(&json!({"total": 1, "busy_ids": [0], "devices": []}), true);
    let fresh = devices.utilization_snapshot();
    assert_eq!(h.runner.calls().len(), 2);
    assert_eq!(fresh["available"], true);
    assert_eq!(fresh["stale"], false);
    assert_eq!(fresh["devices"][0]["busy"], true);
    assert_eq!(fresh["devices"][0]["scheduler_free"], false);
    {
        let state = h.ctx.telemetry.lock().unwrap();
        assert!(state.collecting);
    }
}

#[test]
fn utilization_snapshot_fails_closed_without_falling_back_to_cache() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    h.add_card("nvidia0", 195, 0);
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    let free_data = json!({
        "total": 1,
        "busy_ids": [],
        "devices": [script_device(0, json!({}))]
    });
    h.queue_script(&free_data, true);
    let devices = h.devices();
    let cached = devices.snapshot(false);
    assert_eq!(cached["available"], true);
    assert_eq!(cached["devices"][0]["scheduler_free"], true);

    // No runner response -> fresh collection is unavailable; cached free card
    // must not be reported as schedulable.
    let fresh = devices.utilization_snapshot();
    assert_eq!(fresh["available"], false);
    assert_eq!(fresh["reason"], "vendor_unavailable");
    assert_eq!(fresh["stale"], false);
    assert_eq!(fresh["devices"][0]["scheduler_free"], Value::Null);
    assert_eq!(fresh["devices"][0]["busy"], Value::Null);

    // The uncached call must not mutate the cache.
    let still_cached = devices.snapshot(false);
    assert_eq!(still_cached["available"], true);
    assert_eq!(still_cached["devices"][0]["scheduler_free"], true);
    assert_eq!(h.runner.calls().len(), 2);

    h.env.set("NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT", "invalid");
    let invalid = devices.utilization_snapshot();
    assert_eq!(invalid["available"], false);
    assert_eq!(invalid["reason"], "vendor_config_invalid");
    assert_eq!(invalid["stale"], true);
    assert_eq!(h.runner.calls().len(), 2);
}

#[test]
fn live_pool_checks_busy_open_allocated_and_device_identity() {
    let h = Harness::new();
    h.set_filter("nvidia[0-9]+");
    for index in 0..4 {
        h.add_card(&format!("nvidia{index}"), 195, index);
    }
    h.env.set("NEU_BOX_PROTECTED_DEVICES", "0");
    h.env.set("NEU_BOX_DEVICE_INFO_SCRIPT", "/fake/info");
    h.fs.add_char("/proc/555/fd/9", 195, 0);
    h.add_sandbox("sbx_task", &["195:1"]);
    h.queue_script(
        &json!({
            "total": 4, "busy_ids": [2],
            "devices": (0..4).map(|id| script_device(id, json!({}))).collect::<Vec<_>>()
        }),
        true,
    );
    let dev = h.devices();
    assert_eq!(dev.verified_idle().unwrap(), ["195:3"]);
    assert!(dev.resolve_pool(&[1, 1]).is_err());
    assert!(dev.resolve_pool(&[4]).is_err());
    assert!(dev.set_active_pool(vec!["196:3".into()]).is_err());
    assert_eq!(dev.protected().unwrap(), ["195:0"]);
    h.runner.push_output(0, "", "");
    dev.change_protection("195:3", true).unwrap();
    let args = &h.runner.calls().last().unwrap().1.clone();
    assert!(args.ends_with(&[
        "195:0".into(),
        "protection".into(),
        "add".into(),
        "195:3".into()
    ]));
    dev.set_active_pool(dev.resolve_pool(&[0, 3]).unwrap())
        .unwrap();
    assert_eq!(dev.protected().unwrap(), ["195:0", "195:3"]);
    assert_eq!(dev.startup_pool().unwrap(), ["195:0"]);
    h.runner.push_output(1, "", "reserved");
    assert!(dev.change_protection("195:3", false).is_err());
    assert_eq!(dev.protected().unwrap(), ["195:0", "195:3"]);
}

#![allow(unused_crate_dependencies)]
use anyhow::{Result, anyhow};
use neubox_queue::Queue;
use neubox_queue::backend::Backend;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

static SERIAL: Mutex<()> = Mutex::new(());

const SCHEMA: &str = r#"
CREATE TABLE tasks (
    task_id     TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL,
    command     TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'queued',
    position    INTEGER DEFAULT 0,
    cpu         INTEGER DEFAULT 0,
    mem         TEXT DEFAULT '0',
    devices     TEXT DEFAULT '[]',
    stdout      TEXT,
    stderr      TEXT,
    returncode  INTEGER,
    timed_out   INTEGER DEFAULT 0,
    error       TEXT,
    created_at  REAL,
    started_at  REAL,
    finished_at REAL,
    device_num  INTEGER NOT NULL DEFAULT 0,
    device_ids  TEXT NOT NULL DEFAULT '[]',
    est_time    INTEGER DEFAULT 0,
    target_spec TEXT NOT NULL DEFAULT '{"type":"host"}',
    priority    INTEGER NOT NULL DEFAULT 0 CHECK (priority >= 0 AND priority <= 1),
    command_mode TEXT NOT NULL DEFAULT 'command'
        CHECK (command_mode IN ('command', 'script', 'argv')),
    command_argv TEXT,
    timeout_seconds REAL,
    effective_timeout_seconds REAL,
    execution_started_at REAL,
    deadline_at REAL,
    timeout_metadata_version INTEGER NOT NULL DEFAULT 0,
    share_mode TEXT NOT NULL DEFAULT 'exclusive'
        CHECK (share_mode IN ('exclusive', 'shared'))
);
CREATE INDEX idx_tasks_user ON tasks(user_id);
CREATE INDEX idx_tasks_status ON tasks(status);
CREATE INDEX idx_tasks_created ON tasks(created_at);
CREATE INDEX idx_tasks_priority ON tasks(priority);
CREATE TABLE sandboxes (
    name        TEXT PRIMARY KEY,
    cpu         INTEGER DEFAULT 0,
    mem         TEXT DEFAULT '0',
    devices     TEXT DEFAULT '[]',
    cgroup_path TEXT,
    created_at  REAL,
    pids        TEXT DEFAULT '[]',
    state       TEXT NOT NULL DEFAULT 'ACTIVE'
        CHECK (state IN ('CREATING', 'ACTIVE', 'DESTROYING')),
    origins     TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE containers (
    mount_namespace INTEGER PRIMARY KEY,
    container_ref TEXT NOT NULL,
    container_id TEXT NOT NULL DEFAULT '',
    init_host_pid INTEGER NOT NULL,
    init_start_time INTEGER NOT NULL,
    sandbox_name TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'ACTIVE'
        CHECK (state IN ('ACTIVE', 'DESTROYING')),
    created_at REAL NOT NULL
);
CREATE INDEX idx_containers_sandbox ON containers(sandbox_name);
CREATE TABLE sessions (
    request_id   TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    pid          INTEGER NOT NULL,
    device_num   INTEGER NOT NULL DEFAULT 0,
    device_ids   TEXT NOT NULL DEFAULT '[]',
    priority     INTEGER NOT NULL DEFAULT 0
        CHECK (priority >= 0 AND priority <= 1),
    state        TEXT NOT NULL
        CHECK (state IN ('queued', 'allocating', 'active', 'released',
                         'cancelled', 'failed', 'interrupted')),
    sandbox_name TEXT,
    devices      TEXT NOT NULL DEFAULT '[]',
    code         TEXT,
    requested_at REAL NOT NULL,
    acquired_at  REAL,
    finished_at  REAL
);
CREATE INDEX idx_sessions_state ON sessions(state);
CREATE INDEX idx_sessions_sandbox ON sessions(sandbox_name);
"#;

// The containers index in the real migration comes after containers; keep
// the test schema valid by creating it after both tables.

#[allow(clippy::type_complexity)]
struct FakeState {
    managed: Mutex<Vec<String>>,
    free: Mutex<Vec<String>>,
    topology: Mutex<HashMap<String, i64>>,
    creates: Mutex<Vec<(String, i64, String, Vec<String>)>>,
    destroys: Mutex<Vec<String>>,
    hard_kills: Mutex<Vec<String>>,
    released: Mutex<Vec<(String, Option<i32>)>>,
    lifecycle: Mutex<Value>,
    utilization: Mutex<HashMap<String, f64>>,
    utilization_error: AtomicBool,
    fail_create: AtomicBool,
    fail_destroy: AtomicBool,
    hard_kill_ok: AtomicBool,
    probe_error: AtomicBool,
    hold_preemption: AtomicBool,
    block_runs: AtomicBool,
    release_blocked_runs: AtomicBool,
    runs: Mutex<Vec<Value>>,
}

impl FakeState {
    fn new() -> Arc<Self> {
        let devices = vec!["0:0".to_string(), "0:1".to_string(), "0:2".to_string()];
        let mut topology = HashMap::new();
        topology.insert("0:0".to_string(), 0);
        topology.insert("0:1".to_string(), 0);
        topology.insert("0:2".to_string(), 1);
        Arc::new(Self {
            managed: Mutex::new(devices.clone()),
            free: Mutex::new(devices),
            topology: Mutex::new(topology),
            creates: Mutex::new(Vec::new()),
            destroys: Mutex::new(Vec::new()),
            hard_kills: Mutex::new(Vec::new()),
            released: Mutex::new(Vec::new()),
            lifecycle: Mutex::new(json!({"residuals": []})),
            utilization: Mutex::new(HashMap::new()),
            utilization_error: AtomicBool::new(false),
            fail_create: AtomicBool::new(false),
            fail_destroy: AtomicBool::new(false),
            hard_kill_ok: AtomicBool::new(true),
            probe_error: AtomicBool::new(false),
            hold_preemption: AtomicBool::new(false),
            block_runs: AtomicBool::new(false),
            release_blocked_runs: AtomicBool::new(false),
            runs: Mutex::new(Vec::new()),
        })
    }
}

struct FakeBackend {
    state: Arc<FakeState>,
}

impl Backend for FakeBackend {
    fn managed(&self) -> Vec<String> {
        self.state.managed.lock().unwrap().clone()
    }

    fn free(&self) -> Result<Vec<String>> {
        if self.state.probe_error.load(Ordering::SeqCst) {
            return Err(anyhow!("device probe failed"));
        }
        Ok(self.state.free.lock().unwrap().clone())
    }

    fn topology(&self, devices: &[String]) -> HashMap<String, i64> {
        let topology = self.state.topology.lock().unwrap();
        devices
            .iter()
            .map(|device| (device.clone(), topology.get(device).copied().unwrap_or(-1)))
            .collect()
    }

    fn normalize_target(&self, raw: &Value) -> Result<Value> {
        if raw.is_null() || raw.as_object().is_some_and(|value| value.is_empty()) {
            return Ok(json!({"type": "host"}));
        }
        let Some(object) = raw.as_object() else {
            return Err(anyhow!("target 必须是对象"));
        };
        if object.contains_key("invalid") {
            return Err(anyhow!("invalid target"));
        }
        let mut normalized = object.clone();
        let target_type = normalized
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("host")
            .to_string();
        normalized.insert("type".into(), json!(target_type));
        Ok(Value::Object(normalized))
    }

    fn create(&self, name: &str, cpu: i64, mem: &str, devices: &[String]) -> Result<()> {
        if self.state.fail_create.load(Ordering::SeqCst) {
            return Err(anyhow!("create failed"));
        }
        self.state.creates.lock().unwrap().push((
            name.to_string(),
            cpu,
            mem.to_string(),
            devices.to_vec(),
        ));
        Ok(())
    }

    fn destroy(&self, name: &str) -> Result<()> {
        self.state.destroys.lock().unwrap().push(name.to_string());
        if self.state.fail_destroy.load(Ordering::SeqCst) {
            return Err(anyhow!("destroy failed"));
        }
        Ok(())
    }

    fn hard_kill(&self, name: &str) -> Result<()> {
        self.state.hard_kills.lock().unwrap().push(name.to_string());
        if !self.state.hard_kill_ok.load(Ordering::SeqCst) {
            return Err(anyhow!("hard kill failed"));
        }
        Ok(())
    }

    fn lifecycle_status(&self) -> Value {
        self.state.lifecycle.lock().unwrap().clone()
    }

    fn release_session(&self, name: &str, host_pid: Option<i32>) -> Result<()> {
        self.state
            .released
            .lock()
            .unwrap()
            .push((name.to_string(), host_pid));
        Ok(())
    }

    fn utilization(&self) -> Result<HashMap<String, f64>> {
        if self.state.utilization_error.load(Ordering::SeqCst) {
            return Err(anyhow!("vendor unavailable"));
        }
        Ok(self.state.utilization.lock().unwrap().clone())
    }

    fn run(
        &self,
        task: &Value,
        _name: &str,
        _log: &Path,
        stop: &std::sync::atomic::AtomicU8,
        started: &(dyn Fn() + Sync),
    ) -> Result<Value> {
        started();
        self.state.runs.lock().unwrap().push(task.clone());
        if self.state.block_runs.load(Ordering::SeqCst) {
            loop {
                let code = stop.load(Ordering::SeqCst);
                if code == 3 && !self.state.hold_preemption.load(Ordering::SeqCst) {
                    return Ok(json!({"returncode": -9, "timed_out": false, "error":"preempted"}));
                }
                if code == 1 || code == 2 {
                    return Ok(json!({
                        "returncode": -15,
                        "timed_out": false,
                        "error": null,
                    }));
                }
                if self.state.release_blocked_runs.load(Ordering::SeqCst) {
                    return Ok(json!({
                        "returncode": 0,
                        "timed_out": false,
                        "error": null,
                    }));
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(json!({
            "returncode": 0,
            "timed_out": false,
            "error": null,
        }))
    }
}

fn setup() -> (TempDir, Arc<FakeState>, Arc<Queue>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("queue.db");
    let logs = dir.path().join("logs");
    let connection = Connection::open(&db).unwrap();
    connection.execute_batch(SCHEMA).unwrap();
    drop(connection);
    let state = FakeState::new();
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &logs, backend, false).unwrap());
    (dir, state, queue)
}

fn setup_paused() -> (TempDir, Arc<FakeState>, Arc<Queue>, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("queue.db");
    let logs = dir.path().join("logs");
    let connection = Connection::open(&db).unwrap();
    connection.execute_batch(SCHEMA).unwrap();
    drop(connection);
    let state = FakeState::new();
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &logs, backend, true).unwrap());
    (dir, state, queue, db)
}

fn open_db(db: &Path) -> Connection {
    Connection::open(db).unwrap()
}

#[allow(clippy::too_many_arguments)]
fn seed_task(
    connection: &Connection,
    id: &str,
    user: &str,
    status: &str,
    priority: i64,
    created: f64,
    device_num: i64,
    device_ids: &[&str],
    timeout: Option<f64>,
    effective: Option<f64>,
    timeout_version: i64,
    target: &Value,
    extra: Option<(&str, &str)>,
) {
    let (command, mode, argv) = match extra {
        Some((command, mode)) => {
            let argv = if mode == "argv" {
                Some(
                    serde_json::to_string(&command.split_whitespace().collect::<Vec<_>>()).unwrap(),
                )
            } else {
                None
            };
            (command, mode, argv)
        }
        None => ("echo ok", "command", None),
    };
    let devices: Vec<String> = device_ids.iter().map(|v| v.to_string()).collect();
    connection
        .execute(
            "INSERT INTO tasks (task_id,user_id,command,status,position,cpu,mem,devices,stdout,stderr,\
             returncode,timed_out,error,created_at,started_at,finished_at,device_num,device_ids,est_time,\
             target_spec,priority,command_mode,command_argv,timeout_seconds,effective_timeout_seconds,\
             execution_started_at,deadline_at,timeout_metadata_version) \
             VALUES (?,?,?,?,0,1,'1G','[]','','',NULL,0,NULL,?,NULL,NULL,?,?,0,?,?,?,?,?,?,NULL,NULL,?)",
            params![
                id,
                user,
                command,
                status,
                created,
                device_num,
                serde_json::to_string(&devices).unwrap(),
                target.to_string(),
                priority,
                mode,
                argv,
                timeout,
                effective,
                timeout_version,
            ],
        )
        .unwrap();
}

fn set_task_share_mode(connection: &Connection, id: &str, share_mode: &str) {
    connection
        .execute(
            "UPDATE tasks SET share_mode=? WHERE task_id=?",
            params![share_mode, id],
        )
        .unwrap();
}

fn wait_until(timeout: Duration, condition: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    condition()
}

#[allow(clippy::type_complexity)]
fn task_row(
    db: &Path,
    id: &str,
) -> (
    String,
    Option<i64>,
    bool,
    Option<String>,
    Option<f64>,
    Option<f64>,
    i64,
) {
    let connection = open_db(db);
    connection
        .query_row(
            "SELECT status,returncode,timed_out,error,timeout_seconds,effective_timeout_seconds,timeout_metadata_version \
             FROM tasks WHERE task_id=?",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<f64>>(4)?,
                    row.get::<_, Option<f64>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .unwrap()
}

#[test]
fn maintenance_guards_and_status_shape() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue, _db) = setup_paused();
    let (status, value) = queue.http("GET", "/maintenance", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    let maintenance = value.get("maintenance").unwrap();
    assert_eq!(maintenance["paused"], true);
    assert_eq!(maintenance["pause_in_progress"], false);
    assert_eq!(maintenance["quiet"], true);
    assert_eq!(maintenance["idle_watchdog"]["enabled"], true);

    let (status, _) = queue.http("POST", "/maintenance/pause", &json!({}), &json!({}), false);
    assert_eq!(status, 403);
    assert_eq!(queue.maintenance_status()["paused"], true);
    assert_eq!(queue.maintenance_status()["pause_in_progress"], false);

    let (status, value) = queue.http("POST", "/maintenance/pause", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    assert_eq!(value["maintenance"]["paused"], true);
    assert_eq!(value["maintenance"]["pause_in_progress"], true);

    let (status, value) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 409);
    assert_eq!(value["code"], "maintenance_in_progress");
    assert_eq!(queue.maintenance_status()["paused"], true);

    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), false);
    assert_eq!(status, 403);

    *state.lifecycle.lock().unwrap() = json!({"residuals": ["leftover"]});
    let (status, value) = queue.http("POST", "/maintenance/pause", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    assert_eq!(value["maintenance"]["quiet"], false);
    assert_eq!(
        value["maintenance"]["sandbox_lifecycle"]["residuals"][0],
        "leftover"
    );

    let (status, _) = queue.http("GET", "/missing", &json!({}), &json!({}), false);
    assert_eq!(status, 404);
    let (status, _) = queue.http("POST", "/maintenance", &json!({}), &json!({}), false);
    assert_eq!(status, 405);
}

#[test]
fn create_rejections_recovery_sorting_and_queue_views() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    // HTTP validation basics.
    assert_eq!(
        queue
            .http("POST", "/tasks", &json!({}), &json!([]), false)
            .0,
        400
    );
    assert_eq!(
        queue
            .http("POST", "/tasks", &json!({}), &json!({}), false)
            .0,
        400
    );
    assert_eq!(
        queue
            .http(
                "POST",
                "/tasks",
                &json!({}),
                &json!({"command": "x", "script": "y", "user_id": "nobody"}),
                false
            )
            .0,
        400
    );
    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command": "echo", "user_id": "definitely-no-such-user-xyz"}),
        false,
    );
    assert_eq!(status, 400);
    assert!(value["error"].as_str().unwrap().contains("不存在"));
    let (status, _) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command": "echo", "user_id": "root"}),
        false,
    );
    assert_eq!(status, 403);
    let (status, _) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command_argv": [], "user_id": "nobody"}),
        false,
    );
    assert_eq!(status, 400);
    let (status, _) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"script": "  \n", "user_id": "nobody"}),
        false,
    );
    assert_eq!(status, 400);
    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command": "echo", "user_id": "nobody", "timeout": true}),
        false,
    );
    assert_eq!(status, 400);
    assert!(value["error"].as_str().unwrap().contains("timeout"));

    // Seed recovery rows and a legacy metadata row.
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "orphan000001",
        "worker",
        "running",
        0,
        1.0,
        1,
        &["0:0"],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "normal000001",
        "worker",
        "queued",
        0,
        2.0,
        0,
        &[],
        Some(5.0),
        None,
        0,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "high00000001",
        "worker",
        "queued",
        1,
        3.0,
        1,
        &[],
        Some(50.0),
        Some(50.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "normal000002",
        "worker",
        "queued",
        0,
        1.5,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"docker","image":"img:1","env":{"SECRET":"x"}}),
        Some(("echo ok", "script")),
    );
    drop(connection);

    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    assert!(
        state
            .destroys
            .lock()
            .unwrap()
            .contains(&"sbx_worker_orphan000001.slice".to_string())
    );
    let (status, _, timed_out, error, _, _, _) = task_row(&db, "orphan000001");
    assert_eq!(status, "failed");
    assert!(!timed_out);
    assert!(error.unwrap().contains("重启"));
    let (status, _, _, _, timeout, effective, version) = task_row(&db, "normal000001");
    assert_eq!(status, "queued");
    assert_eq!(timeout, Some(5.0));
    assert_eq!(effective, Some(5.0));
    assert_eq!(version, 1);

    let (status, view) = queue.http("GET", "/tasks", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(view["total_pending"], 3);
    let queue_items = view["queue"].as_array().unwrap();
    let queued: Vec<&Value> = queue_items
        .iter()
        .filter(|item| item["status"] == "queued")
        .collect();
    assert_eq!(queued.len(), 3);
    assert_eq!(queued[0]["task_id"], "high00000001");
    assert_eq!(queued[0]["position"], 1);
    assert_eq!(queued[0]["queue_position"]["priority"], 1);
    assert_eq!(queued[1]["task_id"], "normal000002");
    assert_eq!(queued[1]["position"], 2);
    assert_eq!(queued[2]["task_id"], "normal000001");
    assert_eq!(queued[2]["position"], 3);
    assert_eq!(
        queued[1]["target"],
        json!({"type":"docker","image":"img:1"})
    );
    assert_eq!(queued[1]["script"], "echo ok");
    assert_eq!(queued[1]["mode"], "script");
    assert_eq!(queued[2]["eta"], 0);
    for entry in &queued {
        assert_eq!(entry["share_mode"], "exclusive");
    }

    let (status, filtered) = queue.http(
        "GET",
        "/tasks",
        &json!({"kind": "task", "state": "queued"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(filtered["queue"].as_array().unwrap().len(), 3);

    // GET result for a queued task shows timeout metadata and null result.
    let (status, result) = queue.http("GET", "/tasks/normal000001", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(result["effective_timeout_seconds"], 5.0);
    assert_eq!(result["share_mode"], "exclusive");
    assert_eq!(result["result"]["returncode"], Value::Null);
    assert!(result.get("kind").is_none());

    // Logs: missing file, byte slicing, tail and raw string responses.
    let log_dir = dir.path().join("logs");
    fs::write(log_dir.join("normal000001.log"), "0123456789").unwrap();
    let (status, payload) = queue.http(
        "GET",
        "/tasks/normal000001/log",
        &json!({"offset": "2", "limit": "3"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(payload["data"], "234");
    assert_eq!(payload["offset"], 2);
    assert_eq!(payload["total_size"], 10);
    let (status, payload) = queue.http(
        "GET",
        "/tasks/normal000001/log",
        &json!({"tail": "4"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(payload["data"], "6789");
    assert_eq!(payload["offset"], 6);
    let (status, payload) = queue.http(
        "GET",
        "/tasks/normal000001/log",
        &json!({"raw": "1"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(payload, Value::String("0123456789".to_string()));
    let (status, payload) = queue.http(
        "GET",
        "/tasks/../../etc/passwd/log",
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(payload["data"], "");
}

#[test]
fn scheduling_executes_priority_fifo_and_preserves_executor_target() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "high00000001",
        "worker",
        "queued",
        1,
        10.0,
        1,
        &[],
        Some(30.0),
        Some(30.0),
        1,
        &json!({"type":"docker","image":"img:1","env":{"SECRET":"s"},"workdir":"/w","user":"u","mounts":[{"source":"/a","target":"/b","read_only":true}]}),
        Some(("echo hi", "argv")),
    );
    seed_task(
        &connection,
        "normal000001",
        "worker",
        "queued",
        0,
        1.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host","env":{"K":"V"},"workdir":"/tmp"}),
        None,
    );
    drop(connection);

    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, false).unwrap());
    queue.start();
    assert!(wait_until(Duration::from_secs(5), || {
        let connection = open_db(&db);
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM tasks WHERE task_id IN ('high00000001','normal000001') AND status='completed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        count == 2 && state.runs.lock().unwrap().len() == 2
    }));

    let connections = state.creates.lock().unwrap().clone();
    let names: Vec<&str> = connections.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(
        names.first().copied(),
        Some("sbx_worker_high00000001.slice")
    );
    let high = connections
        .iter()
        .find(|c| c.0.contains("high00000001"))
        .unwrap();
    assert_eq!(high.1, 1);
    assert_eq!(high.2, "1G");
    assert_eq!(high.3.len(), 1);
    assert!(high.3[0] == "0:0" || high.3[0] == "0:1");

    let runs = state.runs.lock().unwrap().clone();
    let high_run = runs
        .iter()
        .find(|task| task["task_id"] == "high00000001")
        .unwrap();
    assert_eq!(high_run["target"]["type"], "docker");
    assert_eq!(high_run["target"]["env"]["SECRET"], "s");
    assert_eq!(high_run["target"]["workdir"], "/w");
    assert_eq!(high_run["target"]["mounts"].as_array().unwrap().len(), 1);
    assert_eq!(high_run["effective_timeout_seconds"], 30.0);
    assert_eq!(high_run["devices"].as_array().unwrap().len(), 1);
    assert_eq!(high_run["command_argv"], json!(["echo", "hi"]));
    assert_eq!(high_run["mode"], "argv");

    // Public views redact docker env and mounts.
    let (status, result) = queue.http("GET", "/tasks/high00000001", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(result["target"], json!({"type":"docker","image":"img:1"}));
    assert_eq!(result["result"]["returncode"], 0);
    assert_eq!(result["status"], "completed");
    // The result becomes visible before the executor finishes retention cleanup.
    assert!(wait_until(Duration::from_secs(3), || queue
        .maintenance_status()["running_tasks"]
        == 0));
    let (_, maintenance) = queue.http("GET", "/maintenance", &json!({}), &json!({}), false);
    assert_eq!(maintenance["maintenance"]["maintenance_errors"], json!({}));
    assert_eq!(maintenance["maintenance"]["running_tasks"], 0);
}

#[test]
fn blocked_head_window_backfill_and_resume() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "head00000001",
        "worker",
        "queued",
        1,
        1.0,
        2,
        &["0:0", "0:1"],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "later0000001",
        "worker",
        "queued",
        0,
        2.0,
        1,
        &[],
        Some(10.0),
        Some(10.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    // Only one card is free initially, so the explicit two-card head blocks
    // while the finite normal task fits the bounded speculative window.
    *state.free.lock().unwrap() = vec!["0:1".to_string()];
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());

    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .creates
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.0.contains("later0000001"))
    }));
    assert!(
        state
            .creates
            .lock()
            .unwrap()
            .iter()
            .all(|call| !call.0.contains("head00000001"))
    );
    let (status, _) = queue.http("GET", "/tasks/head00000001", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert!(wait_until(Duration::from_secs(2), || state
        .runs
        .lock()
        .unwrap()
        .len()
        == 1));
    assert!(wait_until(Duration::from_secs(2), || {
        let connection = open_db(&db);
        let status: String = connection
            .query_row(
                "SELECT status FROM tasks WHERE task_id='later0000001'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        status == "completed"
    }));

    // Releasing the second card allows the blocked explicit head to run.
    *state.free.lock().unwrap() = vec!["0:0".to_string(), "0:1".to_string()];
    queue.window_status();
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .creates
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.0.contains("head00000001"))
    }));
}

#[test]
fn cancel_queued_running_and_delete_records_logs() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "queued000001",
        "worker",
        "queued",
        0,
        1.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "blocked00001",
        "worker",
        "queued",
        0,
        2.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    state.block_runs.store(true, Ordering::SeqCst);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    fs::write(
        dir.path().join("logs").join("queued000001.log"),
        "queued log",
    )
    .unwrap();

    // Cancel queued task keeps a cancelled record and its log.
    let (status, value) = queue.http(
        "DELETE",
        "/tasks/queued000001",
        &json!({"kind": "task"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(value["status"], "cancelled");
    let (status, _, _, error, _, _, _) = task_row(&db, "queued000001");
    assert_eq!(status, "cancelled");
    assert!(error.unwrap().contains("排队中"));
    assert!(dir.path().join("logs").join("queued000001.log").exists());

    let (status, value) = queue.http(
        "DELETE",
        "/tasks/queued000001",
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(value["status"], "deleted");
    assert!(!dir.path().join("logs").join("queued000001.log").exists());
    let (status, _) = queue.http("GET", "/tasks/queued000001", &json!({}), &json!({}), false);
    assert_eq!(status, 404);

    // Start and cancel the running blocked task.
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .runs
            .lock()
            .unwrap()
            .iter()
            .any(|task| task["task_id"] == "blocked00001")
    }));
    let (status, result) = queue.http("GET", "/tasks/blocked00001", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(result["status"], "running");
    assert_eq!(result["sandbox_name"], "sbx_worker_blocked00001.slice");
    let (status, value) = queue.http(
        "DELETE",
        "/tasks/blocked00001",
        &json!({"kind": "task"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(value["status"], "cancelling");
    assert!(wait_until(Duration::from_secs(3), || {
        task_row(&db, "blocked00001").0 == "cancelled"
    }));
    let (_, returncode, timed_out, error, _, _, _) = task_row(&db, "blocked00001");
    assert_eq!(returncode, Some(-15));
    assert!(!timed_out);
    assert_eq!(error.as_deref(), Some("用户手动取消"));
    assert!(
        state
            .destroys
            .lock()
            .unwrap()
            .contains(&"sbx_worker_blocked00001.slice".to_string())
    );
}

#[test]
fn cleanup_failure_and_idle_timeout_are_reported() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "fail00000001",
        "worker",
        "queued",
        0,
        1.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    state.fail_create.store(true, Ordering::SeqCst);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(wait_until(Duration::from_secs(3), || {
        task_row(&db, "fail00000001").0 == "failed"
    }));
    let (_, returncode, timed_out, error, _, _, _) = task_row(&db, "fail00000001");
    assert_eq!(returncode, Some(-1));
    assert!(!timed_out);
    assert!(error.unwrap().contains("启动失败"));
    assert!(
        state
            .destroys
            .lock()
            .unwrap()
            .iter()
            .any(|name| name.contains("fail00000001"))
    );

    let (_dir2, _state2_unused, queue2, db2) = setup_paused();
    drop(queue2);
    let connection = open_db(&db2);
    seed_task(
        &connection,
        "cleanup00001",
        "worker",
        "queued",
        0,
        1.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    let state2 = FakeState::new();
    state2.fail_destroy.store(true, Ordering::SeqCst);
    let backend2: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state2.clone(),
    });
    let queue2 = Arc::new(Queue::new(&db2, &dir.path().join("logs2"), backend2, true).unwrap());
    let (status, _) = queue2.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue2.start();
    assert!(wait_until(Duration::from_secs(3), || {
        task_row(&db2, "cleanup00001").0 == "failed"
    }));
    let (_, _, _, error, _, _, _) = task_row(&db2, "cleanup00001");
    assert_eq!(error.as_deref(), Some("sandbox_cleanup_failed"));
}

fn remove_env(key: &str) {
    unsafe {
        std::env::remove_var(key);
    }
}

fn set_env(key: &str, value: &str) {
    unsafe {
        std::env::set_var(key, value);
    }
}

struct EnvRestore {
    keys: Vec<String>,
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for key in &self.keys {
            remove_env(key);
        }
    }
}

#[test]
fn idle_watchdog_warns_then_expires_after_warmup() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let keys = [
        "NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL",
        "NEU_BOX_TASK_IDLE_TIMEOUT",
        "NEU_BOX_TASK_IDLE_WARMUP",
        "NEU_BOX_TASK_IDLE_WARNING",
        "NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD",
    ];
    let _restore = EnvRestore {
        keys: keys.iter().map(|value| value.to_string()).collect(),
    };
    set_env("NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL", "1");
    set_env("NEU_BOX_TASK_IDLE_TIMEOUT", "2");
    set_env("NEU_BOX_TASK_IDLE_WARMUP", "0");
    set_env("NEU_BOX_TASK_IDLE_WARNING", "1");
    set_env("NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD", "1");

    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "idle00000001",
        "worker",
        "queued",
        0,
        1.0,
        1,
        &["0:0"],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    state.block_runs.store(true, Ordering::SeqCst);
    state
        .utilization
        .lock()
        .unwrap()
        .insert("0:0".to_string(), 0.0);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(
        wait_until(Duration::from_secs(7), || {
            task_row(&db, "idle00000001").0 == "failed"
        }),
        "idle task did not settle in time"
    );
    let (_, returncode, timed_out, error, _, _, _) = task_row(&db, "idle00000001");
    assert_eq!(returncode, Some(124));
    assert!(timed_out);
    assert_eq!(error.as_deref(), Some("idle_timeout"));
    assert_eq!(state.hard_kills.lock().unwrap().len(), 1);
    let log = fs::read_to_string(dir.path().join("logs").join("idle00000001.log")).unwrap();
    assert!(log.contains("低利用率"));
    assert!(log.contains("空闲达到节点上限"));
    let status = queue.maintenance_status();
    assert_eq!(status["maintenance_errors"], json!({}));
}

#[test]
fn idle_timeout_reports_hard_kill_and_cleanup_failures() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let keys = [
        "NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL",
        "NEU_BOX_TASK_IDLE_TIMEOUT",
        "NEU_BOX_TASK_IDLE_WARMUP",
        "NEU_BOX_TASK_IDLE_WARNING",
        "NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD",
    ];
    let _restore = EnvRestore {
        keys: keys.iter().map(|value| value.to_string()).collect(),
    };
    set_env("NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL", "1");
    set_env("NEU_BOX_TASK_IDLE_TIMEOUT", "1");
    set_env("NEU_BOX_TASK_IDLE_WARMUP", "0");
    set_env("NEU_BOX_TASK_IDLE_WARNING", "0");
    set_env("NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD", "5");

    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "idle00000002",
        "worker",
        "queued",
        0,
        1.0,
        1,
        &["0:0"],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    state.block_runs.store(true, Ordering::SeqCst);
    state.hard_kill_ok.store(false, Ordering::SeqCst);
    state.fail_destroy.store(true, Ordering::SeqCst);
    state
        .utilization
        .lock()
        .unwrap()
        .insert("0:0".to_string(), 0.0);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(
        wait_until(Duration::from_secs(6), || {
            task_row(&db, "idle00000002").0 == "failed"
        }),
        "idle task did not settle in time"
    );
    let (_, returncode, timed_out, error, _, _, _) = task_row(&db, "idle00000002");
    assert_eq!(returncode, Some(124));
    assert!(timed_out);
    assert_eq!(
        error.as_deref(),
        Some("idle_timeout;hard_kill_failed; sandbox_cleanup_failed")
    );
    let status = queue.maintenance_status();
    assert_eq!(
        status["maintenance_errors"]["idle00000002"],
        "idle_hard_kill_failed"
    );
}

#[test]
fn shared_tasks_require_hard_timeout_and_expose_share_mode() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(user) = find_non_root_user() else {
        return;
    };
    let _restore = EnvRestore {
        keys: vec!["NEU_BOX_COMMAND_TIMEOUT".to_string()],
    };
    remove_env("NEU_BOX_COMMAND_TIMEOUT");
    let (_dir, _state, queue) = setup();

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "echo shared",
            "user_id": user,
            "device_num": 0,
            "share_mode": "shared"
        }),
        false,
    );
    assert_eq!(status, 400, "{value}");
    assert!(value["error"].as_str().unwrap().contains("timeout"));

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "echo shared",
            "user_id": user,
            "device_num": 0,
            "share_mode": "shared",
            "timeout": 0
        }),
        false,
    );
    assert_eq!(status, 400, "{value}");
    assert!(value["error"].as_str().unwrap().contains("timeout"));

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "echo bad",
            "user_id": user,
            "share_mode": "sometimes"
        }),
        false,
    );
    assert_eq!(status, 400, "{value}");
    assert!(value["error"].as_str().unwrap().contains("share_mode"));

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "echo shared",
            "user_id": user,
            "device_num": 1,
            "timeout": 45,
            "share_mode": "shared"
        }),
        false,
    );
    assert_eq!(status, 202, "{value}");
    assert_eq!(value["share_mode"], "shared");
    let shared_id = value["task_id"].as_str().unwrap().to_string();
    let (status, task) = queue.http(
        "GET",
        &format!("/tasks/{shared_id}"),
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(task["share_mode"], "shared");
    assert_eq!(task["timeout_seconds"], 45.0);
    assert_eq!(task["effective_timeout_seconds"], 45.0);

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "echo exclusive",
            "user_id": user,
            "device_num": 1,
            "timeout": 45
        }),
        false,
    );
    assert_eq!(status, 202, "{value}");
    assert_eq!(value["share_mode"], "exclusive");
    let exclusive_id = value["task_id"].as_str().unwrap().to_string();
    let (status, task) = queue.http(
        "GET",
        &format!("/tasks/{exclusive_id}"),
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(task["share_mode"], "exclusive");
}

#[test]
fn draining_blocks_exclusive_and_shared_device_tasks_but_runs_cpu_only() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "head00000001",
        "worker",
        "queued",
        1,
        1.0,
        2,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "beyond000001",
        "worker",
        "queued",
        0,
        2.0,
        1,
        &[],
        Some(400.0),
        Some(400.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "sharedgpu001",
        "worker",
        "queued",
        0,
        3.0,
        1,
        &[],
        Some(20.0),
        Some(20.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    set_task_share_mode(&connection, "sharedgpu001", "shared");
    seed_task(
        &connection,
        "exclgpu00001",
        "worker",
        "queued",
        0,
        4.0,
        1,
        &[],
        Some(20.0),
        Some(20.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    seed_task(
        &connection,
        "cpulater0001",
        "worker",
        "queued",
        0,
        5.0,
        0,
        &[],
        None,
        None,
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    *state.free.lock().unwrap() = vec!["0:0".to_string()];
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(
        wait_until(Duration::from_secs(3), || {
            task_row(&db, "cpulater0001").0 == "completed"
        }),
        "CPU-only task did not run while draining"
    );
    thread::sleep(Duration::from_millis(120));
    let creates = state.creates.lock().unwrap().clone();
    assert!(creates.iter().any(|call| call.0.contains("cpulater0001")));
    for blocked in [
        "head00000001",
        "beyond000001",
        "sharedgpu001",
        "exclgpu00001",
    ] {
        assert!(
            creates.iter().all(|call| !call.0.contains(blocked)),
            "draining scheduled blocked task {blocked}: {creates:?}"
        );
    }
    let window = queue.window_status();
    assert_eq!(window["draining"], true, "{window}");
    assert_eq!(window["mode"], "drain", "{window}");

    // Head change lifts drain: cancelling the blocked multi-card head lets the
    // queue leave drain instead of keeping stale draining state forever.
    let (status, value) = queue.http(
        "DELETE",
        "/tasks/head00000001",
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200, "{value}");
    assert_eq!(value["status"], "cancelled");
    assert!(
        wait_until(Duration::from_secs(2), || {
            queue.window_status()["draining"] == false
        }),
        "head change did not lift drain: {}",
        queue.window_status()
    );
}

#[test]
fn shared_tasks_share_scheduler_capacity_without_exclusive_overlap() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    seed_task(
        &connection,
        "sharedone001",
        "worker",
        "queued",
        0,
        1.0,
        1,
        &[],
        Some(30.0),
        Some(30.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    set_task_share_mode(&connection, "sharedone001", "shared");
    seed_task(
        &connection,
        "sharedtwo002",
        "worker",
        "queued",
        0,
        2.0,
        1,
        &[],
        Some(30.0),
        Some(30.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    set_task_share_mode(&connection, "sharedtwo002", "shared");
    seed_task(
        &connection,
        "exclusive000",
        "worker",
        "queued",
        0,
        3.0,
        1,
        &[],
        Some(30.0),
        Some(30.0),
        1,
        &json!({"type":"host"}),
        None,
    );
    drop(connection);
    *state.free.lock().unwrap() = vec!["0:0".to_string()];
    state.block_runs.store(true, Ordering::SeqCst);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(
        wait_until(Duration::from_secs(3), || {
            state
                .creates
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.0.contains("shared"))
                .count()
                == 2
        }),
        "both shared tasks should be scheduled on the shared card"
    );
    let creates = state.creates.lock().unwrap().clone();
    for shared_name in ["sharedone001", "sharedtwo002"] {
        let call = creates
            .iter()
            .find(|call| call.0.contains(shared_name))
            .unwrap();
        assert_eq!(call.3, vec!["0:0".to_string()]);
    }
    assert!(
        creates.iter().all(|call| !call.0.contains("exclusive000")),
        "exclusive task must not share a card held by shared tasks: {creates:?}"
    );
    assert_eq!(task_row(&db, "exclusive000").0, "queued");

    state.release_blocked_runs.store(true, Ordering::SeqCst);
    assert!(wait_until(Duration::from_secs(5), || {
        task_row(&db, "sharedone001").0 == "completed"
            && task_row(&db, "sharedtwo002").0 == "completed"
            && task_row(&db, "exclusive000").0 == "completed"
    }));
    let creates = state.creates.lock().unwrap().clone();
    let exclusive = creates
        .iter()
        .find(|call| call.0.contains("exclusive000"))
        .unwrap();
    assert_eq!(exclusive.3, vec!["0:0".to_string()]);
}

fn find_non_root_user() -> Option<String> {
    unsafe {
        let uid = libc::getuid();
        let current = libc::getpwuid(uid);
        if !current.is_null() && (*current).pw_uid != 0 && !(*current).pw_name.is_null() {
            return Some(
                std::ffi::CStr::from_ptr((*current).pw_name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        for candidate in [c"nobody", c"daemon"] {
            let result = libc::getpwnam(candidate.as_ptr());
            if !result.is_null() && (*result).pw_uid != 0 && !(*result).pw_name.is_null() {
                return Some(
                    std::ffi::CStr::from_ptr((*result).pw_name)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    None
}

#[test]
fn http_create_forms_devices_redaction_and_timeout_cap() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(user) = find_non_root_user() else {
        return;
    };
    let _restore = EnvRestore {
        keys: vec!["NEU_BOX_COMMAND_TIMEOUT".to_string()],
    };
    set_env("NEU_BOX_COMMAND_TIMEOUT", "2");
    let (_dir, _state, queue) = setup();

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command": "  echo hi \n",
            "user_id": user,
            "cpu": 2,
            "memory": 3,
            "mem_unit": "mb",
            "device_ids": ["1", "0:1", "0:2"],
            "timeout": 5,
            "priority": 1,
            "est_time": 7,
            "target": {"type": "host", "workdir": "/tmp", "env": {"SECRET": "hidden"}}
        }),
        false,
    );
    assert_eq!(status, 202, "{value}");
    let task_id = value["task_id"].as_str().unwrap().to_string();
    assert_eq!(value["position"], 1);
    assert_eq!(value["queue_position"], json!({"priority":1,"rank":1}));
    assert_eq!(value["priority"], 1);
    assert_eq!(value["timeout_seconds"], 5.0);
    assert_eq!(value["effective_timeout_seconds"], 2.0);
    assert_eq!(value["target"], json!({"type":"host"}));
    assert!(value["message"].as_str().unwrap().contains("#1"));

    let (status, task) = queue.http(
        "GET",
        &format!("/tasks/{task_id}"),
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(task["command"], "echo hi");
    assert_eq!(task["mode"], "command");
    assert_eq!(task["cpu"], 2);
    assert_eq!(task["mem"], "3M");
    assert_eq!(task["est_time"], 7);
    assert_eq!(task["device_num"], 0);
    assert_eq!(task["device_ids"], json!(["0:1", "0:2"]));
    assert_eq!(task["target"], json!({"type":"host"}));
    assert_eq!(task["effective_timeout_seconds"], 2.0);
    assert_eq!(task["timeout_seconds"], 5.0);

    // Script keeps bytes; argv joins like shlex.join and inherits cap when
    // timeout is omitted.
    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"script": "  echo -e 'a'\n", "user_id": user}),
        false,
    );
    assert_eq!(status, 202, "{value}");
    assert_eq!(value["timeout_seconds"], Value::Null);
    assert_eq!(value["effective_timeout_seconds"], 2.0);
    let script_id = value["task_id"].as_str().unwrap();
    let (_, task) = queue.http(
        "GET",
        &format!("/tasks/{script_id}"),
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(task["command"], "  echo -e 'a'\n");
    assert_eq!(task["script"], "  echo -e 'a'\n");
    assert_eq!(task["mode"], "script");

    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command_argv": ["echo", "a b"], "user_id": user}),
        false,
    );
    assert_eq!(status, 202, "{value}");
    let argv_id = value["task_id"].as_str().unwrap();
    let (_, task) = queue.http(
        "GET",
        &format!("/tasks/{argv_id}"),
        &json!({}),
        &json!({}),
        false,
    );
    assert_eq!(task["command"], "echo 'a b'");
    assert_eq!(task["command_argv"], json!(["echo", "a b"]));
    assert_eq!(task["mode"], "argv");

    let cases = [
        (
            json!({"command":"x","user_id":user,"device_ids":"nope"}),
            400,
        ),
        (
            json!({"command":"x","user_id":user,"device_ids":["9:9"]}),
            400,
        ),
        (json!({"command":"x","user_id":user,"device_num":4}), 400),
        (
            json!({"command":"x","user_id":user,"target":{"invalid":true}}),
            400,
        ),
        (
            json!({"command":"x","user_id":user,"target":{"type":"docker","image":"i"}}),
            400,
        ),
        (
            json!({"script":"x","user_id":user,"target":{"type":"docker","image":"i"},"device_num":1}),
            400,
        ),
        (json!({"command":"x","user_id":user,"timeout":0}), 400),
        (json!({"command":"x","user_id":user,"priority":2}), 400),
        (json!({"command":"x","user_id":user,"cpu":-1}), 400),
        (json!({"command":"x","user_id":user,"mem_unit":"TB"}), 400),
    ];
    for (body, expected) in cases {
        let (status, value) = queue.http("POST", "/tasks", &json!({}), &body, false);
        assert_eq!(status, expected, "body={body} response={value}");
    }

    // Docker target accepts device_num and redacts image only publicly.
    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({
            "command":"echo hi",
            "user_id":user,
            "device_num":1,
            "target":{"type":"docker","image":"img:tag","env":{"S":"x"},"mounts":[]}
        }),
        false,
    );
    assert_eq!(status, 202, "{value}");
    assert_eq!(value["target"], json!({"type":"docker","image":"img:tag"}));
}

#[test]
fn paused_create_rejected_with_worker_paused() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(user) = find_non_root_user() else {
        return;
    };
    let (_dir, _state, queue, _db) = setup_paused();
    let (status, value) = queue.http(
        "POST",
        "/tasks",
        &json!({}),
        &json!({"command":"echo","user_id":user}),
        false,
    );
    assert_eq!(status, 503);
    assert_eq!(value["code"], "worker_paused");
}

#[test]
fn legacy_sessions_views_cancel_release_and_reconciliation() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    connection
        .execute(
            "INSERT INTO sandboxes (name,cpu,mem,devices,cgroup_path,created_at,pids,state,origins) \
             VALUES ('sbx_owner_sessactive01.slice',1,'0','[\"0:0\"]','',1.0,'[]','ACTIVE','{}')",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
             VALUES ('sessactive01','owner',4242,1,'[\"0:0\"]',1,'active','sbx_owner_sessactive01.slice','[\"0:0\"]',NULL,5.0,6.0,NULL)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
             VALUES ('sessmissing1','owner',111,1,'[\"0:1\"]',0,'active','sbx_missing.slice','[\"0:1\"]',NULL,1.0,2.0,NULL)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
             VALUES ('sessqueued01','owner',222,1,'[\"0:2\"]',0,'queued',NULL,'[]',NULL,2.0,NULL,NULL)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
             VALUES ('sessreleased','owner',333,0,'[]',0,'released',NULL,'[]','released',0.5,1.0,4.0)",
            [],
        )
        .unwrap();
    drop(connection);

    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let status = queue.maintenance_status();
    assert_eq!(status["running_acquires"], 1);
    assert_eq!(status["pending_acquires"], 0);
    assert_eq!(status["quiet"], false);
    let connection = open_db(&db);
    let missing_state: String = connection
        .query_row(
            "SELECT state FROM sessions WHERE request_id='sessmissing1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let queued_state: String = connection
        .query_row(
            "SELECT state FROM sessions WHERE request_id='sessqueued01'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing_state, "interrupted");
    assert_eq!(queued_state, "interrupted");
    drop(connection);

    let (status, view) = queue.http(
        "GET",
        "/tasks",
        &json!({"kind":"acquire"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    let items = view["queue"].as_array().unwrap();
    let active = items
        .iter()
        .find(|item| item["id"] == "sessactive01")
        .unwrap();
    assert_eq!(active["kind"], "acquire");
    assert_eq!(active["status"], "active");
    assert_eq!(active["pid"], 4242);
    assert_eq!(active["devices"], json!(["0:0"]));
    assert_eq!(active["queue_position"], Value::Null);
    assert!(items.iter().any(|item| item["id"] == "sessreleased"));
    assert_eq!(view["total_pending"], 0);

    let (status, value) = queue.http(
        "DELETE",
        "/tasks/sessactive01",
        &json!({"kind":"acquire"}),
        &json!({"host_pid":"1234"}),
        false,
    );
    assert_eq!(status, 200);
    assert_eq!(value["status"], "released");
    assert_eq!(value["sandbox_name"], "sbx_owner_sessactive01.slice");
    assert_eq!(
        state.released.lock().unwrap().as_slice(),
        &[("sbx_owner_sessactive01.slice".to_string(), Some(1234))]
    );
    let connection = open_db(&db);
    let (state_value, code): (String, Option<String>) = connection
        .query_row(
            "SELECT state, code FROM sessions WHERE request_id='sessactive01'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state_value, "released");
    assert_eq!(code.as_deref(), Some("released"));
    drop(connection);
    let (status, value) = queue.http(
        "DELETE",
        "/tasks/sessactive01",
        &json!({"kind":"acquire"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 404);
    assert_eq!(value["error"], "条目不存在或已经结束");
    let (status, _) = queue.http(
        "DELETE",
        "/tasks/sessactive01",
        &json!({"kind":"acquire"}),
        &json!({"host_pid":"not-an-int"}),
        false,
    );
    assert_eq!(status, 400);
    let (status, _) = queue.http(
        "DELETE",
        "/tasks/sessactive01",
        &json!({"kind":"bad"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 400);

    // Reconcile an active session whose sandbox disappeared after recovery.
    let (dir2, state2, queue2, db2) = setup_paused();
    drop(queue2);
    let connection = open_db(&db2);
    connection
        .execute(
            "INSERT INTO sandboxes (name,cpu,mem,devices,cgroup_path,created_at,pids,state,origins) \
             VALUES ('sbx_owner_reaped01.slice',1,'0','[\"0:0\"]','',1.0,'[]','ACTIVE','{}')",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
             VALUES ('reaped01','owner',1,1,'[\"0:0\"]',0,'active','sbx_owner_reaped01.slice','[\"0:0\"]',NULL,1.0,2.0,NULL)",
            [],
        )
        .unwrap();
    drop(connection);
    let backend2: Arc<dyn Backend> = Arc::new(FakeBackend { state: state2 });
    let queue2 = Arc::new(Queue::new(&db2, &dir2.path().join("logs"), backend2, true).unwrap());
    let connection = open_db(&db2);
    connection
        .execute(
            "DELETE FROM sandboxes WHERE name='sbx_owner_reaped01.slice'",
            [],
        )
        .unwrap();
    drop(connection);
    let status2 = queue2.maintenance_status();
    assert_eq!(status2["running_acquires"], 0);
    let connection = open_db(&db2);
    let (session_state, code): (String, Option<String>) = connection
        .query_row(
            "SELECT state, code FROM sessions WHERE request_id='reaped01'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(session_state, "released");
    assert_eq!(code.as_deref(), Some("reaped"));
}

#[test]
fn retention_and_recent_limits_apply_to_tasks_and_sessions() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore {
        keys: vec![
            "NEU_BOX_COMMAND_MAX_COMPLETED".to_string(),
            "NEU_BOX_COMMAND_QUEUE_RECENT".to_string(),
        ],
    };
    set_env("NEU_BOX_COMMAND_MAX_COMPLETED", "2");
    set_env("NEU_BOX_COMMAND_QUEUE_RECENT", "1");
    let (dir, state, queue, db) = setup_paused();
    drop(queue);
    let connection = open_db(&db);
    for (index, id) in ["retain000001", "retain000002", "retain000003"]
        .iter()
        .enumerate()
    {
        seed_task(
            &connection,
            id,
            "worker",
            "queued",
            0,
            1.0 + index as f64,
            0,
            &[],
            None,
            None,
            1,
            &json!({"type":"host"}),
            None,
        );
    }
    for index in 0..3 {
        connection
            .execute(
                "INSERT INTO sessions (request_id,owner,pid,device_num,device_ids,priority,state,sandbox_name,devices,code,requested_at,acquired_at,finished_at) \
                 VALUES (?, 'owner', 1, 0, '[]', 0, 'released', NULL, '[]', 'released', 1.0, 2.0, ?)",
                params![format!("oldsess0000{index}"), 10.0 + index as f64],
            )
            .unwrap();
    }
    drop(connection);
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, true).unwrap());
    let (status, _) = queue.http("POST", "/maintenance/resume", &json!({}), &json!({}), true);
    assert_eq!(status, 200);
    queue.start();
    assert!(wait_until(Duration::from_secs(5), || {
        queue.maintenance_status()["running_tasks"] == 0 && state.runs.lock().unwrap().len() == 3
    }));
    assert!(wait_until(Duration::from_secs(2), || {
        let connection = open_db(&db);
        let tasks: i64 = connection
            .query_row(
                "SELECT count(*) FROM tasks WHERE status='completed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let sessions: i64 = connection
            .query_row(
                "SELECT count(*) FROM sessions WHERE state='released'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        tasks == 2 && sessions == 2
    }));
    let (status, view) = queue.http("GET", "/tasks", &json!({}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(view["queue"].as_array().unwrap().len(), 1);
    assert_eq!(view["queue"][0]["status"], "completed");
    let (status, view) = queue.http("GET", "/tasks", &json!({"kind":"task"}), &json!({}), false);
    assert_eq!(status, 200);
    assert_eq!(view["queue"].as_array().unwrap().len(), 1);
    let (status, view) = queue.http(
        "GET",
        "/tasks",
        &json!({"kind":"acquire"}),
        &json!({}),
        false,
    );
    assert_eq!(status, 200);
    // Recent limit applies before kind filtering, just like Python: the
    // newest single recent entry may be a task, leaving this list empty.
    assert!(view["queue"].as_array().unwrap().len() <= 1);
}

fn policy_queue(
    policy: &str,
    tasks: &[(&str, i64, i64, &[&str])],
) -> (TempDir, Arc<FakeState>, Arc<Queue>) {
    let _restore = EnvRestore {
        keys: vec!["NEU_BOX_SCHED_POLICY".into()],
    };
    set_env("NEU_BOX_SCHED_POLICY", policy);
    let (dir, state, old, db) = setup_paused();
    drop(old);
    let connection = open_db(&db);
    for (index, &(id, priority, count, devices)) in tasks.iter().enumerate() {
        seed_task(
            &connection,
            id,
            "worker",
            "queued",
            priority,
            index as f64 + 1.0,
            count,
            devices,
            None,
            None,
            1,
            &json!({"type":"host"}),
            None,
        );
        if id.starts_with("shared") {
            set_task_share_mode(&connection, id, "shared");
            connection.execute("UPDATE tasks SET timeout_seconds=60,effective_timeout_seconds=60 WHERE task_id=?", [id]).unwrap();
        }
    }
    drop(connection);
    *state.free.lock().unwrap() = vec!["0:0".into()];
    state.block_runs.store(true, Ordering::SeqCst);
    let backend = Arc::new(FakeBackend {
        state: state.clone(),
    });
    let queue = Arc::new(Queue::new(&db, &dir.path().join("logs"), backend, false).unwrap());
    assert_eq!(queue.scheduler_status()["policy"], policy);
    (dir, state, queue)
}

fn task_view(queue: &Queue, id: &str) -> Value {
    queue
        .http(
            "GET",
            &format!("/tasks/{id}"),
            &json!({}),
            &json!({}),
            false,
        )
        .1
}

fn wait_for_task(queue: &Queue, id: &str, status: &str) {
    assert!(
        wait_until(Duration::from_secs(4), || task_view(queue, id)["status"]
            == status),
        "{id} expected {status}, got {}",
        task_view(queue, id)
    );
}

fn pending(queue: &Queue) -> Value {
    queue
        .http(
            "GET",
            "/tasks",
            &json!({"state":"queued"}),
            &json!({}),
            false,
        )
        .1["queue"]
        .clone()
}

#[test]
fn policy_defaults_validation_and_fifo_order() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _restore = EnvRestore {
        keys: vec![
            "NEU_BOX_SCHED_POLICY".into(),
            "NEU_BOX_SCHED_WINDOW_INITIAL".into(),
        ],
    };
    let (dir, state, old, db) = setup_paused();
    assert_eq!(old.scheduler_status()["policy"], "window");
    drop(old);
    let make_queue = || {
        Queue::new(
            &db,
            &dir.path().join("logs"),
            Arc::new(FakeBackend {
                state: state.clone(),
            }),
            true,
        )
    };
    set_env("NEU_BOX_SCHED_POLICY", "invalid");
    assert!(
        make_queue()
            .err()
            .unwrap()
            .to_string()
            .contains("NEU_BOX_SCHED_POLICY")
    );
    set_env("NEU_BOX_SCHED_WINDOW_INITIAL", "invalid");
    set_env("NEU_BOX_SCHED_POLICY", "window");
    assert!(make_queue().is_err());
    for (policy, count) in [("fifo", 2), ("preemptive", 1)] {
        let (_dir, state, queue) = policy_queue(
            policy,
            &[
                (
                    "head00000001",
                    0,
                    count,
                    if count == 2 {
                        &["0:0", "0:1"]
                    } else {
                        &["0:1"]
                    },
                ),
                ("later0000001", 1, 1, &["0:0"]),
                ("cpu000000001", 0, 0, &[]),
            ],
        );
        let list = pending(&queue);
        assert_eq!(list[0]["task_id"], "head00000001");
        assert_eq!(list[1]["queue_position"], json!({"priority":1,"rank":2}));
        queue.start();
        wait_for_task(&queue, "cpu000000001", "running");
        assert_eq!(task_view(&queue, "later0000001")["status"], "queued");
        state.free.lock().unwrap().push("0:1".into());
        state.release_blocked_runs.store(true, Ordering::SeqCst);
        wait_for_task(&queue, "later0000001", "completed");
        assert!(state.creates.lock().unwrap()[1].0.contains("head"));
    }
}

#[test]
fn preemption_requeues_at_original_position_and_restarts_after_head() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for ids in [&["0:0", "0:1"][..], &[][..]] {
        let (dir, state, queue) = policy_queue(
            "preemptive",
            &[
                ("head00000001", 0, 2, ids),
                ("later0000001", 1, 1, &["0:0"]),
                ("later0000002", 0, 1, &["0:0"]),
            ],
        );
        queue.start();
        wait_for_task(&queue, "later0000001", "running");
        assert_eq!(task_view(&queue, "later0000001")["preemptible"], true);
        assert_eq!(queue.scheduler_status()["preemptible_tasks"], 1);
        state.hold_preemption.store(true, Ordering::SeqCst);
        *state.free.lock().unwrap() = vec!["0:1".into()];
        assert!(wait_until(Duration::from_secs(3), || queue
            .scheduler_status()["preempting_tasks"]
            == 1));
        assert_eq!(task_view(&queue, "later0000001")["preempting"], true);
        assert_eq!(task_view(&queue, "head00000001")["status"], "queued");
        state.hold_preemption.store(false, Ordering::SeqCst);
        wait_for_task(&queue, "later0000001", "queued");
        let list = pending(&queue);
        assert_eq!(list[1]["task_id"], "later0000001");
        assert_eq!(list[1]["preempt_count"], 1);
        assert_eq!(
            task_view(&queue, "later0000001")["queue_position"],
            json!({"priority":1,"rank":2})
        );
        assert_eq!(list[1]["devices"], json!([]));
        for field in ["started_at", "execution_started_at", "deadline_at"] {
            assert!(list[1][field].is_null());
        }
        state.free.lock().unwrap().push("0:0".into());
        wait_for_task(&queue, "head00000001", "running");
        assert_eq!(pending(&queue)[0]["task_id"], "later0000001");
        state.release_blocked_runs.store(true, Ordering::SeqCst);
        wait_for_task(&queue, "later0000002", "completed");
        let ids: Vec<_> = state
            .runs
            .lock()
            .unwrap()
            .iter()
            .map(|r| r["task_id"].clone())
            .collect();
        assert_eq!(
            json!(ids),
            json!([
                "later0000001",
                "head00000001",
                "later0000001",
                "later0000002"
            ])
        );
        let log = fs::read_to_string(dir.path().join("logs/later0000001.log")).unwrap();
        assert!(log.contains("可被抢占") && log.contains("重新排队"));
    }
}

#[test]
fn cancellation_completion_or_cleanup_failure_vetoes_replay() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for expected in ["cancelled", "completed", "failed"] {
        let (_dir, state, queue) = policy_queue(
            "preemptive",
            &[("head00000001", 0, 2, &[]), ("later0000001", 0, 1, &[])],
        );
        state.hold_preemption.store(true, Ordering::SeqCst);
        queue.start();
        wait_for_task(&queue, "later0000001", "running");
        state.free.lock().unwrap().push("0:1".into());
        assert!(wait_until(Duration::from_secs(3), || queue
            .scheduler_status()["preempting_tasks"]
            == 1));
        match expected {
            "cancelled" => {
                assert_eq!(
                    queue
                        .http(
                            "DELETE",
                            "/tasks/later0000001",
                            &json!({}),
                            &json!({}),
                            false
                        )
                        .1["status"],
                    "cancelling"
                );
            }
            "completed" => state.release_blocked_runs.store(true, Ordering::SeqCst),
            _ => state.fail_destroy.store(true, Ordering::SeqCst),
        }
        if expected != "completed" {
            state.hold_preemption.store(false, Ordering::SeqCst);
        }
        wait_for_task(&queue, "later0000001", expected);
        state.fail_destroy.store(false, Ordering::SeqCst);
        state.release_blocked_runs.store(true, Ordering::SeqCst);
        wait_for_task(&queue, "head00000001", "completed");
        assert_eq!(state.runs.lock().unwrap().len(), 2);
    }
}

#[test]
fn preemption_requires_full_capacity_and_preserves_other_cards() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 2, &["0:0", "0:1"]),
            ("shared000001", 0, 1, &["0:0"]),
            ("shared000002", 0, 1, &["0:0"]),
            ("later0000001", 0, 1, &["0:2"]),
        ],
    );
    state.free.lock().unwrap().push("0:2".into());
    queue.start();
    wait_for_task(&queue, "later0000001", "running");
    assert_eq!(task_view(&queue, "shared000002")["status"], "queued");
    assert_eq!(queue.scheduler_status()["preemptible_tasks"], 2);
    state.probe_error.store(true, Ordering::SeqCst);
    state.free.lock().unwrap().push("0:1".into());
    thread::sleep(Duration::from_millis(160));
    assert_eq!(queue.scheduler_status()["preemptible_tasks"], 2);
    state.probe_error.store(false, Ordering::SeqCst);
    wait_for_task(&queue, "head00000001", "running");
    assert_eq!(task_view(&queue, "shared000001")["preempt_count"], 1);
    assert_eq!(task_view(&queue, "later0000001")["preemptible"], true);
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&queue, "shared000002", "completed");
    assert_eq!(state.runs.lock().unwrap().len(), 5);
}

#[test]
fn canceling_blocked_head_promotes_borrower_without_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 2, &[]),
            ("later0000001", 0, 1, &[]),
            ("later0000002", 1, 1, &[]),
        ],
    );
    queue.start();
    wait_for_task(&queue, "later0000001", "running");
    assert_eq!(task_view(&queue, "later0000001")["preemptible"], true);
    assert_eq!(
        queue
            .http(
                "DELETE",
                "/tasks/head00000001",
                &json!({}),
                &json!({}),
                false
            )
            .1["status"],
        "cancelled"
    );
    assert!(wait_until(Duration::from_secs(3), || task_view(
        &queue,
        "later0000001"
    )["preemptible"]
        == false));
    assert_eq!(task_view(&queue, "later0000002")["status"], "queued");
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&queue, "later0000002", "completed");
    assert_eq!(state.runs.lock().unwrap().len(), 2);
}

#[test]
fn multiple_borrowers_return_in_order_and_cannot_backfill_twice() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 3, &[]),
            ("head00000002", 1, 3, &[]),
            ("later0000001", 0, 1, &["0:0"]),
            ("later0000002", 1, 1, &["0:1"]),
        ],
    );
    state.free.lock().unwrap().push("0:1".into());
    state.hold_preemption.store(true, Ordering::SeqCst);
    queue.start();
    wait_for_task(&queue, "later0000002", "running");
    state.free.lock().unwrap().push("0:2".into());
    assert!(wait_until(Duration::from_secs(3), || queue
        .scheduler_status()["preempting_tasks"]
        == 2));

    // Simulate an external allocation during teardown. There are still two
    // idle cards, but neither interrupted task may borrow them a second time.
    state.free.lock().unwrap().pop();
    state.hold_preemption.store(false, Ordering::SeqCst);
    wait_for_task(&queue, "later0000001", "queued");
    wait_for_task(&queue, "later0000002", "queued");
    assert_eq!(
        queue
            .http(
                "DELETE",
                "/tasks/head00000001",
                &json!({}),
                &json!({}),
                false
            )
            .1["status"],
        "cancelled"
    );
    thread::sleep(Duration::from_millis(350));
    let list = pending(&queue);
    assert_eq!(list[0]["task_id"], "head00000002");
    assert_eq!(list[1]["task_id"], "later0000001");
    assert_eq!(list[2]["task_id"], "later0000002");
    assert_eq!(list[1]["preempt_count"], 1);
    assert_eq!(list[2]["preempt_count"], 1);
    assert_eq!(state.runs.lock().unwrap().len(), 2);
    state.free.lock().unwrap().push("0:2".into());
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&queue, "later0000001", "completed");
    wait_for_task(&queue, "later0000002", "completed");
    assert_eq!(state.runs.lock().unwrap().len(), 5);
}

#[test]
fn backfill_prefers_short_estimates_only_while_the_head_is_blocked() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(user) = find_non_root_user() else {
        return;
    };
    let (_dir, state, queue) = policy_queue("preemptive", &[("head00000001", 0, 2, &[])]);
    let submit = |estimate| {
        let (status, response) = queue.http(
            "POST",
            "/tasks",
            &json!({}),
            &json!({"user_id":user,"command":"true","device_num":1,"est_time":estimate}),
            false,
        );
        assert_eq!(status, 202, "{response}");
        response["task_id"].as_str().unwrap().to_owned()
    };
    let unknown = submit(0);
    let long = submit(20);
    let short = submit(3);
    let tie = submit(3);
    queue.start();
    // All requests can use the one idle card. Estimation must not change
    // the actual queue order, including on a subsequent preemption.
    assert!(wait_until(Duration::from_secs(3), || !state
        .runs
        .lock()
        .unwrap()
        .is_empty()));
    assert_eq!(state.runs.lock().unwrap()[0]["task_id"], short);
    state.free.lock().unwrap().push("0:1".into());
    wait_for_task(&queue, "head00000001", "running");
    let list = pending(&queue);
    for (i, id) in [&unknown, &long, &short, &tie].iter().enumerate() {
        assert_eq!(list[i]["task_id"].as_str(), Some(id.as_str()));
    }
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    for id in [&unknown, &long, &short, &tie] {
        wait_for_task(&queue, id, "completed");
    }
    assert!(state.creates.lock().unwrap()[2].0.contains(&unknown));
}

#[test]
fn automatic_backfill_avoids_the_heads_explicit_cards() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 2, &["0:0", "0:1"]),
            ("later0000001", 0, 1, &[]),
        ],
    );
    state.free.lock().unwrap().push("0:2".into());
    queue.start();
    wait_for_task(&queue, "later0000001", "running");
    assert_eq!(task_view(&queue, "later0000001")["devices"], json!(["0:2"]));
    state.free.lock().unwrap().push("0:1".into());
    wait_for_task(&queue, "head00000001", "running");
    assert_eq!(task_view(&queue, "later0000001")["status"], "running");
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&queue, "head00000001", "completed");
    wait_for_task(&queue, "later0000001", "completed");
    assert_eq!(state.runs.lock().unwrap().len(), 2);
}

#[test]
fn preemption_uses_execution_time_instead_of_submission_order() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, queue) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 3, &[]),
            ("later0000001", 0, 1, &["0:1"]),
            ("later0000002", 0, 1, &["0:0"]),
        ],
    );
    state.managed.lock().unwrap().push("0:3".into());
    queue.start();
    wait_for_task(&queue, "later0000002", "running");
    state.free.lock().unwrap().push("0:1".into());
    assert!(wait_until(Duration::from_secs(3), || state
        .runs
        .lock()
        .unwrap()
        .len()
        == 2));
    state
        .free
        .lock()
        .unwrap()
        .extend(["0:2".into(), "0:3".into()]);
    wait_for_task(&queue, "head00000001", "running");
    assert_eq!(task_view(&queue, "later0000001")["preempt_count"], 1);
    assert_eq!(task_view(&queue, "later0000002")["status"], "running");
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&queue, "later0000001", "completed");
}

#[test]
fn live_settings_switch_order_and_promote_running_borrowers() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, q) = policy_queue(
        "window",
        &[
            ("head00000001", 0, 2, &[]),
            ("later0000001", 1, 1, &["0:0"]),
        ],
    );
    let initial = q.runtime_settings();
    assert_eq!(initial["idle"]["timeout_seconds"], 900.0);
    assert_eq!(pending(&q)[0]["task_id"], "later0000001");
    for invalid in [
        json!({"policy":"unknown"}),
        json!({"idle":{"timeout_seconds":2}}),
    ] {
        assert!(
            q.configure(&invalid, vec![], || panic!("invalid settings persisted"))
                .is_err()
        );
    }
    let fifo = json!({"policy":"fifo","idle":{"timeout_seconds":0}});
    assert!(
        q.configure(&fifo, vec![], || anyhow::bail!("write failed"))
            .is_err()
    );
    assert_eq!(q.runtime_settings(), initial);
    q.configure(&fifo, vec![], || Ok(())).unwrap();
    assert_eq!(q.runtime_settings()["idle"]["enabled"], false);
    assert_eq!(pending(&q)[0]["task_id"], "head00000001");
    q.configure(&json!({}), vec![], || Ok(())).unwrap();
    assert_eq!(q.runtime_settings(), initial);
    assert_eq!(pending(&q)[0]["task_id"], "later0000001");
    q.configure(&json!({"policy":"preemptive"}), vec![], || Ok(()))
        .unwrap();
    q.start();
    wait_for_task(&q, "later0000001", "running");
    assert_eq!(task_view(&q, "later0000001")["preemptible"], true);
    q.configure(&fifo, vec![], || Ok(())).unwrap();
    assert_eq!(q.scheduler_status()["preemptible_tasks"], 0);
    assert_eq!(task_view(&q, "later0000001")["status"], "running");
    state.release_blocked_runs.store(true, Ordering::SeqCst);
    wait_for_task(&q, "later0000001", "completed");
}

#[test]
fn live_policy_waits_for_preempted_borrower_to_requeue() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, q) = policy_queue(
        "preemptive",
        &[
            ("head00000001", 0, 2, &[]),
            ("later0000001", 1, 1, &["0:0"]),
        ],
    );
    q.start();
    wait_for_task(&q, "later0000001", "running");
    state.hold_preemption.store(true, Ordering::SeqCst);
    *state.free.lock().unwrap() = vec!["0:1".into()];
    assert!(wait_until(Duration::from_secs(3), || q.scheduler_status()
        ["preempting_tasks"]
        == 1));
    q.configure(&json!({"policy":"fifo"}), vec![], || Ok(()))
        .unwrap();
    assert_eq!(q.runtime_settings()["pending_policy"], "fifo");
    assert_eq!(q.runtime_settings()["policy"], "preemptive");
    state.hold_preemption.store(false, Ordering::SeqCst);
    wait_for_task(&q, "later0000001", "queued");
    assert!(wait_until(Duration::from_secs(3), || q.scheduler_status()
        ["policy"]
        == "fifo"));
    assert_eq!(pending(&q)[1]["task_id"], "later0000001");
    q.configure(&json!({"policy":"preemptive"}), vec![], || Ok(()))
        .unwrap();
    assert_eq!(pending(&q)[1]["preempt_count"], 1);
    state.release_blocked_runs.store(true, Ordering::SeqCst);
}

#[test]
fn live_draining_blocks_device_dispatch_until_confirmed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for policy in ["window", "fifo", "preemptive"] {
        let (_dir, state, q) = policy_queue(
            policy,
            &[
                ("head00000001", 0, 1, &["0:0"]),
                ("cpu000000001", 0, 0, &[]),
            ],
        );
        q.configure(&json!({}), vec!["0:0".into()], || Ok(()))
            .unwrap();
        q.start();
        wait_for_task(&q, "cpu000000001", "running");
        assert_eq!(task_view(&q, "head00000001")["status"], "queued");
        state.release_blocked_runs.store(true, Ordering::SeqCst);
        wait_for_task(&q, "cpu000000001", "completed");
        assert!(wait_until(Duration::from_secs(3), || q
            .maintenance_status()["running_tasks"]
            == 0));
        assert_eq!(task_view(&q, "head00000001")["status"], "queued");
        q.configure(&json!({}), vec![], || Ok(())).unwrap();
        wait_for_task(&q, "head00000001", "completed");
        assert!(wait_until(Duration::from_secs(3), || q
            .maintenance_status()["running_tasks"]
            == 0));
    }
}

#[test]
fn live_idle_watchdog_restarts_for_already_running_tasks() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_dir, state, q) = policy_queue("window", &[("idle00000001", 0, 1, &["0:0"])]);
    q.configure(&json!({"idle":{"timeout_seconds":0}}), vec![], || Ok(()))
        .unwrap();
    state
        .utilization
        .lock()
        .unwrap()
        .insert("0:0".to_string(), 0.0);
    q.start();
    wait_for_task(&q, "idle00000001", "running");
    assert!(task_view(&q, "idle00000001")["idle_watchdog"].is_null());
    q.configure(
        &json!({"idle":{"timeout_seconds":2,"sample_interval_seconds":1,
        "warmup_seconds":0,"warning_seconds":1}}),
        vec![],
        || Ok(()),
    )
    .unwrap();
    assert!(wait_until(Duration::from_secs(7), || task_view(
        &q,
        "idle00000001"
    )["status"]
        == "failed"));
    assert_eq!(state.hard_kills.lock().unwrap().len(), 1);
}

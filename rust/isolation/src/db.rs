use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

pub(crate) const SANDBOX_CREATING: &str = "CREATING";
pub(crate) const SANDBOX_ACTIVE: &str = "ACTIVE";
pub(crate) const SANDBOX_DESTROYING: &str = "DESTROYING";
pub(crate) const CONTAINER_ACTIVE: &str = "ACTIVE";
pub(crate) const CONTAINER_DESTROYING: &str = "DESTROYING";
pub(crate) const SESSION_QUEUED: &str = "queued";
pub(crate) const SESSION_ALLOCATING: &str = "allocating";
pub(crate) const SESSION_ACTIVE: &str = "active";
pub(crate) const SESSION_RELEASED: &str = "released";
pub(crate) const SESSION_CANCELLED: &str = "cancelled";
pub(crate) const SESSION_FAILED: &str = "failed";
pub(crate) const SESSION_INTERRUPTED: &str = "interrupted";
pub(crate) const SESSION_TERMINAL_STATES: [&str; 4] = [
    SESSION_RELEASED,
    SESSION_CANCELLED,
    SESSION_FAILED,
    SESSION_INTERRUPTED,
];

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    command TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'queued',
    position INTEGER DEFAULT 0,
    cpu INTEGER DEFAULT 0,
    mem TEXT DEFAULT '0',
    devices TEXT DEFAULT '[]',
    stdout TEXT,
    stderr TEXT,
    returncode INTEGER,
    timed_out INTEGER DEFAULT 0,
    error TEXT,
    created_at REAL,
    started_at REAL,
    finished_at REAL,
    device_num INTEGER NOT NULL DEFAULT 0,
    device_ids TEXT NOT NULL DEFAULT '[]',
    est_time INTEGER DEFAULT 0,
    target_spec TEXT NOT NULL DEFAULT '{"type":"host"}',
    priority INTEGER NOT NULL DEFAULT 0 CHECK (priority >= 0 AND priority <= 1),
    command_mode TEXT NOT NULL DEFAULT 'command'
        CHECK (command_mode IN ('command', 'script', 'argv')),
    command_argv TEXT,
    timeout_seconds REAL,
    effective_timeout_seconds REAL,
    execution_started_at REAL,
    deadline_at REAL,
    timeout_metadata_version INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_tasks_user ON tasks(user_id);
CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
CREATE INDEX IF NOT EXISTS idx_tasks_created ON tasks(created_at);
CREATE INDEX IF NOT EXISTS idx_tasks_priority ON tasks(priority);

CREATE TABLE IF NOT EXISTS sandboxes (
    name TEXT PRIMARY KEY,
    cpu INTEGER DEFAULT 0,
    mem TEXT DEFAULT '0',
    devices TEXT DEFAULT '[]',
    cgroup_path TEXT,
    created_at REAL,
    pids TEXT DEFAULT '[]',
    state TEXT NOT NULL DEFAULT 'ACTIVE'
        CHECK (state IN ('CREATING', 'ACTIVE', 'DESTROYING')),
    origins TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS containers (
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
CREATE INDEX IF NOT EXISTS idx_containers_sandbox ON containers(sandbox_name);

CREATE TABLE IF NOT EXISTS sessions (
    request_id TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    pid INTEGER NOT NULL,
    device_num INTEGER NOT NULL DEFAULT 0,
    device_ids TEXT NOT NULL DEFAULT '[]',
    priority INTEGER NOT NULL DEFAULT 0
        CHECK (priority >= 0 AND priority <= 1),
    state TEXT NOT NULL
        CHECK (state IN ('queued', 'allocating', 'active', 'released',
                         'cancelled', 'failed', 'interrupted')),
    sandbox_name TEXT,
    devices TEXT NOT NULL DEFAULT '[]',
    code TEXT,
    requested_at REAL NOT NULL,
    acquired_at REAL,
    finished_at REAL
);
CREATE INDEX IF NOT EXISTS idx_sessions_state ON sessions(state);
CREATE INDEX IF NOT EXISTS idx_sessions_sandbox ON sessions(sandbox_name);
"#;

const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    (
        "tasks",
        &[
            "task_id",
            "user_id",
            "command",
            "status",
            "position",
            "cpu",
            "mem",
            "devices",
            "stdout",
            "stderr",
            "returncode",
            "timed_out",
            "error",
            "created_at",
            "started_at",
            "finished_at",
            "device_num",
            "device_ids",
            "est_time",
            "target_spec",
            "priority",
            "command_mode",
            "command_argv",
            "timeout_seconds",
            "effective_timeout_seconds",
            "execution_started_at",
            "deadline_at",
            "timeout_metadata_version",
        ],
    ),
    (
        "sandboxes",
        &[
            "name",
            "cpu",
            "mem",
            "devices",
            "cgroup_path",
            "created_at",
            "pids",
            "state",
            "origins",
        ],
    ),
    (
        "containers",
        &[
            "mount_namespace",
            "container_ref",
            "container_id",
            "init_host_pid",
            "init_start_time",
            "sandbox_name",
            "state",
            "created_at",
        ],
    ),
    (
        "sessions",
        &[
            "request_id",
            "owner",
            "pid",
            "device_num",
            "device_ids",
            "priority",
            "state",
            "sandbox_name",
            "devices",
            "code",
            "requested_at",
            "acquired_at",
            "finished_at",
        ],
    ),
];

#[derive(Debug, Clone)]
pub(crate) struct SandboxRow {
    pub(crate) name: String,
    pub(crate) cpu: Option<i64>,
    pub(crate) mem: Option<String>,
    pub(crate) devices: Value,
    #[allow(dead_code)]
    pub(crate) cgroup_path: Option<String>,
    pub(crate) created_at: Option<f64>,
    pub(crate) pids: Value,
    pub(crate) state: String,
    pub(crate) origins: HashMap<String, String>,
}

impl SandboxRow {
    pub(crate) fn pids(&self) -> Vec<i64> {
        json_pids(&self.pids)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ContainerRow {
    pub(crate) mount_namespace: i64,
    pub(crate) container_ref: String,
    pub(crate) container_id: String,
    pub(crate) init_host_pid: i64,
    pub(crate) init_start_time: i64,
    pub(crate) sandbox_name: String,
    pub(crate) state: String,
    #[allow(dead_code)]
    pub(crate) created_at: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionRow {
    pub(crate) request_id: String,
    pub(crate) owner: String,
    pub(crate) pid: i64,
    pub(crate) device_num: i64,
    pub(crate) device_ids: Value,
    pub(crate) priority: i64,
    pub(crate) state: String,
    pub(crate) sandbox_name: Option<String>,
    pub(crate) devices: Value,
    pub(crate) code: Option<String>,
    pub(crate) requested_at: f64,
    pub(crate) acquired_at: Option<f64>,
    pub(crate) finished_at: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct TaskRow {
    pub(crate) task_id: String,
    pub(crate) user_id: String,
}

pub(crate) struct Db {
    path: PathBuf,
    conn: Mutex<Option<Connection>>,
}

impl Db {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            conn: Mutex::new(None),
        }
    }

    fn with_conn<T>(&self, operation: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().unwrap_or_else(|err| err.into_inner());
        if guard.is_none() {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .with_context(|| format!("无法创建数据库目录 {}", parent.display()))?;
            }
            let conn = Connection::open(&self.path)
                .with_context(|| format!("无法打开数据库 {}", self.path.display()))?;
            conn.busy_timeout(Duration::from_secs(5))
                .context("设置 SQLite busy_timeout 失败")?;
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
                .context("初始化 SQLite 连接失败")?;
            ensure_schema(&conn)?;
            *guard = Some(conn);
        }
        let conn = guard.as_ref().expect("connection initialized");
        operation(conn)
    }

    fn ensure_ready(&self) -> Result<()> {
        self.with_conn(|_| Ok(()))
    }

    pub(crate) fn get_sandbox(&self, name: &str) -> Result<Option<SandboxRow>> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT name, cpu, mem, devices, cgroup_path, created_at, \
                     pids, state, origins FROM sandboxes WHERE name=?",
                    params![name],
                    sandbox_from_row,
                )
                .optional()?;
            Ok(row)
        })
    }

    pub(crate) fn list_sandboxes(&self) -> Result<Vec<SandboxRow>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT name, cpu, mem, devices, cgroup_path, created_at, \
                 pids, state, origins FROM sandboxes",
            )?;
            let rows = statement
                .query_map([], sandbox_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub(crate) fn insert_sandbox(
        &self,
        name: &str,
        cpu: i64,
        mem: &str,
        devices: &[String],
        cgroup_path: &str,
        created_at: f64,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sandboxes \
                 (name, cpu, mem, devices, cgroup_path, created_at, pids, state, origins) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    name,
                    cpu,
                    mem,
                    serde_json::to_string(devices)?,
                    cgroup_path,
                    created_at,
                    "[]",
                    SANDBOX_CREATING,
                    "{}",
                ],
            )?;
            Ok(())
        })
    }

    pub(crate) fn set_sandbox_origin(&self, name: &str, pid: i64, cgroup_path: &str) -> Result<()> {
        self.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT origins FROM sandboxes WHERE name=?",
                    params![name],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw) = raw else {
                return Ok(());
            };
            let mut origins = parse_origins(Some(raw));
            origins.insert(pid.to_string(), cgroup_path.to_string());
            conn.execute(
                "UPDATE sandboxes SET origins=? WHERE name=?",
                params![serde_json::to_string(&origins)?, name],
            )?;
            Ok(())
        })
    }

    pub(crate) fn prune_sandbox_origins(&self, name: &str, keep: &[i64]) -> Result<()> {
        self.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT origins FROM sandboxes WHERE name=?",
                    params![name],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw) = raw else {
                return Ok(());
            };
            let origins = parse_origins(Some(raw));
            let alive: std::collections::HashSet<String> =
                keep.iter().map(|pid| pid.to_string()).collect();
            let pruned: HashMap<String, String> = origins
                .into_iter()
                .filter(|(pid, _)| alive.contains(pid))
                .collect();
            let original_raw: String = conn.query_row(
                "SELECT origins FROM sandboxes WHERE name=?",
                params![name],
                |row| row.get(0),
            )?;
            if parse_origins(Some(original_raw.clone())) == pruned {
                return Ok(());
            }
            conn.execute(
                "UPDATE sandboxes SET origins=? WHERE name=?",
                params![serde_json::to_string(&pruned)?, name],
            )?;
            Ok(())
        })
    }

    pub(crate) fn activate_sandbox(&self, name: &str, pids: &[i64]) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE sandboxes SET state=?, pids=? WHERE name=? AND state=?",
                params![
                    SANDBOX_ACTIVE,
                    serde_json::to_string(pids)?,
                    name,
                    SANDBOX_CREATING
                ],
            )?;
            Ok(changed == 1)
        })
    }

    pub(crate) fn mark_sandbox_destroying(&self, name: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE sandboxes SET state=? WHERE name=? AND state IN (?, ?)",
                params![SANDBOX_DESTROYING, name, SANDBOX_CREATING, SANDBOX_ACTIVE],
            )?;
            Ok(changed == 1)
        })
    }

    pub(crate) fn update_sandbox_pids(&self, name: &str, pids: &[i64]) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sandboxes SET pids=? WHERE name=?",
                params![serde_json::to_string(pids)?, name],
            )?;
            Ok(())
        })
    }

    pub(crate) fn delete_sandbox(&self, name: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("DELETE FROM sandboxes WHERE name=?", params![name])?;
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_container(
        &self,
        mount_namespace: i64,
        container_ref: &str,
        container_id: &str,
        init_host_pid: i64,
        init_start_time: i64,
        sandbox_name: &str,
        created_at: f64,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO containers \
                 (mount_namespace, container_ref, container_id, init_host_pid, \
                  init_start_time, sandbox_name, state, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    mount_namespace,
                    container_ref,
                    container_id,
                    init_host_pid,
                    init_start_time,
                    sandbox_name,
                    CONTAINER_ACTIVE,
                    created_at,
                ],
            )?;
            Ok(())
        })
    }

    #[allow(dead_code)]
    pub(crate) fn mark_container_destroying(&self, mount_namespace: i64) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE containers SET state=? WHERE mount_namespace=? AND state=?",
                params![CONTAINER_DESTROYING, mount_namespace, CONTAINER_ACTIVE],
            )?;
            Ok(changed == 1)
        })
    }

    pub(crate) fn delete_container(&self, mount_namespace: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM containers WHERE mount_namespace=?",
                params![mount_namespace],
            )?;
            Ok(())
        })
    }

    pub(crate) fn delete_containers_of_sandbox(&self, sandbox_name: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM containers WHERE sandbox_name=?",
                params![sandbox_name],
            )?;
            Ok(())
        })
    }

    pub(crate) fn get_container(&self, mount_namespace: i64) -> Result<Option<ContainerRow>> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT mount_namespace, container_ref, container_id, \
                     init_host_pid, init_start_time, sandbox_name, state, created_at \
                     FROM containers WHERE mount_namespace=?",
                    params![mount_namespace],
                    container_from_row,
                )
                .optional()?;
            Ok(row)
        })
    }

    pub(crate) fn list_containers(&self, sandbox_name: Option<&str>) -> Result<Vec<ContainerRow>> {
        self.with_conn(|conn| {
            let sql_all = "SELECT mount_namespace, container_ref, container_id, \
                 init_host_pid, init_start_time, sandbox_name, state, created_at \
                 FROM containers";
            let sql_filtered = "SELECT mount_namespace, container_ref, container_id, \
                 init_host_pid, init_start_time, sandbox_name, state, created_at \
                 FROM containers WHERE sandbox_name=?";
            let rows = if let Some(name) = sandbox_name {
                let mut statement = conn.prepare(sql_filtered)?;
                statement
                    .query_map(params![name], container_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                let mut statement = conn.prepare(sql_all)?;
                statement
                    .query_map([], container_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok(rows)
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    pub(crate) fn insert_session(
        &self,
        request_id: &str,
        owner: &str,
        pid: i64,
        device_num: i64,
        device_ids: &[String],
        priority: i64,
        requested_at: f64,
    ) -> Result<()> {
        if !(0..=1).contains(&priority) {
            bail!("priority 只能是 0（普通）或 1（赶论文）: {priority}");
        }
        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO sessions \
                 (request_id, owner, pid, device_num, device_ids, priority, state, \
                  sandbox_name, devices, code, requested_at, acquired_at, finished_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, NULL, ?, NULL, NULL)",
                params![
                    request_id,
                    owner,
                    pid,
                    device_num,
                    serde_json::to_string(device_ids)?,
                    priority,
                    SESSION_QUEUED,
                    "[]",
                    requested_at,
                ],
            )?;
            Ok(())
        })
    }

    pub(crate) fn get_session(&self, request_id: &str) -> Result<Option<SessionRow>> {
        self.with_conn(|conn| {
            let row = conn
                .query_row(
                    "SELECT request_id, owner, pid, device_num, device_ids, \
                     priority, state, sandbox_name, devices, code, requested_at, \
                     acquired_at, finished_at FROM sessions WHERE request_id=?",
                    params![request_id],
                    session_from_row,
                )
                .optional()?;
            Ok(row)
        })
    }

    #[allow(dead_code, clippy::too_many_arguments)]
    pub(crate) fn update_session_state(
        &self,
        request_id: &str,
        state: &str,
        sandbox_name: Option<&str>,
        devices: Option<&[String]>,
        code: Option<&str>,
        acquired_at: Option<f64>,
        finished_at: Option<f64>,
    ) -> Result<bool> {
        if ![
            SESSION_QUEUED,
            SESSION_ALLOCATING,
            SESSION_ACTIVE,
            SESSION_RELEASED,
            SESSION_CANCELLED,
            SESSION_FAILED,
            SESSION_INTERRUPTED,
        ]
        .contains(&state)
        {
            bail!("未知的会话状态: {state}");
        }
        let mut assignments = vec!["state=?"];
        let mut values: Vec<rusqlite::types::Value> = vec![state.to_string().into()];
        if let Some(name) = sandbox_name {
            assignments.push("sandbox_name=?");
            values.push(name.to_string().into());
        }
        if let Some(devices) = devices {
            assignments.push("devices=?");
            values.push(serde_json::to_string(devices)?.into());
        }
        if let Some(code) = code {
            assignments.push("code=?");
            values.push(code.to_string().into());
        }
        if let Some(acquired_at) = acquired_at {
            assignments.push("acquired_at=?");
            values.push(acquired_at.into());
        }
        if let Some(finished_at) = finished_at {
            assignments.push("finished_at=?");
            values.push(finished_at.into());
        }
        values.push(request_id.to_string().into());
        let sql = format!(
            "UPDATE sessions SET {} WHERE request_id=?",
            assignments.join(", ")
        );
        self.with_conn(|conn| {
            let changed = conn.execute(&sql, rusqlite::params_from_iter(values))?;
            Ok(changed == 1)
        })
    }

    pub(crate) fn release_sessions_of_sandbox(
        &self,
        sandbox_name: &str,
        finished_at: f64,
    ) -> Result<usize> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE sessions SET state=?, finished_at=? \
                 WHERE sandbox_name=? AND state=?",
                params![SESSION_RELEASED, finished_at, sandbox_name, SESSION_ACTIVE],
            )?;
            Ok(changed)
        })
    }

    pub(crate) fn close_interrupted_sessions(&self, finished_at: f64) -> Result<usize> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE sessions SET state=?, finished_at=? \
                 WHERE state IN (?, ?) \
                    OR (state=? AND (sandbox_name IS NULL OR sandbox_name NOT IN \
                        (SELECT name FROM sandboxes)))",
                params![
                    SESSION_INTERRUPTED,
                    finished_at,
                    SESSION_QUEUED,
                    SESSION_ALLOCATING,
                    SESSION_ACTIVE
                ],
            )?;
            Ok(changed)
        })
    }

    pub(crate) fn cleanup_old_sessions(&self, keep: usize) -> Result<usize> {
        let placeholders = SESSION_TERMINAL_STATES.join(", ");
        let mut sql = format!(
            "DELETE FROM sessions WHERE state IN ({placeholders}) AND \
             request_id NOT IN (SELECT request_id FROM sessions \
             WHERE state IN ({placeholders}) \
             ORDER BY finished_at DESC LIMIT ?)"
        );
        // Placeholders are constants; inline them to avoid dynamic SQL params.
        sql = sql.replace(
            &placeholders,
            "'released', 'cancelled', 'failed', 'interrupted'",
        );
        self.with_conn(|conn| {
            let changed = conn.execute(&sql, params![keep as i64])?;
            Ok(changed)
        })
    }

    pub(crate) fn list_running_tasks(&self) -> Result<Vec<TaskRow>> {
        self.with_conn(|conn| {
            let mut statement =
                conn.prepare("SELECT task_id, user_id FROM tasks WHERE status='running'")?;
            let rows = statement
                .query_map([], |row| {
                    Ok(TaskRow {
                        task_id: row.get(0)?,
                        user_id: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub(crate) fn ensure_connections_ready(&self) -> Result<()> {
        self.ensure_ready()
    }

    #[cfg(test)]
    pub(crate) fn test_with_conn<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T> {
        self.with_conn(|conn| operation(conn).map_err(Into::into))
    }
}

fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)
        .context("初始化数据库 schema 失败")?;
    for (table, required) in REQUIRED_COLUMNS {
        let mut statement = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
        let existing: std::collections::HashSet<String> = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<_>>()?;
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|column| !existing.contains(*column))
            .collect();
        if !missing.is_empty() {
            return Err(anyhow!("表 {table} 缺少字段 {}", missing.join(", ")));
        }
    }
    Ok(())
}

fn parse_json_field(raw: Option<String>) -> Value {
    match raw {
        None => Value::Null,
        Some(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
    }
}

fn parse_origins(raw: Option<String>) -> HashMap<String, String> {
    let Some(text) = raw else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let Some(object) = value.as_object() else {
        return HashMap::new();
    };
    let mut origins = HashMap::new();
    for (pid, path) in object {
        if let Some(path) = path.as_str() {
            origins.insert(pid.clone(), path.to_string());
        }
    }
    origins
}

fn json_pids(value: &Value) -> Vec<i64> {
    let Some(array) = value.as_array() else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for item in array {
        if let Some(pid) = item.as_i64() {
            pids.push(pid);
        } else if let Some(pid) = item.as_str().and_then(|text| text.parse::<i64>().ok()) {
            pids.push(pid);
        }
    }
    pids
}

fn sandbox_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SandboxRow> {
    let devices_raw: Option<String> = row.get(3)?;
    let pids_raw: Option<String> = row.get(6)?;
    let origins_raw: Option<String> = row.get(8)?;
    Ok(SandboxRow {
        name: row.get(0)?,
        cpu: row.get(1)?,
        mem: row.get(2)?,
        devices: parse_json_field(devices_raw),
        cgroup_path: row.get(4)?,
        created_at: row.get(5)?,
        pids: parse_json_field(pids_raw),
        state: row.get(7)?,
        origins: parse_origins(origins_raw),
    })
}

fn container_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContainerRow> {
    Ok(ContainerRow {
        mount_namespace: row.get(0)?,
        container_ref: row.get(1)?,
        container_id: row.get(2)?,
        init_host_pid: row.get(3)?,
        init_start_time: row.get(4)?,
        sandbox_name: row.get(5)?,
        state: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    let device_ids_raw: Option<String> = row.get(4)?;
    let devices_raw: Option<String> = row.get(8)?;
    Ok(SessionRow {
        request_id: row.get(0)?,
        owner: row.get(1)?,
        pid: row.get(2)?,
        device_num: row.get(3)?,
        device_ids: parse_json_field(device_ids_raw),
        priority: row.get(5)?,
        state: row.get(6)?,
        sandbox_name: row.get(7)?,
        devices: parse_json_field(devices_raw),
        code: row.get(9)?,
        requested_at: row.get(10)?,
        acquired_at: row.get(11)?,
        finished_at: row.get(12)?,
    })
}

#[allow(dead_code)]
pub(crate) fn is_terminal_session_state(state: &str) -> bool {
    SESSION_TERMINAL_STATES.contains(&state)
}

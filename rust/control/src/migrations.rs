use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, c_int, c_void};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Static migration inventory. The SQL is embedded byte-for-byte from the
/// repository's reference migration directory.
#[derive(Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub kind: &'static str,
    pub filename: &'static str,
    pub content: &'static [u8],
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial",
        kind: "sql",
        filename: "0001_initial.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0001_initial.sql"),
    },
    Migration {
        version: 2,
        name: "add_task_priority",
        kind: "sql",
        filename: "0002_add_task_priority.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0002_add_task_priority.sql"),
    },
    Migration {
        version: 3,
        name: "tighten_task_priority",
        kind: "sql",
        filename: "0003_tighten_task_priority.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0003_tighten_task_priority.sql"),
    },
    Migration {
        version: 4,
        name: "add_sandbox_state",
        kind: "sql",
        filename: "0004_add_sandbox_state.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0004_add_sandbox_state.sql"),
    },
    Migration {
        version: 5,
        name: "create_containers",
        kind: "sql",
        filename: "0005_create_containers.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0005_create_containers.sql"),
    },
    Migration {
        version: 6,
        name: "add_sandbox_origins",
        kind: "sql",
        filename: "0006_add_sandbox_origins.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0006_add_sandbox_origins.sql"),
    },
    Migration {
        version: 7,
        name: "create_sessions",
        kind: "sql",
        filename: "0007_create_sessions.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0007_create_sessions.sql"),
    },
    Migration {
        version: 8,
        name: "add_task_command_modes",
        kind: "sql",
        filename: "0008_add_task_command_modes.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0008_add_task_command_modes.sql"),
    },
    Migration {
        version: 9,
        name: "add_task_timeout",
        kind: "sql",
        filename: "0009_add_task_timeout.sql",
        content: include_bytes!("../../../src/neu_box/migrations/0009_add_task_timeout.sql"),
    },
];

pub const LATEST_SCHEMA_VERSION: u32 = 9;

pub const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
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

pub const REQUIRED_INDEXES: &[&str] = &[
    "idx_tasks_user",
    "idx_tasks_status",
    "idx_tasks_created",
    "idx_tasks_priority",
    "idx_containers_sandbox",
    "idx_sessions_state",
    "idx_sessions_sandbox",
];

const HISTORY_TABLE_SQL: &str = "\nCREATE TABLE schema_migrations (\n    version     INTEGER PRIMARY KEY,\n    name        TEXT NOT NULL,\n    checksum    TEXT NOT NULL,\n    applied_at  TEXT NOT NULL\n)\n";

#[derive(Debug, Clone, Serialize)]
pub struct SchemaStatus {
    pub database: String,
    pub state: String,
    pub current: u32,
    pub latest: u32,
    pub pending: Vec<u32>,
}

#[derive(Clone)]
struct HistoryRow {
    name: String,
    checksum: String,
    #[allow(dead_code)]
    applied_at: String,
}

pub fn discover_migrations() -> Result<Vec<Migration>> {
    let migrations = MIGRATIONS.to_vec();
    if migrations.is_empty() {
        bail!("迁移包 neu_box.migrations 中没有迁移文件");
    }
    let versions: Vec<u32> = migrations.iter().map(|m| m.version).collect();
    let unique: BTreeSet<u32> = versions.iter().copied().collect();
    if versions.len() != unique.len() {
        bail!("迁移包 neu_box.migrations 包含重复版本");
    }
    if versions[0] != 1 {
        bail!("迁移包 neu_box.migrations 必须从 0001 开始");
    }
    let expected: Vec<u32> = (1..=*versions.last().unwrap()).collect();
    if versions != expected {
        bail!("迁移包 neu_box.migrations 版本不连续: {:?}", versions);
    }
    Ok(migrations)
}

impl Migration {
    pub fn checksum(&self) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.content);
        let mut out = String::from("sha256:");
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

fn connect(path: &Path) -> Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
    Ok(conn)
}

fn table_exists(conn: &rusqlite::Connection, table: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
            [table],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    Ok(found.is_some())
}

fn user_tables(conn: &rusqlite::Connection) -> Result<BTreeSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = BTreeSet::new();
    for row in rows {
        tables.insert(row?);
    }
    Ok(tables)
}

fn columns(conn: &rusqlite::Connection, table: &str) -> Result<BTreeSet<String>> {
    let quoted = table.replace('"', "\"\"");
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{quoted}\")"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut names = BTreeSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

fn read_history(conn: &rusqlite::Connection) -> Result<BTreeMap<u32, HistoryRow>> {
    if !table_exists(conn, "schema_migrations")? {
        return Ok(BTreeMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut history = BTreeMap::new();
    for row in rows {
        let (version, name, checksum, applied_at) = row?;
        let version =
            u32::try_from(version).map_err(|_| anyhow::anyhow!("无效的迁移版本: {version}"))?;
        history.insert(
            version,
            HistoryRow {
                name,
                checksum,
                applied_at,
            },
        );
    }
    Ok(history)
}

fn validate_history(migrations: &[Migration], history: &BTreeMap<u32, HistoryRow>) -> Result<()> {
    let by_version: BTreeMap<u32, &Migration> =
        migrations.iter().map(|item| (item.version, item)).collect();
    for (version, row) in history {
        let Some(migration) = by_version.get(version) else {
            bail!("数据库包含当前程序未知的迁移版本 {version:04}");
        };
        if row.name != migration.name {
            bail!(
                "迁移 {version:04} 名称不一致：数据库={} 文件={}",
                row.name,
                migration.name
            );
        }
        if row.checksum != migration.checksum() {
            bail!(
                "迁移 {version:04}_{} 已被修改，checksum 不一致",
                migration.name
            );
        }
    }
    let applied: Vec<u32> = history.keys().copied().collect();
    if let Some(last) = applied.last() {
        let expected: Vec<u32> = (1..=*last).collect();
        if applied != expected {
            bail!("数据库迁移历史不连续: {:?}", applied);
        }
    }
    Ok(())
}

fn complete_statement(sql: &str) -> bool {
    let Ok(csql) = CString::new(sql) else {
        return false;
    };
    unsafe { rusqlite::ffi::sqlite3_complete(csql.as_ptr()) != 0 }
}

fn execute_sql(conn: &rusqlite::Connection, content: &[u8]) -> Result<()> {
    let script = std::str::from_utf8(content).context("SQL 迁移不是有效 UTF-8")?;
    let mut buffer = String::new();
    for ch in script.chars() {
        buffer.push(ch);
        if ch != ';' || !complete_statement(&buffer) {
            continue;
        }
        let statement = buffer.trim().to_string();
        buffer.clear();
        if !statement.is_empty() {
            conn.execute_batch(&statement)?;
        }
    }
    let remainder = buffer
        .split('\n')
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !line.trim_start().starts_with("--")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !remainder.trim().is_empty() {
        bail!("SQL 迁移末尾包含不完整语句");
    }
    Ok(())
}

unsafe extern "C" fn deny_transaction_control(
    _data: *mut c_void,
    action: c_int,
    _arg1: *const std::ffi::c_char,
    _arg2: *const std::ffi::c_char,
    _dbname: *const std::ffi::c_char,
    _trigger: *const std::ffi::c_char,
) -> c_int {
    if action == rusqlite::ffi::SQLITE_TRANSACTION || action == rusqlite::ffi::SQLITE_SAVEPOINT {
        rusqlite::ffi::SQLITE_DENY
    } else {
        rusqlite::ffi::SQLITE_OK
    }
}

fn apply_one(conn: &rusqlite::Connection, migration: &Migration) -> Result<()> {
    if migration.kind != "sql" {
        bail!("不支持的迁移类型: {}", migration.kind);
    }
    let rc = unsafe {
        rusqlite::ffi::sqlite3_set_authorizer(
            conn.handle(),
            Some(deny_transaction_control),
            std::ptr::null_mut(),
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        bail!("无法设置 SQLite authorizer: {rc}");
    }
    let result = execute_sql(conn, migration.content);
    unsafe {
        rusqlite::ffi::sqlite3_set_authorizer(conn.handle(), None, std::ptr::null_mut());
    }
    result
}

type TableInfoRow = (i64, String, String, i64, Option<String>, i64);

fn table_info(conn: &rusqlite::Connection, table: &str) -> Result<Vec<TableInfoRow>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn index_columns(conn: &rusqlite::Connection, index: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_index_info(?) ORDER BY seqno")?;
    let rows = stmt.query_map([index], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn legacy_worker_version(conn: &rusqlite::Connection) -> Result<Option<u32>> {
    let tables = user_tables(conn)?;
    let expected_tables: BTreeSet<String> = ["tasks", "sandboxes"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if tables != expected_tables {
        return Ok(None);
    }

    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='index'")?;
    let index_rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut indexes = BTreeSet::new();
    for row in index_rows {
        indexes.insert(row?);
    }
    for required in ["idx_tasks_user", "idx_tasks_status", "idx_tasks_created"] {
        if !indexes.contains(required) {
            return Ok(None);
        }
    }

    let v1_tasks: BTreeSet<&str> = [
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
    ]
    .into_iter()
    .collect();
    let v1_sandboxes: BTreeSet<&str> = [
        "name",
        "cpu",
        "mem",
        "devices",
        "cgroup_path",
        "created_at",
        "pids",
    ]
    .into_iter()
    .collect();
    let task_columns: BTreeSet<String> = columns(conn, "tasks")?;
    let sandbox_columns: BTreeSet<String> = columns(conn, "sandboxes")?;
    let task_columns_ref: BTreeSet<&str> = task_columns.iter().map(String::as_str).collect();
    let sandbox_columns_ref: BTreeSet<&str> = sandbox_columns.iter().map(String::as_str).collect();

    fn row(
        cid: i64,
        name: &str,
        ty: &str,
        notnull: i64,
        default: Option<&str>,
        pk: i64,
    ) -> TableInfoRow {
        (
            cid,
            name.to_string(),
            ty.to_string(),
            notnull,
            default.map(str::to_string),
            pk,
        )
    }

    let v1_task_info = vec![
        row(0, "task_id", "TEXT", 0, None, 1),
        row(1, "user_id", "TEXT", 1, None, 0),
        row(2, "command", "TEXT", 1, None, 0),
        row(3, "status", "TEXT", 1, Some("'queued'"), 0),
        row(4, "position", "INTEGER", 0, Some("0"), 0),
        row(5, "cpu", "INTEGER", 0, Some("0"), 0),
        row(6, "mem", "TEXT", 0, Some("'0'"), 0),
        row(7, "devices", "TEXT", 0, Some("'[]'"), 0),
        row(8, "stdout", "TEXT", 0, None, 0),
        row(9, "stderr", "TEXT", 0, None, 0),
        row(10, "returncode", "INTEGER", 0, None, 0),
        row(11, "timed_out", "INTEGER", 0, Some("0"), 0),
        row(12, "error", "TEXT", 0, None, 0),
        row(13, "created_at", "REAL", 0, None, 0),
        row(14, "started_at", "REAL", 0, None, 0),
        row(15, "finished_at", "REAL", 0, None, 0),
        row(16, "device_num", "INTEGER", 1, Some("0"), 0),
        row(17, "device_ids", "TEXT", 1, Some("'[]'"), 0),
        row(18, "est_time", "INTEGER", 0, Some("0"), 0),
        row(
            19,
            "target_spec",
            "TEXT",
            1,
            Some("'{\"type\":\"host\"}'"),
            0,
        ),
    ];
    let v1_sandbox_info = vec![
        row(0, "name", "TEXT", 0, None, 1),
        row(1, "cpu", "INTEGER", 0, Some("0"), 0),
        row(2, "mem", "TEXT", 0, Some("'0'"), 0),
        row(3, "devices", "TEXT", 0, Some("'[]'"), 0),
        row(4, "cgroup_path", "TEXT", 0, None, 0),
        row(5, "created_at", "REAL", 0, None, 0),
        row(6, "pids", "TEXT", 0, Some("'[]'"), 0),
    ];
    let has_expected_indexes = |with_priority: bool| -> Result<bool> {
        let mut expected: Vec<(&str, Vec<&str>)> = vec![
            ("idx_tasks_user", vec!["user_id"]),
            ("idx_tasks_status", vec!["status"]),
            ("idx_tasks_created", vec!["created_at"]),
        ];
        if with_priority {
            expected.push(("idx_tasks_priority", vec!["priority"]));
        }
        for (name, cols) in expected {
            let observed = index_columns(conn, name)?;
            if observed != cols {
                return Ok(false);
            }
        }
        Ok(true)
    };

    let has_state = sandbox_columns_ref
        == v1_sandboxes
            .union(&["state"].into_iter().collect::<BTreeSet<_>>())
            .copied()
            .collect()
        && table_info(conn, "sandboxes")?
            == v1_sandbox_info
                .iter()
                .cloned()
                .chain(std::iter::once(row(
                    7,
                    "state",
                    "TEXT",
                    1,
                    Some("'ACTIVE'"),
                    0,
                )))
                .collect::<Vec<_>>();
    if task_columns_ref == v1_tasks
        && sandbox_columns_ref == v1_sandboxes
        && table_info(conn, "tasks")? == v1_task_info
        && table_info(conn, "sandboxes")? == v1_sandbox_info
    {
        return Ok(if has_expected_indexes(false)? {
            Some(1)
        } else {
            None
        });
    }
    let tasks_with_priority: BTreeSet<&str> = v1_tasks
        .union(&["priority"].into_iter().collect())
        .copied()
        .collect();
    if task_columns_ref != tasks_with_priority {
        return Ok(None);
    }
    let priority_info = row(20, "priority", "INTEGER", 1, Some("0"), 0);
    let has_no_state = sandbox_columns_ref == v1_sandboxes;
    if has_no_state && table_info(conn, "sandboxes")? != v1_sandbox_info {
        return Ok(None);
    }
    if !(has_state || has_no_state)
        || table_info(conn, "tasks")?
            != v1_task_info
                .iter()
                .cloned()
                .chain(std::iter::once(priority_info))
                .collect::<Vec<_>>()
        || !has_expected_indexes(true)?
    {
        return Ok(None);
    }
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='tasks'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )?
        .unwrap_or_default();
    let normalized = regex::Regex::new(r"\s+")
        .unwrap()
        .replace_all(&sql.to_lowercase(), " ")
        .to_string();
    if regex::Regex::new(r"priority\s*>=\s*0\s+and\s+priority\s*<=\s*1")
        .unwrap()
        .is_match(&normalized)
    {
        return Ok(Some(if has_state { 4 } else { 3 }));
    }
    if regex::Regex::new(r"priority\s*>=\s*0")
        .unwrap()
        .is_match(&normalized)
    {
        return Ok(if has_no_state { Some(2) } else { None });
    }
    Ok(None)
}

fn adopt_legacy_history(
    conn: &rusqlite::Connection,
    migrations: &[Migration],
) -> Result<BTreeMap<u32, HistoryRow>> {
    let Some(version) = legacy_worker_version(conn)? else {
        bail!("检测到未纳入迁移历史的旧数据库，请先执行独立的数据库割接");
    };
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<()> {
        conn.execute_batch(HISTORY_TABLE_SQL)?;
        let now = now_iso();
        for migration in migrations {
            if migration.version > version {
                break;
            }
            conn.execute(
                "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?, ?, ?, ?)",
                rusqlite::params![
                    migration.version,
                    migration.name,
                    migration.checksum(),
                    now
                ],
            )?;
        }
        conn.execute_batch("COMMIT")?;
        Ok(())
    })();
    if let Err(err) = result {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(err);
    }
    read_history(conn)
}

pub fn validate_existing_schema(conn: &rusqlite::Connection) -> Result<()> {
    let mut problems = Vec::new();
    for (table, required_columns) in REQUIRED_COLUMNS {
        if !table_exists(conn, table)? {
            problems.push(format!("缺少表 {table}"));
            continue;
        }
        let existing = columns(conn, table)?;
        let missing: BTreeSet<&str> = required_columns
            .iter()
            .copied()
            .filter(|name| !existing.contains(*name))
            .collect();
        if !missing.is_empty() {
            let list = missing.into_iter().collect::<Vec<_>>().join(", ");
            problems.push(format!("表 {table} 缺少字段 {list}"));
        }
    }
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='index'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut existing_indexes = BTreeSet::new();
    for row in rows {
        existing_indexes.insert(row?);
    }
    let missing_indexes: BTreeSet<&str> = REQUIRED_INDEXES
        .iter()
        .copied()
        .filter(|name| !existing_indexes.contains(*name))
        .collect();
    if !missing_indexes.is_empty() {
        let list = missing_indexes.into_iter().collect::<Vec<_>>().join(", ");
        problems.push(format!("缺少索引 {list}"));
    }
    if !problems.is_empty() {
        bail!("数据库结构不符合要求：{}", problems.join("；"));
    }
    Ok(())
}

fn now_iso() -> String {
    use time::OffsetDateTime;
    let now = OffsetDateTime::now_utc();
    if now.microsecond() == 0 {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
            now.year(),
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
            now.year(),
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            now.second(),
            now.microsecond()
        )
    }
}

pub fn schema_status(database: &Path) -> Result<SchemaStatus> {
    let path = super::config::resolve_expanded(database);
    let migrations = discover_migrations()?;
    let latest = migrations.last().unwrap().version;
    let all_pending = || -> Vec<u32> { migrations.iter().map(|m| m.version).collect() };
    let display = path.to_string_lossy().to_string();
    if !path.exists() {
        return Ok(SchemaStatus {
            database: display,
            state: "missing".into(),
            current: 0,
            latest,
            pending: all_pending(),
        });
    }
    let conn = connect(&path)?;
    let tables = user_tables(&conn)?;
    if tables.is_empty() {
        return Ok(SchemaStatus {
            database: display,
            state: "empty".into(),
            current: 0,
            latest,
            pending: all_pending(),
        });
    }
    let history = read_history(&conn)?;
    if history.is_empty() {
        if tables.len() == 1 && tables.contains("schema_migrations") {
            return Ok(SchemaStatus {
                database: display,
                state: "empty".into(),
                current: 0,
                latest,
                pending: all_pending(),
            });
        }
        return Ok(SchemaStatus {
            database: display,
            state: "untracked".into(),
            current: 0,
            latest,
            pending: all_pending(),
        });
    }
    validate_history(&migrations, &history)?;
    let current = history.keys().next_back().copied().unwrap_or(0);
    let pending: Vec<u32> = migrations
        .iter()
        .filter(|item| !history.contains_key(&item.version))
        .map(|item| item.version)
        .collect();
    Ok(SchemaStatus {
        database: display,
        state: if pending.is_empty() {
            "current".into()
        } else {
            "pending".into()
        },
        current,
        latest,
        pending,
    })
}

pub fn migrate_database(database: &Path) -> Result<SchemaStatus> {
    let path = super::config::resolve_expanded(database);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let migrations = discover_migrations()?;
    let conn = connect(&path)?;
    let tables = user_tables(&conn)?;
    let mut history = read_history(&conn)?;

    if !tables.is_empty() && !tables.contains("schema_migrations") {
        history = adopt_legacy_history(&conn, &migrations)?;
    }
    if tables.contains("schema_migrations")
        && history.is_empty()
        && !(tables.len() == 1 && tables.contains("schema_migrations"))
    {
        bail!(
            "数据库存在 schema_migrations 但没有任何记录，拒绝猜测旧 schema；请先执行独立的数据库割接"
        );
    } else if !tables.contains("schema_migrations") && history.is_empty() {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            conn.execute_batch(HISTORY_TABLE_SQL)?;
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(err) = result {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            return Err(err);
        }
        history = BTreeMap::new();
    }

    validate_history(&migrations, &history)?;
    for migration in &migrations {
        if history.contains_key(&migration.version) {
            continue;
        }
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            apply_one(&conn, migration)?;
            if conn.is_autocommit() {
                bail!("迁移 {} 非法提交了自己的事务", migration.filename);
            }
            conn.execute(
                "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?, ?, ?, ?)",
                rusqlite::params![
                    migration.version,
                    migration.name,
                    migration.checksum(),
                    now_iso()
                ],
            )?;
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(err) = result {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            return Err(err);
        }
        history = read_history(&conn)?;
    }
    validate_history(&migrations, &history)?;
    validate_existing_schema(&conn)?;
    drop(conn);
    schema_status(&path)
}

pub fn require_current_schema(database: &Path) -> Result<()> {
    let status = schema_status(database)?;
    if status.state != "current" {
        bail!(
            "数据库 schema 未就绪：state={}, current={}, latest={}；请先执行对应服务的 `db migrate`",
            status.state,
            status.current,
            status.latest
        );
    }
    let conn = connect(Path::new(&status.database))?;
    validate_existing_schema(&conn)
}

pub fn check_database_status(database: &Path) -> Result<SchemaStatus> {
    let path = super::config::resolve_expanded(database);
    if !path.is_file() {
        bail!("数据库不存在: {}", path.display());
    }
    let conn = connect(&path)?;
    let result: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if result != "ok" {
        bail!("SQLite integrity_check 失败: {result}");
    }
    drop(conn);
    let status = schema_status(&path)?;
    if !matches!(status.state.as_str(), "current" | "pending" | "untracked") {
        bail!("数据库状态不可用: {}", status.state);
    }
    let conn = connect(&path)?;
    validate_existing_schema(&conn)?;
    Ok(status)
}

fn run_backup(source: &rusqlite::Connection, target: &mut rusqlite::Connection) -> Result<()> {
    let backup = rusqlite::backup::Backup::new(source, target)?;
    backup.run_to_completion(5, Duration::from_millis(1), None)?;
    Ok(())
}

fn timestamp_for_backup() -> String {
    use time::OffsetDateTime;
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}{:06}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.microsecond()
    )
}

pub fn backup_database(database: &Path, backup_dir: &Path, role: &str) -> Result<PathBuf> {
    let source_path = super::config::resolve_expanded(database);
    if !source_path.is_file() {
        bail!("数据库不存在: {}", source_path.display());
    }
    let destination_dir = super::config::resolve_expanded(backup_dir);
    fs::create_dir_all(&destination_dir)?;
    let destination = destination_dir.join(format!("{role}-{}.db", timestamp_for_backup()));
    let mut temp_os = destination.clone().into_os_string();
    temp_os.push(".tmp");
    let temporary = PathBuf::from(temp_os);
    if temporary.exists() {
        fs::remove_file(&temporary)?;
    }
    let source = connect(&source_path)?;
    let mut target = rusqlite::Connection::open(&temporary)?;
    let result = (|| -> Result<()> {
        run_backup(&source, &mut target)?;
        let result: String = target.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result != "ok" {
            bail!("备份完整性检查失败: {result}");
        }
        Ok(())
    })();
    drop(target);
    drop(source);
    result?;
    fs::rename(&temporary, &destination)?;
    Ok(destination)
}

fn integrity_check(path: &Path) -> Result<()> {
    let conn = connect(path)
        .map_err(|err| anyhow::anyhow!("SQLite 数据库不可读: {}: {err}", path.display()))?;
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|err| anyhow::anyhow!("SQLite 数据库不可读: {}: {err}", path.display()))?;
    if result != "ok" {
        bail!("SQLite integrity_check 失败: {}: {result}", path.display());
    }
    Ok(())
}

pub fn restore_database(
    database: &Path,
    backup: &Path,
    backup_dir: &Path,
    role: &str,
) -> Result<Option<PathBuf>> {
    let target_path = super::config::resolve_expanded(database);
    let source_path = super::config::resolve_expanded(backup);
    if !source_path.is_file() {
        bail!("备份数据库不存在: {}", source_path.display());
    }
    if target_path == source_path {
        bail!("恢复源不能与目标数据库相同");
    }
    integrity_check(&source_path)?;
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut safety_backup = None;
    if target_path.is_file() {
        integrity_check(&target_path)?;
        safety_backup = Some(backup_database(&target_path, backup_dir, role)?);
    }
    let target_name = target_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let temporary =
        target_path.with_file_name(format!(".{target_name}.restore-{}", std::process::id()));
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let source = connect(&source_path)?;
    let mut destination = rusqlite::Connection::open(&temporary)?;
    let copy_result = (|| -> Result<()> {
        run_backup(&source, &mut destination)
            .map_err(|err| anyhow::anyhow!("恢复 SQLite 数据库失败: {err}"))?;
        let result: String = destination
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|err| anyhow::anyhow!("恢复 SQLite 数据库失败: {err}"))?;
        if result != "ok" {
            bail!("恢复后 SQLite integrity_check 失败: {result}");
        }
        Ok(())
    })();
    drop(destination);
    drop(source);
    if let Err(err) = copy_result {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    let replace_result = (|| -> Result<()> {
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = target_path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = PathBuf::from(sidecar);
            match fs::remove_file(&sidecar) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        if target_path.exists() {
            let mode = fs::metadata(&target_path)?.permissions().mode() & 0o777;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(mode))?;
        }
        fs::rename(&temporary, &target_path)?;
        Ok(())
    })();
    if let Err(err) = replace_result {
        let _ = fs::remove_file(&temporary);
        bail!("原子替换数据库失败: {err}");
    }
    Ok(safety_backup)
}

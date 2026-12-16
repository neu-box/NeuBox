//! Hard runtime gates for the SQLite bundled into the packaged Worker.
//!
//! The published portable packages used to inherit the build image's SQLite 3.34.1.
//! Migration `0003_tighten_task_priority.sql` uses `ALTER TABLE ... DROP COLUMN`,
//! which SQLite only supports from 3.35. A file-count or migration-file inventory
//! check cannot catch that failure: the migration only breaks when it runs against
//! the SQLite actually loaded by the packaged process.
//!
//! This crate therefore exercises the packaged Rust Worker (and, on the host
//! release path, the packaged Rust client) against temporary databases:
//!
//! * packaged Worker self-check reports the expected SQLite version and schema 9;
//! * a fresh database migrates to schema 9;
//! * a seeded v2 database with priorities 0, 1 and 5 migrates to schema 9, keeps
//!   every legacy task/sandbox field and identity, and clamps priority 5 to 1;
//! * re-running the migration is idempotent;
//! * a migration that fails after `DROP INDEX` rolls back completely, remains a
//!   valid v2 database, and then migrates successfully on retry.
//!
//! Every migration and every schema/version observation runs in the packaged Worker.
//! The database files, config, XDG directories and TMPDIR are temporary; the
//! caller's HOME is preserved unchanged. No service, host root account, live Worker
//! database, network or host installation is used.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, anyhow};
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::{Builder as TempBuilder, TempDir};
use wait_timeout::ChildExt;

const STRIPPED_ENV_VARS: [&str; 4] = ["LD_LIBRARY_PATH", "LD_PRELOAD", "PYTHONHOME", "PYTHONPATH"];

const H_TABLE_SQL: &str = "
CREATE TABLE schema_migrations (
    version     INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    checksum    TEXT NOT NULL,
    applied_at  TEXT NOT NULL
)
";

const LEGACY_TASK_COLUMNS: &[&str] = &[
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
];

const LEGACY_SANDBOX_COLUMNS: &[&str] = &[
    "name",
    "cpu",
    "mem",
    "devices",
    "cgroup_path",
    "created_at",
    "pids",
];

const FINAL_COLUMNS: &[(&str, &[&str])] = &[
    (
        "tasks",
        &[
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
    ("sandboxes", &["state", "origins"]),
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

pub struct CliSmokeUnavailable {
    message: String,
}

impl CliSmokeUnavailable {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CliSmokeUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for CliSmokeUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CliSmokeUnavailable")
            .field(&self.message)
            .finish()
    }
}

impl std::error::Error for CliSmokeUnavailable {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub version: i64,
    pub name: String,
    pub kind: String,
    pub filename: String,
    pub content: Vec<u8>,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRow {
    version: i64,
    name: String,
    checksum: String,
    applied_at: String,
}

#[derive(Debug, Clone)]
pub struct ProcessResult {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

pub fn default_lock_path() -> PathBuf {
    project_root()
        .join("deploy")
        .join("container")
        .join("versions.lock.json")
}

pub fn default_migrations_dir() -> PathBuf {
    project_root()
        .join("crates")
        .join("control")
        .join("migrations")
}

pub fn default_worker_bundle() -> PathBuf {
    project_root()
        .join("build")
        .join("release")
        .join("cargo")
        .join("release")
}

pub fn default_client() -> PathBuf {
    project_root()
        .join("build")
        .join("release")
        .join("cargo")
        .join("release")
        .join("neubox")
}

pub fn expected_sqlite_version(lock_path: &Path) -> Result<String> {
    let text = fs::read_to_string(lock_path).map_err(|exc| {
        anyhow!(
            "cannot read SQLite material lock {}: {}",
            lock_path.display(),
            exc
        )
    })?;
    let lock: Value = serde_json::from_str(&text).map_err(|exc| {
        anyhow!(
            "cannot read SQLite material lock {}: {}",
            lock_path.display(),
            exc
        )
    })?;
    let version_value = lock
        .get("sqlite")
        .and_then(|value| value.get("version"))
        .ok_or_else(|| {
            anyhow!(
                "SQLite material lock is missing sqlite.version: {}",
                lock_path.display()
            )
        })?;
    let version = python_value_to_string(version_value);
    let pattern = Regex::new(r"^[0-9]+(?:\.[0-9]+){2}$")?;
    if !pattern.is_match(&version) {
        return Err(anyhow!("invalid pinned SQLite version: '{}'", version));
    }
    Ok(version)
}

pub fn load_migrations(directory: &Path) -> Result<Vec<Migration>> {
    let pattern = Regex::new(r"^(?P<version>[0-9]{4})_(?P<name>[a-z0-9_]+)\.(?P<kind>sql|py)$")?;
    let read_dir = fs::read_dir(directory).map_err(|exc| {
        anyhow!(
            "cannot read migration directory {}: {}",
            directory.display(),
            exc
        )
    })?;
    let mut paths = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|exc| {
            anyhow!(
                "cannot read migration directory {}: {}",
                directory.display(),
                exc
            )
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    let mut migrations = Vec::new();
    for path in paths {
        let filename = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name,
            None => continue,
        };
        let captures = match pattern.captures(filename) {
            Some(captures) => captures,
            None => continue,
        };
        if !path.is_file() {
            continue;
        }
        let content = fs::read(&path)
            .map_err(|exc| anyhow!("cannot read migration {}: {}", path.display(), exc))?;
        let version: i64 = captures
            .name("version")
            .and_then(|value| value.as_str().parse().ok())
            .ok_or_else(|| anyhow!("invalid migration version in {}", filename))?;
        let name = captures
            .name("name")
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default();
        let kind = captures
            .name("kind")
            .map(|value| value.as_str().to_owned())
            .unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&content);
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        migrations.push(Migration {
            version,
            name,
            kind,
            filename: filename.to_owned(),
            content,
            checksum: format!("sha256:{hex}"),
        });
    }
    migrations.sort_by_key(|item| item.version);

    let versions: Vec<i64> = migrations.iter().map(|item| item.version).collect();
    let last = versions.last().copied().unwrap_or(0);
    let contiguous: Vec<i64> = (1..=last).collect();
    if versions != contiguous {
        return Err(anyhow!(
            "migration inventory is not contiguous: {:?}",
            versions
        ));
    }
    if migrations.is_empty() || migrations.last().map(|item| item.version) != Some(9) {
        return Err(anyhow!(
            "the frozen schema target changed; update the SQLite migration gate (observed migrations: {:?})",
            versions
        ));
    }
    Ok(migrations)
}

fn connect(database: &Path) -> Result<Connection> {
    let connection = Connection::open(database).map_err(|exc| {
        anyhow!(
            "cannot open SQLite database {}: {}",
            database.display(),
            exc
        )
    })?;
    connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
    Ok(connection)
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
            [table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn columns(connection: &Connection, table: &str) -> Result<BTreeSet<String>> {
    let quoted = table.replace('"', "\"\"");
    let sql = format!("PRAGMA table_info(\"{quoted}\")");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    let mut names = BTreeSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

fn indexes(connection: &Connection) -> Result<BTreeSet<String>> {
    let mut statement = connection.prepare("SELECT name FROM sqlite_master WHERE type='index'")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut names = BTreeSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

fn history(connection: &Connection) -> Result<Vec<HistoryRow>> {
    if !table_exists(connection, "schema_migrations")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT version, name, checksum, applied_at \
         FROM schema_migrations ORDER BY version",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(HistoryRow {
            version: row.get(0)?,
            name: row.get(1)?,
            checksum: row.get(2)?,
            applied_at: row.get(3)?,
        })
    })?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

fn assert_history(
    connection: &Connection,
    migrations: &[Migration],
    maximum: i64,
) -> Result<Vec<HistoryRow>> {
    let rows = history(connection)?;
    let observed: Vec<(i64, String, String)> = rows
        .iter()
        .map(|row| (row.version, row.name.clone(), row.checksum.clone()))
        .collect();
    let expected: Vec<(i64, String, String)> = migrations
        .iter()
        .filter(|item| item.version <= maximum)
        .map(|item| (item.version, item.name.clone(), item.checksum.clone()))
        .collect();
    if observed != expected {
        return Err(anyhow!(
            "migration history mismatch (expected versions through {}): observed={:?} expected={:?}",
            maximum,
            observed,
            expected
        ));
    }
    for row in &rows {
        if row.applied_at.is_empty() {
            return Err(anyhow!(
                "migration {:04} has an empty applied_at timestamp",
                row.version
            ));
        }
    }
    Ok(rows)
}

fn is_integrity_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == ErrorCode::ConstraintViolation
    )
}

fn assert_schema9(connection: &Connection, migrations: &[Migration]) -> Result<()> {
    assert_history(connection, migrations, 9)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(anyhow!("SQLite integrity_check failed: {}", integrity));
    }
    for (table, required) in FINAL_COLUMNS {
        if !table_exists(connection, table)? {
            return Err(anyhow!("schema 9 is missing table '{}'", table));
        }
        let observed = columns(connection, table)?;
        let mut missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|column| !observed.contains(*column))
            .collect();
        missing.sort_unstable();
        if !missing.is_empty() {
            return Err(anyhow!(
                "schema 9 table '{}' is missing columns {:?}",
                table,
                missing
            ));
        }
    }
    let observed_indexes = indexes(connection)?;
    if !observed_indexes.contains("idx_tasks_priority") {
        return Err(anyhow!("schema 9 is missing idx_tasks_priority"));
    }
    let tasks_sql: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='tasks'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let tasks_sql = tasks_sql.unwrap_or_default();
    let whitespace = Regex::new(r"\s+")?;
    let collapsed = whitespace.replace_all(&tasks_sql, " ").to_lowercase();
    let check_pattern = Regex::new(r"priority\s*>=\s*0\s+and\s+priority\s*<=\s*1")?;
    if !check_pattern.is_match(&collapsed) {
        return Err(anyhow!(
            "schema 9 tasks.priority does not have the 0..1 CHECK"
        ));
    }

    // Verify the CHECK is enforced, not just present as text.
    connection.execute_batch("SAVEPOINT sqlite_gate_priority")?;
    let insert_result = connection.execute(
        "INSERT INTO tasks (task_id, user_id, command, priority) \
         VALUES ('__sqlite_gate_bad_priority__', 'gate', 'true', 2)",
        [],
    );
    let rollback_result = (|| -> rusqlite::Result<()> {
        connection.execute_batch("ROLLBACK TO sqlite_gate_priority")?;
        connection.execute_batch("RELEASE sqlite_gate_priority")?;
        Ok(())
    })();
    match insert_result {
        Ok(_) => {
            rollback_result?;
            return Err(anyhow!(
                "schema 9 accepted priority 2 despite the 0..1 CHECK"
            ));
        }
        Err(error) => {
            let expected_error = is_integrity_error(&error);
            rollback_result?;
            if !expected_error {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

fn legacy_snapshot(
    connection: &Connection,
    table: &str,
    selected_columns: &[&str],
) -> Result<BTreeMap<String, BTreeMap<String, SqlValue>>> {
    let key = if table == "tasks" { "task_id" } else { "name" };
    let selected = selected_columns.join(", ");
    let sql = format!("SELECT {selected} FROM \"{table}\" ORDER BY \"{key}\"");
    let key_index = selected_columns
        .iter()
        .position(|column| *column == key)
        .ok_or_else(|| anyhow!("snapshot key column {} is missing", key))?;
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut snapshot = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key_value: SqlValue = row.get(key_index)?;
        let item_key = sql_value_to_string(&key_value);
        let mut fields = BTreeMap::new();
        for (index, column) in selected_columns.iter().enumerate() {
            let value: SqlValue = row.get(index)?;
            fields.insert((*column).to_owned(), value);
        }
        snapshot.insert(item_key, fields);
    }
    Ok(snapshot)
}

fn priorities(connection: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut statement = connection.prepare("SELECT task_id, priority FROM tasks")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut result = BTreeMap::new();
    for row in rows {
        let (task_id, priority) = row?;
        result.insert(task_id, priority);
    }
    Ok(result)
}

fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut value = database.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn seeded_rows() -> Vec<Vec<SqlValue>> {
    let text = |value: &str| SqlValue::Text(value.to_owned());
    let integer = |value: i64| SqlValue::Integer(value);
    let real = |value: f64| SqlValue::Real(value);
    let null = || SqlValue::Null;

    vec![
        vec![
            text("v2-priority-zero"),
            text("gate-user"),
            text("echo zero"),
            text("completed"),
            integer(0),
            integer(0),
            text("0"),
            text("[\"nvidia0\"]"),
            text("zero stdout"),
            null(),
            integer(0),
            integer(0),
            null(),
            real(1000.5),
            real(1001.5),
            real(1002.5),
            integer(1),
            text("[\"nvidia0\"]"),
            integer(3),
            text("{\"type\":\"host\",\"workdir\":\"/tmp/gate-zero\"}"),
            integer(0),
        ],
        vec![
            text("v2-priority-one"),
            text("gate-user"),
            text("printf one"),
            text("failed"),
            integer(1),
            integer(1),
            text("1"),
            text("[\"nvidia1\"]"),
            text("one stdout"),
            text("one stderr"),
            integer(7),
            integer(1),
            text("expected failure"),
            real(1100.25),
            real(1101.25),
            real(1102.25),
            integer(1),
            text("[\"nvidia1\"]"),
            integer(4),
            text("{\"type\":\"docker\",\"image\":\"gate:one\"}"),
            integer(1),
        ],
        vec![
            text("v2-priority-five"),
            text("other-user"),
            text("echo five"),
            text("queued"),
            integer(2),
            integer(2),
            text("2"),
            text("[\"nvidia2\",\"nvidia3\"]"),
            null(),
            null(),
            null(),
            integer(0),
            null(),
            real(1200.75),
            null(),
            null(),
            integer(2),
            text("[\"nvidia2\",\"nvidia3\"]"),
            integer(5),
            text("{\"type\":\"host\"}"),
            integer(5),
        ],
    ]
}

pub fn seed_v2_database(database: &Path, migrations: &[Migration]) -> Result<()> {
    if let Some(parent) = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|exc| {
            anyhow!(
                "cannot create database directory {}: {}",
                parent.display(),
                exc
            )
        })?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let path = sidecar_path(database, suffix);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(exc) if exc.kind() == io::ErrorKind::NotFound => {}
            Err(exc) => {
                return Err(anyhow!(
                    "cannot remove fixture database {}: {}",
                    path.display(),
                    exc
                ));
            }
        }
    }
    if migrations.len() < 2 {
        return Err(anyhow!("the v2 fixture requires migrations 1 and 2"));
    }
    let connection = connect(database)?;
    for migration in &migrations[..2] {
        if migration.kind != "sql" {
            return Err(anyhow!(
                "the v2 fixture assumes SQL-only migrations 1 and 2"
            ));
        }
        let content = std::str::from_utf8(&migration.content).map_err(|exc| {
            anyhow!(
                "migration {} is not valid UTF-8: {}",
                migration.filename,
                exc
            )
        })?;
        connection.execute_batch(content)?;
    }
    connection.execute_batch(H_TABLE_SQL)?;
    for migration in &migrations[..2] {
        let applied_at = format!("2026-01-0{}T00:00:00+00:00", migration.version);
        connection.execute(
            "INSERT INTO schema_migrations \
             (version, name, checksum, applied_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                migration.version,
                migration.name,
                migration.checksum,
                applied_at
            ],
        )?;
    }
    let mut task_columns: Vec<&str> = LEGACY_TASK_COLUMNS.to_vec();
    task_columns.push("priority");
    let columns_sql = task_columns.join(", ");
    let placeholders = vec!["?"; task_columns.len()].join(", ");
    let insert_sql = format!("INSERT INTO tasks ({columns_sql}) VALUES ({placeholders})");
    for row in seeded_rows() {
        connection.execute(&insert_sql, rusqlite::params_from_iter(row))?;
    }
    connection.execute(
        "INSERT INTO sandboxes \
         (name, cpu, mem, devices, cgroup_path, created_at, pids) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            "v2-sandbox",
            3_i64,
            "7",
            "[\"nvidia0\"]",
            "/sys/fs/cgroup/sbx_gate",
            1300.5_f64,
            "[\"123\",\"456\"]"
        ],
    )?;
    assert_history(&connection, migrations, 2)?;
    if !table_exists(&connection, "schema_migrations")? {
        return Err(anyhow!("v2 fixture did not create migration history"));
    }
    Ok(())
}

fn truncated_chars(value: &str, maximum: usize) -> &str {
    match value.char_indices().nth(maximum) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

fn tail_chars(value: &str, maximum: usize) -> &str {
    let count = value.chars().count();
    if count <= maximum {
        return value;
    }
    let start = value
        .char_indices()
        .nth(count - maximum)
        .map(|(index, _)| index)
        .unwrap_or(0);
    &value[start..]
}

fn sql_value_to_string(value: &SqlValue) -> String {
    match value {
        SqlValue::Null => "None".to_owned(),
        SqlValue::Integer(number) => number.to_string(),
        SqlValue::Real(number) => number.to_string(),
        SqlValue::Text(text) => text.clone(),
        SqlValue::Blob(blob) => String::from_utf8_lossy(blob).into_owned(),
    }
}

fn python_value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|item| item != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
    }
}

fn format_priority_map(map: &BTreeMap<String, i64>) -> String {
    let entries: Vec<String> = map
        .iter()
        .map(|(key, value)| format!("'{}': {}", key, value))
        .collect();
    format!("{{{}}}", entries.join(", "))
}

fn parse_status(process: &ProcessResult) -> Result<Map<String, Value>> {
    let text = process.stdout.trim();
    let parsed = match serde_json::from_str::<Value>(text) {
        Ok(value) => value,
        Err(_) => {
            let start = text.find('{');
            let end = text.rfind('}');
            match (start, end) {
                (Some(start), Some(end)) if end > start => {
                    let candidate = &text[start..=end];
                    serde_json::from_str::<Value>(candidate).map_err(|_| {
                        anyhow!(
                            "migration command printed invalid JSON status: {:?}",
                            truncated_chars(text, 1000)
                        )
                    })?
                }
                _ => {
                    return Err(anyhow!(
                        "migration command did not print a JSON status: {:?}",
                        truncated_chars(text, 1000)
                    ));
                }
            }
        }
    };
    match parsed {
        Value::Object(map) => Ok(map),
        other => Err(anyhow!("migration status is not an object: {}", other)),
    }
}

fn value_equals_latest(value: Option<&Value>, latest: i64) -> bool {
    match value {
        Some(Value::Number(number)) => {
            number.as_i64() == Some(latest) || number.as_f64() == Some(latest as f64)
        }
        _ => false,
    }
}

fn assert_current_status(status: &Map<String, Value>) -> Result<()> {
    let expected = [
        ("state", json!("current")),
        ("current", json!(9)),
        ("latest", json!(9)),
        ("pending", json!([])),
    ];
    for (key, wanted) in expected {
        let observed = status.get(key);
        let matches = if key == "current" || key == "latest" {
            value_equals_latest(observed, 9)
        } else {
            observed == Some(&wanted)
        };
        if !matches {
            let observed_text = match observed {
                Some(value) => value.to_string(),
                None => "None".to_owned(),
            };
            return Err(anyhow!(
                "migration status {}={}, expected {}: {}",
                key,
                observed_text,
                wanted,
                Value::Object(status.clone())
            ));
        }
    }
    Ok(())
}

fn filter_environment(stripped: &[&str]) -> BTreeMap<OsString, OsString> {
    std::env::vars_os()
        .filter(|(key, _)| {
            !stripped
                .iter()
                .any(|name| key.as_os_str() == OsStr::new(name))
        })
        .collect()
}

fn runtime_home(database: &Path) -> PathBuf {
    let parent = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join("runtime-home")
}

pub fn runtime_environment(config: &Path, database: &Path) -> Result<BTreeMap<OsString, OsString>> {
    let base = runtime_home(database);
    fs::create_dir_all(&base).map_err(|exc| {
        anyhow!(
            "cannot create runtime directory {}: {}",
            base.display(),
            exc
        )
    })?;
    let tmp = base.join("tmp");
    fs::create_dir_all(&tmp)
        .map_err(|exc| anyhow!("cannot create runtime directory {}: {}", tmp.display(), exc))?;
    let mut environment = filter_environment(&STRIPPED_ENV_VARS);
    environment.insert(
        OsString::from("XDG_DATA_HOME"),
        base.join("data").into_os_string(),
    );
    environment.insert(
        OsString::from("XDG_CONFIG_HOME"),
        base.join("config").into_os_string(),
    );
    environment.insert(
        OsString::from("XDG_STATE_HOME"),
        base.join("state").into_os_string(),
    );
    environment.insert(OsString::from("TMPDIR"), tmp.into_os_string());
    environment.insert(
        OsString::from("NEU_BOX_CONFIG"),
        config.as_os_str().to_os_string(),
    );
    environment.insert(
        OsString::from("NEU_BOX_DB_PATH"),
        database.as_os_str().to_os_string(),
    );
    environment.insert(OsString::from("PYTHONNOUSERSITE"), OsString::from("1"));
    environment.insert(
        OsString::from("PYTHONDONTWRITEBYTECODE"),
        OsString::from("1"),
    );
    Ok(environment)
}

fn configure_runtime_environment(
    command: &mut Command,
    config: &Path,
    database: &Path,
) -> Result<()> {
    let environment = runtime_environment(config, database)?;
    command.env_clear().envs(environment);
    Ok(())
}

fn spawn_reader<R>(mut stream: R) -> JoinHandle<io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        stream.read_to_end(&mut buffer)?;
        Ok(buffer)
    })
}

fn join_reader(handle: Option<JoinHandle<io::Result<Vec<u8>>>>) -> Result<Vec<u8>> {
    match handle {
        None => Ok(Vec::new()),
        Some(handle) => match handle.join() {
            Ok(result) => result.map_err(|exc| anyhow!("cannot read command output: {}", exc)),
            Err(_) => Err(anyhow!("command output reader panicked")),
        },
    }
}

fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(0))
}

fn argv_display(argv: &[OsString]) -> String {
    argv.iter()
        .map(|item| item.to_string_lossy().into_owned())
        .collect::<Vec<String>>()
        .join(" ")
}

fn run_process<F>(
    argv: &[OsString],
    configure: F,
    expect_success: bool,
    timeout: Duration,
) -> Result<ProcessResult>
where
    F: FnOnce(&mut Command) -> Result<()>,
{
    let program = argv
        .first()
        .ok_or_else(|| anyhow!("cannot run empty command"))?;
    let program_display = Path::new(program).display().to_string();
    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure(&mut command)?;
    let mut child = command
        .spawn()
        .map_err(|exc| anyhow!("cannot run {}: {}", program_display, exc))?;
    let stdout_handle = child.stdout.take().map(spawn_reader);
    let stderr_handle = child.stderr.take().map(spawn_reader);

    let wait_result = child.wait_timeout(timeout);
    let status = match wait_result {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = join_reader(stdout_handle);
            let _ = join_reader(stderr_handle);
            return Err(anyhow!(
                "cannot run {}: timed out after {} seconds",
                program_display,
                timeout.as_secs()
            ));
        }
        Err(exc) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = join_reader(stdout_handle);
            let _ = join_reader(stderr_handle);
            return Err(anyhow!("cannot run {}: {}", program_display, exc));
        }
    };
    let stdout_bytes = join_reader(stdout_handle)?;
    let stderr_bytes = join_reader(stderr_handle)?;
    let result = ProcessResult {
        returncode: status_code(status),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    };
    if expect_success && result.returncode != 0 {
        let combined = format!("{}{}", result.stdout, result.stderr);
        let trimmed = combined.trim();
        return Err(anyhow!(
            "command failed ({}): {}\n{}",
            result.returncode,
            argv_display(argv),
            tail_chars(trimmed, 4000)
        ));
    }
    Ok(result)
}

trait Runner {
    fn name(&self) -> &str;
    fn run_db(
        &self,
        config: &Path,
        database: &Path,
        action: &str,
        expect_success: bool,
    ) -> Result<ProcessResult>;
    fn close(&self) {}
}

struct DirectWorkerRunner {
    worker: PathBuf,
}

impl DirectWorkerRunner {
    fn new(worker: impl Into<PathBuf>) -> Self {
        Self {
            worker: worker.into(),
        }
    }
}

impl Runner for DirectWorkerRunner {
    fn name(&self) -> &str {
        "frozen-worker"
    }

    fn run_db(
        &self,
        config: &Path,
        database: &Path,
        action: &str,
        expect_success: bool,
    ) -> Result<ProcessResult> {
        let argv = vec![
            self.worker.as_os_str().to_os_string(),
            OsString::from("--config"),
            config.as_os_str().to_os_string(),
            OsString::from("__node_maintenance__"),
            OsString::from("db"),
            OsString::from(action),
        ];
        run_process(
            &argv,
            |command| configure_runtime_environment(command, config, database),
            expect_success,
            Duration::from_secs(180),
        )
    }
}

struct FrozenCliRunner {
    client: PathBuf,
    worker_bundle: PathBuf,
    unshare: Option<PathBuf>,
    root: Option<TempDir>,
}

fn resolve_path(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(_) => {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|current| current.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            }
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

fn find_in_path(name: &str, path_value: Option<&OsStr>) -> Option<PathBuf> {
    let path_value = path_value?;
    for directory in std::env::split_paths(path_value) {
        let candidate = directory.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

impl FrozenCliRunner {
    fn new(client: &Path, worker_bundle: &Path) -> Self {
        Self {
            client: resolve_path(client),
            worker_bundle: resolve_path(worker_bundle),
            unshare: None,
            root: None,
        }
    }

    fn enter(&mut self) -> Result<()> {
        let path_value = std::env::var_os("PATH");
        self.enter_with_path(path_value.as_deref())
    }

    fn enter_with_path(&mut self, path_value: Option<&OsStr>) -> Result<()> {
        let unshare = find_in_path("unshare", path_value).ok_or_else(|| {
            CliSmokeUnavailable::new(
                "packaged CLI smoke skipped: util-linux unshare is not available",
            )
        })?;
        let root = TempBuilder::new()
            .prefix("neubox-cli-root-")
            .tempdir()
            .map_err(|exc| anyhow!("cannot create CLI smoke root: {}", exc))?;
        let tree = root.path().join("neu-box");
        fs::create_dir_all(&tree)
            .map_err(|exc| anyhow!("cannot create CLI smoke tree {}: {}", tree.display(), exc))?;
        std::os::unix::fs::symlink(&self.worker_bundle, tree.join("neuboxd"))
            .map_err(|exc| anyhow!("cannot create CLI smoke worker bundle link: {}", exc))?;
        if let Some(lib_source) = self
            .worker_bundle
            .parent()
            .map(|parent| parent.join("lib"))
            .filter(|path| path.exists())
        {
            std::os::unix::fs::symlink(&lib_source, tree.join("lib"))
                .map_err(|exc| anyhow!("cannot create CLI smoke SQLite library link: {}", exc))?;
        }
        let probe_argv = vec![
            unshare.as_os_str().to_os_string(),
            OsString::from("--mount"),
            OsString::from("--map-root-user"),
            OsString::from("--propagation"),
            OsString::from("private"),
            OsString::from("sh"),
            OsString::from("-c"),
            OsString::from(
                "mount --bind \"$1\" /usr/libexec && test -d /usr/libexec/neu-box/neuboxd",
            ),
            OsString::from("_"),
            root.path().as_os_str().to_os_string(),
        ];
        let probe = run_process(
            &probe_argv,
            |command| {
                let environment = filter_environment(&["LD_LIBRARY_PATH", "LD_PRELOAD"]);
                command.env_clear().envs(environment);
                Ok(())
            },
            false,
            Duration::from_secs(30),
        )?;
        if probe.returncode != 0 {
            let detail_source = if !probe.stderr.is_empty() {
                probe.stderr.as_str()
            } else if !probe.stdout.is_empty() {
                probe.stdout.as_str()
            } else {
                ""
            };
            let detail = truncated_chars(detail_source.trim(), 500).to_owned();
            drop(root);
            self.root = None;
            self.unshare = None;
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(CliSmokeUnavailable::new(format!(
                "packaged CLI smoke skipped: unprivileged mount/user namespace is unavailable{suffix}"
            ))
            .into());
        }
        self.unshare = Some(unshare);
        self.root = Some(root);
        Ok(())
    }
}

impl Runner for FrozenCliRunner {
    fn name(&self) -> &str {
        "frozen-cli"
    }

    fn run_db(
        &self,
        config: &Path,
        database: &Path,
        action: &str,
        expect_success: bool,
    ) -> Result<ProcessResult> {
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| anyhow!("FrozenCliRunner must be used as a context manager"))?;
        let unshare = self
            .unshare
            .clone()
            .unwrap_or_else(|| PathBuf::from("unshare"));
        let script = "mount --bind \"$1\" /usr/libexec; shift; exec \"$@\"";
        let argv = vec![
            unshare.into_os_string(),
            OsString::from("--mount"),
            OsString::from("--map-root-user"),
            OsString::from("--propagation"),
            OsString::from("private"),
            OsString::from("sh"),
            OsString::from("-c"),
            OsString::from(script),
            OsString::from("_"),
            root.path().as_os_str().to_os_string(),
            self.client.as_os_str().to_os_string(),
            OsString::from("node"),
            OsString::from("--config"),
            config.as_os_str().to_os_string(),
            OsString::from("db"),
            OsString::from(action),
        ];
        run_process(
            &argv,
            |command| configure_runtime_environment(command, config, database),
            expect_success,
            Duration::from_secs(180),
        )
    }
}

fn new_fixture(base: &Path, name: &str) -> Result<(PathBuf, PathBuf)> {
    let root = base.join(name);
    fs::create_dir(&root).map_err(|exc| {
        anyhow!(
            "cannot create fixture directory {}: {}",
            root.display(),
            exc
        )
    })?;
    let config = root.join("worker.env");
    fs::write(
        &config,
        "# SQLite runtime gate; no service or host database.\n",
    )
    .map_err(|exc| anyhow!("cannot write fixture config {}: {}", config.display(), exc))?;
    let database = root.join("worker.db");
    Ok((config, database))
}

fn run_fresh<R: Runner + ?Sized>(
    runner: &R,
    base: &Path,
    migrations: &[Migration],
) -> Result<Value> {
    let (config, database) = new_fixture(base, "fresh")?;
    let process = runner.run_db(&config, &database, "migrate", true)?;
    let status = parse_status(&process)?;
    assert_current_status(&status)?;
    let connection = connect(&database)?;
    assert_schema9(&connection, migrations)?;
    let history = history(&connection)?;
    drop(connection);
    let versions: Vec<i64> = history.iter().map(|row| row.version).collect();
    Ok(json!({
        "schema": 9,
        "history_versions": versions,
    }))
}

fn run_v2_upgrade<R: Runner + ?Sized>(
    runner: &R,
    base: &Path,
    migrations: &[Migration],
) -> Result<Value> {
    let (config, database) = new_fixture(base, "v2-upgrade")?;
    seed_v2_database(&database, migrations)?;
    let (before_tasks, before_sandboxes, before_priorities) = {
        let connection = connect(&database)?;
        let tasks = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)?;
        let sandboxes = legacy_snapshot(&connection, "sandboxes", LEGACY_SANDBOX_COLUMNS)?;
        let priorities = priorities(&connection)?;
        assert_history(&connection, migrations, 2)?;
        (tasks, sandboxes, priorities)
    };
    let expected_before: BTreeMap<String, i64> = [
        ("v2-priority-zero", 0),
        ("v2-priority-one", 1),
        ("v2-priority-five", 5),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    if before_priorities != expected_before {
        return Err(anyhow!(
            "v2 fixture priorities are wrong: {}",
            format_priority_map(&before_priorities)
        ));
    }

    let process = runner.run_db(&config, &database, "migrate", true)?;
    assert_current_status(&parse_status(&process)?)?;

    let (after_tasks, after_sandboxes, after_priorities, history_after_first) = {
        let connection = connect(&database)?;
        assert_schema9(&connection, migrations)?;
        let tasks = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)?;
        let sandboxes = legacy_snapshot(&connection, "sandboxes", LEGACY_SANDBOX_COLUMNS)?;
        let priorities = priorities(&connection)?;
        let history = history(&connection)?;
        (tasks, sandboxes, priorities, history)
    };
    if after_tasks != before_tasks {
        return Err(anyhow!(
            "v2 task identities or legacy fields changed during upgrade"
        ));
    }
    if after_sandboxes != before_sandboxes {
        return Err(anyhow!("v2 sandbox legacy fields changed during upgrade"));
    }
    let expected_after: BTreeMap<String, i64> = [
        ("v2-priority-zero", 0),
        ("v2-priority-one", 1),
        ("v2-priority-five", 1),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    if after_priorities != expected_after {
        return Err(anyhow!(
            "v2 priority clamp is wrong: {}, expected {}",
            format_priority_map(&after_priorities),
            format_priority_map(&expected_after)
        ));
    }

    // Idempotent rerun: no new history rows, no data rewrite.
    let process = runner.run_db(&config, &database, "migrate", true)?;
    assert_current_status(&parse_status(&process)?)?;
    let (history_after_second, tasks_after_second, priorities_after_second) = {
        let connection = connect(&database)?;
        assert_schema9(&connection, migrations)?;
        let history = history(&connection)?;
        let tasks = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)?;
        let priorities = priorities(&connection)?;
        (history, tasks, priorities)
    };
    if history_after_second != history_after_first {
        return Err(anyhow!(
            "re-running migrations changed the migration history"
        ));
    }
    if tasks_after_second != before_tasks {
        return Err(anyhow!("re-running migrations changed task data"));
    }
    if priorities_after_second != expected_after {
        return Err(anyhow!("re-running migrations changed clamped priorities"));
    }

    Ok(json!({
        "schema": 9,
        "priorities": &after_priorities,
        "idempotent": true,
        "preserved_tasks": after_tasks.len(),
        "preserved_sandboxes": after_sandboxes.len(),
    }))
}

fn run_failed_migration_retry<R: Runner + ?Sized>(
    runner: &R,
    base: &Path,
    migrations: &[Migration],
) -> Result<Value> {
    let (config, database) = new_fixture(base, "failed-retry")?;
    seed_v2_database(&database, migrations)?;
    let (before_tasks, before_sandboxes, before_history) = {
        let connection = connect(&database)?;
        let tasks = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)?;
        let sandboxes = legacy_snapshot(&connection, "sandboxes", LEGACY_SANDBOX_COLUMNS)?;
        let history = history(&connection)?;
        connection
            .execute_batch("CREATE VIEW gate_block_priority AS SELECT priority FROM tasks")?;
        (tasks, sandboxes, history)
    };

    let failed = runner.run_db(&config, &database, "migrate", false)?;
    if failed.returncode == 0 {
        return Err(anyhow!(
            "migration unexpectedly succeeded even though a view depended on tasks.priority"
        ));
    }
    let failure_output = format!("{}{}", failed.stdout, failed.stderr)
        .trim()
        .to_owned();

    // This is the shape an old/failed 0003 attempt leaves behind after its
    // transaction rolls back: still v2, no staging table, original index intact.
    {
        let connection = connect(&database)?;
        assert_history(&connection, migrations, 2)?;
        if history(&connection)? != before_history {
            return Err(anyhow!("failed migration changed migration history"));
        }
        if table_exists(&connection, "_tasks_priority_staging")? {
            return Err(anyhow!("failed migration left a partial staging table"));
        }
        if !indexes(&connection)?.contains("idx_tasks_priority") {
            return Err(anyhow!("failed migration lost idx_tasks_priority"));
        }
        if legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)? != before_tasks {
            return Err(anyhow!("failed migration changed v2 task data"));
        }
        if legacy_snapshot(&connection, "sandboxes", LEGACY_SANDBOX_COLUMNS)? != before_sandboxes {
            return Err(anyhow!("failed migration changed v2 sandbox data"));
        }
        let expected_v2: BTreeMap<String, i64> = [
            ("v2-priority-zero", 0),
            ("v2-priority-one", 1),
            ("v2-priority-five", 5),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        if priorities(&connection)? != expected_v2 {
            return Err(anyhow!("failed migration changed v2 priorities"));
        }
        connection.execute_batch("DROP VIEW gate_block_priority")?;
    }

    let process = runner.run_db(&config, &database, "migrate", true)?;
    assert_current_status(&parse_status(&process)?)?;
    let (after_tasks, after_sandboxes, after_priorities) = {
        let connection = connect(&database)?;
        assert_schema9(&connection, migrations)?;
        let tasks = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS)?;
        let sandboxes = legacy_snapshot(&connection, "sandboxes", LEGACY_SANDBOX_COLUMNS)?;
        let priorities = priorities(&connection)?;
        (tasks, sandboxes, priorities)
    };
    if after_tasks != before_tasks {
        return Err(anyhow!("retry after a failed migration changed task data"));
    }
    if after_sandboxes != before_sandboxes {
        return Err(anyhow!(
            "retry after a failed migration changed sandbox data"
        ));
    }
    let expected_after: BTreeMap<String, i64> = [
        ("v2-priority-zero", 0),
        ("v2-priority-one", 1),
        ("v2-priority-five", 1),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    if after_priorities != expected_after {
        return Err(anyhow!(
            "retry after a failed migration clamped wrong: {}",
            format_priority_map(&after_priorities)
        ));
    }

    Ok(json!({
        "schema": 9,
        "failed_attempt_returncode": failed.returncode,
        "failed_attempt_output": tail_chars(&failure_output, 1000),
        "rolled_back_v2": true,
        "retry_recovered": true,
    }))
}

fn run_migration_scenarios<R: Runner + ?Sized>(
    runner: &R,
    migrations: &[Migration],
) -> Result<Value> {
    let base = TempBuilder::new()
        .prefix("neubox-sqlite-gate-")
        .tempdir()
        .map_err(|exc| anyhow!("cannot create migration scenario directory: {}", exc))?;
    let result = (|| -> Result<Value> {
        let fresh = run_fresh(runner, base.path(), migrations)?;
        let v2_upgrade = run_v2_upgrade(runner, base.path(), migrations)?;
        let failed_retry = run_failed_migration_retry(runner, base.path(), migrations)?;
        Ok(json!({
            "runtime": runner.name(),
            "fresh": fresh,
            "v2_upgrade": v2_upgrade,
            "failed_retry": failed_retry,
        }))
    })();
    runner.close();
    result
}

fn check_frozen_self_check_with_migrations(
    worker_bundle: &Path,
    expected_version: &str,
    migrations: &[Migration],
) -> Result<Value> {
    let entry = worker_bundle.join("neuboxd");
    if !entry.is_file() {
        return Err(anyhow!(
            "packaged Worker entry point is missing: {}",
            entry.display()
        ));
    }
    let argv = vec![
        entry.as_os_str().to_os_string(),
        OsString::from("__node_maintenance__"),
        OsString::from("self-check"),
        OsString::from("--json"),
    ];
    let process = run_process(
        &argv,
        |command| {
            let environment = filter_environment(&STRIPPED_ENV_VARS);
            command.env_clear().envs(environment);
            Ok(())
        },
        true,
        Duration::from_secs(180),
    )?;
    let payload: Value = serde_json::from_str(&process.stdout).map_err(|_| {
        anyhow!(
            "packaged Worker self-check did not return JSON: {:?}",
            truncated_chars(&process.stdout, 1000)
        )
    })?;
    if payload.get("role") != Some(&json!("worker")) {
        return Err(anyhow!(
            "packaged Worker self-check role is not worker: {}",
            payload
        ));
    }
    if payload.get("maintenance_mode") != Some(&json!("embedded")) {
        return Err(anyhow!(
            "packaged Worker self-check maintenance mode is wrong: {}",
            payload
        ));
    }
    let latest = migrations
        .last()
        .map(|item| item.version)
        .ok_or_else(|| anyhow!("migration inventory is empty"))?;
    if !value_equals_latest(payload.get("schema_version"), latest) {
        let observed = match payload.get("schema_version") {
            Some(value) => python_value_to_string(value),
            None => "None".to_owned(),
        };
        return Err(anyhow!(
            "packaged Worker self-check schema_version={}, expected {}",
            observed,
            latest
        ));
    }
    let observed_sqlite = match payload.get("sqlite_version") {
        Some(value) if python_truthy(value) => python_value_to_string(value),
        _ => String::new(),
    };
    if observed_sqlite != expected_version {
        let observed = if observed_sqlite.is_empty() {
            "<missing>"
        } else {
            observed_sqlite.as_str()
        };
        return Err(anyhow!(
            "packaged Worker loads SQLite {}, expected {}; the package would either use the system SQLite or ship the wrong private copy",
            observed,
            expected_version
        ));
    }
    Ok(payload)
}

pub fn check_frozen_self_check(worker_bundle: &Path, expected_version: &str) -> Result<Value> {
    let expected = if expected_version.is_empty() {
        expected_sqlite_version(&default_lock_path())?
    } else {
        expected_version.to_owned()
    };
    let migrations = load_migrations(&default_migrations_dir())?;
    check_frozen_self_check_with_migrations(worker_bundle, &expected, &migrations)
}

fn verify_worker_runtime_with_migrations(
    bundle: &Path,
    expected_version: &str,
    migrations: &[Migration],
) -> Result<Value> {
    let expected = if expected_version.is_empty() {
        expected_sqlite_version(&default_lock_path())?
    } else {
        expected_version.to_owned()
    };
    let payload = check_frozen_self_check_with_migrations(bundle, &expected, migrations)?;
    let runner = DirectWorkerRunner::new(bundle.join("neuboxd"));
    let mut report = run_migration_scenarios(&runner, migrations)?;
    let object = report
        .as_object_mut()
        .ok_or_else(|| anyhow!("migration report is not an object"))?;
    object.insert(
        "sqlite_version".to_owned(),
        payload
            .get("sqlite_version")
            .cloned()
            .unwrap_or(Value::Null),
    );
    object.insert(
        "self_check_schema_version".to_owned(),
        payload
            .get("schema_version")
            .cloned()
            .unwrap_or(Value::Null),
    );
    Ok(report)
}

pub fn verify_worker_runtime(
    bundle: &std::path::Path,
    expected_version: &str,
) -> anyhow::Result<serde_json::Value> {
    let expected = if expected_version.is_empty() {
        expected_sqlite_version(&default_lock_path())?
    } else {
        expected_version.to_owned()
    };
    let migrations = load_migrations(&default_migrations_dir())?;
    verify_worker_runtime_with_migrations(bundle, &expected, &migrations)
}

fn verify_cli_runtime_with_migrations(
    client: &Path,
    worker_bundle: &Path,
    expected_version: &str,
    migrations: &[Migration],
) -> Result<Value> {
    let expected = if expected_version.is_empty() {
        expected_sqlite_version(&default_lock_path())?
    } else {
        expected_version.to_owned()
    };
    let payload = check_frozen_self_check_with_migrations(worker_bundle, &expected, migrations)?;
    if !client.is_file() {
        return Err(anyhow!(
            "packaged Rust client is missing: {}",
            client.display()
        ));
    }
    let result = (|| -> Result<Value> {
        let mut runner = FrozenCliRunner::new(client, worker_bundle);
        runner.enter()?;
        run_migration_scenarios(&runner, migrations)
    })();
    let mut report = result?;
    let object = report
        .as_object_mut()
        .ok_or_else(|| anyhow!("migration report is not an object"))?;
    object.insert(
        "sqlite_version".to_owned(),
        payload
            .get("sqlite_version")
            .cloned()
            .unwrap_or(Value::Null),
    );
    Ok(report)
}

pub fn verify_cli_runtime(
    client: &Path,
    worker_bundle: &Path,
    expected_version: &str,
) -> Result<Value> {
    let expected = if expected_version.is_empty() {
        expected_sqlite_version(&default_lock_path())?
    } else {
        expected_version.to_owned()
    };
    let migrations = load_migrations(&default_migrations_dir())?;
    verify_cli_runtime_with_migrations(client, worker_bundle, &expected, &migrations)
}

struct ParsedArgs {
    worker_bundle: PathBuf,
    client: PathBuf,
    lock: PathBuf,
    expected_sqlite_version: Option<String>,
    migrations_dir: PathBuf,
    cli_smoke: bool,
}

enum ParseResult {
    Run(ParsedArgs),
    Help,
    Error(String),
}

fn usage() -> &'static str {
    "usage: neubox-sqlite-gate [-h] [--worker-bundle WORKER_BUNDLE]\n\
     \x20                          [--client CLIENT] [--lock LOCK]\n\
     \x20                          [--expected-sqlite-version EXPECTED_SQLITE_VERSION]\n\
     \x20                          [--migrations-dir MIGRATIONS_DIR] [--cli-smoke]\n"
}

fn help_text() -> String {
    format!(
        "Hard runtime gates for the SQLite bundled into the packaged Worker.\n\noptions:\n\
         \x20 -h, --help            show this help message and exit\n\
         \x20 --worker-bundle WORKER_BUNDLE\n\
         \x20                       packaged Rust worker directory (default: {})\n\
         \x20 --client CLIENT      packaged Rust client used by --cli-smoke (default: {})\n\
         \x20 --lock LOCK          material lock providing the expected SQLite version (default: {})\n\
         \x20 --expected-sqlite-version EXPECTED_SQLITE_VERSION\n\
         \x20                       expected SQLite version (default: lock sqlite.version)\n\
         \x20 --migrations-dir MIGRATIONS_DIR\n\
         \x20                       first-party migration directory (default: {})\n\
         \x20 --cli-smoke          also drive fresh/v2 migration through the packaged Rust client in a private mount+user namespace\n",
        default_worker_bundle().display(),
        default_client().display(),
        default_lock_path().display(),
        default_migrations_dir().display(),
    )
}

fn parse_option_value(
    args: &[OsString],
    index: &mut usize,
    inline: Option<String>,
    option: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    *index += 1;
    match args.get(*index) {
        Some(value) => value
            .to_str()
            .map(|text| text.to_owned())
            .ok_or_else(|| format!("argument {option}: invalid UTF-8 value")),
        None => Err(format!("argument {option}: expected one argument")),
    }
}

fn parse_args<I>(args: I) -> ParseResult
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let mut worker_bundle = default_worker_bundle();
    let mut client = default_client();
    let mut lock = default_lock_path();
    let mut expected_sqlite_version = None;
    let mut migrations_dir = default_migrations_dir();
    let mut cli_smoke = false;
    let mut index = 0_usize;

    while index < args.len() {
        let argument = match args[index].to_str() {
            Some(text) => text,
            None => {
                return ParseResult::Error(format!(
                    "unrecognized arguments: {}",
                    args[index].to_string_lossy()
                ));
            }
        };
        if argument == "-h" || argument == "--help" {
            return ParseResult::Help;
        }
        if argument == "--cli-smoke" {
            cli_smoke = true;
            index += 1;
            continue;
        }
        if !argument.starts_with("--") {
            return ParseResult::Error(format!("unrecognized arguments: {argument}"));
        }
        let (name, inline) = match argument.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (argument, None),
        };
        let value = match name {
            "--worker-bundle"
            | "--client"
            | "--lock"
            | "--expected-sqlite-version"
            | "--migrations-dir" => match parse_option_value(&args, &mut index, inline, name) {
                Ok(value) => value,
                Err(message) => return ParseResult::Error(message),
            },
            _ => {
                return ParseResult::Error(format!("unrecognized arguments: {argument}"));
            }
        };
        match name {
            "--worker-bundle" => worker_bundle = PathBuf::from(value),
            "--client" => client = PathBuf::from(value),
            "--lock" => lock = PathBuf::from(value),
            "--expected-sqlite-version" => {
                expected_sqlite_version = Some(value);
            }
            "--migrations-dir" => migrations_dir = PathBuf::from(value),
            _ => {}
        }
        index += 1;
    }

    ParseResult::Run(ParsedArgs {
        worker_bundle,
        client,
        lock,
        expected_sqlite_version,
        migrations_dir,
        cli_smoke,
    })
}

fn execute_cli(args: ParsedArgs) -> Result<Value> {
    let expected = match args.expected_sqlite_version {
        Some(value) if !value.is_empty() => value,
        _ => expected_sqlite_version(&args.lock)?,
    };
    let migrations = load_migrations(&args.migrations_dir)?;
    let mut report =
        verify_worker_runtime_with_migrations(&args.worker_bundle, &expected, &migrations)?;
    if args.cli_smoke {
        match verify_cli_runtime_with_migrations(
            &args.client,
            &args.worker_bundle,
            &expected,
            &migrations,
        ) {
            Ok(cli) => {
                if let Some(object) = report.as_object_mut() {
                    object.insert("cli".to_owned(), cli);
                }
            }
            Err(error) => {
                if let Some(unavailable) = error.downcast_ref::<CliSmokeUnavailable>() {
                    let reason = unavailable.to_string();
                    eprintln!("warning: {reason}");
                    if let Some(object) = report.as_object_mut() {
                        object.insert(
                            "cli".to_owned(),
                            json!({
                                "skipped": true,
                                "reason": reason,
                            }),
                        );
                    }
                } else {
                    return Err(error);
                }
            }
        }
    }
    Ok(report)
}

pub fn cli_main<I>(args: I) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    let parsed = match parse_args(args) {
        ParseResult::Run(parsed) => parsed,
        ParseResult::Help => {
            print!("{}", help_text());
            return 0;
        }
        ParseResult::Error(message) => {
            eprint!("{}", usage());
            eprintln!("neubox-sqlite-gate: error: {message}");
            return 2;
        }
    };
    match execute_cli(parsed) {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(error) => {
                eprintln!("error: cannot encode report JSON: {error}");
                2
            }
        },
        Err(error) => {
            eprintln!("error: {error}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::types::Value as SqlValue;
    use std::os::unix::fs::PermissionsExt;

    struct FixtureRunner;

    impl FixtureRunner {
        fn apply_migrations(
            &self,
            database: &Path,
            migrations: &[Migration],
        ) -> Result<ProcessResult> {
            let connection = connect(database)?;
            connection.execute_batch(
                "CREATE TABLE IF NOT EXISTS schema_migrations (\
                 version INTEGER PRIMARY KEY, \
                 name TEXT NOT NULL, \
                 checksum TEXT NOT NULL, \
                 applied_at TEXT NOT NULL)",
            )?;
            let applied: BTreeSet<i64> = history(&connection)?
                .into_iter()
                .map(|row| row.version)
                .collect();
            for migration in migrations {
                if applied.contains(&migration.version) {
                    continue;
                }
                let content = std::str::from_utf8(&migration.content)?;
                connection.execute_batch("BEGIN IMMEDIATE")?;
                let result = (|| -> Result<()> {
                    connection.execute_batch(content)?;
                    connection.execute(
                        "INSERT INTO schema_migrations \
                         (version, name, checksum, applied_at) \
                         VALUES (?1, ?2, ?3, ?4)",
                        rusqlite::params![
                            migration.version,
                            migration.name,
                            migration.checksum,
                            format!("2026-02-01T00:00:0{}+00:00", migration.version)
                        ],
                    )?;
                    Ok(())
                })();
                match result {
                    Ok(()) => connection.execute_batch("COMMIT")?,
                    Err(error) => {
                        let _ = connection.execute_batch("ROLLBACK");
                        return Ok(ProcessResult {
                            returncode: 1,
                            stdout: String::new(),
                            stderr: format!("migration {} failed: {}", migration.version, error),
                        });
                    }
                }
            }
            let status = json!({
                "state": "current",
                "current": 9,
                "latest": 9,
                "pending": [],
            });
            Ok(ProcessResult {
                returncode: 0,
                stdout: serde_json::to_string(&status)?,
                stderr: String::new(),
            })
        }
    }

    impl Runner for FixtureRunner {
        fn name(&self) -> &str {
            "fixture"
        }

        fn run_db(
            &self,
            _config: &Path,
            database: &Path,
            action: &str,
            _expect_success: bool,
        ) -> Result<ProcessResult> {
            if action != "migrate" {
                return Err(anyhow!("unsupported action {}", action));
            }
            let migrations = load_migrations(&default_migrations_dir())?;
            self.apply_migrations(database, &migrations)
        }
    }

    fn write_worker_script(bundle: &Path, body: &str) -> Result<()> {
        fs::create_dir_all(bundle)?;
        let entry = bundle.join("neuboxd");
        fs::write(&entry, body)?;
        let mut permissions = fs::metadata(&entry)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&entry, permissions)?;
        Ok(())
    }

    #[test]
    fn expected_sqlite_version_comes_from_the_current_lock() {
        let lock_path = default_lock_path();
        let text = fs::read_to_string(&lock_path).unwrap();
        let lock: Value = serde_json::from_str(&text).unwrap();
        let expected = lock["sqlite"]["version"].as_str().unwrap();
        assert_eq!(expected_sqlite_version(&lock_path).unwrap(), expected);
        assert_eq!(expected, "3.55.0");
    }

    #[test]
    fn seed_v2_has_exact_boundary_history_and_priorities() {
        let migrations = load_migrations(&default_migrations_dir()).unwrap();
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let database = temp.path().join("v2.db");
        seed_v2_database(&database, &migrations).unwrap();
        let connection = Connection::open(&database).unwrap();
        let rows = history(&connection).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.version).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(rows[0].name, "initial");
        assert_eq!(rows[1].name, "add_task_priority");
        assert_eq!(rows[0].checksum, migrations[0].checksum);
        assert_eq!(rows[1].checksum, migrations[1].checksum);
        let observed_priorities = priorities(&connection).unwrap();
        assert_eq!(
            observed_priorities,
            BTreeMap::from([
                ("v2-priority-zero".to_owned(), 0),
                ("v2-priority-one".to_owned(), 1),
                ("v2-priority-five".to_owned(), 5),
            ])
        );
        assert!(!table_exists(&connection, "_tasks_priority_staging").unwrap());
    }

    #[test]
    fn runtime_environment_preserves_home() {
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let config = temp.path().join("worker.env");
        fs::write(&config, "# gate\n").unwrap();
        let database = temp.path().join("worker.db");
        let environment = runtime_environment(&config, &database).unwrap();
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(environment.get(&OsString::from("HOME")), Some(&home));
        }
        assert_eq!(
            environment.get(&OsString::from("NEU_BOX_CONFIG")),
            Some(&config.as_os_str().to_os_string())
        );
        assert_eq!(
            environment.get(&OsString::from("NEU_BOX_DB_PATH")),
            Some(&database.as_os_str().to_os_string())
        );
    }

    #[test]
    fn cli_smoke_skips_when_unprivileged_namespace_is_unavailable() {
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let bundle = temp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let client = temp.path().join("neubox");
        fs::write(&client, "#!/bin/sh\n").unwrap();
        let mut permissions = fs::metadata(&client).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&client, permissions).unwrap();
        let empty_path = temp.path().join("empty-path");
        fs::create_dir_all(&empty_path).unwrap();
        let mut runner = FrozenCliRunner::new(&client, &bundle);
        let error = runner
            .enter_with_path(Some(empty_path.as_os_str()))
            .expect_err("CLI smoke must be unavailable with an empty PATH");
        let unavailable = error
            .downcast_ref::<CliSmokeUnavailable>()
            .expect("expected CliSmokeUnavailable");
        assert!(
            unavailable
                .to_string()
                .contains("util-linux unshare is not available")
        );
    }

    #[test]
    fn self_check_rejects_wrong_sqlite_version() {
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let bundle = temp.path().join("neuboxd");
        write_worker_script(
            &bundle,
            "#!/bin/sh\n\
             printf '%s\\n' '{\"role\":\"worker\",\"maintenance_mode\":\"embedded\",\"schema_version\":9,\"sqlite_version\":\"3.34.1\"}'\n",
        )
        .unwrap();
        let error = check_frozen_self_check(&bundle, "3.55.0")
            .expect_err("wrong SQLite version must be rejected")
            .to_string();
        assert!(error.contains("3.34.1"), "{error}");
        assert!(error.contains("expected 3.55.0"), "{error}");
    }

    #[test]
    fn self_check_accepts_matching_mock_worker() {
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let bundle = temp.path().join("neuboxd");
        write_worker_script(
            &bundle,
            "#!/bin/sh\n\
             printf '%s\\n' '{\"role\":\"worker\",\"maintenance_mode\":\"embedded\",\"schema_version\":9,\"sqlite_version\":\"3.55.0\"}'\n",
        )
        .unwrap();
        let payload = check_frozen_self_check(&bundle, "3.55.0").unwrap();
        assert_eq!(payload["sqlite_version"], "3.55.0");
        assert_eq!(payload["schema_version"], 9);
    }

    #[test]
    fn migration_scenarios_cover_fresh_v2_idempotence_and_retry() {
        let migrations = load_migrations(&default_migrations_dir()).unwrap();
        let report = run_migration_scenarios(&FixtureRunner, &migrations).unwrap();
        assert_eq!(report["runtime"], "fixture");
        assert_eq!(report["fresh"]["schema"], 9);
        assert_eq!(
            report["fresh"]["history_versions"],
            json!([1, 2, 3, 4, 5, 6, 7, 8, 9])
        );
        assert_eq!(report["v2_upgrade"]["schema"], 9);
        assert_eq!(report["v2_upgrade"]["idempotent"], true);
        assert_eq!(
            report["v2_upgrade"]["priorities"],
            json!({
                "v2-priority-zero": 0,
                "v2-priority-one": 1,
                "v2-priority-five": 1,
            })
        );
        assert_eq!(report["v2_upgrade"]["preserved_tasks"], 3);
        assert_eq!(report["v2_upgrade"]["preserved_sandboxes"], 1);
        assert_eq!(report["failed_retry"]["schema"], 9);
        assert_eq!(report["failed_retry"]["rolled_back_v2"], true);
        assert_eq!(report["failed_retry"]["retry_recovered"], true);
        assert_ne!(report["failed_retry"]["failed_attempt_returncode"], 0);
    }

    #[test]
    fn fixture_v2_snapshot_preserves_legacy_types() {
        let migrations = load_migrations(&default_migrations_dir()).unwrap();
        let temp = TempBuilder::new()
            .prefix("neubox-gate-test-")
            .tempdir()
            .unwrap();
        let database = temp.path().join("v2.db");
        seed_v2_database(&database, &migrations).unwrap();
        let connection = connect(&database).unwrap();
        let snapshot = legacy_snapshot(&connection, "tasks", LEGACY_TASK_COLUMNS).unwrap();
        let zero = &snapshot["v2-priority-zero"];
        assert_eq!(zero["stdout"], SqlValue::Text("zero stdout".to_owned()));
        assert_eq!(zero["created_at"], SqlValue::Real(1000.5));
        assert_eq!(zero["device_num"], SqlValue::Integer(1));
    }
}

use crate::docker_config::{activate_docker_config, prepare_docker_config};
use crate::migrations::{
    backup_database, check_database_status, discover_migrations, migrate_database,
    restore_database, schema_status,
};
use crate::runtime_config::{assignment, comment, encode_value, render, split_lines_keepends};
use crate::worker_config::migrate_config;
use crate::{load_worker_env, maintenance, pause_marker};
use rusqlite::{Connection, params};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self { saved: Vec::new() }
    }

    fn record(&mut self, key: &str) {
        if !self.saved.iter().any(|(name, _)| name == key) {
            self.saved.push((key.to_string(), env::var_os(key)));
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        self.record(key);
        unsafe {
            env::set_var(key, value);
        }
    }

    fn remove(&mut self, key: &str) {
        self.record(key);
        unsafe {
            env::remove_var(key);
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, old) in &self.saved {
            unsafe {
                match old {
                    Some(value) => env::set_var(key, value),
                    None => env::remove_var(key),
                }
            }
        }
    }
}

type TaskSnapshot = Vec<(String, String, String, String, Option<String>, Option<f64>)>;

const HISTORY_TABLE_SQL: &str = "\nCREATE TABLE schema_migrations (\n    version     INTEGER PRIMARY KEY,\n    name        TEXT NOT NULL,\n    checksum    TEXT NOT NULL,\n    applied_at  TEXT NOT NULL\n)\n";

fn write_executable(path: &Path, content: &str) {
    let mut file = fs::File::create(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
    drop(file);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn seed_v2_database(database: &Path) {
    let migrations = discover_migrations().unwrap();
    let conn = Connection::open(database).unwrap();
    for migration in &migrations[..2] {
        let sql = std::str::from_utf8(migration.content).unwrap();
        conn.execute_batch(sql).unwrap();
    }
    conn.execute_batch(HISTORY_TABLE_SQL).unwrap();
    for migration in &migrations[..2] {
        conn.execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?, ?, ?, ?)",
            params![
                migration.version,
                migration.name,
                migration.checksum(),
                format!("2026-01-0{}T00:00:00+00:00", migration.version)
            ],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command, status, position, cpu, mem, devices, stdout, stderr, returncode, timed_out, error, created_at, started_at, finished_at, device_num, device_ids, est_time, target_spec, priority) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            "v2-priority-zero", "gate-user", "echo zero", "completed", 0, 0, "0",
            "[\"nvidia0\"]", "zero stdout", Option::<String>::None, 0, 0,
            Option::<String>::None, 1000.5, 1001.5, 1002.5, 1, "[\"nvidia0\"]", 3,
            "{\"type\":\"host\",\"workdir\":\"/tmp/gate-zero\"}", 0
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command, status, position, cpu, mem, devices, stdout, stderr, returncode, timed_out, error, created_at, started_at, finished_at, device_num, device_ids, est_time, target_spec, priority) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            "v2-priority-one", "gate-user", "printf one", "failed", 1, 1, "1",
            "[\"nvidia1\"]", "one stdout", "one stderr", 7, 1, "expected failure",
            1100.25, 1101.25, 1102.25, 1, "[\"nvidia1\"]", 4, "{\"type\":\"docker\",\"image\":\"gate:one\"}", 1
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command, status, position, cpu, mem, devices, stdout, stderr, returncode, timed_out, error, created_at, started_at, finished_at, device_num, device_ids, est_time, target_spec, priority) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            "v2-priority-five", "other-user", "echo five", "queued", 2, 2, "2",
            "[\"nvidia2\",\"nvidia3\"]", Option::<String>::None, Option::<String>::None,
            Option::<i64>::None, 0, Option::<String>::None, 1200.75, Option::<f64>::None,
            Option::<f64>::None, 2, "[\"nvidia2\",\"nvidia3\"]", 5, "{\"type\":\"host\"}", 5
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO sandboxes (name, cpu, mem, devices, cgroup_path, created_at, pids) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["v2-sandbox", 3, "7", "[\"nvidia0\"]", "/sys/fs/cgroup/sbx_gate", 1300.5, "[\"123\",\"456\"]"],
    )
    .unwrap();
}

fn history_versions(conn: &Connection) -> Vec<i64> {
    let mut stmt = conn
        .prepare("SELECT version FROM schema_migrations ORDER BY version")
        .unwrap();
    let rows = stmt.query_map([], |row| row.get::<_, i64>(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

#[test]
fn fresh_migration_reaches_schema_9_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("worker.db");
    assert_eq!(schema_status(&database).unwrap().state, "missing");
    let status = migrate_database(&database).unwrap();
    assert_eq!(status.state, "current");
    assert_eq!(status.current, 9);
    assert_eq!(status.latest, 9);
    assert!(status.pending.is_empty());
    let migrations = discover_migrations().unwrap();
    let conn = Connection::open(&database).unwrap();
    assert_eq!(history_versions(&conn), (1..=9).collect::<Vec<_>>());
    let rows: Vec<(i64, String, String, String)> = conn
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (row, migration) in rows.iter().zip(migrations.iter()) {
        assert_eq!(row.0, migration.version as i64);
        assert_eq!(row.1, migration.name);
        assert_eq!(row.2, migration.checksum());
        assert!(!row.3.is_empty());
    }
    drop(conn);
    check_database_status(&database).unwrap();

    let before: Vec<(i64, String, String, String)> = Connection::open(&database)
        .unwrap()
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let rerun = migrate_database(&database).unwrap();
    assert_eq!(rerun.state, "current");
    let after: Vec<(i64, String, String, String)> = Connection::open(&database)
        .unwrap()
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(before, after);

    let conn = Connection::open(&database).unwrap();
    let failed = conn.execute(
        "INSERT INTO tasks (task_id, user_id, command, priority) VALUES ('bad', 'u', 'true', 2)",
        [],
    );
    assert!(failed.is_err());
}

#[test]
fn v2_upgrade_clamps_priority_and_preserves_legacy_fields() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("worker.db");
    seed_v2_database(&database);
    let v2_status = schema_status(&database).unwrap();
    assert_eq!(v2_status.state, "pending");
    assert_eq!(v2_status.current, 2);
    assert_eq!(v2_status.pending, vec![3, 4, 5, 6, 7, 8, 9]);

    let conn = Connection::open(&database).unwrap();
    let before_tasks: TaskSnapshot = conn
        .prepare("SELECT task_id, user_id, command, status, stderr, finished_at FROM tasks ORDER BY task_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    drop(conn);

    let status = migrate_database(&database).unwrap();
    assert_eq!(status.state, "current");
    assert_eq!(status.current, 9);
    let conn = Connection::open(&database).unwrap();
    let priorities: Vec<(String, i64)> = conn
        .prepare("SELECT task_id, priority FROM tasks ORDER BY task_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        priorities,
        vec![
            ("v2-priority-five".to_string(), 1),
            ("v2-priority-one".to_string(), 1),
            ("v2-priority-zero".to_string(), 0),
        ]
    );
    let after_tasks: TaskSnapshot = conn
        .prepare("SELECT task_id, user_id, command, status, stderr, finished_at FROM tasks ORDER BY task_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(before_tasks, after_tasks);
    let sandbox: (String, String, String) = conn
        .query_row(
            "SELECT cgroup_path, pids, state FROM sandboxes WHERE name='v2-sandbox'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        sandbox,
        (
            "/sys/fs/cgroup/sbx_gate".to_string(),
            "[\"123\",\"456\"]".to_string(),
            "ACTIVE".to_string()
        )
    );
    drop(conn);

    let history_before: Vec<(i64, String, String, String)> = Connection::open(&database)
        .unwrap()
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    migrate_database(&database).unwrap();
    let history_after: Vec<(i64, String, String, String)> = Connection::open(&database)
        .unwrap()
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(history_before, history_after);
}

#[test]
fn failed_migration_rolls_back_then_retry_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("worker.db");
    seed_v2_database(&database);
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("CREATE VIEW gate_block_priority AS SELECT priority FROM tasks")
        .unwrap();
    let before_history: Vec<(i64, String, String, String)> = conn
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    drop(conn);

    let failed = migrate_database(&database);
    assert!(failed.is_err());
    let conn = Connection::open(&database).unwrap();
    assert_eq!(history_versions(&conn), vec![1, 2]);
    let staging: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='_tasks_priority_staging'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(staging, 0);
    let idx: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_tasks_priority'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(idx, 1);
    let priorities: Vec<(String, i64)> = conn
        .prepare("SELECT task_id, priority FROM tasks ORDER BY task_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        priorities,
        vec![
            ("v2-priority-five".to_string(), 5),
            ("v2-priority-one".to_string(), 1),
            ("v2-priority-zero".to_string(), 0),
        ]
    );
    let after_history: Vec<(i64, String, String, String)> = conn
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(before_history, after_history);
    conn.execute_batch("DROP VIEW gate_block_priority").unwrap();
    drop(conn);

    let status = migrate_database(&database).unwrap();
    assert_eq!(status.current, 9);
    let conn = Connection::open(&database).unwrap();
    let priority: i64 = conn
        .query_row(
            "SELECT priority FROM tasks WHERE task_id='v2-priority-five'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(priority, 1);
}

#[test]
fn legacy_v1_database_is_adopted_then_upgraded() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("legacy.db");
    let migrations = discover_migrations().unwrap();
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch(std::str::from_utf8(migrations[0].content).unwrap())
        .unwrap();
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command) VALUES ('legacy', 'u', 'true')",
        [],
    )
    .unwrap();
    drop(conn);
    assert_eq!(schema_status(&database).unwrap().state, "untracked");
    let status = migrate_database(&database).unwrap();
    assert_eq!(status.state, "current");
    assert_eq!(status.current, 9);
    let conn = Connection::open(&database).unwrap();
    assert_eq!(history_versions(&conn), (1..=9).collect::<Vec<_>>());
    let priority: i64 = conn
        .query_row(
            "SELECT priority FROM tasks WHERE task_id='legacy'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(priority, 0);

    let unknown = dir.path().join("unknown.db");
    let conn = Connection::open(&unknown).unwrap();
    conn.execute_batch("CREATE TABLE tasks (id TEXT); CREATE TABLE sandboxes (id TEXT);")
        .unwrap();
    drop(conn);
    let result = migrate_database(&unknown);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("割接"));
}

#[test]
fn history_checksum_and_continuity_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("worker.db");
    migrate_database(&database).unwrap();
    let conn = Connection::open(&database).unwrap();
    conn.execute(
        "UPDATE schema_migrations SET checksum='sha256:bad' WHERE version=1",
        [],
    )
    .unwrap();
    drop(conn);
    let err = schema_status(&database).unwrap_err().to_string();
    assert!(err.contains("checksum"), "{err}");
    assert!(migrate_database(&database).is_err());

    let database2 = dir.path().join("worker2.db");
    migrate_database(&database2).unwrap();
    let conn = Connection::open(&database2).unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE version=2", [])
        .unwrap();
    drop(conn);
    let err = schema_status(&database2).unwrap_err().to_string();
    assert!(err.contains("不连续"), "{err}");
}

#[test]
fn backup_and_restore_round_trip_with_safety_backup() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("worker.db");
    let backup_dir = dir.path().join("backups");
    migrate_database(&database).unwrap();
    let conn = Connection::open(&database).unwrap();
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command) VALUES ('before-backup', 'u', 'true')",
        [],
    )
    .unwrap();
    drop(conn);
    let backup = backup_database(&database, &backup_dir, "worker").unwrap();
    assert!(backup.is_file());
    assert!(backup.extension().map(|ext| ext == "db").unwrap_or(false));
    let backup_conn = Connection::open(&backup).unwrap();
    let count: i64 = backup_conn
        .query_row("SELECT count(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    drop(backup_conn);

    let conn = Connection::open(&database).unwrap();
    conn.execute(
        "INSERT INTO tasks (task_id, user_id, command) VALUES ('after-backup', 'u', 'true')",
        [],
    )
    .unwrap();
    drop(conn);
    fs::write(dir.path().join("worker.db-wal"), b"stale").unwrap();
    fs::write(dir.path().join("worker.db-shm"), b"stale").unwrap();
    let safety = restore_database(&database, &backup, &backup_dir, "worker")
        .unwrap()
        .expect("safety backup");
    assert!(safety.is_file());
    assert!(!dir.path().join("worker.db-wal").exists());
    assert!(!dir.path().join("worker.db-shm").exists());
    let conn = Connection::open(&database).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    let restored: String = conn
        .query_row("SELECT task_id FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(restored, "before-backup");
    drop(conn);
    let safety_conn = Connection::open(&safety).unwrap();
    let safety_count: i64 = safety_conn
        .query_row("SELECT count(*) FROM tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(safety_count, 2);
    drop(safety_conn);
    assert!(restore_database(&database, &database, &backup_dir, "worker").is_err());
    assert!(
        restore_database(
            &database,
            &dir.path().join("missing.db"),
            &backup_dir,
            "worker"
        )
        .is_err()
    );
}

#[test]
fn config_file_loading_precedence_and_dotenv_parsing() {
    let _lock = lock_env();
    let mut env_guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("worker.env");
    fs::write(
        &cfg,
        "# comment\nexport DOTENV_A=fromfile\nDOTENV_B=\"hello world\"\nDOTENV_C='single # kept'\nDOTENV_INLINE=plain # trailing\nDOTENV_DUP=first\nDOTENV_DUP=second\nDOTENV_INTERP=\"${DOTENV_A}-suffix\"\nDOTENV_MULTI=\"line1\\nline2\"\n",
    )
    .unwrap();
    env_guard.set("DOTENV_A", "existing");
    env_guard.remove("DOTENV_B");
    env_guard.remove("DOTENV_C");
    env_guard.remove("DOTENV_INLINE");
    env_guard.remove("DOTENV_DUP");
    env_guard.remove("DOTENV_INTERP");
    env_guard.remove("DOTENV_MULTI");
    env_guard.remove("NEU_BOX_CONFIG");
    load_worker_env(Some(cfg.to_str().unwrap())).unwrap();
    assert_eq!(env::var("DOTENV_A").unwrap(), "existing");
    assert_eq!(env::var("DOTENV_B").unwrap(), "hello world");
    assert_eq!(env::var("DOTENV_C").unwrap(), "single # kept");
    assert_eq!(env::var("DOTENV_INLINE").unwrap(), "plain");
    assert_eq!(env::var("DOTENV_DUP").unwrap(), "second");
    assert_eq!(env::var("DOTENV_INTERP").unwrap(), "existing-suffix");
    assert_eq!(env::var("DOTENV_MULTI").unwrap(), "line1\nline2");

    let missing = dir.path().join("missing.env");
    let err = load_worker_env(Some(missing.to_str().unwrap())).unwrap_err();
    assert!(err.to_string().contains("配置文件不存在"), "{err}");
}

#[test]
fn maintenance_db_commands_and_self_check_use_config_paths() {
    let _lock = lock_env();
    let mut env_guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("data").join("worker.db");
    let cfg = dir.path().join("worker.env");
    fs::write(&cfg, format!("NEU_BOX_DB_PATH={}\n", database.display())).unwrap();
    env_guard.remove("NEU_BOX_DB_PATH");
    env_guard.remove("NEU_BOX_CONFIG");
    let cfg_string = cfg.to_string_lossy().to_string();

    env_guard.set(
        "NEU_BOX_CONFIG",
        dir.path().join("missing-self-check.env").to_str().unwrap(),
    );
    assert_eq!(
        maintenance(&["self-check".to_string(), "--json".to_string()]).unwrap(),
        0
    );
    assert_eq!(maintenance(&["self-check".to_string()]).unwrap(), 0);

    let args = vec![
        "--config".to_string(),
        cfg_string.clone(),
        "db".to_string(),
        "migrate".to_string(),
    ];
    assert_eq!(maintenance(&args).unwrap(), 0);
    assert_eq!(schema_status(&database).unwrap().current, 9);
    let status_args = vec![
        "--config".to_string(),
        cfg_string.clone(),
        "db".to_string(),
        "status".to_string(),
    ];
    assert_eq!(maintenance(&status_args).unwrap(), 0);
    assert_eq!(crate::db_path(), database);
    assert_eq!(
        pause_marker(),
        PathBuf::from(format!("{}.paused", database.display()))
    );

    let backup_dir = dir.path().join("backups");
    let backup_args = vec![
        "--config".to_string(),
        cfg_string.clone(),
        "db".to_string(),
        "backup".to_string(),
        "--output-dir".to_string(),
        backup_dir.to_string_lossy().to_string(),
    ];
    assert_eq!(maintenance(&backup_args).unwrap(), 0);
    assert!(backup_dir.is_dir());
    let backups: Vec<_> = fs::read_dir(&backup_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().map(|ext| ext == "db").unwrap_or(false))
        .collect();
    assert_eq!(backups.len(), 1);

    let status = maintenance(&["always-unknown".to_string()]);
    assert!(status.is_err());
}

#[test]
fn worker_config_migrates_legacy_keys_and_environment() {
    let _lock = lock_env();
    let mut env_guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("worker.env");
    fs::write(
        &cfg,
        "port=12345\nlisten=127.0.0.1\ndevice_filter=nvidia[0-9]+ # comment\nsandbox_script_path=/old/sandbox.sh\nNEU_BOX_DEVICE_INFO_SCRIPT=/opt/neu-box/current/info/nm.sh\ndb_dir=/tmp/legacy-db\nUNKNOWN=keep\n",
    )
    .unwrap();
    let keys = [
        "NEU_BOX_PORT",
        "NEU_BOX_LISTEN",
        "NEU_BOX_DEVICE_FILTER",
        "NEU_BOX_SANDBOX_EXECUTABLE",
        "NEU_BOX_DEVICE_INFO_SCRIPT",
        "NEU_BOX_DB_PATH",
    ];
    for key in keys {
        env_guard.remove(key);
    }
    migrate_config(Some(&cfg)).unwrap();
    let migrated = fs::read_to_string(&cfg).unwrap();
    assert!(migrated.contains("NEU_BOX_PORT=12345\n"));
    assert!(migrated.contains("NEU_BOX_LISTEN=127.0.0.1\n"));
    assert!(migrated.contains("NEU_BOX_DEVICE_FILTER=nvidia[0-9]+\n"));
    assert!(migrated.contains("NEU_BOX_SANDBOX_EXECUTABLE=/usr/libexec/neu-box/neu-box-sandbox\n"));
    assert!(migrated.contains("NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/nm.sh\n"));
    assert!(migrated.contains("NEU_BOX_DB_PATH=/tmp/legacy-db/neu_box.db\n"));
    assert!(migrated.contains("UNKNOWN=keep\n"));
    assert!(!migrated.contains("port=12345"));
    assert_eq!(env::var("NEU_BOX_PORT").unwrap(), "12345");
    assert_eq!(
        env::var("NEU_BOX_SANDBOX_EXECUTABLE").unwrap(),
        "/usr/libexec/neu-box/neu-box-sandbox"
    );
    migrate_config(Some(&cfg)).unwrap();
    assert_eq!(fs::read_to_string(&cfg).unwrap(), migrated);

    let canonical = dir.path().join("canonical.env");
    fs::write(&canonical, "port=1111\nNEU_BOX_PORT=2222\n").unwrap();
    let before = fs::read_to_string(&canonical).unwrap();
    migrate_config(Some(&canonical)).unwrap();
    assert_eq!(fs::read_to_string(&canonical).unwrap(), before);
}

#[test]
fn runtime_config_assignment_rendering_and_encoding() {
    assert_eq!(
        assignment("export NEU_BOX_HOOK=/path # note\n"),
        Some(("NEU_BOX_HOOK".to_string(), "/path".to_string()))
    );
    assert_eq!(
        assignment("KEY=\"quoted value\"\n"),
        Some(("KEY".to_string(), "quoted value".to_string()))
    );
    assert_eq!(
        assignment("KEY=value # comment\n"),
        Some(("KEY".to_string(), "value".to_string()))
    );
    assert_eq!(assignment("# KEY=value\n"), None);
    assert_eq!(comment(" old # keep  \r\n"), " # keep  ");
    assert_eq!(comment(" \"old\" # keep\n"), " # keep");
    assert_eq!(encode_value("K", "plain").unwrap(), "plain");
    assert_eq!(encode_value("K", "a # b").unwrap(), "'a # b'");
    assert_eq!(encode_value("K", "'starts").unwrap(), "\"'starts\"");
    assert!(encode_value("K", "a\nb").is_err());
    assert!(encode_value("K", "a ' # b \"c").is_err());

    let lines = split_lines_keepends(
        "# header\nNEU_BOX_CONFIG_VERSION=1 # keep\nCUSTOM=hello # untouched\nexport NEU_BOX_WORKER_URL=\"http://old\"\n",
    );
    let updates = vec![
        ("NEU_BOX_CONFIG_VERSION".to_string(), "1".to_string()),
        (
            "NEU_BOX_WORKER_URL".to_string(),
            "http://127.0.0.1:59075".to_string(),
        ),
        (
            "NEU_BOX_HOOK".to_string(),
            "/usr/libexec/neu-box/neu-box-hook".to_string(),
        ),
        (
            "NEU_BOX_HOOK_PHASE".to_string(),
            "createRuntime".to_string(),
        ),
        ("NEU_BOX_REAL_RUNC".to_string(), "/usr/bin/runc".to_string()),
        ("NEU_BOX_DRIVER_HANDLER".to_string(), "none".to_string()),
        ("NEU_BOX_DRIVER_TIMEOUT".to_string(), "10".to_string()),
    ];
    let rendered = render(&lines, &updates).unwrap();
    assert!(rendered.contains("NEU_BOX_CONFIG_VERSION=1 # keep\n"));
    assert!(rendered.contains("CUSTOM=hello # untouched\n"));
    assert!(rendered.contains("export NEU_BOX_WORKER_URL=http://127.0.0.1:59075\n"));
    assert!(rendered.contains("NEU_BOX_HOOK=/usr/libexec/neu-box/neu-box-hook\n"));
    assert!(rendered.contains("NEU_BOX_DRIVER_HANDLER=none\n"));
}

#[test]
fn docker_config_prepares_validates_and_activates_with_mocks() {
    let _lock = lock_env();
    let mut env_guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    write_executable(&bin.join("dockerd"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nif [ \"$1\" = \"info\" ]; then\n  case \"$3\" in\n    *DefaultRuntime*) printf '%s\\n' 'neu-box-runtime' ;;\n    *Runtimes*) printf '%s\\n' '{\"neu-box-runtime\":{\"path\":\"/usr/libexec/neu-box/neu-box-runtime\"}}' ;;\n  esac\n  exit 0\nfi\nexit 1\n",
    );
    env_guard.set("PATH", &format!("{}:/usr/bin:/bin", bin.display()));

    let daemon = dir.path().join("daemon.json");
    fs::write(
        &daemon,
        "{\n  \"default-runtime\": \"runc\",\n  \"live-restore\": true,\n  \"runtimes\": {\n    \"neu-box-runtime\": {\n      \"path\": \"/old/runtime\",\n      \"extra\": true\n    }\n  }\n}\n",
    )
    .unwrap();
    let plan = prepare_docker_config(&daemon)
        .unwrap()
        .expect("docker config plan");
    let content = plan.content.clone().expect("content");
    assert!(content.contains("\"default-runtime\": \"neu-box-runtime\""));
    assert!(content.contains("\"path\": \"/usr/libexec/neu-box/neu-box-runtime\""));
    assert!(content.contains("\"extra\": true"));
    let default_pos = content.find("\"default-runtime\"").unwrap();
    let live_pos = content.find("\"live-restore\"").unwrap();
    let runtimes_pos = content.find("\"runtimes\"").unwrap();
    assert!(default_pos < live_pos && live_pos < runtimes_pos);

    let deferred = activate_docker_config(Some(&plan), Some(false)).unwrap();
    assert!(!deferred);
    assert_eq!(fs::read_to_string(&daemon).unwrap(), content);
    let backups: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.contains(".neubox.bak."))
        .collect();
    assert_eq!(backups.len(), 1);

    let ready_plan = prepare_docker_config(&daemon).unwrap().unwrap();
    assert!(ready_plan.content.is_none());
    assert!(activate_docker_config(Some(&ready_plan), None).unwrap());

    let symlink = dir.path().join("daemon-link.json");
    std::os::unix::fs::symlink(&daemon, &symlink).unwrap();
    assert!(prepare_docker_config(&symlink).is_err());

    let duplicate = dir.path().join("duplicate.json");
    fs::write(&duplicate, "{\"a\": 1, \"a\": 2}\n").unwrap();
    assert!(prepare_docker_config(&duplicate).is_err());

    let other_runtime = dir.path().join("other.json");
    fs::write(&other_runtime, "{\"default-runtime\": \"kata\"}\n").unwrap();
    let err = prepare_docker_config(&other_runtime)
        .unwrap_err()
        .to_string();
    assert!(err.contains("其他默认运行时"), "{err}");
}

#[test]
fn maintenance_forwards_sandbox_and_test_commands() {
    let _lock = lock_env();
    let mut env_guard = EnvGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("args.txt");
    let script = dir.path().join("sandbox-mock");
    write_executable(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
            out.display()
        ),
    );
    let cfg = dir.path().join("worker.env");
    fs::write(
        &cfg,
        format!("NEU_BOX_SANDBOX_EXECUTABLE={}\n", script.display()),
    )
    .unwrap();
    env_guard.remove("NEU_BOX_SANDBOX_EXECUTABLE");
    env_guard.remove("NEU_BOX_CONFIG");
    let args = vec![
        "--config".to_string(),
        cfg.to_string_lossy().to_string(),
        "sandbox".to_string(),
        "a".to_string(),
        "--b".to_string(),
    ];
    assert_eq!(maintenance(&args).unwrap(), 7);
    assert_eq!(fs::read_to_string(&out).unwrap(), "a\n--b\n");
}

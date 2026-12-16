#!/usr/bin/env python3
"""Hard runtime gates for the SQLite bundled into the frozen Worker.

The published portable packages used to inherit the build image's SQLite 3.34.1.
Migration ``0003_tighten_task_priority.sql`` uses ``ALTER TABLE ... DROP COLUMN``,
which SQLite only supports from 3.35.  A file-count or migration-file inventory
check cannot catch that failure: the migration only breaks when it runs against
the SQLite actually loaded by the frozen process.

This module therefore exercises the **packaged Rust Worker** (and, on the host
release path, the packaged Rust client) against temporary databases:

* frozen self-check reports the expected SQLite version and schema 9;
* a fresh database migrates to schema 9;
* a seeded v2 database with priorities 0, 1 and 5 migrates to schema 9, keeps
  every legacy task/sandbox field and identity, and clamps priority 5 to 1;
* re-running the migration is idempotent;
* a migration that fails after ``DROP INDEX`` rolls back completely, remains a
  valid v2 database, and then migrates successfully on retry.

Only the setup of the v2 fixture uses the gate process' Python SQLite.  Every
migration and every schema/version observation runs in the frozen Worker.  The
database files, config, XDG directories, TMPDIR and namespace mount root are
temporary; the caller's HOME is preserved unchanged.  No service, host root
account, live Worker database, network or host installation is used.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_LOCK = Path(__file__).resolve().parent / "container" / "versions.lock.json"
DEFAULT_MIGRATIONS = ROOT / "src" / "neu_box" / "migrations"
DEFAULT_WORKER_BUNDLE = ROOT / "build" / "release" / "pyinstaller-dist" / "neuboxd"
DEFAULT_CLIENT = ROOT / "build" / "release" / "cargo" / "release" / "neubox"

_MIGRATION_RE = re.compile(
    r"^(?P<version>[0-9]{4})_(?P<name>[a-z0-9_]+)\.(?P<kind>sql|py)$"
)
_HISTORY_TABLE_SQL = """
CREATE TABLE schema_migrations (
    version     INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    checksum    TEXT NOT NULL,
    applied_at  TEXT NOT NULL
)
"""
_LEGACY_TASK_COLUMNS = (
    "task_id", "user_id", "command", "status", "position", "cpu", "mem",
    "devices", "stdout", "stderr", "returncode", "timed_out", "error",
    "created_at", "started_at", "finished_at", "device_num", "device_ids",
    "est_time", "target_spec",
)
_LEGACY_SANDBOX_COLUMNS = (
    "name", "cpu", "mem", "devices", "cgroup_path", "created_at", "pids",
)
_FINAL_COLUMNS = {
    "tasks": {
        "priority", "command_mode", "command_argv", "timeout_seconds",
        "effective_timeout_seconds", "execution_started_at", "deadline_at",
        "timeout_metadata_version",
    },
    "sandboxes": {"state", "origins"},
    "containers": {
        "mount_namespace", "container_ref", "container_id", "init_host_pid",
        "init_start_time", "sandbox_name", "state", "created_at",
    },
    "sessions": {
        "request_id", "owner", "pid", "device_num", "device_ids", "priority",
        "state", "sandbox_name", "devices", "code", "requested_at",
        "acquired_at", "finished_at",
    },
}
_SEEDED_TASKS = (
    (
        "v2-priority-zero", "gate-user", "echo zero", "completed", 0, 0, "0",
        '["nvidia0"]', "zero stdout", None, 0, 0, None, 1000.5, 1001.5, 1002.5,
        1, '["nvidia0"]', 3, '{"type":"host","workdir":"/tmp/gate-zero"}', 0,
    ),
    (
        "v2-priority-one", "gate-user", "printf one", "failed", 1, 1, "1",
        '["nvidia1"]', "one stdout", "one stderr", 7, 1, "expected failure",
        1100.25, 1101.25, 1102.25, 1, '["nvidia1"]', 4,
        '{"type":"docker","image":"gate:one"}', 1,
    ),
    (
        "v2-priority-five", "other-user", "echo five", "queued", 2, 2, "2",
        '["nvidia2","nvidia3"]', None, None, None, 0, None,
        1200.75, None, None, 2, '["nvidia2","nvidia3"]', 5,
        '{"type":"host"}', 5,
    ),
)
_SEEDED_TASK_COLUMNS = _LEGACY_TASK_COLUMNS + ("priority",)


class GateError(RuntimeError):
    """The frozen runtime cannot safely migrate the shipped schema."""


class CliSmokeUnavailable(GateError):
    """The host cannot create the unprivileged namespace for the optional CLI smoke."""


def expected_sqlite_version(lock_path: Path = DEFAULT_LOCK) -> str:
    try:
        lock = json.loads(Path(lock_path).read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise GateError(f"cannot read SQLite material lock {lock_path}: {exc}") from exc
    try:
        version = str(lock["sqlite"]["version"])
    except (KeyError, TypeError) as exc:
        raise GateError(f"SQLite material lock is missing sqlite.version: {lock_path}") from exc
    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+){2}", version):
        raise GateError(f"invalid pinned SQLite version: {version!r}")
    return version


def load_migrations(directory: Path = DEFAULT_MIGRATIONS) -> list[dict]:
    migrations: list[dict] = []
    for path in sorted(Path(directory).iterdir()):
        match = _MIGRATION_RE.fullmatch(path.name)
        if not match or not path.is_file():
            continue
        content = path.read_bytes()
        migrations.append({
            "version": int(match.group("version")),
            "name": match.group("name"),
            "kind": match.group("kind"),
            "filename": path.name,
            "content": content,
            "checksum": "sha256:" + hashlib.sha256(content).hexdigest(),
        })
    migrations.sort(key=lambda item: item["version"])
    versions = [item["version"] for item in migrations]
    if versions != list(range(1, (versions[-1] if versions else 0) + 1)):
        raise GateError(f"migration inventory is not contiguous: {versions!r}")
    if not migrations or migrations[-1]["version"] != 9:
        raise GateError(
            "the frozen schema target changed; update the SQLite migration gate "
            f"(observed migrations: {versions!r})"
        )
    return migrations


def _connect(database: Path) -> sqlite3.Connection:
    connection = sqlite3.connect(database, isolation_level=None)
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA foreign_keys=ON")
    connection.execute("PRAGMA busy_timeout=5000")
    return connection


def _history(connection: sqlite3.Connection) -> list[dict]:
    if not connection.execute(
        "SELECT 1 FROM sqlite_master WHERE type='table' "
        "AND name='schema_migrations'"
    ).fetchone():
        return []
    return [
        {
            "version": int(row["version"]),
            "name": str(row["name"]),
            "checksum": str(row["checksum"]),
            "applied_at": str(row["applied_at"]),
        }
        for row in connection.execute(
            "SELECT version, name, checksum, applied_at "
            "FROM schema_migrations ORDER BY version"
        )
    ]


def _expected_history(migrations: list[dict], maximum: int) -> list[tuple]:
    return [
        (item["version"], item["name"], item["checksum"])
        for item in migrations
        if item["version"] <= maximum
    ]


def _assert_history(
    connection: sqlite3.Connection, migrations: list[dict], maximum: int,
) -> list[dict]:
    rows = _history(connection)
    observed = [(row["version"], row["name"], row["checksum"]) for row in rows]
    expected = _expected_history(migrations, maximum)
    if observed != expected:
        raise GateError(
            f"migration history mismatch (expected versions through {maximum}): "
            f"observed={observed!r} expected={expected!r}"
        )
    for row in rows:
        if not row["applied_at"]:
            raise GateError(
                f"migration {row['version']:04d} has an empty applied_at timestamp"
            )
    return rows


def _table_exists(connection: sqlite3.Connection, table: str) -> bool:
    return connection.execute(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?",
        (table,),
    ).fetchone() is not None


def _columns(connection: sqlite3.Connection, table: str) -> set[str]:
    quoted = table.replace('"', '""')
    return {
        str(row["name"])
        for row in connection.execute(f'PRAGMA table_info("{quoted}")')
    }


def _assert_schema9(connection: sqlite3.Connection, migrations: list[dict]) -> None:
    _assert_history(connection, migrations, 9)
    integrity = str(connection.execute("PRAGMA integrity_check").fetchone()[0])
    if integrity != "ok":
        raise GateError(f"SQLite integrity_check failed: {integrity}")
    for table, required in _FINAL_COLUMNS.items():
        if not _table_exists(connection, table):
            raise GateError(f"schema 9 is missing table {table!r}")
        missing = required - _columns(connection, table)
        if missing:
            raise GateError(
                f"schema 9 table {table!r} is missing columns {sorted(missing)!r}"
            )
    indexes = {
        str(row["name"])
        for row in connection.execute("SELECT name FROM sqlite_master WHERE type='index'")
    }
    if "idx_tasks_priority" not in indexes:
        raise GateError("schema 9 is missing idx_tasks_priority")
    tasks_sql_row = connection.execute(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='tasks'"
    ).fetchone()
    tasks_sql = re.sub(r"\s+", " ", str(tasks_sql_row[0] or "")).lower()
    if not re.search(
        r"priority\s*>=\s*0\s+and\s+priority\s*<=\s*1", tasks_sql,
    ):
        raise GateError("schema 9 tasks.priority does not have the 0..1 CHECK")
    # Verify the CHECK is enforced, not just present as text.
    connection.execute("SAVEPOINT sqlite_gate_priority")
    try:
        connection.execute(
            "INSERT INTO tasks (task_id, user_id, command, priority) "
            "VALUES ('__sqlite_gate_bad_priority__', 'gate', 'true', 2)"
        )
    except sqlite3.IntegrityError:
        pass
    else:
        raise GateError("schema 9 accepted priority 2 despite the 0..1 CHECK")
    finally:
        connection.execute("ROLLBACK TO sqlite_gate_priority")
        connection.execute("RELEASE sqlite_gate_priority")


def _legacy_snapshot(
    connection: sqlite3.Connection, table: str, columns: tuple[str, ...],
) -> dict[str, dict]:
    key = "task_id" if table == "tasks" else "name"
    selected = ", ".join(columns)
    return {
        str(row[key]): {column: row[column] for column in columns}
        for row in connection.execute(
            f'SELECT {selected} FROM "{table}" ORDER BY "{key}"'
        )
    }


def seed_v2_database(
    database: Path,
    migrations: list[dict],
) -> None:
    """Create the exact v2 boundary left by a failed/old 0003 attempt."""
    database = Path(database)
    database.parent.mkdir(parents=True, exist_ok=True)
    for suffix in ("", "-wal", "-shm"):
        Path(f"{database}{suffix}").unlink(missing_ok=True)
    connection = _connect(database)
    try:
        for migration in migrations[:2]:
            if migration["kind"] != "sql":
                raise GateError("the v2 fixture assumes SQL-only migrations 1 and 2")
            connection.executescript(migration["content"].decode("utf-8"))
        connection.execute(_HISTORY_TABLE_SQL)
        for migration in migrations[:2]:
            connection.execute(
                "INSERT INTO schema_migrations "
                "(version, name, checksum, applied_at) VALUES (?, ?, ?, ?)",
                (
                    migration["version"], migration["name"], migration["checksum"],
                    f"2026-01-0{migration['version']}T00:00:00+00:00",
                ),
            )
        placeholders = ", ".join("?" for _ in _SEEDED_TASK_COLUMNS)
        columns = ", ".join(_SEEDED_TASK_COLUMNS)
        for row in _SEEDED_TASKS:
            connection.execute(
                f"INSERT INTO tasks ({columns}) VALUES ({placeholders})", row,
            )
        connection.execute(
            "INSERT INTO sandboxes "
            "(name, cpu, mem, devices, cgroup_path, created_at, pids) "
            "VALUES (?, ?, ?, ?, ?, ?, ?)",
            (
                "v2-sandbox", 3, "7", '["nvidia0"]',
                "/sys/fs/cgroup/sbx_gate", 1300.5, '["123","456"]',
            ),
        )
        _assert_history(connection, migrations, 2)
        if not _table_exists(connection, "schema_migrations"):
            raise GateError("v2 fixture did not create migration history")
    finally:
        connection.close()


def _parse_status(process: subprocess.CompletedProcess) -> dict:
    text = (process.stdout or "").strip()
    try:
        value = json.loads(text)
    except ValueError:
        start = text.find("{")
        end = text.rfind("}")
        if start < 0 or end <= start:
            raise GateError(
                f"migration command did not print a JSON status: {text[:1000]!r}"
            )
        try:
            value = json.loads(text[start:end + 1])
        except ValueError as exc:
            raise GateError(
                f"migration command printed invalid JSON status: {text[:1000]!r}"
            ) from exc
    if not isinstance(value, dict):
        raise GateError(f"migration status is not an object: {value!r}")
    return value


def _assert_current_status(status: dict) -> None:
    expected = {
        "state": "current", "current": 9, "latest": 9, "pending": [],
    }
    for key, value in expected.items():
        observed = status.get(key)
        if observed != value:
            raise GateError(
                f"migration status {key}={observed!r}, expected {value!r}: {status}"
            )


def _runtime_environment(config: Path, database: Path) -> dict[str, str]:
    base = database.parent / "runtime-home"
    base.mkdir(parents=True, exist_ok=True)
    environment = {
        key: value for key, value in os.environ.items()
        if key not in {
            "LD_LIBRARY_PATH", "LD_PRELOAD", "PYTHONHOME", "PYTHONPATH",
        }
    }
    environment.update({
        "XDG_DATA_HOME": str(base / "data"),
        "XDG_CONFIG_HOME": str(base / "config"),
        "XDG_STATE_HOME": str(base / "state"),
        "TMPDIR": str(base / "tmp"),
        "NEU_BOX_CONFIG": str(config),
        "NEU_BOX_DB_PATH": str(database),
        "PYTHONNOUSERSITE": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
    })
    (base / "tmp").mkdir(parents=True, exist_ok=True)
    return environment


def _run(
    argv: list[str],
    *,
    environment: dict[str, str],
    expect_success: bool = True,
    timeout: int = 180,
) -> subprocess.CompletedProcess:
    try:
        process = subprocess.run(
            argv, capture_output=True, text=True, env=environment,
            timeout=timeout,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise GateError(f"cannot run {argv[0]}: {exc}") from exc
    output = ((process.stdout or "") + (process.stderr or "")).strip()
    if expect_success and process.returncode != 0:
        raise GateError(
            f"command failed ({process.returncode}): {' '.join(argv)}\n"
            f"{output[-4000:]}"
        )
    return process


class DirectWorkerRunner:
    """Run the frozen Worker's hidden maintenance db commands."""

    name = "frozen-worker"

    def __init__(self, worker: Path):
        self.worker = Path(worker)

    def run_db(
        self, config: Path, database: Path, action: str, *,
        expect_success: bool = True,
    ) -> subprocess.CompletedProcess:
        argv = [
            str(self.worker), "--config", str(config),
            "__node_maintenance__", "db", action,
        ]
        return _run(
            argv,
            environment=_runtime_environment(config, database),
            expect_success=expect_success,
        )

    def close(self) -> None:
        return None


class FrozenCliRunner:
    """Run the packaged Rust client against a temporary fixed layout.

    The client deliberately hardcodes ``/usr/libexec/neu-box/neuboxd/neuboxd``.
    An unprivileged mount+user namespace lets us bind a temporary directory
    over ``/usr/libexec`` for this one subprocess, without writing to the host or
    requiring root.  The client and Worker are the real frozen binaries.
    """

    name = "frozen-cli"

    def __init__(self, client: Path, worker_bundle: Path):
        self.client = Path(client).resolve()
        self.worker_bundle = Path(worker_bundle).resolve()
        self._root: Path | None = None

    def __enter__(self) -> "FrozenCliRunner":
        unshare = shutil.which("unshare")
        if not unshare:
            raise CliSmokeUnavailable(
                "frozen CLI smoke skipped: util-linux unshare is not available"
            )
        self._root = Path(tempfile.mkdtemp(prefix="neubox-cli-root-"))
        tree = self._root / "neu-box"
        tree.mkdir(parents=True)
        (tree / "neuboxd").symlink_to(self.worker_bundle, target_is_directory=True)
        probe = subprocess.run(
            [
                unshare, "--mount", "--map-root-user", "--propagation",
                "private", "sh", "-c",
                'mount --bind "$1" /usr/libexec && '
                'test -d /usr/libexec/neu-box/neuboxd',
                "_", str(self._root),
            ],
            capture_output=True, text=True, timeout=30,
            env={key: value for key, value in os.environ.items()
                 if key not in {"LD_LIBRARY_PATH", "LD_PRELOAD"}},
        )
        if probe.returncode != 0:
            detail = (probe.stderr or probe.stdout or "").strip()[:500]
            shutil.rmtree(self._root, ignore_errors=True)
            self._root = None
            raise CliSmokeUnavailable(
                "frozen CLI smoke skipped: unprivileged mount/user namespace "
                f"is unavailable{': ' + detail if detail else ''}"
            )
        return self

    def __exit__(self, *_exc) -> None:
        if self._root is not None:
            shutil.rmtree(self._root, ignore_errors=True)

    def close(self) -> None:
        return None

    def run_db(
        self, config: Path, database: Path, action: str, *,
        expect_success: bool = True,
    ) -> subprocess.CompletedProcess:
        if self._root is None:
            raise GateError("FrozenCliRunner must be used as a context manager")
        script = 'mount --bind "$1" /usr/libexec; shift; exec "$@"'
        argv = [
            shutil.which("unshare") or "unshare",
            "--mount", "--map-root-user", "--propagation", "private",
            "sh", "-c", script, "_", str(self._root),
            str(self.client), "node", "--config", str(config), "db", action,
        ]
        return _run(
            argv,
            environment=_runtime_environment(config, database),
            expect_success=expect_success,
        )


def _new_fixture(base: Path, name: str) -> tuple[Path, Path]:
    root = base / name
    root.mkdir()
    config = root / "worker.env"
    config.write_text("# SQLite runtime gate; no service or host database.\n", encoding="utf-8")
    return config, root / "worker.db"


def _run_fresh(
    runner, base: Path, migrations: list[dict],
) -> dict:
    config, database = _new_fixture(base, "fresh")
    process = runner.run_db(config, database, "migrate")
    status = _parse_status(process)
    _assert_current_status(status)
    connection = _connect(database)
    try:
        _assert_schema9(connection, migrations)
        history = _history(connection)
    finally:
        connection.close()
    return {"schema": 9, "history_versions": [row["version"] for row in history]}


def _run_v2_upgrade(
    runner, base: Path, migrations: list[dict],
) -> dict:
    config, database = _new_fixture(base, "v2-upgrade")
    seed_v2_database(database, migrations)
    connection = _connect(database)
    try:
        before_tasks = _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS)
        before_sandboxes = _legacy_snapshot(
            connection, "sandboxes", _LEGACY_SANDBOX_COLUMNS,
        )
        before_priorities = {
            str(row["task_id"]): int(row["priority"])
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        }
        _assert_history(connection, migrations, 2)
    finally:
        connection.close()
    if before_priorities != {
        "v2-priority-zero": 0,
        "v2-priority-one": 1,
        "v2-priority-five": 5,
    }:
        raise GateError(f"v2 fixture priorities are wrong: {before_priorities}")

    process = runner.run_db(config, database, "migrate")
    _assert_current_status(_parse_status(process))

    connection = _connect(database)
    try:
        _assert_schema9(connection, migrations)
        after_tasks = _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS)
        after_sandboxes = _legacy_snapshot(
            connection, "sandboxes", _LEGACY_SANDBOX_COLUMNS,
        )
        after_priorities = {
            str(row["task_id"]): int(row["priority"])
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        }
        history_after_first = _history(connection)
    finally:
        connection.close()
    if after_tasks != before_tasks:
        raise GateError("v2 task identities or legacy fields changed during upgrade")
    if after_sandboxes != before_sandboxes:
        raise GateError("v2 sandbox legacy fields changed during upgrade")
    expected_priorities = {
        "v2-priority-zero": 0,
        "v2-priority-one": 1,
        "v2-priority-five": 1,
    }
    if after_priorities != expected_priorities:
        raise GateError(
            f"v2 priority clamp is wrong: {after_priorities}, "
            f"expected {expected_priorities}"
        )

    # Idempotent rerun: no new history rows, no data rewrite.
    process = runner.run_db(config, database, "migrate")
    _assert_current_status(_parse_status(process))
    connection = _connect(database)
    try:
        _assert_schema9(connection, migrations)
        history_after_second = _history(connection)
        tasks_after_second = _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS)
        priorities_after_second = {
            str(row["task_id"]): int(row["priority"])
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        }
    finally:
        connection.close()
    if history_after_second != history_after_first:
        raise GateError("re-running migrations changed the migration history")
    if tasks_after_second != before_tasks:
        raise GateError("re-running migrations changed task data")
    if priorities_after_second != expected_priorities:
        raise GateError("re-running migrations changed clamped priorities")

    return {
        "schema": 9,
        "priorities": after_priorities,
        "idempotent": True,
        "preserved_tasks": len(after_tasks),
        "preserved_sandboxes": len(after_sandboxes),
    }


def _run_failed_migration_retry(
    runner, base: Path, migrations: list[dict],
) -> dict:
    config, database = _new_fixture(base, "failed-retry")
    seed_v2_database(database, migrations)
    connection = _connect(database)
    try:
        before_tasks = _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS)
        before_sandboxes = _legacy_snapshot(
            connection, "sandboxes", _LEGACY_SANDBOX_COLUMNS,
        )
        before_history = _history(connection)
        connection.execute(
            "CREATE VIEW gate_block_priority AS SELECT priority FROM tasks"
        )
    finally:
        connection.close()

    failed = runner.run_db(
        config, database, "migrate", expect_success=False,
    )
    if failed.returncode == 0:
        raise GateError(
            "migration unexpectedly succeeded even though a view depended on "
            "tasks.priority"
        )
    failure_output = ((failed.stdout or "") + (failed.stderr or "")).strip()

    # This is the shape an old/failed 0003 attempt leaves behind after its
    # transaction rolls back: still v2, no staging table, original index intact.
    connection = _connect(database)
    try:
        _assert_history(connection, migrations, 2)
        if _history(connection) != before_history:
            raise GateError("failed migration changed migration history")
        if _table_exists(connection, "_tasks_priority_staging"):
            raise GateError("failed migration left a partial staging table")
        indexes = {
            str(row["name"])
            for row in connection.execute(
                "SELECT name FROM sqlite_master WHERE type='index'"
            )
        }
        if "idx_tasks_priority" not in indexes:
            raise GateError("failed migration lost idx_tasks_priority")
        if _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS) != before_tasks:
            raise GateError("failed migration changed v2 task data")
        if _legacy_snapshot(
            connection, "sandboxes", _LEGACY_SANDBOX_COLUMNS,
        ) != before_sandboxes:
            raise GateError("failed migration changed v2 sandbox data")
        if {
            str(row["task_id"]): int(row["priority"])
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        } != {"v2-priority-zero": 0, "v2-priority-one": 1, "v2-priority-five": 5}:
            raise GateError("failed migration changed v2 priorities")
        connection.execute("DROP VIEW gate_block_priority")
    finally:
        connection.close()

    process = runner.run_db(config, database, "migrate")
    _assert_current_status(_parse_status(process))
    connection = _connect(database)
    try:
        _assert_schema9(connection, migrations)
        after_tasks = _legacy_snapshot(connection, "tasks", _LEGACY_TASK_COLUMNS)
        after_sandboxes = _legacy_snapshot(
            connection, "sandboxes", _LEGACY_SANDBOX_COLUMNS,
        )
        priorities = {
            str(row["task_id"]): int(row["priority"])
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        }
    finally:
        connection.close()
    if after_tasks != before_tasks:
        raise GateError("retry after a failed migration changed task data")
    if after_sandboxes != before_sandboxes:
        raise GateError("retry after a failed migration changed sandbox data")
    if priorities != {
        "v2-priority-zero": 0,
        "v2-priority-one": 1,
        "v2-priority-five": 1,
    }:
        raise GateError(f"retry after a failed migration clamped wrong: {priorities}")

    return {
        "schema": 9,
        "failed_attempt_returncode": failed.returncode,
        "failed_attempt_output": failure_output[-1000:],
        "rolled_back_v2": True,
        "retry_recovered": True,
    }


def run_migration_scenarios(
    runner, *, migrations: list[dict] | None = None,
) -> dict:
    migrations = migrations or load_migrations()
    try:
        with tempfile.TemporaryDirectory(prefix="neubox-sqlite-gate-") as raw:
            base = Path(raw)
            report = {
                "runtime": runner.name,
                "fresh": _run_fresh(runner, base, migrations),
                "v2_upgrade": _run_v2_upgrade(runner, base, migrations),
                "failed_retry": _run_failed_migration_retry(
                    runner, base, migrations,
                ),
            }
    finally:
        runner.close()
    return report


def check_frozen_self_check(
    worker_bundle: Path,
    expected_version: str,
    *,
    migrations: list[dict] | None = None,
) -> dict:
    migrations = migrations or load_migrations()
    entry = Path(worker_bundle) / "neuboxd"
    if not entry.is_file():
        raise GateError(f"frozen Worker entry point is missing: {entry}")
    environment = {
        key: value for key, value in os.environ.items()
        if key not in {"LD_LIBRARY_PATH", "LD_PRELOAD", "PYTHONHOME", "PYTHONPATH"}
    }
    process = _run(
        [str(entry), "__node_maintenance__", "self-check", "--json"],
        environment=environment,
    )
    try:
        payload = json.loads(process.stdout)
    except ValueError as exc:
        raise GateError(
            f"frozen Worker self-check did not return JSON: {process.stdout[:1000]!r}"
        ) from exc
    if payload.get("role") != "worker":
        raise GateError(f"frozen self-check role is not worker: {payload!r}")
    if payload.get("maintenance_mode") != "embedded":
        raise GateError(f"frozen self-check maintenance mode is wrong: {payload!r}")
    latest = migrations[-1]["version"]
    if payload.get("schema_version") != latest:
        raise GateError(
            f"frozen self-check schema_version={payload.get('schema_version')!r}, "
            f"expected {latest}"
        )
    observed = str(payload.get("sqlite_version") or "")
    if observed != expected_version:
        raise GateError(
            f"frozen Worker loads SQLite {observed or '<missing>'}, expected "
            f"{expected_version}; the package would either use the system "
            "SQLite or ship the wrong private copy"
        )
    return payload


def verify_worker_runtime(
    worker_bundle: Path,
    *,
    expected_version: str | None = None,
    migrations: list[dict] | None = None,
) -> dict:
    expected_version = expected_version or expected_sqlite_version()
    migrations = migrations or load_migrations()
    payload = check_frozen_self_check(
        worker_bundle, expected_version, migrations=migrations,
    )
    runner = DirectWorkerRunner(Path(worker_bundle) / "neuboxd")
    report = run_migration_scenarios(runner, migrations=migrations)
    report["sqlite_version"] = payload["sqlite_version"]
    report["self_check_schema_version"] = payload["schema_version"]
    return report


def verify_cli_runtime(
    client: Path,
    worker_bundle: Path,
    *,
    expected_version: str | None = None,
    migrations: list[dict] | None = None,
) -> dict:
    expected_version = expected_version or expected_sqlite_version()
    migrations = migrations or load_migrations()
    payload = check_frozen_self_check(
        worker_bundle, expected_version, migrations=migrations,
    )
    if not Path(client).is_file():
        raise GateError(f"frozen Rust client is missing: {client}")
    with FrozenCliRunner(client, worker_bundle) as runner:
        report = run_migration_scenarios(runner, migrations=migrations)
    report["sqlite_version"] = payload["sqlite_version"]
    return report


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--worker-bundle", type=Path, default=DEFAULT_WORKER_BUNDLE,
        help="packaged Rust worker directory (default: %(default)s)",
    )
    parser.add_argument(
        "--client", type=Path, default=DEFAULT_CLIENT,
        help="frozen Rust client used by --cli-smoke (default: %(default)s)",
    )
    parser.add_argument(
        "--lock", type=Path, default=DEFAULT_LOCK,
        help="material lock providing the expected SQLite version",
    )
    parser.add_argument(
        "--expected-sqlite-version", default=None,
        help="expected SQLite version (default: lock sqlite.version)",
    )
    parser.add_argument(
        "--migrations-dir", type=Path, default=DEFAULT_MIGRATIONS,
        help="first-party migration directory (default: %(default)s)",
    )
    parser.add_argument(
        "--cli-smoke", action="store_true",
        help=(
            "also drive fresh/v2 migration through the packaged Rust client "
            "in a private mount+user namespace"
        ),
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    expected = args.expected_sqlite_version or expected_sqlite_version(args.lock)
    try:
        migrations = load_migrations(args.migrations_dir)
        report = verify_worker_runtime(
            args.worker_bundle,
            expected_version=expected,
            migrations=migrations,
        )
        if args.cli_smoke:
            try:
                report["cli"] = verify_cli_runtime(
                    args.client,
                    args.worker_bundle,
                    expected_version=expected,
                    migrations=migrations,
                )
            except CliSmokeUnavailable as exc:
                report["cli"] = {
                    "skipped": True,
                    "reason": str(exc),
                }
                print(f"warning: {exc}", file=sys.stderr)
    except GateError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    print(json.dumps(report, ensure_ascii=False, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

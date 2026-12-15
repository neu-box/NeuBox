"""Hard frozen SQLite gate helpers: v2 fixture and pinned version enforcement."""

from __future__ import annotations

import importlib.util
import json
import sqlite3
import sys
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


gate = _load("neu_box_frozen_sqlite_gate_test", DEPLOY / "frozen_sqlite_gate.py")


def test_expected_sqlite_version_comes_from_the_current_lock():
    lock = json.loads(
        (DEPLOY / "container" / "versions.lock.json").read_text(encoding="utf-8")
    )
    assert gate.expected_sqlite_version() == lock["sqlite"]["version"] == "3.55.0"


def test_seed_v2_has_exact_boundary_history_and_priorities(tmp_path):
    migrations = gate.load_migrations()
    database = tmp_path / "v2.db"
    gate.seed_v2_database(database, migrations)
    connection = sqlite3.connect(database)
    connection.row_factory = sqlite3.Row
    try:
        history = connection.execute(
            "SELECT version, name, checksum FROM schema_migrations ORDER BY version"
        ).fetchall()
        assert [row["version"] for row in history] == [1, 2]
        assert history[0]["name"] == "initial"
        assert history[1]["name"] == "add_task_priority"
        assert history[0]["checksum"] == migrations[0]["checksum"]
        assert history[1]["checksum"] == migrations[1]["checksum"]
        priorities = {
            row["task_id"]: row["priority"]
            for row in connection.execute("SELECT task_id, priority FROM tasks")
        }
        assert priorities == {
            "v2-priority-zero": 0,
            "v2-priority-one": 1,
            "v2-priority-five": 5,
        }
        assert connection.execute(
            "SELECT 1 FROM sqlite_master "
            "WHERE type='table' AND name='_tasks_priority_staging'"
        ).fetchone() is None
    finally:
        connection.close()


def test_gate_environment_preserves_home(tmp_path, monkeypatch):
    monkeypatch.setenv("HOME", "/home/caller-must-stay")
    config = tmp_path / "worker.env"
    config.write_text("# gate\n", encoding="utf-8")
    environment = gate._runtime_environment(config, tmp_path / "worker.db")
    assert environment["HOME"] == "/home/caller-must-stay"
    assert environment["NEU_BOX_CONFIG"] == str(config)
    assert environment["NEU_BOX_DB_PATH"] == str(tmp_path / "worker.db")


def test_cli_smoke_skips_when_unprivileged_namespace_is_unavailable(
    tmp_path, monkeypatch,
):
    bundle = tmp_path / "bundle"
    bundle.mkdir()
    client = tmp_path / "neubox"
    client.write_text("#!/bin/sh\n", encoding="utf-8")
    client.chmod(0o755)
    monkeypatch.setattr(
        gate.shutil, "which",
        lambda name: None if name == "unshare" else "/usr/bin/" + name,
    )
    with pytest.raises(gate.CliSmokeUnavailable):
        with gate.FrozenCliRunner(client, bundle):
            pass


def test_self_check_rejects_wrong_sqlite_version(tmp_path):
    worker_bundle = tmp_path / "neuboxd"
    worker_bundle.mkdir()
    worker = worker_bundle / "neuboxd"
    worker.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' '{\"role\":\"worker\",\"maintenance_mode\":\"embedded\","
        "\"schema_version\":9,\"sqlite_version\":\"3.34.1\"}'\n",
        encoding="utf-8",
    )
    worker.chmod(0o755)
    with pytest.raises(gate.GateError, match="3.34.1.*expected 3.55.0"):
        gate.check_frozen_self_check(worker_bundle, "3.55.0")


def test_packaging_contract_uses_lock_version_and_frozen_gate():
    build_rpm = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    build_release = (DEPLOY / "build_release.py").read_text(encoding="utf-8")
    entry = (DEPLOY / "container" / "container_entry.sh").read_text(
        encoding="utf-8",
    )
    build_portable = (DEPLOY / "container" / "build_portable.sh").read_text(
        encoding="utf-8",
    )
    assert "frozen_sqlite_gate.verify_worker_runtime(" in build_rpm
    assert "expected_sqlite_version()" in build_rpm
    assert "does not match " in build_rpm and "the version pinned in versions.lock.json" in build_rpm
    assert '"abi": "libsqlite3.so.0"' in build_rpm
    assert '"--sqlite-version"' in build_release
    assert "PINNED_SQLITE_VERSION" in entry
    assert "BUILT_SQLITE_VERSION" in entry
    assert "versions.lock.json pins" in entry
    assert 'patchelf --set-soname libsqlite3.so.0 "$candidate"' in entry
    assert "patchelf --set-rpath '$ORIGIN' \"$candidate\"" in entry
    assert 'patchelf --print-soname "$sqlite_library"' in entry
    assert 'patchelf --print-rpath "$sqlite_library"' in entry
    assert "readelf --wide --dynamic \"$sqlite_library\"" in entry
    assert "readlink -f \"$SQLITE_PREFIX/lib/libsqlite3.so.0\"" in entry
    assert "NEU_BOX_SQLITE_VERSION=$SQLITE_VERSION" in build_portable
    assert "frozen_sqlite_gate.py" in build_portable
    assert "CLI_SMOKE=0" in build_portable
    assert "--cli-smoke) CLI_SMOKE=1" in build_portable
    assert "--skip-runtime-gate" not in build_portable

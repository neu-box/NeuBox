"""Clean-builder PyInstaller resource inventory regression.

The release builder does not pip-install the project and must not depend on a
host PYTHONPATH.  These tests prove the spec makes ``src/`` importable before
collection, that every migration resource is required, and (when PyInstaller is
available) that a real frozen Worker contains the SQL migrations and reports
the expected schema.
"""

from __future__ import annotations

import importlib.util
import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"
SPEC = DEPLOY / "pyinstaller" / "neuboxd.spec"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


resources = _load(
    "neu_box_source_resources", DEPLOY / "pyinstaller" / "source_resources.py",
)
build_release = _load("neu_box_build_release", DEPLOY / "build_release.py")
frozen_sqlite_gate = _load(
    "neu_box_frozen_sqlite_gate", DEPLOY / "frozen_sqlite_gate.py",
)


def test_expected_inventory_contains_every_sql_migration_and_package_init():
    expected = resources.expected_migration_resources(ROOT / "src")
    names = {path.name for path, _destination in expected}
    sql = sorted(name for name in names if name.endswith(".sql"))
    assert sql == [
        "0001_initial.sql",
        "0002_add_task_priority.sql",
        "0003_tighten_task_priority.sql",
        "0004_add_sandbox_state.sql",
        "0005_create_containers.sql",
        "0006_add_sandbox_origins.sql",
        "0007_create_sessions.sql",
        "0008_add_task_command_modes.sql",
        "0009_add_task_timeout.sql",
    ]
    assert "__init__.py" in names


def test_collection_verifier_rejects_a_missing_migration():
    expected = resources.expected_migration_resources(ROOT / "src")
    collected = [
        (str(path), destination) for path, destination in expected
    ]
    resources.verify_collected_resources(ROOT / "src", collected)

    missing = collected[0][0]
    with pytest.raises(SystemExit, match=Path(missing).name):
        resources.verify_collected_resources(ROOT / "src", collected[1:])


def test_spec_makes_source_importable_before_collection():
    source = SPEC.read_text(encoding="utf-8")
    path_insert = source.index("sys.path.insert(0, str(SRC))")
    collection = source.index("collect_data_files(MIGRATIONS_PACKAGE")
    assert path_insert < collection
    assert "verify_collected_resources(SRC, datas)" in source
    assert "verify_hidden_imports(SRC, migration_hiddenimports)" in source


def test_build_worker_forces_current_source_on_pythonpath(monkeypatch, tmp_path):
    commands = []

    def fake_run(command, *, cwd=ROOT, env=None):
        commands.append((command, env))

    monkeypatch.setattr(build_release, "_run", fake_run)
    monkeypatch.setattr(build_release, "BUILD_ROOT", tmp_path)
    build_release._build_worker(tmp_path / "dist", tmp_path / "work")
    (cargo, _), (freeze, environment) = commands
    assert cargo[:2] == ["cargo", "build"]
    assert {"--release", "--locked", "--offline", "neubox-scheduler"} <= set(cargo)
    assert Path(cargo[cargo.index("--target-dir") + 1]) == tmp_path / "rust"
    assert Path(environment["NEU_BOX_SCHEDULER_LIBRARY"]) == (
        tmp_path / "rust/release/libneubox_scheduler.so"
    )
    pythonpath = environment["PYTHONPATH"].split(os.pathsep)
    assert pythonpath[0] == str((ROOT / "src").resolve())
    assert "--distpath" in freeze


def test_frozen_worker_contains_migrations_and_self_check_schema9(tmp_path):
    if importlib.util.find_spec("PyInstaller") is None:
        pytest.skip("PyInstaller is not installed in this environment")
    dist = tmp_path / "dist"
    work = tmp_path / "work"
    environment = {
        **os.environ,
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
        "PYINSTALLER_CONFIG_DIR": str(tmp_path / "pyinstaller-cache"),
    }
    # Prove the spec, not a host/editable installation, finds the source.
    environment.pop("PYTHONPATH", None)
    result = subprocess.run(
        [
            sys.executable, "-m", "PyInstaller",
            "--log-level=ERROR", "--clean", "--noconfirm",
            "--distpath", str(dist), "--workpath", str(work),
            str(SPEC),
        ],
        cwd=ROOT, env=environment, capture_output=True, text=True,
        timeout=600,
    )
    assert result.returncode == 0, (result.stdout[-2000:] + result.stderr[-2000:])

    bundle = dist / "neuboxd"
    library = bundle / "_internal" / "libneubox_scheduler.so"
    assert library.is_file()
    migration_dir = bundle / "_internal" / "neu_box" / "migrations"
    assert migration_dir.is_dir()
    sql = sorted(path.name for path in migration_dir.glob("*.sql"))
    assert len(sql) == 9
    assert sql[-1] == "0009_add_task_timeout.sql"

    probe = subprocess.run(
        [str(bundle / "neuboxd"), "__node_maintenance__", "self-check", "--json"],
        capture_output=True, text=True, env=environment, timeout=120,
    )
    assert probe.returncode == 0, probe.stderr[-2000:]
    payload = json.loads(probe.stdout)
    assert payload["role"] == "worker"
    assert payload["schema_version"] == 9
    assert payload["sqlite_version"] == sqlite3.sqlite_version

    # Exercise the real frozen migration runtime, not just migration file counts:
    # fresh DB, seeded v2 priority clamp/data preservation, idempotent rerun,
    # failed-migration rollback and recovery.
    report = frozen_sqlite_gate.verify_worker_runtime(
        bundle, expected_version=sqlite3.sqlite_version,
    )
    assert report["fresh"]["schema"] == 9
    assert report["v2_upgrade"]["priorities"] == {
        "v2-priority-zero": 0,
        "v2-priority-one": 1,
        "v2-priority-five": 1,
    }
    assert report["v2_upgrade"]["idempotent"] is True
    assert report["failed_retry"]["rolled_back_v2"] is True
    assert report["failed_retry"]["retry_recovered"] is True

    # A broken package must fail even when a good source-tree build exists.
    # Keep the separate DB maintenance path usable for diagnosis.
    library.rename(tmp_path / library.name)
    entry = [str(bundle / "neuboxd"), "__node_maintenance__"]
    failure = subprocess.run(
        entry + ["self-check", "--json"], capture_output=True, text=True,
        cwd=ROOT, env=environment, timeout=30,
    )
    assert failure.returncode != 0
    assert "libneubox_scheduler.so" in failure.stderr
    assert "Traceback" not in failure.stderr
    subprocess.run(entry + ["db", "--help"], check=True, env=environment, timeout=30)

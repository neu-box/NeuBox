"""Production worker and migration tests with no Python worker on sys.path."""

import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


build_release = _load("neu_box_build_release", DEPLOY / "build_release.py")
frozen_sqlite_gate = _load(
    "neu_box_frozen_sqlite_gate", DEPLOY / "frozen_sqlite_gate.py",
)


def test_cargo_build_requires_locked_inputs(monkeypatch, tmp_path):
    commands = []
    monkeypatch.setattr(build_release, "BUILD_ROOT", tmp_path)
    monkeypatch.setattr(build_release, "_run", lambda cmd, env: commands.append((cmd, env)))
    monkeypatch.setenv("NEU_BOX_SQLITE_PREFIX", str(tmp_path / "private"))
    binaries = build_release._build_rust(tmp_path / "libbpf.a")
    (cargo, env), = commands
    assert binaries == tmp_path / "cargo/release"
    assert cargo[:2] == ["cargo", "build"]
    assert {
        "--workspace", "--bins", "--release", "--locked", "--offline",
        "--no-default-features",
    } <= set(cargo)
    assert env["SQLITE3_NO_PKG_CONFIG"] == "1"
    assert env["SQLITE3_LIB_DIR"] == str(tmp_path / "private/lib")
    assert env["LIBBPF_STATIC_LIB"] == str(tmp_path / "libbpf.a")


def test_worker_embeds_every_migration_and_runs_outside_the_repo(tmp_path):
    binary = Path(os.environ.get("NEU_BOX_TEST_DAEMON", ROOT / "target/debug/neuboxd"))
    if not binary.is_file():
        subprocess.run(
            ["cargo", "build", "--locked", "--bin", "neuboxd"],
            cwd=ROOT, check=True, timeout=600,
        )
    bundle = tmp_path / "worker"
    bundle.mkdir()
    shutil.copy2(binary, bundle / "neuboxd")
    environment = {"HOME": str(tmp_path), "PATH": os.defpath}
    probe = subprocess.run(
        [str(bundle / "neuboxd"), "__node_maintenance__", "self-check", "--json"],
        cwd=tmp_path, capture_output=True, text=True, env=environment, timeout=60,
    )
    assert probe.returncode == 0, probe.stderr[-2000:]
    payload = json.loads(probe.stdout)
    assert payload["role"] == "worker"
    assert payload["schema_version"] == 9
    assert payload["api_version"] == 2
    assert payload["maintenance_mode"] == "embedded"
    assert "node-local-maintenance" in payload["capabilities"]
    assert len(frozen_sqlite_gate.load_migrations()) == 9
    report = frozen_sqlite_gate.verify_worker_runtime(
        bundle, expected_version=payload["sqlite_version"],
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

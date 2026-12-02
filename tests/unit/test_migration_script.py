"""旧 /opt 迁移脚本的不可变契约（不执行 root/host 操作）。"""

from __future__ import annotations

import importlib.util
import types
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "deploy" / "deb" / "migrate_legacy_opt.py"


def _load():
    spec = importlib.util.spec_from_file_location("neu_box_migrate_legacy", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


migration = _load()


def test_read_env_file_ignores_comments_and_quotes(tmp_path):
    path = tmp_path / "worker.env"
    path.write_text(
        "# comment\n"
        "NEU_BOX_PORT=59075\n"
        'NEU_BOX_DB_PATH="/var/lib/neu-box/worker/neu_box.db"\n'
        "EMPTY=\n",
        encoding="utf-8",
    )
    values = migration.read_env_file(path)
    assert values["NEU_BOX_PORT"] == "59075"
    assert values["NEU_BOX_DB_PATH"] == "/var/lib/neu-box/worker/neu_box.db"
    assert values["EMPTY"] == ""


def test_compare_docker_requires_identical_pid_and_containers():
    before = {
        "docker_pid": "3140",
        "containers": {
            "abc": {"name": "a", "pid": "42", "started_at": "t", "restart_count": "0"},
        },
    }
    after = {
        "docker_pid": "3140",
        "containers": {
            "abc": {"name": "a", "pid": "42", "started_at": "t", "restart_count": "0"},
        },
    }
    migration.compare_docker(before, after)

    changed_pid = dict(after, docker_pid="3141")
    with pytest.raises(migration.MigrationError, match="Docker PID changed"):
        migration.compare_docker(before, changed_pid)

    changed_container = {
        "docker_pid": "3140",
        "containers": {
            "abc": {"name": "a", "pid": "43", "started_at": "t", "restart_count": "0"},
        },
    }
    with pytest.raises(migration.MigrationError, match="containers changed"):
        migration.compare_docker(before, changed_container)


def test_restore_config_preserves_site_values_and_existing_runtime_env(
    monkeypatch, tmp_path,
):
    backup = tmp_path / "backup"
    config_dir = backup / "config"
    config_dir.mkdir(parents=True)
    config = tmp_path / "etc" / "worker.env"
    runtime = tmp_path / "etc" / "runtime.env"
    config.parent.mkdir(parents=True)
    config.write_text("NEW_DEFAULT=1\n", encoding="utf-8")
    runtime.write_text("OLD_DEFAULT=1\n", encoding="utf-8")
    (config_dir / "worker.env").write_text(
        "NEU_BOX_PORT=61234\nSITE=keep\n", encoding="utf-8",
    )
    (config_dir / "runtime.env").write_text(
        "NEU_BOX_DRIVER_HANDLER=/site/handler\n", encoding="utf-8",
    )

    monkeypatch.setattr(migration, "CONFIG", config)
    monkeypatch.setattr(migration, "RUNTIME_CONFIG", runtime)
    migration.restore_config(backup)

    assert config.read_text(encoding="utf-8") == "NEU_BOX_PORT=61234\nSITE=keep\n"
    assert runtime.read_text(encoding="utf-8") == (
        "NEU_BOX_DRIVER_HANDLER=/site/handler\n"
    )
    assert config.stat().st_mode & 0o777 == 0o640


def test_allow_busy_relaxes_only_the_idle_count():
    migration.require_device_baseline(4, 4, 4, False)
    with pytest.raises(migration.MigrationError, match="idle GPU count"):
        migration.require_device_baseline(4, 2, 4, False)

    migration.require_device_baseline(4, 2, 4, True)
    with pytest.raises(migration.MigrationError, match="no idle GPU"):
        migration.require_device_baseline(4, 0, 4, True)
    with pytest.raises(migration.MigrationError, match="GPU total"):
        migration.require_device_baseline(3, 1, 4, True)


def _fake_smi(monkeypatch, *, memory="0\n0\n0\n0\n", apps="", inventory="0\n1\n2\n3\n"):
    calls = []

    def fake_run(argv, **kwargs):
        calls.append(list(argv))
        joined = " ".join(argv)
        if "--query-gpu=index" in joined:
            return types.SimpleNamespace(returncode=0, stdout=inventory, stderr="")
        if "--query-gpu=memory.used" in joined:
            return types.SimpleNamespace(returncode=0, stdout=memory, stderr="")
        if "--query-compute-apps=pid" in joined:
            return types.SimpleNamespace(returncode=0, stdout=apps, stderr="")
        raise AssertionError(joined)

    monkeypatch.setattr(migration, "run", fake_run)
    return calls


def test_busy_device_safety_accepts_low_memory_and_no_compute_processes(monkeypatch):
    calls = _fake_smi(monkeypatch)
    migration.check_gpu_safety(4, True)
    assert any("memory.used" in " ".join(call) for call in calls)
    assert any("compute-apps" in " ".join(call) for call in calls)


def test_busy_device_safety_rejects_high_memory_or_compute_processes(monkeypatch):
    _fake_smi(monkeypatch, memory="0\n0\n250\n0\n")
    with pytest.raises(migration.MigrationError, match="memory.used"):
        migration.check_gpu_safety(4, True)

    _fake_smi(monkeypatch, apps="12345\n")
    with pytest.raises(migration.MigrationError, match="compute processes"):
        migration.check_gpu_safety(4, False)


def test_business_container_guard_rejects_gpu_requests_and_privileged(monkeypatch):
    def fake_run(argv, **kwargs):
        return types.SimpleNamespace(
            returncode=0,
            stdout="id1\tnull\tfalse\t[]\n",
            stderr="",
        )

    monkeypatch.setattr(migration, "run", fake_run)
    migration.check_business_containers_do_not_request_gpus(["id1"])

    for line, message in (
        ('id1\t[{"Count":1}]\tfalse\t[]', "device request"),
        ('id1\tnull\ttrue\t[]', "privileged"),
        ('id1\tnull\tfalse\t[{"PathOnHost":"/dev/nvidia3"}]', "mounts an NVIDIA"),
    ):
        monkeypatch.setattr(
            migration, "run",
            lambda argv, _line=line, **kwargs: types.SimpleNamespace(
                returncode=0, stdout=_line + "\n", stderr="",
            ),
        )
        with pytest.raises(migration.MigrationError, match=message):
            migration.check_business_containers_do_not_request_gpus(["id1"])


def test_script_matches_the_old_worker_idle_contract():
    source = SCRIPT.read_text(encoding="utf-8")
    assert '"completed"' in source
    assert "HTTP_TIMEOUT = 45" in source
    assert 'http_json("http://127.0.0.1:%d/maintenance"' not in source
    assert "active_sandboxes" in source
    assert "schema_version" in source
    assert "bpftool not found" in source
    assert "bpftool cgroup show failed" in source
    assert "--allow-busy-devices" in source


def test_move_old_root_preserves_releases_and_hides_the_stable_symlink(
    monkeypatch, tmp_path,
):
    opt = tmp_path / "opt" / "neu-box"
    release = opt / "releases" / "0.4.1" / "worker"
    release.mkdir(parents=True)
    current = opt / "current"
    current.symlink_to(Path("releases/0.4.1"))
    monkeypatch.setattr(migration, "OLD_ROOT", current)

    moved = migration.move_old_root()
    assert not current.exists()
    assert moved.is_symlink()
    assert moved.resolve() == release.parent.resolve()
    assert (opt / "releases" / "0.4.1").is_dir()


def test_script_is_python38_compatible_and_does_not_embed_credentials():
    source = SCRIPT.read_text(encoding="utf-8")
    # 3.8 不支持的内建泛型/联合类型语法不能出现。
    assert "list[str]" not in source
    assert "dict[str" not in source
    assert " | None" not in source
    for marker in ("sshpass", "password=", "PRIVATE KEY"):
        assert marker.lower() not in source.lower()

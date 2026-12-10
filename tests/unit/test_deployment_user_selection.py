"""Rootless tests for deployment-test user selection and probe privilege drop."""

from __future__ import annotations

import importlib.util
from pathlib import Path
from types import SimpleNamespace

import pytest


ROOT = Path(__file__).resolve().parents[2]
SUPPORT = ROOT / "tests" / "deployment" / "deployment_support.py"


def _load_support():
    spec = importlib.util.spec_from_file_location(
        "neu_box_deployment_support_under_test", SUPPORT,
    )
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


support = _load_support()


def test_default_task_user_prefers_sudo_invoker_when_root(monkeypatch):
    monkeypatch.setattr(support, "current_user", lambda: "root")
    monkeypatch.setattr(
        support, "user_exists",
        lambda name: name in {"root", "alice"},
    )
    monkeypatch.setattr(
        support, "user_uid",
        lambda name: {"root": 0, "alice": 1000, "missing": 1000}[name],
    )
    monkeypatch.setenv("SUDO_USER", "alice")
    assert support.default_task_user() == "alice"

    monkeypatch.setenv("SUDO_USER", "missing")
    assert support.default_task_user() == "root"


def test_default_task_user_keeps_root_without_nonroot_sudo_user(monkeypatch):
    monkeypatch.setattr(support, "current_user", lambda: "root")
    monkeypatch.setattr(
        support, "user_exists", lambda name: name == "root",
    )
    monkeypatch.setattr(support, "user_uid", lambda name: 0)
    monkeypatch.delenv("SUDO_USER", raising=False)
    assert support.default_task_user() == "root"

    monkeypatch.setenv("SUDO_USER", "root")
    assert support.default_task_user() == "root"


def test_default_task_user_keeps_nonroot_even_with_sudo_user(monkeypatch):
    monkeypatch.setattr(support, "current_user", lambda: "alice")
    monkeypatch.setattr(support, "user_exists", lambda name: True)
    monkeypatch.setattr(
        support, "user_uid",
        lambda name: 1000 if name == "alice" else 2000,
    )
    monkeypatch.setenv("SUDO_USER", "bob")
    assert support.default_task_user() == "alice"


def test_probe_privilege_drop_sets_groups_then_gid_then_uid():
    account = SimpleNamespace(pw_name="alice", pw_uid=1000, pw_gid=1001)
    events = []
    support.drop_probe_privileges(
        account, [1001, 2000],
        geteuid=lambda: 0,
        getegid=lambda: 0,
        setgroups=lambda values: events.append(("groups", list(values))),
        setgid=lambda value: events.append(("gid", value)),
        setuid=lambda value: events.append(("uid", value)),
    )
    assert events == [
        ("groups", [1001, 2000]),
        ("gid", 1001),
        ("uid", 1000),
    ]


def test_probe_privilege_drop_rejects_wrong_nonroot_identity():
    account = SimpleNamespace(pw_name="alice", pw_uid=1000, pw_gid=1001)
    support.drop_probe_privileges(
        account, [1001],
        geteuid=lambda: 1000, getegid=lambda: 1001,
        setgroups=lambda _values: pytest.fail("must not change groups as non-root"),
        setgid=lambda _value: pytest.fail("must not change gid as non-root"),
        setuid=lambda _value: pytest.fail("must not change uid as non-root"),
    )
    with pytest.raises(PermissionError):
        support.drop_probe_privileges(
            account, [1001],
            geteuid=lambda: 1000, getegid=lambda: 999,
            setgroups=lambda _values: None,
            setgid=lambda _value: None,
            setuid=lambda _value: None,
        )


def test_probe_device_open_forks_and_drops_to_selected_user(tmp_path):
    deployment = support.Deployment(
        user=support.current_user(),
        config=str(tmp_path / "worker.env"),
        manifest=str(tmp_path / "manifest.json"),
    )
    try:
        assert deployment.probe_device_open("/dev/null") == support.OPEN_OK
    finally:
        deployment.cleanup()

"""SbxManager → native CLI 的策略参数传递。

真正的判定在 BPF 里，规范化/校验在 ``bpf_policy`` 里；这里只确认所有加载路径
（``load_bpf`` 与 ``create``）都把**同一份**策略参数交给 native helper，并且
CPU-only 路径（发现的 major 为 0/None）仍然带上默认受管 major 195。

不启动任何进程：``_run_native`` 被换成记录参数并返回成功结果的替身；
``_device_major`` 直接给值，免得这里也要假 /dev。
"""

from __future__ import annotations

import subprocess

import pytest

from neu_box.config import ConfigError
from neu_box.runtime import sandbox

MANAGED = 'NEU_BOX_BPF_EXTRA_MAJORS'
SHARED = 'NEU_BOX_BPF_SHARED_DEVICES'


@pytest.fixture
def manager(monkeypatch):
    monkeypatch.delenv(MANAGED, raising=False)
    monkeypatch.delenv(SHARED, raising=False)
    instance = sandbox.SbxManager.__new__(sandbox.SbxManager)
    instance._native_path = '/usr/libexec/neu-box/neu-box-sandbox'
    instance.calls = []

    def run_native(*args):
        instance.calls.append(args)
        return subprocess.CompletedProcess(args, 0, '', '')

    instance._run_native = run_native
    return instance


def test_load_uses_the_default_policy(manager, monkeypatch):
    monkeypatch.setattr(manager, '_device_major', lambda: 236)

    assert manager.load_bpf() is True

    assert manager.calls == [
        ('--managed-majors', '195,236', '--shared-devices', '195:255', 'load'),
    ]


def test_load_skips_entirely_when_no_managed_device(manager, monkeypatch):
    """Worker 启动时没有受管设备 → 不加载 BPF（既有行为）。"""
    monkeypatch.setattr(manager, '_device_major', lambda: None)

    assert manager.load_bpf() is True
    assert manager.calls == []


def test_create_passes_the_same_policy_even_without_a_discovered_major(
        manager, monkeypatch):
    """CPU-only 但仍然走到 create 的旧路径: major 0 不能抹掉默认受管 195。"""
    monkeypatch.setattr(manager, '_device_major', lambda: None)
    manager.db = _FakeDatabase()
    manager.lock = _NullLock()
    monkeypatch.setattr(sandbox.os.path, 'isdir', lambda _path: False)

    assert manager.create_sandbox('sbx_a', cpu=2, mem='1g', devices=['195:0']) is True

    assert manager.calls == [
        ('--managed-majors', '195', '--shared-devices', '195:255',
         'create', 'sbx_a', '2', '1g', '195:0'),
    ]


def test_create_uses_the_same_arguments_as_load(manager, monkeypatch):
    monkeypatch.setattr(manager, '_device_major', lambda: 236)
    manager.db = _FakeDatabase()
    manager.lock = _NullLock()
    monkeypatch.setattr(sandbox.os.path, 'isdir', lambda _path: False)

    manager.load_bpf()
    manager.create_sandbox('sbx_b', cpu=1, mem='0', devices=['236:0'])
    manager.load_bpf()

    prefix = ('--managed-majors', '195,236', '--shared-devices', '195:255')
    assert manager.calls[0] == prefix + ('load',)
    assert manager.calls[1][:4] == prefix
    assert manager.calls[2] == prefix + ('load',)


def test_explicit_empty_configuration_reaches_native_as_empty_lists(
        manager, monkeypatch):
    monkeypatch.setenv(MANAGED, '')
    monkeypatch.setenv(SHARED, '')
    monkeypatch.setattr(manager, '_device_major', lambda: 236)

    manager.load_bpf()

    assert manager.calls == [
        ('--managed-majors', '236', '--shared-devices', '', 'load'),
    ]


def test_invalid_policy_prevents_any_native_call(manager, monkeypatch):
    """坏配置必须在这里失败，不能带着半份策略去加载。"""
    monkeypatch.setenv(MANAGED, '195:*')
    monkeypatch.setattr(manager, '_device_major', lambda: 236)

    with pytest.raises(ConfigError):
        manager.load_bpf()
    assert manager.calls == []


def test_over_capacity_policy_prevents_any_native_call(manager, monkeypatch):
    monkeypatch.setenv(
        MANAGED, ','.join(str(300 + index) for index in range(17)))
    monkeypatch.setattr(manager, '_device_major', lambda: 236)

    with pytest.raises(ConfigError, match='上限'):
        manager.load_bpf()
    assert manager.calls == []


class _NullLock:
    def __enter__(self):
        return self

    def __exit__(self, *_exception):
        return False


class _FakeDatabase:
    """只够 ``create_sandbox`` 记录 intent 的 DB 替身。"""

    def __init__(self):
        self.inserted = []

    def get_sandbox(self, _name):
        return None

    def insert_sandbox(self, **values):
        self.inserted.append(values)

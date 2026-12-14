"""Protected-card configuration, evidence and startup ordering."""

from __future__ import annotations

import os
import stat as stat_module
from types import SimpleNamespace

from pathlib import Path

import pytest

from neu_box.config import ConfigError
from neu_box.runtime import bpf_policy, devices, protection
from neu_box.runtime.sandbox import SbxManager


def test_missing_or_empty_configuration_disables_protection(monkeypatch):
    monkeypatch.delenv(protection.PROTECTED_DEVICES_ENV, raising=False)
    assert protection.configured_minors() is None
    assert protection.protected_devices() == ()
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '')
    assert protection.configured_minors() is None
    assert protection.protected_devices() == ()


@pytest.mark.parametrize('value', ['0,0', '-1', 'a', '1.5', '1:x'])
def test_invalid_or_duplicate_minors_are_rejected(monkeypatch, value):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, value)
    with pytest.raises(ConfigError):
        protection.configured_minors()


def test_nonexistent_and_ambiguous_minors_are_rejected(monkeypatch):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '0,2')
    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['195:0'])
    with pytest.raises(ConfigError, match='不存在'):
        protection.protected_devices()
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '0')
    monkeypatch.setattr(devices, 'discover_nodes',
                        lambda: ['195:0', '236:0'])
    with pytest.raises(ConfigError, match='多个 major'):
        protection.protected_devices()


def test_protected_device_cannot_be_shared_or_unmanaged(monkeypatch):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '0')
    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['195:0'])
    monkeypatch.setenv(bpf_policy.SHARED_DEVICES_ENV, '195:0')
    with pytest.raises(ConfigError, match='冲突'):
        protection.protected_devices()
    monkeypatch.setenv(bpf_policy.SHARED_DEVICES_ENV, '195:255')
    with pytest.raises(ConfigError, match='major'):
        bpf_policy.normalize([195], [], [(236, 0)])


def test_unified_proc_cgroup_path_matches_recovered_owner():
    assert protection._owner_for_cgroup(
        '/sandbox_sbx_user_task-1.slice', ['sbx_user_task-1.slice'],
    ) == 'sbx_user_task-1.slice'
    assert protection._owner_for_cgroup(
        '/system.slice/sandbox_x', ['x'],
    ) is None


def test_unreadable_proc_evidence_fails_closed(monkeypatch):
    monkeypatch.setattr(protection, '_legitimate_owners',
                        lambda *_a, **_k: {})
    monkeypatch.setattr(protection.os, 'listdir',
                        lambda _path: (_ for _ in ()).throw(PermissionError()))
    violations = protection.preexisting_access_violations(
        ['195:0'], proc_root='/proc',
    )
    assert violations and '无法读取' in violations[0]


def test_fd_holder_is_matched_by_rdev_not_alias_path(monkeypatch):
    def fake_listdir(path):
        if path == '/proc':
            return ['123']
        if path == '/proc/123/fd':
            return ['7']
        raise OSError(path)

    mode = stat_module.S_IFCHR | 0o600
    monkeypatch.setattr(protection.os, 'listdir', fake_listdir)
    monkeypatch.setattr(
        protection.os, 'stat',
        lambda _path: SimpleNamespace(
            st_mode=mode, st_rdev=os.makedev(195, 0)),
    )
    assert protection._fd_holders({'195:0'}, '/proc') == [(123, '195:0')]


def test_recovered_owner_requires_actual_reservations_and_identity(
        monkeypatch):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '0')
    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['195:0'])

    class DB:
        @staticmethod
        def list_sandboxes():
            return [{
                'name': 'sbx_x', 'state': 'ACTIVE', 'devices': ['195:0'],
            }]

    monkeypatch.setattr(protection.Database, 'get_instance',
                        staticmethod(lambda: DB()))
    monkeypatch.setattr(protection.os.path, 'isdir', lambda _p: True)
    monkeypatch.setattr(protection, '_stored_cgroup_id', lambda _n: 7)
    monkeypatch.setattr(protection, '_live_cgroup_id', lambda _n: 7)
    assert protection._legitimate_owners(
        {'195:0'}, lambda _name, _cgid: {'195:0'},
    ) == {'sbx_x': {'195:0'}}
    with pytest.raises(protection.ProtectionEvidenceError, match='账本不一致'):
        protection._legitimate_owners(
            {'195:0'}, lambda _name, _cgid: {'195:1'},
        )


def test_busy_card_needs_verified_device_attribution(monkeypatch):
    monkeypatch.setattr(protection, '_legitimate_owners',
                        lambda *_a, **_k: {'sbx_x': {'195:0'}})
    monkeypatch.setattr(protection, '_fd_holders', lambda *_a, **_k: [])
    monkeypatch.setattr(protection, '_vendor_process_pids',
                        lambda _p: {'195:0': []})
    monkeypatch.setattr(protection.devices, 'external_busy',
                        lambda: {'195:0'})
    violations = protection.preexisting_access_violations(
        ['195:0'], reservation_lookup=lambda *_: {'195:0'},
    )
    assert any('没有可归属' in item for item in violations)

    monkeypatch.setattr(protection, '_vendor_process_pids',
                        lambda _p: {'195:0': [42]})
    monkeypatch.setattr(protection, '_pid_cgroup',
                        lambda _pid, _root: '/sandbox_sbx_x')
    assert protection.preexisting_access_violations(
        ['195:0'], reservation_lookup=lambda *_: {'195:0'},
    ) == []


def test_one_foreign_vendor_pid_is_not_excused_by_a_legitimate_holder(
        monkeypatch):
    monkeypatch.setattr(protection, '_legitimate_owners',
                        lambda *_a, **_k: {'sbx_x': {'195:0'}})
    monkeypatch.setattr(protection, '_fd_holders', lambda *_a, **_k: [])
    monkeypatch.setattr(protection, '_vendor_process_pids',
                        lambda _p: {'195:0': [42, 43]})
    monkeypatch.setattr(
        protection, '_pid_cgroup',
        lambda pid, _root: '/sandbox_sbx_x' if pid == 42 else '/system.slice/x',
    )
    monkeypatch.setattr(protection.devices, 'external_busy',
                        lambda: {'195:0'})
    violations = protection.preexisting_access_violations(
        ['195:0'], reservation_lookup=lambda *_: {'195:0'},
    )
    assert any('PID 43' in item for item in violations), violations


def test_startup_validates_before_and_after_native_load(monkeypatch):
    monkeypatch.setattr(protection, 'protected_devices',
                        lambda: ('195:0',))
    phases = []
    monkeypatch.setattr(
        protection, 'verify_protected_pool',
        lambda _protected, *, phase, **kwargs: phases.append(phase),
    )
    calls = []

    manager = SbxManager.__new__(SbxManager)
    manager._native_path = '/usr/libexec/neu-box/neu-box-sandbox'

    def run_native(*args):
        calls.append(args)
        return SimpleNamespace(returncode=0, stderr='')
    manager._run_native = run_native
    monkeypatch.setattr(manager, '_device_major', lambda: 195)

    assert manager.load_bpf() is True
    assert phases == ['加载保护池前', '保护池生效后']
    assert calls[0][:2] == ('--managed-majors', '195')
    assert '--protected-devices' in calls[0]
    assert calls[0][calls[0].index('--protected-devices') + 1] == '195:0'
    assert calls[0][-1] == 'load'


def test_new_install_profiles_explicitly_enable_two_card_pool():
    root = Path(__file__).resolve().parents[2]
    for profile in ('nvidia', 'ascend'):
        text = (root / 'deploy' / 'config' / profile / 'worker.env.example').read_text(
            encoding='utf-8')
        assert 'NEU_BOX_PROTECTED_DEVICES=auto' in text, profile

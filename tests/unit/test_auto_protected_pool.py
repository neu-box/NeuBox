"""Auto 50% protected-pool selection/startup safety."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from neu_box.config import ConfigError
from neu_box.runtime import bpf_policy, devices, protection


def _managed(count):
    return [f'234:{minor}' for minor in range(count)]


def _vendor(count, *, busy=(), free=(), mapping=True, visible=True, procs=False):
    rows = []
    for minor in range(count):
        rows.append({
            'npu_id': minor, 'chip_id': 0, 'pci_bus_id': f'{minor:02x}:00.0',
            'visible': visible, 'busy': minor in busy or minor not in free,
            'mapping_certain': mapping, 'processes_known': True,
            'processes': [{'pid': 4242}] if procs and minor in free else [],
            'memory_total_mb': 100, 'memory_used_mb': 1,
            'utilization_percent': 0,
        })
    return {'vendor': 'ascend', 'total': count,
            'busy_ids': [minor for minor in range(count) if minor in busy or minor not in free],
            'devices': rows}


def _install(monkeypatch, count, vendor, holders=()):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, 'auto')
    monkeypatch.setattr(devices, 'discover_nodes', lambda: _managed(count))
    monkeypatch.setattr(devices, 'info_script_data',
                        lambda timeout=10, details=False: vendor)
    monkeypatch.setattr(protection, '_fd_holders',
                        lambda keys, proc_root='/proc': list(holders))
    protection.reset_cache()


@pytest.mark.parametrize('count,required', [(1, 1), (2, 1), (3, 2), (7, 4), (8, 4)])
def test_auto_rounding_uses_total_managed_physical_cards(monkeypatch, count, required):
    vendor = _vendor(count, free=set(range(count)))
    _install(monkeypatch, count, vendor)
    chosen = protection.protected_devices()
    assert len(chosen) == required
    assert chosen == tuple(f'234:{minor}' for minor in range(required))


def test_auto_requires_enough_verified_free_and_never_preempts(monkeypatch):
    # 8 managed, only 3 free -> ceil(8/2)=4 required -> startup failure.
    vendor = _vendor(8, busy={0, 1, 2, 3, 4}, free={5, 6, 7})
    _install(monkeypatch, 8, vendor)
    with pytest.raises(ConfigError, match='需要 4 张空闲卡'):
        protection.protected_devices()


def test_auto_unknown_vendor_mapping_probe_and_held_fd_fail_closed(monkeypatch):
    _install(monkeypatch, 8, None)
    with pytest.raises(ConfigError, match='厂商明细'):
        protection.protected_devices()

    vendor = _vendor(8, free=set(range(8)), mapping=False)
    _install(monkeypatch, 8, vendor)
    with pytest.raises(ConfigError, match='需要 4 张空闲卡'):
        protection.protected_devices()

    vendor = _vendor(8, free=set(range(8)))
    _install(monkeypatch, 8, vendor, holders=[(123, '234:4')])
    chosen = protection.protected_devices()
    assert len(chosen) == 4
    assert '234:4' not in chosen


def test_auto_pool_is_stable_after_first_selection(monkeypatch):
    vendor = _vendor(8, free=set(range(8)))
    _install(monkeypatch, 8, vendor)
    first = protection.protected_devices()
    # Vendor state changes after startup; the selected pool must remain stable.
    monkeypatch.setattr(devices, 'info_script_data',
                        lambda timeout=10, details=False: _vendor(
                            8, busy=set(range(8)), free=set()))
    assert protection.protected_devices() == first
    assert len(first) == 4


def test_auto_native_arguments_contain_exact_chosen_four(monkeypatch):
    vendor = _vendor(8, free=set(range(3, 8)), busy={0, 1, 2})
    _install(monkeypatch, 8, vendor)
    chosen = protection.protected_devices()
    args = bpf_policy.native_arguments(234, [
        tuple(int(part) for part in device.split(':', 1)) for device in chosen
    ])
    protected_arg = args[args.index('--protected-devices') + 1]
    assert protected_arg.split(',') == list(chosen)
    assert len(chosen) == 4


def test_auto_cache_reset_allows_a_fresh_reboot_inventory(monkeypatch):
    vendor = _vendor(8, free=set(range(8)))
    _install(monkeypatch, 8, vendor)
    first = protection.protected_devices()
    protection.reset_cache()
    monkeypatch.setattr(devices, 'info_script_data',
                        lambda timeout=10, details=False: _vendor(
                            8, busy={0, 1, 2, 3}, free={4, 5, 6, 7}))
    second = protection.protected_devices()
    assert first != second
    assert second == ('234:4', '234:5', '234:6', '234:7')


def test_legacy_explicit_mode_still_deliberate(monkeypatch):
    monkeypatch.setenv(protection.PROTECTED_DEVICES_ENV, '0')
    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['234:0', '234:1'])
    assert protection.configured_mode() == 'explicit'
    assert protection.protected_devices() == ('234:0',)


def test_auto_rejects_bool_float_negative_ids_and_unknown_process_evidence(monkeypatch):
    vendor = _vendor(8, free=set(range(8)))
    for row in vendor['devices']:
        if row['npu_id'] in (0, 1, 2, 3):
            row['npu_id'] = {0: True, 1: 1.5, 2: -1, 3: '4'}[row['npu_id']]
    _install(monkeypatch, 8, vendor)
    with pytest.raises(ConfigError, match='需要 4 张空闲卡'):
        protection.protected_devices()

    vendor = _vendor(8, free=set(range(8)))
    for row in vendor['devices']:
        row.pop('processes_known', None)
    _install(monkeypatch, 8, vendor)
    with pytest.raises(ConfigError, match='需要 4 张空闲卡'):
        protection.protected_devices()

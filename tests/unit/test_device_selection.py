"""Shared NVIDIA-neutral automatic device selection (NUMA preference)."""

from __future__ import annotations

import os
from pathlib import Path

from neu_box.runtime import numa
from neu_box.scheduling import resources
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling.selection import select_devices
from neu_box.scheduling.window import _candidate_devices


def _install(monkeypatch, mapping):
    monkeypatch.setattr(
        'neu_box.scheduling.selection.numa.device_numa_nodes',
        lambda devices, vendor_bdf=None, sys_root='/sys': {
            device: mapping.get(device) for device in devices
        },
    )
    monkeypatch.setattr(
        'neu_box.scheduling.selection.vendor.pci_bus_ids', lambda: {},
    )


def test_same_node_preference_wins_even_when_lower_node_is_partial(monkeypatch):
    free = ['234:0', '234:1', '234:2']
    _install(monkeypatch, {'234:0': 1, '234:1': 1, '234:2': 0})
    assert select_devices(None, 2, free) == ['234:0', '234:1']


def test_interleaved_minors_are_grouped_by_numa_node(monkeypatch):
    free = ['234:0', '234:1', '234:2', '234:3']
    _install(monkeypatch, {
        '234:0': 1, '234:1': 0, '234:2': 1, '234:3': 0,
    })
    # Both nodes have two cards; the lowest known node id wins.
    assert select_devices(None, 2, free) == ['234:1', '234:3']


def test_immediate_cross_node_fallback_is_deterministic(monkeypatch):
    free = ['234:3', '234:2', '234:1', '234:0']
    _install(monkeypatch, {
        '234:0': 1, '234:1': 0, '234:2': 1, '234:3': 0,
    })
    # No node has three cards: known nodes ascending, then minor.
    assert select_devices(None, 3, free) == ['234:1', '234:3', '234:0']
    assert select_devices(None, 3, free) == ['234:1', '234:3', '234:0']


def test_unknown_and_minus_one_are_never_grouped_as_a_real_node(monkeypatch):
    free = ['234:0', '234:1', '234:2', '234:3']
    _install(monkeypatch, {
        '234:0': 0, '234:1': None, '234:2': None, '234:3': -1,
    })
    # Known node cards come first, but unknown cards are not claimed to be a
    # single node; the fallback is still deterministic by minor.
    assert select_devices(None, 2, free) == ['234:0', '234:1']
    assert select_devices(None, 3, free) == ['234:0', '234:1', '234:2']


def test_partial_mapping_and_unreadable_topology_fall_back_safely(monkeypatch):
    free = ['234:2', '234:1', '234:0']
    _install(monkeypatch, {'234:1': 2})
    assert select_devices(None, 2, free) == ['234:1', '234:0']

    monkeypatch.setattr(
        'neu_box.scheduling.selection.numa.device_numa_nodes',
        lambda *_args, **_kwargs: (_ for _ in ()).throw(OSError('unreadable')),
    )
    assert select_devices(None, 2, free) == ['234:0', '234:1']


def test_explicit_ids_are_unchanged_and_busy_cards_are_excluded_by_input(
        monkeypatch):
    _install(monkeypatch, {'234:1': 1, '234:2': 1})
    assert select_devices(['234:9', '234:0'], 3, ['234:1', '234:2']) == [
        '234:9', '234:0',
    ]
    # ``free`` already had busy cards removed by the allocator.
    assert select_devices(None, 2, ['234:2', '234:1']) == ['234:1', '234:2']


def test_numa_sysfs_missing_minus_one_and_vendor_fallback(tmp_path):
    sys_root = tmp_path / 'sys'
    pci = sys_root / 'bus' / 'pci' / 'devices'
    (pci / '0000:3b:00.0').mkdir(parents=True)
    (pci / '0000:3b:00.0' / 'numa_node').write_text('1\n', encoding='ascii')
    (pci / '0000:3c:00.0').mkdir(parents=True)
    (pci / '0000:3c:00.0' / 'numa_node').write_text('-1\n', encoding='ascii')
    (pci / '0000:3d:00.0').mkdir(parents=True)
    (pci / '0000:3d:00.0' / 'numa_node').write_text('not-a-number\n',
                                                     encoding='ascii')
    char = sys_root / 'dev' / 'char'
    (char / '234:0').mkdir(parents=True)
    (char / '234:0' / 'device').symlink_to(pci / '0000:3b:00.0')
    (char / '234:1').mkdir(parents=True)
    (char / '234:1' / 'device').symlink_to(pci / '0000:3c:00.0')
    (char / '234:2').mkdir(parents=True)
    (char / '234:2' / 'device').symlink_to(pci / '0000:3d:00.0')

    numa.reset_cache()
    assert numa.device_numa_node('234:0', sys_root=str(sys_root)) == 1
    assert numa.device_numa_node('234:1', sys_root=str(sys_root)) is None
    assert numa.device_numa_node('234:2', sys_root=str(sys_root)) is None
    assert numa.device_numa_node('234:3', sys_root=str(sys_root)) is None
    assert numa.device_numa_node(
        '234:3', vendor_bdf='0000:3b:00.0', sys_root=str(sys_root),
    ) == 1
    assert numa.bdf_from_sysfs('234:9', sys_root=str(sys_root)) is None


class _Sbx:
    def __init__(self):
        self.created = []

    def allocation_guard(self):
        class Guard:
            def __enter__(self):
                return self

            def __exit__(self, *_exc):
                return False
        return Guard()

    def create_sandbox(self, name, *, cpu, mem, devices):
        self.created.append((name, list(devices or [])))
        return True


def test_planner_and_executor_use_the_same_selection(monkeypatch):
    free = ['234:0', '234:1', '234:2', '234:3']
    _install(monkeypatch, {
        '234:0': 1, '234:1': 0, '234:2': 1, '234:3': 0,
    })
    sbx = _Sbx()
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sbx))
    monkeypatch.setattr(resources, 'free_devices', lambda *a, **k: list(free))

    planned = _candidate_devices({'device_ids': [], 'device_num': 2}, free)
    allocated = resources.allocate('u', 't', device_num=2)
    assert planned == allocated['devices'] == ['234:1', '234:3']

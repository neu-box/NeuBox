"""Vendor identity normalization / retry contract tests (no real vendor calls)."""

from __future__ import annotations

from pathlib import Path

from neu_box.runtime import devices, numa, vendor
from neu_box.scheduling import selection
from neu_box.scheduling.selection import select_devices


def _entry(npu=None, minor=None, bdf=None, certain=True, **extra):
    row = {}
    if npu is not None:
        row['npu_id'] = npu
    if minor is not None:
        row['minor'] = minor
    if bdf is not None:
        row['pci_bus_id'] = bdf
    if certain is not None:
        row['mapping_certain'] = certain
    row.update(extra)
    return row


def _install(monkeypatch, rows, managed):
    monkeypatch.setattr(
        vendor.devices, 'info_script_data',
        lambda timeout=10, details=False: {'total': len(rows), 'devices': rows},
    )
    monkeypatch.setattr(
        vendor.devices, 'discover_nodes',
        lambda: [f'234:{minor}' for minor in managed],
    )
    vendor.reset_cache()
    numa.reset_cache()


def _sysfs(tmp_path: Path, nodes: dict[str, int]) -> Path:
    for bdf, node in nodes.items():
        path = tmp_path / 'bus' / 'pci' / 'devices' / bdf
        path.mkdir(parents=True)
        (path / 'numa_node').write_text(f'{node}\n', encoding='ascii')
    return tmp_path


def test_ascend_npu_id_only_maps_to_physical_minor_and_canonical_bdf(monkeypatch):
    rows = [
        _entry(npu=3, bdf='82:00.0', certain=True),
        _entry(npu=4, bdf='01:00.0', certain=True),
        _entry(npu=5, bdf='02:00.0', certain=True),
        _entry(npu=6, bdf='41:00.0', certain=True),
        _entry(npu=7, bdf='42:00.0', certain=True),
    ]
    _install(monkeypatch, rows, range(8))
    mapping = vendor.pci_bus_ids()
    assert mapping['234:3'] == '0000:82:00.0'
    assert mapping['234:4'] == '0000:01:00.0'
    assert mapping['234:5'] == '0000:02:00.0'
    assert '234:0' not in mapping  # missing row stays unknown/retryable


def test_real_ascend_mapping_flows_through_sysfs_to_select_4_5_not_3_4(
        monkeypatch, tmp_path):
    rows = [
        _entry(npu=3, bdf='82:00.0'),
        _entry(npu=4, bdf='01:00.0'),
        _entry(npu=5, bdf='02:00.0'),
        _entry(npu=6, bdf='41:00.0'),
        _entry(npu=7, bdf='42:00.0'),
    ]
    _install(monkeypatch, rows, range(8))
    mapping = vendor.pci_bus_ids()
    sys_root = _sysfs(tmp_path, {
        '0000:82:00.0': 4,
        '0000:01:00.0': 0,
        '0000:02:00.0': 0,
        '0000:41:00.0': 2,
        '0000:42:00.0': 2,
    })
    real_numa = numa.device_numa_nodes

    def fake_numa(items, vendor_bdf=None, sys_root_ignored='/sys'):
        return real_numa(items, vendor_bdf=mapping, sys_root=str(sys_root))

    monkeypatch.setattr(selection.numa, 'device_numa_nodes', fake_numa)
    monkeypatch.setattr(selection.vendor, 'pci_bus_ids', lambda: mapping)
    assert select_devices(None, 2, ['234:3', '234:4', '234:5']) == [
        '234:4', '234:5',
    ]


def test_nvidia_minor_semantics_still_work(monkeypatch):
    rows = [
        _entry(minor=0, bdf='3b:00.0', certain=None),
        _entry(minor=1, bdf='3c:00.0', certain=None),
    ]
    _install(monkeypatch, rows, [0, 1])
    mapping = vendor.pci_bus_ids()
    assert mapping == {
        '234:0': '0000:3b:00.0',
        '234:1': '0000:3c:00.0',
    }


def test_uncertain_ambiguous_malformed_and_conflicting_rows_are_not_guessed(
        monkeypatch):
    rows = [
        _entry(npu=0, bdf='01:00.0', certain=False),       # explicit uncertain
        _entry(npu=1, bdf='02:00.0', certain=True),
        _entry(npu=1, bdf='03:00.0', certain=True),       # duplicate conflict
        _entry(minor=2, npu=3, bdf='04:00.0'),             # conflicting ids
        _entry(npu='bad', bdf='05:00.0'),                  # malformed id
        _entry(npu=4, bdf='06:00.0', identity_ambiguous=True),
        _entry(npu=5, bdf='07:00.0'),
        _entry(npu=6, bdf='07:00.0'),                      # same BDF, two minors
    ]
    _install(monkeypatch, rows, range(7))
    mapping = vendor.pci_bus_ids()
    assert '234:0' not in mapping
    assert '234:1' not in mapping
    assert '234:2' not in mapping and '234:3' not in mapping
    assert '234:4' not in mapping
    assert '234:5' not in mapping and '234:6' not in mapping


def test_partial_then_full_probe_retries_and_then_caches_stable_mapping(
        monkeypatch):
    calls = []
    full = [
        _entry(npu=4, bdf='01:00.0'),
        _entry(npu=5, bdf='02:00.0'),
    ]
    datasets = [
        {'devices': []},
        {'devices': full[:1]},
        {'devices': full},
    ]

    def fake(timeout=10, details=False):
        calls.append(1)
        return datasets[min(len(calls) - 1, len(datasets) - 1)]

    monkeypatch.setattr(vendor.devices, 'info_script_data', fake)
    monkeypatch.setattr(vendor.devices, 'discover_nodes',
                        lambda: ['234:4', '234:5'])
    vendor.reset_cache()
    assert vendor.pci_bus_ids() == {}
    assert len(calls) == 1
    assert vendor.pci_bus_ids() == {'234:4': '0000:01:00.0'}
    assert len(calls) == 2
    assert vendor.pci_bus_ids() == {
        '234:4': '0000:01:00.0', '234:5': '0000:02:00.0',
    }
    assert len(calls) == 3
    # Complete stable topology is cached; an invalid later probe does not erase it.
    monkeypatch.setattr(vendor.devices, 'info_script_data',
                        lambda timeout=10, details=False: {'devices': []})
    assert vendor.pci_bus_ids() == {
        '234:4': '0000:01:00.0', '234:5': '0000:02:00.0',
    }
    assert len(calls) == 3

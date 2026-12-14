"""Cold-start telemetry NUMA regression: vendor npu_id + short BDF -> sysfs."""

from __future__ import annotations

from pathlib import Path

from flask import Flask

from neu_box.api.devices import devices_bp
from neu_box.runtime import devices, numa, protection, telemetry, vendor
from neu_box.scheduling import selection
from neu_box.scheduling.selection import select_devices


def _sysfs(tmp_path: Path, nodes: dict[str, int]) -> Path:
    for bdf, node in nodes.items():
        path = tmp_path / 'bus' / 'pci' / 'devices' / bdf
        path.mkdir(parents=True, exist_ok=True)
        (path / 'numa_node').write_text(f'{node}\n', encoding='ascii')
    return tmp_path


def _managed(minors=range(6)):
    return [(f'/dev/davinci{minor}', f'234:{minor}') for minor in minors]


def _vendor(short_bdfs: dict[int, str]):
    rows = []
    for minor in range(6):
        rows.append({
            'npu_id': minor,
            'chip_id': 0,
            'pci_bus_id': short_bdfs.get(minor, f'{minor:02x}:01.0'),
            'visible': True,
            'busy': minor in (0, 1, 2),
            'mapping_certain': True,
            'processes_known': True,
            'processes': [],
            'memory_total_mb': 1000,
            'memory_used_mb': 1,
            'utilization_percent': 0,
        })
    return {'vendor': 'ascend', 'total': 6, 'busy_ids': [0, 1, 2], 'devices': rows}


def _collect(monkeypatch, tmp_path, short_bdfs):
    fake = _sysfs(tmp_path, {
        '0000:c1:00.0': 6, '0000:c2:00.0': 6, '0000:81:00.0': 4,
        '0000:82:00.0': 4, '0000:01:00.0': 0, '0000:02:00.0': 0,
    })
    real = numa.device_numa_nodes
    monkeypatch.setattr(
        numa, 'device_numa_nodes',
        lambda items, vendor_bdf=None, sys_root='/sys': real(
            items, vendor_bdf=vendor_bdf, sys_root=str(fake)),
    )
    monkeypatch.setattr(protection, 'protected_devices',
                        lambda: ('234:4', '234:5'))
    numa.reset_cache()
    vendor.reset_cache()
    return telemetry.collect_snapshot(
        script_data=_vendor(short_bdfs), managed=_managed(), reservations=[],
    )


def test_telemetry_first_cold_start_resolves_short_npu_bdfs(monkeypatch, tmp_path):
    snapshot = _collect(monkeypatch, tmp_path, {4: '01:00.0', 5: '02:00.0'})
    cards = {card['minor']: card for card in snapshot['devices']}
    assert cards[4]['pci_bus_id'] == '01:00.0'  # raw vendor display retained
    assert cards[5]['pci_bus_id'] == '02:00.0'
    assert cards[4]['numa_node'] == 0
    assert cards[5]['numa_node'] == 0
    assert numa._cache.get('234:4') == 0
    assert numa._cache.get('234:5') == 0


def test_api_propagates_corrected_numa(monkeypatch, tmp_path):
    snapshot = _collect(monkeypatch, tmp_path, {4: '01:00.0', 5: '02:00.0'})
    monkeypatch.setattr(telemetry, 'get_snapshot', lambda force=False: snapshot)
    app = Flask(__name__)
    app.register_blueprint(devices_bp)
    body = app.test_client().get('/devices?refresh=1').get_json()
    cards = {card['minor']: card for card in body['devices']}
    assert cards[4]['numa_node'] == 0
    assert cards[5]['numa_node'] == 0


def test_scheduler_after_telemetry_and_cold_cache(monkeypatch, tmp_path):
    fake = _sysfs(tmp_path, {
        '0000:82:00.0': 4, '0000:01:00.0': 0, '0000:02:00.0': 0,
    })
    # Telemetry first (cold), then scheduler cold after explicit cache reset.
    _collect(monkeypatch, tmp_path, {4: '01:00.0', 5: '02:00.0'})
    numa.reset_cache()
    vendor.reset_cache()
    monkeypatch.setattr(
        vendor.devices, 'info_script_data',
        lambda timeout=10, details=False: _vendor({4: '01:00.0', 5: '02:00.0'}),
    )
    monkeypatch.setattr(
        vendor.devices, 'discover_nodes',
        lambda: [f'234:{minor}' for minor in range(6)],
    )
    mapping = vendor.pci_bus_ids()
    assert mapping['234:4'] == '0000:01:00.0'
    assert mapping['234:5'] == '0000:02:00.0'
    real = numa.device_numa_nodes
    monkeypatch.setattr(
        selection.numa, 'device_numa_nodes',
        lambda items, vendor_bdf=None, sys_root='/sys': real(
            items, vendor_bdf=mapping, sys_root=str(fake)),
    )
    monkeypatch.setattr(selection.vendor, 'pci_bus_ids', lambda: mapping)
    assert select_devices(None, 2, ['234:3', '234:4', '234:5']) == ['234:4', '234:5']


def test_invalid_mapping_is_not_cache_warmed(monkeypatch, tmp_path):
    snapshot = _collect(monkeypatch, tmp_path, {4: 'not-a-bdf', 5: '02:00.0'})
    cards = {card['minor']: card for card in snapshot['devices']}
    assert cards[4]['numa_node'] is None
    assert '234:4' not in numa._cache
    # Later valid evidence is retried and resolves.
    snapshot = _collect(monkeypatch, tmp_path, {4: '01:00.0', 5: '02:00.0'})
    cards = {card['minor']: card for card in snapshot['devices']}
    assert cards[4]['numa_node'] == 0


def test_nvidia_domain_forms_and_unknown_remain_conservative(tmp_path):
    fake = _sysfs(tmp_path, {'0000:3b:00.0': 1, '0000:3c:00.0': -1})
    assert numa.numa_node_for_bdf('0000:3b:00.0', str(fake)) == 1
    assert numa.numa_node_for_bdf('00000000:3b:00.0', str(fake)) == 1
    assert vendor.normalize_bdf('00000000:3b:00.0') == '0000:3b:00.0'
    assert vendor.normalize_bdf('3c:00.0') == '0000:3c:00.0'
    assert numa.numa_node_for_bdf('3c:00.0', str(fake)) is None  # -1
    assert numa.numa_node_for_bdf('missing:00.0', str(fake)) is None
    assert vendor.normalize_bdf('not-a-bdf') is None

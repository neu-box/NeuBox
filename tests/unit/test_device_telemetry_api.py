"""Worker /devices 与 /status.device_telemetry 的向后兼容契约。"""

from flask import Flask

from neu_box.api.devices import devices_bp
from neu_box.api.status import NodeManager, status_bp
from neu_box.runtime import telemetry


SNAPSHOT = {
    'available': True,
    'reason': None,
    'vendor': 'nvidia',
    'collected_at': 1700000000.0,
    'age_seconds': 0.2,
    'stale': False,
    'devices': [{
        'minor': 0,
        'path': '/dev/nvidia0',
        'device': '195:0',
        'vendor': 'nvidia',
        'pci_bus_id': '3b:00.0',
        'uuid': 'GPU-a',
        'npu_id': None,
        'chip_id': None,
        'vendor_visible': True,
        'busy': False,
        'scheduler_free': True,
        'memory_total_mb': 1000,
        'memory_used_mb': 250,
        'memory_used_percent': 25.0,
        'utilization_percent': 40,
        'metrics_available': True,
        'mapping_certain': True,
        'processes_known': True,
        'processes_coverage': 'compute',
        'processes': [{
            'pid': 10, 'uid': 1000, 'user': 'alice',
            'user_available': True, 'name': 'python',
            'name_available': True, 'alive': True, 'memory_mb': 250,
        }],
        'users': ['alice'],
        'reservations': [],
    }],
}


def _app():
    app = Flask(__name__)
    app.register_blueprint(devices_bp)
    app.register_blueprint(status_bp)
    return app


def test_devices_endpoint_and_refresh_flag(monkeypatch):
    calls = []

    def snapshot(force=False):
        calls.append(force)
        return SNAPSHOT

    monkeypatch.setattr(telemetry, 'get_snapshot', snapshot)
    client = _app().test_client()

    response = client.get('/devices')
    assert response.status_code == 200
    assert response.get_json()['devices'][0]['memory_used_percent'] == 25.0

    response = client.get('/devices?refresh=1')
    assert response.status_code == 200
    assert calls == [False, True]


def test_status_keeps_old_fields_and_adds_optional_telemetry(monkeypatch):
    class DummyQueue:
        @staticmethod
        def maintenance_status():
            return {'quiet': True}

        @classmethod
        def get_instance(cls):
            return cls()

    from neu_box.api import status as status_module

    monkeypatch.setattr(status_module, 'TaskQueue', DummyQueue)
    monkeypatch.setattr(status_module.NodeManager, '_instance', None)
    monkeypatch.setattr(status_module.NodeManager, 'cpu_info',
                        lambda self: (8, 7.5))
    monkeypatch.setattr(status_module.NodeManager, 'mem_info',
                        staticmethod(lambda: (1024, 512)))
    monkeypatch.setattr(status_module.NodeManager, 'device_info',
                        staticmethod(lambda _telemetry=None: {
                            'total': 1, 'idle': 1, 'dev_status': {0: 0},
                        }))
    monkeypatch.setattr(status_module.NodeManager, 'telemetry_info',
                        staticmethod(lambda: SNAPSHOT))
    monkeypatch.setattr(status_module.NodeManager, 'active_sandbox_count',
                        staticmethod(lambda: 0))

    response = _app().test_client().get('/status')
    assert response.status_code == 200
    body = response.get_json()

    # 旧字段/语义保持不变。
    assert body['total_devices'] == 1
    assert body['idle_devices'] == 1
    assert body['dev_status'] == {'0': 0}
    assert body['total_cpu'] == 8
    assert body['idle_cpu'] == 7.5
    # 新增字段是可选的附加信息。
    assert body['device_telemetry']['devices'][0]['users'] == ['alice']
    assert body['device_telemetry']['stale'] is False


def test_status_telemetry_failure_does_not_break_status(monkeypatch):
    from neu_box.api import status as status_module

    def broken():
        raise RuntimeError('boom')

    monkeypatch.setattr(telemetry, 'get_snapshot', broken)

    info = NodeManager.telemetry_info()

    assert info['available'] is False
    assert info['reason'] == 'collection_failed'
    assert info['devices'] == []


def test_dev_status_is_display_cache_plus_fresh_allocations(monkeypatch):
    from neu_box.api import status as status_module
    from neu_box.runtime import devices
    from neu_box.scheduling import resources

    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['195:0', '195:1'])
    monkeypatch.setattr(resources, 'allocated_devices', lambda: {'195:1'})
    # 展示路径不能再跑一次厂商脚本；external_busy 属于分配路径。
    monkeypatch.setattr(devices, 'external_busy',
                        lambda: (_ for _ in ()).throw(AssertionError('不能调用')))

    fresh = {
        'available': True, 'stale': False,
        'devices': [
            {'minor': 0, 'scheduler_free': True},
            {'minor': 1, 'scheduler_free': True},
        ],
    }
    info = NodeManager.device_info(fresh)
    assert info == {
        'total': 2, 'idle': 1, 'dev_status': {0: 0, 1: 1},
    }

    for unknown in (
        {'available': False, 'stale': False, 'devices': []},
        {'available': True, 'stale': True, 'devices': [
            {'minor': 0, 'scheduler_free': True},
            {'minor': 1, 'scheduler_free': True},
        ]},
    ):
        info = NodeManager.device_info(unknown)
        assert info['idle'] == 0
        assert info['dev_status'] == {0: 1, 1: 1}

    def broken_allocations():
        raise RuntimeError('db unavailable')

    monkeypatch.setattr(resources, 'allocated_devices', broken_allocations)
    info = NodeManager.device_info(fresh)
    assert info['idle'] == 0
    assert info['dev_status'] == {0: 1, 1: 1}

"""设备遥测：物理卡映射、外部/多用户、预留、失败与缓存。

全部用纯 fixture：不跑真厂商命令、不读真 /proc、不碰真 DB。
"""

import threading

import pytest

from neu_box.runtime import telemetry


MANAGED = [('/dev/nvidia0', '195:0'), ('/dev/nvidia1', '195:1')]


@pytest.fixture(autouse=True)
def _clear_cache(monkeypatch):
    telemetry._reset_cache()
    monkeypatch.setattr(telemetry, '_load_reservations', lambda: ([], True))
    yield
    telemetry._reset_cache()


def test_telemetry_script_timeout_default_override_and_wait_budget(monkeypatch):
    monkeypatch.delenv(telemetry.SCRIPT_TIMEOUT_ENV, raising=False)
    assert telemetry.configured_script_timeout_seconds() == 3.0
    assert telemetry._wait_limit_seconds() == 5.0

    monkeypatch.setenv(telemetry.SCRIPT_TIMEOUT_ENV, '10')
    assert telemetry.configured_script_timeout_seconds() == 10.0
    assert telemetry._wait_limit_seconds() == 12.0

    # 动态读取：worker.env 加载后的环境变化不需要重启模块。
    monkeypatch.setenv(telemetry.SCRIPT_TIMEOUT_ENV, '3')
    assert telemetry.configured_script_timeout_seconds() == 3.0
    assert telemetry._wait_limit_seconds() == 5.0


@pytest.mark.parametrize('raw', [
    '', 'abc', 'nan', 'inf', '-1', '0.5', '30.1', '31',
])
def test_telemetry_script_timeout_rejects_invalid_and_out_of_range(
        monkeypatch, raw):
    monkeypatch.setenv(telemetry.SCRIPT_TIMEOUT_ENV, raw)
    with pytest.raises(telemetry.TelemetryConfigError):
        telemetry.configured_script_timeout_seconds()


def test_invalid_telemetry_timeout_is_unavailable_not_idle(monkeypatch):
    monkeypatch.setenv(telemetry.SCRIPT_TIMEOUT_ENV, 'not-a-number')
    snapshot = telemetry.get_snapshot()
    assert snapshot['available'] is False
    assert snapshot['reason'] == 'vendor_config_invalid'
    assert snapshot['stale'] is True


def _proc_map(identities):
    def reader(pid):
        return dict(identities[pid])
    return reader


def _identity(pid, uid=None, user=None, name=None, alive=True):
    return {
        'pid': pid, 'uid': uid, 'user': user,
        'user_available': user is not None,
        'name': name, 'name_available': name is not None,
        'alive': alive,
    }


def _data(devices, busy_ids, total=2, vendor='nvidia'):
    return {
        'total': total, 'idle': total - len(busy_ids),
        'busy_ids': busy_ids, 'vendor': vendor, 'devices': devices,
    }


def test_physical_mapping_multiuser_external_and_pid_exit(monkeypatch):
    data = _data([
        {
            'minor': 0, 'pci_bus_id': '3b:00.0', 'uuid': 'GPU-a',
            'visible': True, 'busy': False, 'mapping_certain': True,
            'memory_total_mb': 1000, 'memory_used_mb': 250,
            'utilization_percent': 50,
            'processes_known': True, 'processes_coverage': 'compute',
            'processes': [
                {'pid': 10, 'memory_mb': 100},
                {'pid': 11, 'memory_mb': 100},
                {'pid': 12, 'memory_mb': 50},
            ],
        },
        {
            'minor': 1, 'pci_bus_id': '3c:00.0', 'uuid': None,
            'visible': False, 'busy': True, 'mapping_certain': True,
            'memory_total_mb': None, 'memory_used_mb': None,
            'utilization_percent': None,
            'processes_known': False, 'processes_coverage': None,
            'processes': [],
        },
    ], [1])
    readers = _proc_map({
        10: _identity(10, 1000, 'alice', 'python'),
        11: _identity(11, 1001, 'bob', 'train'),
        12: _identity(12, alive=False),
    })

    snapshot = telemetry.collect_snapshot(
        script_data=data, managed=MANAGED, reservations=[],
        proc_identity=readers, collected_at=123.0,
    )

    assert snapshot['available'] is True
    assert snapshot['collected_at'] == 123.0
    card0, card1 = snapshot['devices']
    assert card0['minor'] == 0 and card0['device'] == '195:0'
    assert card0['memory_used_percent'] == 25.0
    assert card0['utilization_percent'] == 50
    assert card0['metrics_available'] is True
    assert card0['users'] == ['alice', 'bob']
    assert card0['scheduler_free'] is True
    # PID 退出：保留 PID，账户/名称显式 unknown，不伪造。
    exited = card0['processes'][2]
    assert exited['pid'] == 12
    assert exited['alive'] is False
    assert exited['user'] is None and exited['user_available'] is False
    assert exited['name'] is None and exited['name_available'] is False

    # 隐藏卡：指标 Unknown、进程未知，不能报空闲。
    assert card1['vendor_visible'] is False
    assert card1['memory_total_mb'] is None
    assert card1['memory_used_mb'] is None
    assert card1['memory_used_percent'] is None
    assert card1['metrics_available'] is False
    assert card1['processes_known'] is False
    assert card1['busy'] is True
    assert card1['scheduler_free'] is False


def test_reserved_but_idle_is_not_scheduler_free_and_owner_is_separate():
    data = _data([{
        'minor': 0, 'visible': True, 'busy': False,
        'memory_total_mb': 1000, 'memory_used_mb': 0,
        'utilization_percent': 0, 'processes_known': True,
        'processes': [],
    }], [])
    reservations = [{
        'sandbox': 'sbx_alice_task-1.slice', 'owner': 'alice',
        'kind': 'task', 'task_id': 'task-1', 'created_at': 1.0,
        'devices': ['195:0'],
    }]

    snapshot = telemetry.collect_snapshot(
        script_data=data, managed=MANAGED[:1], reservations=reservations,
        proc_identity=_proc_map({}),
    )

    card = snapshot['devices'][0]
    assert card['busy'] is False
    assert card['users'] == []
    assert card['reservations'][0]['owner'] == 'alice'
    assert card['reservations'][0]['task_id'] == 'task-1'
    # 已预留但厂商侧 idle：scheduler_free 必须为 false（不能重复分配）。
    assert card['scheduler_free'] is False


def test_script_failure_and_total_zero_are_unavailable_not_free():
    reservations = [{
        'sandbox': 'sbx_bob_task-2.slice', 'owner': 'bob',
        'kind': 'task', 'task_id': 'task-2', 'created_at': 2.0,
        'devices': ['195:1'],
    }]

    failed = telemetry.collect_snapshot(
        script_data=None, managed=MANAGED, reservations=reservations,
        proc_identity=_proc_map({}),
    )
    zero = telemetry.collect_snapshot(
        script_data={'total': 0, 'idle': 0, 'busy_ids': []},
        managed=MANAGED, reservations=[], proc_identity=_proc_map({}),
    )

    for snapshot in (failed, zero):
        assert snapshot['available'] is False
        assert snapshot['reason'] == 'vendor_unavailable'
        assert len(snapshot['devices']) == 2
        for card in snapshot['devices']:
            assert card['memory_total_mb'] is None
            assert card['utilization_percent'] is None
            assert card['processes_known'] is False
            # 预留能确定占用；没有预留但状态未知时必须 Unknown，不能报空闲。
            if card['reservations']:
                assert card['scheduler_free'] is False
            else:
                assert card['scheduler_free'] is None
    assert failed['devices'][1]['reservations'][0]['owner'] == 'bob'
    assert failed['devices'][1]['scheduler_free'] is False


def test_malformed_metrics_and_untrusted_process_ids_are_unknown():
    data = _data([{
        'minor': 0, 'visible': True, 'busy': True,
        'memory_total_mb': 100, 'memory_used_mb': 200,
        'utilization_percent': 150,
        'processes_known': True,
        'processes': [
            {'pid': -1}, {'pid': 'abc'}, {'pid': True},
            {'pid': 20, 'memory_mb': 'N/A'},
        ],
    }], [0])
    readers = _proc_map({
        20: _identity(20, 1002, 'carol', 'python'),
    })

    snapshot = telemetry.collect_snapshot(
        script_data=data, managed=MANAGED[:1], reservations=[],
        proc_identity=readers,
    )

    card = snapshot['devices'][0]
    assert card['memory_used_mb'] is None
    assert card['memory_total_mb'] is None
    assert card['memory_used_percent'] is None
    assert card['metrics_available'] is False
    assert card['utilization_percent'] is None
    assert [process['pid'] for process in card['processes']] == [20]
    assert card['processes'][0]['memory_mb'] is None
    assert card['users'] == ['carol']


def test_cache_ttl_and_force_refresh_are_bounded(monkeypatch):
    calls = []
    clock = [1000.0]
    original_collect = telemetry.collect_snapshot

    def collect(**_kwargs):
        calls.append(1)
        return original_collect(
            script_data=_data([], []), managed=[], reservations=[],
            proc_identity=_proc_map({}),
        )

    monkeypatch.setattr(telemetry, 'collect_snapshot', collect)
    monkeypatch.setattr(telemetry, '_monotonic', lambda: clock[0])

    first = telemetry.get_snapshot()
    second = telemetry.get_snapshot()
    assert len(calls) == 1
    assert first['stale'] is False and second['stale'] is False

    clock[0] += telemetry.CACHE_TTL_SECONDS + 1
    third = telemetry.get_snapshot()
    assert len(calls) == 2
    assert third['stale'] is False

    telemetry.get_snapshot(force=True)
    assert len(calls) == 3


def test_concurrent_requests_share_one_collection(monkeypatch):
    calls = []
    gate = threading.Event()
    original_collect = telemetry.collect_snapshot

    def collect(**_kwargs):
        calls.append(1)
        gate.wait(timeout=5)
        return original_collect(
            script_data=_data([], []), managed=[], reservations=[],
            proc_identity=_proc_map({}),
        )

    monkeypatch.setattr(telemetry, 'collect_snapshot', collect)
    results = []
    errors = []

    def request():
        try:
            results.append(telemetry.get_snapshot())
        except Exception as error:  # pragma: no cover - 失败时给出可读断言
            errors.append(error)

    threads = [threading.Thread(target=request) for _ in range(6)]
    for thread in threads:
        thread.start()
    # 给所有等待者进入条件变量等待的时间，然后放行唯一一次采集。
    gate.set()
    for thread in threads:
        thread.join(timeout=5)

    assert errors == []
    assert len(results) == 6
    assert len(calls) == 1
    assert all(result['stale'] is False for result in results)


def test_unknown_reservation_state_never_claims_scheduler_free(monkeypatch):
    monkeypatch.setattr(telemetry, '_load_reservations', lambda: ([], False))
    data = _data([{
        'minor': 0, 'visible': True, 'busy': False,
        'memory_total_mb': 1000, 'memory_used_mb': 0,
        'utilization_percent': 0, 'processes_known': True,
        'processes': [],
    }], [])

    snapshot = telemetry.collect_snapshot(
        script_data=data, managed=MANAGED[:1],
        proc_identity=_proc_map({}),
    )

    card = snapshot['devices'][0]
    assert snapshot['reservations_known'] is False
    assert card['reservations_known'] is False
    assert card['busy'] is False
    assert card['scheduler_free'] is None


def test_ambiguous_mapping_or_duplicate_ids_do_not_contribute_readings():
    ambiguous_mapping = _data([{
        'minor': 0, 'visible': True, 'busy': False,
        'mapping_certain': False,
        'memory_total_mb': 1000, 'memory_used_mb': 100,
        'utilization_percent': 10, 'processes_known': True,
        'processes_coverage': 'process-table',
        'processes': [{'pid': 10}],
    }], [])
    duplicate_ids = _data([
        {
            'minor': 1, 'visible': True, 'busy': False,
            'mapping_certain': True, 'memory_total_mb': 1000,
            'memory_used_mb': 100, 'utilization_percent': 10,
            'processes_known': True,
        },
        {
            'minor': 1, 'visible': True, 'busy': True,
            'mapping_certain': True, 'memory_total_mb': 2000,
            'memory_used_mb': 2000, 'utilization_percent': 90,
            'processes_known': True,
        },
    ], [])

    mapping = telemetry.collect_snapshot(
        script_data=ambiguous_mapping, managed=MANAGED[:1],
        reservations=[], proc_identity=_proc_map({}),
    )['devices'][0]
    duplicate = telemetry.collect_snapshot(
        script_data=duplicate_ids, managed=MANAGED,
        reservations=[], proc_identity=_proc_map({}),
    )['devices'][1]

    for card in (mapping, duplicate):
        assert card['memory_total_mb'] is None
        assert card['memory_used_mb'] is None
        assert card['metrics_available'] is False
        assert card['processes'] == []
        assert card['processes_known'] is False
        assert card['users'] == []
        assert card['busy'] is None
        assert card['scheduler_free'] is None
    assert mapping['mapping_certain'] is False
    assert duplicate['identity_ambiguous'] is True


def test_concurrent_force_refreshes_coalesce(monkeypatch):
    calls = []
    started = threading.Event()
    gate = threading.Event()
    original_collect = telemetry.collect_snapshot

    def collect(**_kwargs):
        calls.append(1)
        started.set()
        gate.wait(timeout=5)
        return original_collect(
            script_data=_data([], []), managed=[], reservations=[],
            proc_identity=_proc_map({}),
        )

    monkeypatch.setattr(telemetry, 'collect_snapshot', collect)
    results = []
    errors = []

    def request():
        try:
            results.append(telemetry.get_snapshot(force=True))
        except Exception as error:  # pragma: no cover
            errors.append(error)

    first = threading.Thread(target=request)
    first.start()
    assert started.wait(timeout=5)
    second = threading.Thread(target=request)
    second.start()
    gate.set()
    first.join(timeout=5)
    second.join(timeout=5)

    assert errors == []
    assert len(results) == 2
    assert len(calls) == 1
    assert all(result['stale'] is False for result in results)


def test_cached_vendor_sample_is_overlaid_with_fresh_reservations(monkeypatch):
    base = telemetry.collect_snapshot(
        script_data=_data([{
            'minor': 0, 'visible': True, 'busy': False,
            'memory_total_mb': 1000, 'memory_used_mb': 0,
            'utilization_percent': 0, 'processes_known': True,
            'processes': [],
        }], []),
        managed=MANAGED[:1], reservations=[], proc_identity=_proc_map({}),
    )
    monkeypatch.setattr(telemetry, 'collect_snapshot',
                        lambda **kwargs: base)

    free = telemetry.get_snapshot()
    assert free['devices'][0]['scheduler_free'] is True

    # 同一份缓存样本：预留是当次现读的，不能被缓存 8 秒。
    reservation = {
        'sandbox': 'sbx_alice_task-9.slice', 'owner': 'alice',
        'kind': 'task', 'task_id': 'task-9', 'created_at': 9.0,
        'devices': ['195:0'],
    }
    monkeypatch.setattr(telemetry, '_load_reservations',
                        lambda: ([reservation], True))
    reserved = telemetry.get_snapshot()
    assert reserved['devices'][0]['reservations'][0]['owner'] == 'alice'
    assert reserved['devices'][0]['scheduler_free'] is False

    # 过期快照仍可展示旧测量值，但"可分配"必须变成 Unknown。
    stale = telemetry._apply_fresh_reservations(
        telemetry._public(base, 30.0, True), [], True, stale=True,
    )
    card = stale['devices'][0]
    assert card['memory_total_mb'] == 1000
    assert card['scheduler_free'] is None
    assert stale['stale'] is True
    assert stale['age_seconds'] == 30.0


def test_telemetry_uses_details_mode_but_admission_stays_minimal(monkeypatch):
    calls = []

    def fake_info(timeout=10, details=False):
        calls.append((timeout, details))
        return {'total': 0, 'idle': 0, 'busy_ids': []}

    monkeypatch.setattr(telemetry.devices, 'info_script_data', fake_info)

    telemetry.collect_snapshot(managed=[], proc_identity=_proc_map({}))
    assert calls[-1][1] is True
    assert calls[-1][0] == telemetry.configured_script_timeout_seconds()

    monkeypatch.setenv(telemetry.SCRIPT_TIMEOUT_ENV, '10')
    telemetry.collect_snapshot(managed=[], proc_identity=_proc_map({}))
    assert calls[-1][1] is True
    assert calls[-1][0] == 10.0

    monkeypatch.setattr(telemetry.devices, 'discover_nodes',
                        lambda: ['195:0'])
    telemetry.devices.external_busy()
    assert calls[-1][1] is False


def test_legacy_no_args_script_still_works_and_details_use_env_not_argv(
    tmp_path, monkeypatch,
):
    from neu_box.runtime import devices

    flag_log = tmp_path / 'flags.txt'
    script = tmp_path / 'custom_info.sh'
    script.write_text('''#!/bin/bash
if [ "$#" -ne 0 ]; then
    echo "this legacy script accepts no arguments" >&2
    exit 2
fi
printf '%s\\n' "${NEU_BOX_DEVICE_INFO_DETAILS:-unset}" >> "$FLAG_LOG"
echo '{"total":1,"idle":0,"busy_ids":[0]}'
''', encoding='utf-8')
    script.chmod(0o755)
    monkeypatch.setenv('FLAG_LOG', str(flag_log))
    monkeypatch.setattr(
        devices, 'env_text',
        lambda key: str(script) if key == 'NEU_BOX_DEVICE_INFO_SCRIPT' else '',
    )
    monkeypatch.setattr(devices, 'scan_nodes',
                        lambda root='/dev': [('/dev/nvidia0', '195:0')])
    monkeypatch.setattr(devices, 'discover_nodes', lambda: ['195:0'])

    # 明细采集：不追加 argv；旧脚本忽略 env，仍返回旧协议。
    data = devices.info_script_data(details=True)
    assert data == {'total': 1, 'idle': 0, 'busy_ids': [0]}
    legacy = telemetry.collect_snapshot(
        managed=[('/dev/nvidia0', '195:0')], reservations=[],
        proc_identity=_proc_map({}),
    )
    card = legacy['devices'][0]
    assert legacy['available'] is True
    assert card['busy'] is True
    assert card['metrics_available'] is False
    assert card['memory_total_mb'] is None
    assert card['processes_known'] is False
    assert card['scheduler_free'] is False

    # 分配路径仍使用旧协议，且显式关闭明细（不被继承环境打开）。
    monkeypatch.setenv('NEU_BOX_DEVICE_INFO_DETAILS', '1')
    assert devices.external_busy() == {'195:0'}

    assert flag_log.read_text(encoding='utf-8').splitlines() == ['1', '1', '0']


def test_numa_and_protected_pool_membership_are_separate_from_owner(monkeypatch):
    from neu_box.runtime import protection

    data = _data([{
        'minor': 0, 'visible': True, 'busy': False,
        'memory_total_mb': 1000, 'memory_used_mb': 0,
        'utilization_percent': 0, 'processes_known': True,
        'processes': [],
    }, {
        'minor': 1, 'visible': True, 'busy': False,
        'memory_total_mb': 1000, 'memory_used_mb': 0,
        'utilization_percent': 0, 'processes_known': True,
        'processes': [],
    }], [])
    monkeypatch.setattr(
        telemetry.numa, 'device_numa_nodes',
        lambda devices, vendor_bdf=None, sys_root='/sys': {
            device: {'195:0': 0, '195:1': 1}[device] for device in devices
        },
    )
    monkeypatch.setattr(protection, 'protected_devices',
                        lambda: ('195:0', '195:1'))
    reservation = [{
        'sandbox': 'sbx_alice_task-1.slice', 'owner': 'alice',
        'kind': 'task', 'task_id': 'task-1', 'created_at': 1.0,
        'devices': ['195:0'],
    }]

    snapshot = telemetry.collect_snapshot(
        script_data=data, managed=MANAGED, reservations=reservation,
        proc_identity=_proc_map({}),
    )
    assigned, idle = snapshot['devices']
    assert snapshot['protected_pool_known'] is True
    assert snapshot['protected_devices'] == [0, 1]
    assert assigned['numa_node'] == 0 and idle['numa_node'] == 1
    assert assigned['protected'] is True and idle['protected'] is True
    # Membership is not busy; only the assigned card has an owner and is not
    # reported as an idle protected card.
    assert idle['scheduler_free'] is True and idle['protected_idle'] is True
    assert assigned['scheduler_free'] is False and assigned['protected_idle'] is False

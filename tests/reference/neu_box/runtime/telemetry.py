"""设备占用遥测：给展示用的每卡内存/利用率/实际用户/预留人。

和分配路径严格分开：

* :func:`neu_box.runtime.devices.external_busy` / ``scheduling.resources``
  每次决策都重新跑脚本，失败即 fail-closed；它们**不读**这里的缓存。
* 本模块的缓存只服务 ``/status`` 的附加字段、``GET /devices`` 和 CLI/UI
  展示。缓存过期不会影响准入，也不会把“缓存说空闲”变成“可以分配”。

采集是单飞的：同一时刻最多跑一次厂商脚本，其它请求在条件变量上等待
（有界）；成功/失败都缓存，避免每个 HTTP 请求都开子进程。脚本失败时仍然
列出受管物理卡和 NeuBox 预留，只把厂商指标标成 Unknown。
"""

from __future__ import annotations

import copy
import logging
import math
import os
import pwd
import threading
import time
from typing import Any

from neu_box.config import env_text
from neu_box.runtime import devices, numa, protection
from neu_box.scheduling.tasks import sandbox_name as task_sandbox_name
from neu_box.storage import Database

logger = logging.getLogger(__name__)

# 展示缓存。脚本单次采集上限由 NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT 配置，
# 默认 3s（旧配置不变）；过期后由第一个请求同步刷新（单飞），其余请求等这一次
# 结果。调用方 HTTP 超时必须大于配置的采集上限 + 等待余量；调大采集上限会
# 延长冷启动/显式 force 刷新的等待时间。
CACHE_TTL_SECONDS = 8.0
SCRIPT_TIMEOUT_SECONDS = 3.0
SCRIPT_TIMEOUT_ENV = 'NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT'
MIN_SCRIPT_TIMEOUT_SECONDS = 1.0
MAX_SCRIPT_TIMEOUT_SECONDS = 30.0
_WAIT_MARGIN_SECONDS = 2.0


class TelemetryConfigError(ValueError):
    """遥测采集超时配置不是有限、合法的秒数。"""


def configured_script_timeout_seconds() -> float:
    """读取当前生效的遥测脚本上限（env 动态读取，含 worker.env 加载后）。"""
    raw = env_text(SCRIPT_TIMEOUT_ENV, str(SCRIPT_TIMEOUT_SECONDS))
    try:
        value = float(raw)
    except (TypeError, ValueError) as exc:
        raise TelemetryConfigError(
            f'{SCRIPT_TIMEOUT_ENV} 必须是数字，实际为 {raw!r}',
        ) from exc
    if not math.isfinite(value):
        raise TelemetryConfigError(
            f'{SCRIPT_TIMEOUT_ENV} 必须是有限数字，实际为 {raw!r}',
        )
    if not MIN_SCRIPT_TIMEOUT_SECONDS <= value <= MAX_SCRIPT_TIMEOUT_SECONDS:
        raise TelemetryConfigError(
            f'{SCRIPT_TIMEOUT_ENV} 必须在 '
            f'{MIN_SCRIPT_TIMEOUT_SECONDS:g}..{MAX_SCRIPT_TIMEOUT_SECONDS:g} '
            f'秒之间，实际为 {raw!r}',
        )
    return value


def _wait_limit_seconds() -> float:
    """缓存单飞等待上限：配置的采集上限 + 固定余量。"""
    return configured_script_timeout_seconds() + _WAIT_MARGIN_SECONDS

_UNSET = object()
_lock = threading.Condition()
_snapshot: dict | None = None
_snapshot_at = 0.0
_collecting = False


def _monotonic() -> float:
    return time.monotonic()


def _wall_time() -> float:
    return time.time()


def _reset_cache() -> None:
    """测试钩子：清空缓存，不影响生产调用。"""
    global _snapshot, _snapshot_at, _collecting
    with _lock:
        _snapshot = None
        _snapshot_at = 0.0
        _collecting = False
        _lock.notify_all()


def _number(value: Any) -> float | int | None:
    """厂商字段 -> 数字；N/A、空串、布尔、NaN/Inf 一律 None（不是 0）。"""
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, (int, float)):
        number = value
    elif isinstance(value, str):
        text = value.strip()
        if not text or text.upper() in {'N/A', 'NA', 'UNKNOWN', '-'}:
            return None
        try:
            number = float(text)
        except ValueError:
            return None
    else:
        return None
    if number != number or number in (float('inf'), float('-inf')):
        return None
    if number < 0:
        return None
    return int(number) if float(number).is_integer() else number


def _integer(value: Any) -> int | None:
    number = _number(value)
    if number is None or int(number) != number:
        return None
    return int(number)


def _boolean(value: Any) -> bool | None:
    return value if isinstance(value, bool) else None


def _percent(used: Any, total: Any) -> float | None:
    """占用率 = used / total；越界或 total<=0 时 Unknown。"""
    used_number = _number(used)
    total_number = _number(total)
    if used_number is None or total_number is None or total_number <= 0:
        return None
    if used_number > total_number:
        return None
    return round(used_number / total_number * 100.0, 1)


def _utilization(value: Any) -> float | None:
    number = _number(value)
    if number is None or number > 100:
        return None
    return number


def _owner_from_sandbox(name: str) -> str:
    """``sbx_<owner>_<id>.slice`` -> owner；用户名可含下划线，从右切。"""
    if not isinstance(name, str) or not name.startswith('sbx_'):
        return ''
    stem = name[:-6] if name.endswith('.slice') else name
    payload = stem[4:]
    owner, separator, _identifier = payload.rpartition('_')
    return owner if separator else ''


def _load_reservations() -> tuple[list[dict], bool]:
    """读 DB 的沙盒预留（不是厂商进程表）。

    返回 ``(reservations, known)``。DB 读失败时 ``known=False``：展示层必须
    把预留状态标成 Unknown，绝不能因此把卡标成"可调度/空闲"。
    """
    try:
        database = Database.get_instance()
        sandboxes = database.list_sandboxes()
        tasks = {
            task_sandbox_name(task): task
            for task in database.get_queue_tasks()
            if task.get('status') == 'running'
        }
    except Exception:
        logger.warning('读取设备预留失败，预留状态按 Unknown 展示', exc_info=True)
        return [], False
    reservations = []
    for record in sandboxes:
        name = record.get('name')
        if not isinstance(name, str) or not name:
            continue
        task = tasks.get(name)
        owner = _owner_from_sandbox(name)
        if task is not None:
            kind = 'task'
            owner = task.get('user_id') or owner
        elif name.rsplit('_', 1)[-1].endswith('.slice') or name.startswith('sbx_'):
            kind = 'session'
        else:
            kind = 'sandbox'
        reservations.append({
            'sandbox': name,
            'owner': owner or None,
            'kind': kind,
            'task_id': task.get('task_id') if task else None,
            'created_at': record.get('created_at'),
            'devices': list(record.get('devices') or []),
        })
    return reservations, True


def _proc_identity(pid: int) -> dict:
    """读 /proc 取真实 UID/账户/名称；PID 已退出或不可读时明确标 Unknown。"""
    identity = {
        'pid': pid, 'uid': None, 'user': None, 'user_available': False,
        'name': None, 'name_available': False, 'alive': None,
    }
    try:
        with open(f'/proc/{pid}/status', encoding='utf-8',
                  errors='replace') as handle:
            for line in handle:
                if line.startswith('Uid:'):
                    fields = line.split()
                    if len(fields) >= 2:
                        try:
                            identity['uid'] = int(fields[1])
                        except ValueError:
                            pass
                elif line.startswith('Name:') and identity['name'] is None:
                    name = line.split(':', 1)[1].strip()
                    if name:
                        identity['name'] = name
                        identity['name_available'] = True
    except FileNotFoundError:
        identity['alive'] = False
        return identity
    except PermissionError:
        return identity
    except OSError:
        return identity
    identity['alive'] = True
    uid = identity['uid']
    if uid is not None:
        try:
            identity['user'] = pwd.getpwuid(uid).pw_name
            identity['user_available'] = True
        except (KeyError, OSError):
            identity['user'] = None
    return identity


def _vendor_processes(entry: dict, proc_identity) -> list[dict]:
    processes = []
    raw = entry.get('processes')
    if not isinstance(raw, list):
        return processes
    seen = set()
    for item in raw:
        if not isinstance(item, dict):
            continue
        pid = _integer(item.get('pid'))
        if pid is None or pid <= 0 or pid in seen:
            continue
        seen.add(pid)
        identity = dict(proc_identity(pid))
        memory = _number(item.get('memory_mb'))
        identity['memory_mb'] = memory
        chip_id = _integer(item.get('chip_id'))
        if chip_id is not None:
            identity['chip_id'] = chip_id
        processes.append(identity)
    return processes


def _entry_index(data: dict) -> tuple[dict, set]:
    """按 minor / npu_id 建索引；重复或互相矛盾的 ID 标为 ambiguous。

    厂商表偶尔会把同一个 minor 报两行，或者用 NPU ID 冒充 device minor。
    这种条目不能"取第一条"然后当作可信读数。
    """
    entries = data.get('devices')
    if not isinstance(entries, list):
        return {}, set()
    index: dict[tuple[str, int], dict] = {}
    ambiguous: set[tuple[str, int]] = set()
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        keys = []
        minor = _integer(entry.get('minor'))
        npu_id = _integer(entry.get('npu_id'))
        if minor is not None:
            keys.append(('minor', minor))
        if npu_id is not None:
            keys.append(('npu', npu_id))
        for key in keys:
            existing = index.get(key)
            if existing is not None and existing is not entry:
                ambiguous.add(key)
            else:
                index[key] = entry
    return index, ambiguous


def _device_entry(data: dict, minor: int) -> tuple[dict | None, bool]:
    """返回 ``(entry, ambiguous)``；同一 minor 有多个候选时拒绝猜。"""
    index, ambiguous = _entry_index(data)
    for key in (('minor', minor), ('npu', minor)):
        if key in ambiguous:
            return None, True
        if key in index:
            return index[key], False
    return None, False


def _reservation_map(reservations: list[dict]) -> dict[int, list[dict]]:
    by_minor: dict[int, list[dict]] = {}
    for record in reservations:
        for device in record.get('devices') or []:
            try:
                minor = int(str(device).split(':', 1)[1])
            except (IndexError, ValueError):
                continue
            by_minor.setdefault(minor, []).append(record)
    return by_minor


def _safe_busy_ids(data: dict | None) -> set[int] | None:
    if not isinstance(data, dict):
        return None
    raw = data.get('busy_ids')
    if not isinstance(raw, list):
        return None
    busy = set()
    for value in raw:
        number = _integer(value)
        if number is not None:
            busy.add(number)
    return busy


def _vendor_name(data: dict | None, entry: dict | None) -> str:
    if isinstance(data, dict) and isinstance(data.get('vendor'), str):
        return data['vendor']
    if isinstance(entry, dict):
        if entry.get('minor') is not None or entry.get('uuid') is not None:
            return 'nvidia'
        if entry.get('npu_id') is not None:
            return 'ascend'
    return 'unknown'


def _protection_idle(card: dict) -> bool | None:
    if card.get('protected') is not True:
        return None
    if card.get('reservations'):
        return False
    if card.get('busy') is True:
        return False
    if card.get('busy') is False and card.get('reservations_known') is not False:
        return True
    return None


def collect_snapshot(
    *,
    script_data: Any = _UNSET,
    managed: list[tuple] | None = None,
    reservations: Any = _UNSET,
    proc_identity=None,
    collected_at: float | None = None,
) -> dict:
    """采集一次快照。参数可注入，便于做纯 fixture 测试。"""
    if script_data is _UNSET:
        script_data = devices.info_script_data(
            timeout=configured_script_timeout_seconds(), details=True,
        )
    if managed is None:
        managed = devices.scan_nodes()
    if reservations is _UNSET:
        reservations, reservations_known = _load_reservations()
    else:
        reservations_known = True
    if proc_identity is None:
        proc_identity = _proc_identity

    data = script_data if isinstance(script_data, dict) else None
    busy_ids = _safe_busy_ids(data)
    available = data is not None
    reason = None
    if data is None:
        reason = 'vendor_unavailable'
    else:
        try:
            total = int(data.get('total', 0))
        except (TypeError, ValueError):
            total = 0
        if managed and total <= 0:
            available = False
            reason = 'vendor_unavailable'
    if not available:
        # 厂商查询失败/总数无效时，busy_ids 不能用来证明任何卡空闲。
        busy_ids = None

    by_minor = _reservation_map(reservations)
    try:
        protected_pool = set(protection.protected_devices())
        protected_known = True
    except Exception:
        logger.warning('读取保护池配置失败，展示为 Unknown', exc_info=True)
        protected_pool = set()
        protected_known = False

    bdf_map: dict[str, str] = {}
    for _path, device in managed:
        try:
            minor = int(str(device).split(':', 1)[1])
        except (IndexError, TypeError, ValueError):
            continue
        entry, ambiguous = (
            _device_entry(data, minor) if data is not None else (None, False)
        )
        if not ambiguous and isinstance(entry, dict):
            bdf = entry.get('pci_bus_id')
            if isinstance(bdf, str) and bdf:
                bdf_map[device] = bdf
    try:
        topology = numa.device_numa_nodes(
            [device for _path, device in managed], vendor_bdf=bdf_map,
        )
    except Exception:
        topology = {device: None for _path, device in managed}

    result_devices = []
    for path, device in managed:
        try:
            minor = int(str(device).split(':', 1)[1])
        except (IndexError, ValueError):
            continue
        entry, identity_ambiguous = (
            _device_entry(data, minor) if data is not None else (None, False)
        )
        vendor = _vendor_name(data, entry)
        card = {
            'minor': minor,
            'path': path,
            'device': device,
            'vendor': vendor,
            'pci_bus_id': None,
            'numa_node': topology.get(device),
            'protected': (
                device in protected_pool if protected_known else None
            ),
            'protected_idle': None,
            'npu_id': None,
            'chip_id': None,
            'vendor_visible': None,
            'busy': None,
            'scheduler_free': None,
            'memory_total_mb': None,
            'memory_used_mb': None,
            'memory_used_percent': None,
            'utilization_percent': None,
            'metrics_available': False,
            'mapping_certain': None,
            'identity_ambiguous': identity_ambiguous,
            'processes_known': False,
            'processes_coverage': None,
            'processes': [],
            'users': [],
            'reservations': by_minor.get(minor, []),
            'reservations_known': reservations_known,
        }
        ambiguous_mapping = False
        if entry is not None:
            card['vendor_visible'] = _boolean(entry.get('visible'))
            for key in ('pci_bus_id', 'uuid'):
                value = entry.get(key)
                if isinstance(value, str) and value:
                    card[key] = value
            for key in ('npu_id', 'chip_id'):
                card[key] = _integer(entry.get(key))
            mapping_certain = _boolean(entry.get('mapping_certain'))
            card['mapping_certain'] = mapping_certain
            ambiguous_mapping = mapping_certain is False
            if not ambiguous_mapping:
                total = _number(entry.get('memory_total_mb'))
                used = _number(entry.get('memory_used_mb'))
                if total is not None and used is not None and (
                    total <= 0 or used > total
                ):
                    # 厂商表错位/异常数据：整组显存指标按 Unknown 处理，
                    # 不把越界值显示成事实。
                    total = None
                    used = None
                card['memory_total_mb'] = total
                card['memory_used_mb'] = used
                card['memory_used_percent'] = _percent(used, total)
                card['utilization_percent'] = _utilization(
                    entry.get('utilization_percent'))
                card['metrics_available'] = (
                    total is not None and used is not None
                )
                card['processes_known'] = (
                    entry.get('processes_known') is True
                    and _boolean(entry.get('visible')) is not False
                )
                coverage = entry.get('processes_coverage')
                if isinstance(coverage, str) and coverage:
                    card['processes_coverage'] = coverage
                card['busy'] = _boolean(entry.get('busy'))
                card['processes'] = _vendor_processes(
                    entry, proc_identity)
        if entry is None and not identity_ambiguous:
            if busy_ids is not None:
                card['busy'] = minor in busy_ids
        if identity_ambiguous:
            # 重复/矛盾 ID：不采用任何一行的指标、进程或忙闲声明。
            card['busy'] = None
            card['metrics_available'] = False
            card['processes_known'] = False
            card['processes'] = []

        card['users'] = sorted({
            process['user']
            for process in card['processes']
            if process.get('user_available') and process.get('user')
        })
        if card['reservations']:
            card['scheduler_free'] = False
        elif not reservations_known:
            # 不知道有没有预留时不能声称可分配。
            card['scheduler_free'] = None
        elif card['busy'] is True:
            card['scheduler_free'] = False
        elif card['busy'] is False:
            card['scheduler_free'] = True
        else:
            card['scheduler_free'] = None
        card['protected_idle'] = _protection_idle(card)
        result_devices.append(card)

    return {
        'available': available,
        'reason': reason,
        'vendor': data.get('vendor') if data else None,
        'collected_at': _wall_time() if collected_at is None else collected_at,
        'reservations_known': reservations_known,
        'protected_pool_known': protected_known,
        'protected_devices': (
            sorted(int(device.split(':', 1)[1]) for device in protected_pool)
            if protected_known else None
        ),
        'devices': result_devices,
    }


def _apply_fresh_reservations(
    snapshot: dict,
    reservations: list[dict],
    known: bool,
    *,
    stale: bool,
) -> dict:
    """把当次 DB 预留叠加到（可能缓存的）厂商样本上。

    厂商显存/进程可以缓存几秒，但"谁刚刚预留了这张卡"必须每次现读；否则会
    出现 chips 说忙、明细却显示可分配的矛盾。预留读不到或快照过期时，
    ``scheduler_free`` 一律 Unknown（已预留仍为 False）。
    """
    result = copy.deepcopy(snapshot)
    by_minor = _reservation_map(reservations)
    result['reservations_known'] = known
    result['reservations_at'] = _wall_time()
    unavailable = (
        not known
        or stale
        or bool(result.get('stale'))
        or result.get('available') is not True
    )
    for card in result.get('devices') or []:
        try:
            minor = int(card['minor'])
        except (KeyError, TypeError, ValueError):
            continue
        card_reservations = by_minor.get(minor, [])
        card['reservations'] = card_reservations
        card['reservations_known'] = known
        if card_reservations:
            card['scheduler_free'] = False
        elif unavailable:
            card['scheduler_free'] = None
        elif card.get('busy') is True:
            card['scheduler_free'] = False
        elif card.get('busy') is False:
            card['scheduler_free'] = True
        else:
            card['scheduler_free'] = None
        card['protected_idle'] = _protection_idle(card)
    return result


def _public(snapshot: dict, age: float, stale: bool) -> dict:
    public = copy.deepcopy(snapshot)
    public['age_seconds'] = round(max(0.0, age), 1)
    public['stale'] = bool(stale)
    return public


def _fresh_view(snapshot: dict, age: float, stale: bool) -> dict:
    public = _public(snapshot, age, stale)
    reservations, known = _load_reservations()
    return _apply_fresh_reservations(
        public, reservations, known, stale=stale,
    )


def _unavailable(reason: str) -> dict:
    return {
        'available': False,
        'reason': reason,
        'vendor': None,
        'collected_at': _wall_time(),
        'reservations_known': False,
        'protected_pool_known': False,
        'protected_devices': None,
        'devices': [],
    }


def _collect_guarded() -> dict:
    try:
        # 缓存里只放厂商/进程样本；预留每次响应现叠加，避免展示层状态过期。
        return collect_snapshot(reservations=[])
    except TelemetryConfigError:
        logger.exception('设备遥测采集超时配置无效，按不可用处理')
        return _unavailable('vendor_config_invalid')
    except Exception:
        logger.exception('设备遥测采集失败')
        return _unavailable('collection_failed')


def get_snapshot(force: bool = False) -> dict:
    """返回缓存快照；过期时单飞同步刷新（脚本上限可配置，默认 3s）。

    调用方 HTTP 超时必须大于采集上限 + 2s 余量；显式 force 刷新会同步等待
    一次完整采集。配置无效时返回 available=false，不把未知指标当成空闲。
    """
    global _snapshot, _snapshot_at, _collecting
    try:
        wait_limit = _wait_limit_seconds()
    except TelemetryConfigError:
        logger.exception('设备遥测采集超时配置无效，按不可用处理')
        return _fresh_view(_unavailable('vendor_config_invalid'), 0.0, True)
    deadline = _monotonic() + wait_limit
    waited = False
    with _lock:
        while True:
            now = _monotonic()
            if waited and force and not _collecting and _snapshot is not None:
                # 并发 force 请求合并到同一次采集：等到结果就直接复用，
                # 不再各跑一遍厂商脚本。
                return _fresh_view(_snapshot, now - _snapshot_at, False)
            if _snapshot is not None and not force:
                age = now - _snapshot_at
                if age <= CACHE_TTL_SECONDS:
                    return _fresh_view(_snapshot, age, False)
            if not _collecting:
                _collecting = True
                break
            remaining = deadline - now
            if remaining <= 0:
                if _snapshot is not None:
                    return _fresh_view(_snapshot, now - _snapshot_at, True)
                return _fresh_view(_unavailable('collection_in_progress'), 0, True)
            _lock.wait(timeout=remaining)
            waited = True
            # 等到的刷新已经落在 TTL 内时，非强制调用直接复用。
            if _snapshot is not None and not force:
                age = _monotonic() - _snapshot_at
                if age <= CACHE_TTL_SECONDS:
                    return _fresh_view(_snapshot, age, False)

    snapshot = _collect_guarded()
    with _lock:
        _snapshot = snapshot
        _snapshot_at = _monotonic()
        _collecting = False
        _lock.notify_all()
    return _fresh_view(snapshot, 0.0, False)

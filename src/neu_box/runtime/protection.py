"""Fixed protected-card pool configuration and startup access gate.

``NEU_BOX_PROTECTED_DEVICES`` is a persistent isolation policy: a small set of
physical card minors that ordinary host callers may not open unless the task's
sandbox actually owns one of them.  It is not a fake allocation and it does not
remove cards from NeuBox's schedulable pool.

Missing or empty configuration disables the policy (the CPU-only/backward-
compatible default).  Configured IDs must be unique, valid decimal physical
minors that currently exist.  No database table or schema change is involved.
"""

from __future__ import annotations

import logging
import os
import re
import stat as stat_module
import threading
from pathlib import Path
from typing import Iterable

from neu_box.config import ConfigError
from neu_box.runtime import bpf_policy, devices
from neu_box.runtime import cgroup as cgroup_paths
from neu_box.storage import Database

logger = logging.getLogger(__name__)

_auto_cache: tuple[str, ...] | None = None
_auto_lock = threading.Lock()

PROTECTED_DEVICES_ENV = 'NEU_BOX_PROTECTED_DEVICES'


def _raw_config() -> str | None:
    raw = os.environ.get(PROTECTED_DEVICES_ENV)
    if raw is None:
        return None
    return raw.strip().strip('"').strip("'")


def parse_minors(text: str) -> list[int] | None:
    """Parse a configured minor list; ``None``/blank means disabled."""
    text = (text or '').strip()
    if not text:
        return None
    minors: list[int] = []
    seen: set[int] = set()
    for token in re.split(r'[,\s]+', text):
        if not token:
            continue
        if not re.fullmatch(r'[0-9]+', token):
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV} 只接受十进制物理 minor，非法值: {token!r}')
        minor = int(token, 10)
        if minor in seen:
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV} 含有重复 minor: {minor}')
        seen.add(minor)
        minors.append(minor)
    return minors or None


def configured_mode() -> str:
    """Return ``disabled``, ``auto``, or ``explicit``."""
    raw = _raw_config()
    if not raw:
        return 'disabled'
    if raw.strip().lower() == 'auto':
        return 'auto'
    return 'explicit'


def configured_minors() -> list[int] | None:
    raw = _raw_config()
    if configured_mode() != 'explicit':
        return None
    return parse_minors(raw)


def reset_cache() -> None:
    global _auto_cache
    with _auto_lock:
        _auto_cache = None


def _managed_by_minor() -> dict[int, list[str]]:
    result: dict[int, list[str]] = {}
    for device in devices.discover_nodes():
        try:
            minor = int(str(device).split(':', 1)[1])
        except (IndexError, TypeError, ValueError):
            continue
        result.setdefault(minor, []).append(str(device))
    return result


def _validate_chosen(chosen: tuple[str, ...]) -> tuple[str, ...]:
    discovered_major = None
    all_devices = devices.discover_nodes()
    majors = {int(device.split(':', 1)[0]) for device in all_devices}
    if len(majors) == 1:
        discovered_major = next(iter(majors))
    _majors, shared = bpf_policy.policy(discovered_major)
    conflict = sorted(set(chosen) & {
        f'{major}:{minor}' for major, minor in shared
    })
    if conflict:
        raise ConfigError(
            f'{PROTECTED_DEVICES_ENV} 与 {bpf_policy.SHARED_DEVICES_ENV} '
            f'冲突（共享设备会绕过保护）: {conflict}')
    bpf_policy.full_policy(
        discovered_major,
        [tuple(int(part) for part in device.split(':', 1))
         for device in chosen],
    )
    return chosen


def _resolve_explicit(minors: list[int]) -> tuple[str, ...]:
    managed = _managed_by_minor()
    missing = [minor for minor in minors if minor not in managed]
    if missing:
        raise ConfigError(
            f'{PROTECTED_DEVICES_ENV} 配置了不存在的物理 minor: {missing}; '
            f'当前受管卡: {sorted(managed)}')
    ambiguous = [minor for minor in minors if len(managed[minor]) > 1]
    if ambiguous:
        raise ConfigError(
            f'{PROTECTED_DEVICES_ENV} 的 minor 对应多个 major，无法确定: '
            f'{[(minor, managed[minor]) for minor in ambiguous]}')
    return _validate_chosen(tuple(managed[minor][0] for minor in minors))


def _vendor_id(value) -> int | None:
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, int):
        number = value
    elif isinstance(value, str):
        text = value.strip()
        if not re.fullmatch(r'[0-9]+', text):
            return None
        number = int(text, 10)
    else:
        return None
    return number if 0 <= number <= 0xFFFFFFFF else None


def _vendor_rows(data: dict, minors: Iterable[int]) -> dict[int, dict]:
    wanted = set(minors)
    by_minor: dict[int, dict] = {}
    ambiguous: set[int] = set()
    for entry in data.get('devices') or []:
        if not isinstance(entry, dict):
            continue
        ids = []
        malformed = False
        for key in ('minor', 'npu_id'):
            value = entry.get(key)
            if value is None:
                continue
            number = _vendor_id(value)
            if number is None:
                malformed = True
                break
            ids.append(number)
        if malformed:
            continue
        if not ids or len(set(ids)) > 1:
            # A malformed/conflicting row is unknown, never a free candidate.
            continue
        minor = ids[0]
        if minor in wanted:
            if minor in by_minor and by_minor[minor] is not entry:
                ambiguous.add(minor)
            else:
                by_minor[minor] = entry
    for minor in ambiguous:
        by_minor.pop(minor, None)
    return {minor: by_minor[minor] for minor in by_minor if minor in wanted}


def _auto_protected_pool() -> tuple[str, ...]:
    global _auto_cache
    with _auto_lock:
        if _auto_cache is not None:
            return _auto_cache
        managed = _managed_by_minor()
        total = len(managed)
        if total <= 0:
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV}=auto 找不到受管物理卡')
        required = (total + 1) // 2  # ceil(total/2)
        data = devices.info_script_data(details=True)
        if not isinstance(data, dict):
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV}=auto 需要可读的厂商明细；'
                '设备信息脚本失败或不可用')
        raw_busy = data.get('busy_ids')
        if not isinstance(raw_busy, list):
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV}=auto 厂商 busy_ids 不可用')
        busy_ids: set[int] = set()
        for item in raw_busy:
            number = _vendor_id(item)
            if number is None:
                raise ConfigError(
                    f'{PROTECTED_DEVICES_ENV}=auto 厂商 busy_ids 非法: {raw_busy!r}')
            busy_ids.add(number)
        rows = _vendor_rows(data, managed)
        free_minors: list[int] = []
        reasons: list[str] = []
        for minor in sorted(managed):
            if len(managed[minor]) != 1:
                reasons.append(f'{minor}:ambiguous-major')
                continue
            entry = rows.get(minor)
            if entry is None:
                reasons.append(f'{minor}:vendor-unknown')
                continue
            if entry.get('visible') is not True:
                reasons.append(f'{minor}:vendor-hidden')
                continue
            if entry.get('busy') is not False or minor in busy_ids:
                reasons.append(f'{minor}:busy-or-unknown')
                continue
            if entry.get('mapping_certain') is not True:
                reasons.append(f'{minor}:mapping-uncertain')
                continue
            processes = entry.get('processes')
            if entry.get('processes_known') is not True:
                reasons.append(f'{minor}:process-unknown')
                continue
            if not isinstance(processes, list):
                reasons.append(f'{minor}:process-missing')
                continue
            if processes:
                reasons.append(f'{minor}:vendor-process')
                continue
            free_minors.append(minor)
        chosen_minors = [minor for minor in free_minors
                         if len(managed[minor]) == 1]
        device_keys = {managed[minor][0] for minor in chosen_minors}
        try:
            holders = _fd_holders(device_keys, '/proc')
        except ProtectionEvidenceError as exc:
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV}=auto 无法确认预打开 FD: {exc}') from exc
        held = {
            int(str(device).split(':', 1)[1]) for _pid, device in holders
        }
        free_minors = [minor for minor in free_minors if minor not in held]
        if len(free_minors) < required:
            raise ConfigError(
                f'{PROTECTED_DEVICES_ENV}=auto 需要 {required} 张空闲卡'
                f'（总卡 {total} 的 ceil(50%)），当前仅有 {len(free_minors)} 张'
                f'可验证空闲 {free_minors}; 明细: {reasons}; 不抢占外部工作')
        chosen = tuple(managed[minor][0] for minor in free_minors[:required])
        chosen = _validate_chosen(chosen)
        _auto_cache = chosen
        logger.warning(
            'NEU_BOX_PROTECTED_DEVICES=auto 选定保护池 %s（总卡 %s，要求 ceil(50%%)=%s，空闲候选 %s）',
            chosen, total, required, free_minors)
        return chosen


def protected_devices() -> tuple[str, ...]:
    """Resolve protected cards; ``auto`` picks ceil(total/2) verified free cards.

    Missing/empty config remains disabled.  ``auto`` counts the actual managed
    physical card inventory, selects only vendor-free/mapping-certain/unheld
    cards, requires ceil(total/2), and caches the choice for this Worker
    lifetime.  Explicit legacy minor lists keep their existing behavior.
    """
    mode = configured_mode()
    if mode == 'disabled':
        return ()
    if mode == 'auto':
        return _auto_protected_pool()
    return _resolve_explicit(configured_minors() or [])


class ProtectionEvidenceError(RuntimeError):
    """Proc/cgroup evidence could not be read; protection must fail closed."""


def _native_state_path(name: str) -> Path:
    # Import lazily to avoid the sandbox <-> protection module cycle.  These are
    # the same constants that native/sandbox/src/state.cpp writes.
    from neu_box.runtime.sandbox import (
        NATIVE_STATE_DIRECTORY, NATIVE_STATE_PREFIX,
    )
    return Path(NATIVE_STATE_DIRECTORY) / f'{NATIVE_STATE_PREFIX}{name}'


def _stored_cgroup_id(name: str) -> int:
    try:
        value = int(_native_state_path(name).read_text(encoding='utf-8').strip())
    except (OSError, ValueError) as exc:
        raise ProtectionEvidenceError(
            f'无法读取沙盒 {name} 的 native owner 状态: {exc}') from exc
    if value <= 0:
        raise ProtectionEvidenceError(f'沙盒 {name} 的 native owner 状态无效')
    return value


def _live_cgroup_id(name: str) -> int:
    try:
        return int(os.stat(cgroup_paths.path(name)).st_ino)
    except OSError as exc:
        raise ProtectionEvidenceError(
            f'无法读取沙盒 {name} 的实际 cgroup 身份: {exc}') from exc


def _legitimate_owners(
    protected: set[str],
    reservation_lookup,
) -> dict[str, set[str]]:
    """Recovered sandboxes verified by live cgroup *and* reservation evidence.

    A DB row plus a directory/inode is not enough: the actual pinned
    ``reserved_devices`` entries for that cgroup must equal the DB record.
    DESTROYING/orphan records are still internal identities so a failed startup
    cleanup can become retryable once the Worker is running; they remain subject
    to the normal reaper.
    """
    owners: dict[str, set[str]] = {}
    try:
        records = Database.get_instance().list_sandboxes()
    except Exception as exc:
        raise ProtectionEvidenceError(
            f'无法读取沙盒账本，拒绝在身份不明时启用保护池: {exc}') from exc
    for record in records:
        name = record.get('name')
        if not isinstance(name, str) or not name:
            continue
        assigned = protected.intersection(record.get('devices') or [])
        if not assigned:
            continue
        if not os.path.isdir(cgroup_paths.path(name)):
            continue
        stored = _stored_cgroup_id(name)
        live = _live_cgroup_id(name)
        if stored != live:
            raise ProtectionEvidenceError(
                f'沙盒 {name} 的 native owner {stored} 与实际 cgroup {live} 不一致')
        if reservation_lookup is None:
            raise ProtectionEvidenceError(
                f'没有可用的 reserved_devices 只读检查，无法确认沙盒 {name}')
        try:
            actual = set(reservation_lookup(name, live))
        except Exception as exc:
            raise ProtectionEvidenceError(
                f'无法读取沙盒 {name} 的实际设备预留: {exc}') from exc
        expected = {str(device) for device in record.get('devices') or []}
        if actual != expected:
            raise ProtectionEvidenceError(
                f'沙盒 {name} 的 reserved_devices 与账本不一致: '
                f'实际 {sorted(actual)}，账本 {sorted(expected)}')
        owners[name] = set(assigned)
    return owners


def _vendor_process_pids(protected: set[str]) -> dict[str, list[int]]:
    """Fresh vendor process PIDs per protected device, when the script has them."""
    data = devices.info_script_data(details=True)
    if not isinstance(data, dict):
        return {}
    by_minor: dict[int, set[int]] = {}
    ambiguous: set[int] = set()
    for entry in data.get('devices') or []:
        if not isinstance(entry, dict):
            continue
        ids = []
        for key in ('minor', 'npu_id'):
            value = entry.get(key)
            if value is None:
                continue
            try:
                ids.append(int(value))
            except (TypeError, ValueError):
                ids = []
                break
        if not ids or len(set(ids)) > 1:
            continue
        minor = ids[0]
        pids = by_minor.setdefault(minor, set())
        for process in entry.get('processes') or []:
            if not isinstance(process, dict):
                continue
            try:
                pid = int(process.get('pid'))
            except (TypeError, ValueError):
                continue
            if pid > 0:
                pids.add(pid)
    result: dict[str, list[int]] = {}
    for device in protected:
        try:
            minor = int(device.split(':', 1)[1])
        except (IndexError, TypeError, ValueError):
            continue
        if minor in ambiguous:
            continue
        result[device] = sorted(by_minor.get(minor, set()))
    return result


def _pid_cgroup(pid: int, proc_root: str) -> str | None:
    try:
        with open(os.path.join(proc_root, str(pid), 'cgroup'),
                  encoding='utf-8') as handle:
            for line in handle:
                hierarchy, _controllers, path = line.rstrip('\n').split(':', 2)
                if hierarchy == '0':
                    return path.rstrip('/') or '/'
    except FileNotFoundError:
        return None
    except (OSError, ValueError) as exc:
        raise ProtectionEvidenceError(
            f'无法读取 PID {pid} 的 cgroup 身份: {exc}') from exc
    return None


def _owner_for_cgroup(path: str | None, owners: Iterable[str]) -> str | None:
    """Map the unified ``/proc/PID/cgroup`` path to a sandbox name."""
    if not path:
        return None
    from neu_box.runtime.cgroup import CGROUP_PREFIX
    for name in owners:
        expected = f'/{CGROUP_PREFIX}{name}'
        if path == expected or path.startswith(expected + '/'):
            return name
    return None


def _fd_holders(
    protected: set[str],
    proc_root: str,
) -> list[tuple[int, str]]:
    """Find open character-device FDs by actual ``st_rdev``, not path text."""
    wanted: dict[tuple[int, int], str] = {}
    for device in protected:
        try:
            major, minor = (int(part) for part in device.split(':', 1))
        except (TypeError, ValueError):
            continue
        wanted[(major, minor)] = device
    holders: list[tuple[int, str]] = []
    try:
        entries = os.listdir(proc_root)
    except OSError as exc:
        raise ProtectionEvidenceError(
            f'无法读取 {proc_root}，不能确认保护卡是否已被打开: {exc}') from exc
    for entry in entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        fd_dir = os.path.join(proc_root, entry, 'fd')
        try:
            fds = os.listdir(fd_dir)
        except FileNotFoundError:
            # Definite PID race: process vanished while scanning.
            continue
        except OSError as exc:
            raise ProtectionEvidenceError(
                f'无法读取 PID {pid} 的 fd 清单: {exc}') from exc
        for fd in fds:
            fd_path = os.path.join(fd_dir, fd)
            try:
                info = os.stat(fd_path)
            except FileNotFoundError:
                # Definite FD race: closed between listdir and stat.
                continue
            except OSError as exc:
                raise ProtectionEvidenceError(
                    f'无法读取 PID {pid} fd {fd} 的设备身份: {exc}') from exc
            if not stat_module.S_ISCHR(info.st_mode):
                continue
            device = wanted.get((os.major(info.st_rdev), os.minor(info.st_rdev)))
            if device is not None:
                holders.append((pid, device))
    return holders


def preexisting_access_violations(
    protected: Iterable[str],
    *,
    proc_root: str = '/proc',
    reservation_lookup=None,
) -> list[str]:
    """Find protected cards already open/used by a non-recovered identity."""
    protected = set(protected)
    if not protected:
        return []
    try:
        owners = _legitimate_owners(protected, reservation_lookup)
        violations: list[str] = []
        attributed: set[str] = set()
        for pid, device in _fd_holders(protected, proc_root):
            cgroup = _pid_cgroup(pid, proc_root)
            owner = _owner_for_cgroup(cgroup, owners)
            if owner is None or device not in owners[owner]:
                violations.append(
                    f'{device} 已被 PID {pid} 预先打开'
                    f'（cgroup={cgroup or "unknown"}，不属于合法的恢复沙盒）')
            else:
                attributed.add(device)
        for device, pids in _vendor_process_pids(protected).items():
            # Every vendor-reported PID is checked.  One legitimate holder must
            # never excuse a second foreign/unknown holder on the same card.
            for pid in pids:
                cgroup = _pid_cgroup(pid, proc_root)
                owner = _owner_for_cgroup(cgroup, owners)
                if owner is not None and device in owners[owner]:
                    attributed.add(device)
                else:
                    violations.append(
                        f'{device} 被厂商报给外部 PID {pid}'
                        f'（cgroup={cgroup or "unknown"}，不属于合法的恢复沙盒）')
        busy = devices.external_busy()
        if busy is None:
            violations.append('设备状态脚本不可读，无法确认保护卡是否被外部作业占用')
        else:
            for device in sorted(protected & busy):
                if device not in attributed:
                    violations.append(
                        f'{device} 被外部作业报为 busy，但没有可归属到合法沙盒的'
                        f'实际 FD/进程证据')
        return violations
    except ProtectionEvidenceError as exc:
        return [str(exc)]


def verify_protected_pool(
    protected: Iterable[str],
    *,
    phase: str,
    proc_root: str = '/proc',
    reservation_lookup=None,
) -> None:
    """Fail closed when protection would seize a card that is already in use.

    Call before loading/attaching protection and again after it is active.  The
    second check closes the check/attach race: a card opened in that window is
    detected instead of being silently taken over.
    """
    violations = preexisting_access_violations(
        protected, proc_root=proc_root,
        reservation_lookup=reservation_lookup,
    )
    if violations:
        raise RuntimeError(
            f'保护池启动检查失败（{phase}）：'
            + '；'.join(violations)
            + '。未杀死任何外部作业；请先释放这些卡，再执行维护重载'
              '（neubox node pause && neubox node setup）。')


__all__ = [
    'PROTECTED_DEVICES_ENV',
    'configured_minors',
    'configured_mode',
    'reset_cache',
    'parse_minors',
    'preexisting_access_violations',
    'protected_devices',
    'verify_protected_pool',
]

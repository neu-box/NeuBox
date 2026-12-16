"""Hard-kill helpers for a task's own cgroup.

Timeout enforcement must not rely on the launcher or on a TERM handler.  The
native sandbox already uses ``cgroup.kill`` when it destroys a sandbox; this
module exposes the same primitive for the deadline path without releasing the
device reservation or deleting sandbox bookkeeping.

If ``cgroup.kill`` is unavailable, the fallback never raw-kills a PID read from
``cgroup.procs``.  It opens a Linux pidfd for the exact process, re-verifies that
the same process still belongs to the target cgroup tree (and to the canonical
``/proc/<pid>/cgroup`` path when it can be derived), then sends SIGKILL through
the pidfd.  A recycled PID cannot receive the signal because the pidfd pins the
original process identity; if pidfd support is unavailable the fallback reports
failure so callers retain the allocation instead of guessing.

The caller must only pass a sandbox-owned cgroup path.  Nothing here touches a
process outside that cgroup or any container that is not registered to the
sandbox; container retirement remains the sandbox manager's responsibility.
"""

from __future__ import annotations

import logging
import os
import signal
import time
from pathlib import Path
from typing import Callable

logger = logging.getLogger(__name__)

DEFAULT_KILL_TIMEOUT = 5.0
CGROUP_ROOT = Path("/sys/fs/cgroup")

# Kept as module-level names so tests can inject unsupported/failing APIs
# without changing the production call path.
pidfd_open = getattr(os, "pidfd_open", None)
pidfd_send_signal = getattr(signal, "pidfd_send_signal", None)


def _read_populated(cgroup: Path) -> int | None:
    try:
        text = (cgroup / "cgroup.events").read_text(encoding="utf-8")
    except FileNotFoundError:
        # A deleted cgroup is empty; a live directory without cgroup.events
        # is unreadable state and must not be mistaken for success.
        return 0 if not cgroup.is_dir() else None
    except OSError:
        return None
    for line in text.splitlines():
        name, _, value = line.partition(" ")
        if name == "populated":
            try:
                return int(value.strip())
            except ValueError:
                return None
    return None


def _cgroup_procs(cgroup: Path) -> list[int]:
    pids: list[int] = []
    for directory, _dirs, files in os.walk(cgroup):
        if "cgroup.procs" not in files:
            continue
        try:
            lines = (Path(directory) / "cgroup.procs").read_text(
                encoding="utf-8",
            ).split()
        except OSError:
            continue
        for line in lines:
            try:
                pid = int(line)
            except ValueError:
                continue
            if pid > 0 and pid not in pids:
                pids.append(pid)
    return pids


def _expected_proc_cgroup(cgroup: Path) -> str | None:
    """Return the ``/proc/<pid>/cgroup`` v2 path for a real cgroup path."""
    try:
        resolved = cgroup.resolve()
        relative = resolved.relative_to(CGROUP_ROOT)
    except (OSError, ValueError):
        # Test/helper paths outside the mounted cgroup hierarchy cannot be
        # mapped to /proc/<pid>/cgroup; membership rescan remains the check.
        return None
    if not relative.parts:
        return "/"
    return "/" + relative.as_posix()


def _proc_cgroup_matches(pid: int, expected: str | None) -> bool:
    if expected is None:
        return True
    try:
        content = Path(f"/proc/{pid}/cgroup").read_text(encoding="utf-8")
    except FileNotFoundError:
        return False
    except OSError:
        return False
    for line in content.splitlines():
        hierarchy, _, path = line.partition("::")
        if hierarchy.strip() == "0":
            return path.strip() == expected
    return True


def _pid_in_cgroup(pid: int, cgroup: Path) -> bool:
    """Re-verify membership *after* the pidfd was opened."""
    if pid not in _cgroup_procs(cgroup):
        return False
    return _proc_cgroup_matches(pid, _expected_proc_cgroup(cgroup))


def _signal_pid_if_member(pid: int, cgroup: Path) -> bool:
    """Signal one exact PID identity, or return safely without signalling."""
    if pidfd_open is None or pidfd_send_signal is None:
        logger.error('内核/Python 不支持 pidfd，拒绝按裸 PID 回退强杀')
        return False
    try:
        pidfd = pidfd_open(pid)
    except ProcessLookupError:
        # The task process disappeared before we opened it; nothing to kill.
        return True
    except OSError as exc:
        logger.error('pidfd_open(PID %s) 失败，保留资源等待重试: %s', pid, exc)
        return False
    try:
        # The pidfd pins the old process.  Re-check membership only after the
        # open: a PID reused by an unrelated process cannot match the original
        # cgroup, and the pidfd signal still targets only the original identity.
        if not _pid_in_cgroup(pid, cgroup):
            return True
        try:
            pidfd_send_signal(pidfd, signal.SIGKILL)
        except ProcessLookupError:
            return True
        except OSError as exc:
            logger.error('pidfd_send_signal(PID %s) 失败: %s', pid, exc)
            return False
        return True
    finally:
        try:
            os.close(pidfd)
        except OSError:
            logger.debug('关闭 pidfd %s 失败', pidfd, exc_info=True)


def hard_kill_cgroup(
    cgroup: str | os.PathLike[str],
    *,
    timeout: float = DEFAULT_KILL_TIMEOUT,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> bool:
    """SIGKILL every process in ``cgroup`` and wait (boundedly) for it to empty.

    Returns ``True`` only when the cgroup is gone or reports ``populated 0``
    within ``timeout``.  A missing cgroup is success: there is no task process
    left to supervise.  Any remaining process, unavailable safe signalling, or
    unreadable state is reported as failure so callers retain the allocation
    instead of freeing busy cards.
    """
    path = Path(cgroup)
    if not path.is_dir():
        return True

    use_kill_file = (path / "cgroup.kill").exists()
    if use_kill_file:
        try:
            (path / "cgroup.kill").write_text("1", encoding="ascii")
        except FileNotFoundError:
            # Only a *deleted directory* makes a vanished kill file success.
            # A live cgroup that merely lost the file must use the safe
            # per-PID fallback.
            if not path.is_dir():
                return True
            use_kill_file = False
        except OSError as exc:
            logger.warning(
                '写入 %s/cgroup.kill 失败，回退为 pidfd 精确强杀: %s',
                path, exc,
            )
            use_kill_file = False

    if not use_kill_file and (pidfd_open is None or pidfd_send_signal is None):
        logger.error(
            'cgroup %s 无法使用 cgroup.kill，且 pidfd API 不可用；'
            '拒绝裸 PID 强杀并保留资源', path,
        )
        return False

    deadline = clock() + max(0.0, float(timeout))
    while True:
        populated = _read_populated(path)
        if populated == 0 or not path.is_dir():
            return True
        if not use_kill_file:
            # Rescan every round: a shell that exits during the kill must not
            # hide detached children.  Each candidate PID is identity-checked
            # after opening its pidfd before any signal is sent.
            for pid in _cgroup_procs(path):
                _signal_pid_if_member(pid, path)
        remaining = deadline - clock()
        if remaining <= 0:
            break
        sleep(min(0.05, remaining))

    populated = _read_populated(path)
    if populated in (None, 0) and not path.is_dir():
        return True
    if populated == 0:
        return True
    logger.error(
        'cgroup %s 在硬杀后仍未清空（populated=%s），保留资源等待重试',
        path, populated,
    )
    return False

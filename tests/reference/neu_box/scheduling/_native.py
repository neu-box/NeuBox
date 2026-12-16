"""Small ctypes bridge to the versioned Rust scheduling ABI.

The shared library is loaded only from an absolute, trusted location: the
PyInstaller extraction directory (``sys._MEIPASS``) when frozen, or the
workspace's ``target/release/libneubox_scheduler.so`` during development.
"""

from __future__ import annotations

import array
import ctypes
import sys
import threading
from pathlib import Path

ABI_VERSION = 1
MAX_ROWS = 100_000
MAX_DEVICES = 100_000
MAX_IDS = 1_000_000


class ScheduleInput(ctypes.Structure):
    _fields_ = [
        ('initial', ctypes.c_double),
        ('maximum', ctypes.c_double),
        ('growth', ctypes.c_double),
        ('margin', ctypes.c_double),
        ('state_width', ctypes.c_double),
        ('state_deadline', ctypes.c_double),
        ('state_max_width_seen', ctypes.c_double),
        ('state_has_deadline', ctypes.c_int64),
        ('state_draining', ctypes.c_int64),
        ('state_mode', ctypes.c_int64),
        ('state_growth_count', ctypes.c_int64),
        ('now', ctypes.c_double),
        ('head_enqueue_seq', ctypes.c_int64),
        ('high_count', ctypes.c_uint32),
        ('mode', ctypes.c_uint32),
        ('pending_len', ctypes.c_uint32),
        ('running_len', ctypes.c_uint32),
        ('free_len', ctypes.c_uint32),
        ('managed_len', ctypes.c_uint32),
        ('device_count', ctypes.c_uint32),
        ('pending_flat_len', ctypes.c_uint32),
        ('running_flat_len', ctypes.c_uint32),
        ('pending_ids_offset', ctypes.POINTER(ctypes.c_uint32)),
        ('pending_ids_len', ctypes.POINTER(ctypes.c_uint32)),
        ('pending_device_num', ctypes.POINTER(ctypes.c_int64)),
        ('pending_timeout', ctypes.POINTER(ctypes.c_double)),
        ('pending_device_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('running_ids_offset', ctypes.POINTER(ctypes.c_uint32)),
        ('running_ids_len', ctypes.POINTER(ctypes.c_uint32)),
        ('running_deadline', ctypes.POINTER(ctypes.c_double)),
        ('running_dispatch_seq', ctypes.POINTER(ctypes.c_int64)),
        ('running_device_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('free_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('free_nodes', ctypes.POINTER(ctypes.c_int64)),
        ('free_minors', ctypes.POINTER(ctypes.c_int64)),
        ('managed_ids', ctypes.POINTER(ctypes.c_uint32)),
    ]


class ScheduleOutput(ctypes.Structure):
    _fields_ = [
        ('state_width', ctypes.c_double),
        ('state_deadline', ctypes.c_double),
        ('state_max_width_seen', ctypes.c_double),
        ('state_growth_count', ctypes.c_int64),
        ('state_has_deadline', ctypes.c_int64),
        ('state_draining', ctypes.c_int64),
        ('state_mode', ctypes.c_int64),
        ('decision_draining', ctypes.c_int64),
        ('decision_mode', ctypes.c_int64),
        ('decision_width', ctypes.c_double),
        ('decision_deadline', ctypes.c_double),
        ('decision_protected', ctypes.c_double),
        ('chosen_index', ctypes.c_int64),
    ]


class SelectInput(ctypes.Structure):
    _fields_ = [
        ('explicit_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('free_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('free_nodes', ctypes.POINTER(ctypes.c_int64)),
        ('free_minors', ctypes.POINTER(ctypes.c_int64)),
        ('out_ids', ctypes.POINTER(ctypes.c_uint32)),
        ('out_len', ctypes.POINTER(ctypes.c_uint32)),
        ('device_num', ctypes.c_int64),
        ('explicit_len', ctypes.c_uint32),
        ('free_len', ctypes.c_uint32),
        ('device_count', ctypes.c_uint32),
        ('out_cap', ctypes.c_uint32),
    ]


_LIBRARY = None
_LIBRARY_LOCK = threading.Lock()


def _resolve_library_path() -> Path:
    meipass = getattr(sys, '_MEIPASS', None)
    if meipass is not None:
        base = Path(meipass)
        if not base.is_absolute():
            raise OSError(
                'sys._MEIPASS must be absolute for libneubox_scheduler.so'
            )
        candidate = base / 'libneubox_scheduler.so'
    else:
        repo_root = Path(__file__).resolve().parents[4]
        candidate = repo_root / 'target' / 'release' / 'libneubox_scheduler.so'
    if not candidate.is_absolute():
        raise OSError('libneubox_scheduler.so path must be absolute')
    return candidate


def _configure(lib: ctypes.CDLL) -> None:
    try:
        lib.neubox_scheduler_abi_version
        lib.neubox_scheduler_schedule
        lib.neubox_scheduler_select
    except AttributeError as exc:
        raise RuntimeError(
            f'missing symbol in libneubox_scheduler.so: {exc}'
        ) from exc
    lib.neubox_scheduler_abi_version.argtypes = []
    lib.neubox_scheduler_abi_version.restype = ctypes.c_uint32
    lib.neubox_scheduler_schedule.argtypes = [
        ctypes.POINTER(ScheduleInput),
        ctypes.POINTER(ScheduleOutput),
    ]
    lib.neubox_scheduler_schedule.restype = ctypes.c_int32
    lib.neubox_scheduler_select.argtypes = [ctypes.POINTER(SelectInput)]
    lib.neubox_scheduler_select.restype = ctypes.c_int32


def library() -> ctypes.CDLL:
    """Load, configure, and cache the native scheduler library."""
    global _LIBRARY
    with _LIBRARY_LOCK:
        if _LIBRARY is not None:
            return _LIBRARY
        path = _resolve_library_path()
        if not path.is_file():
            raise OSError(f'libneubox_scheduler.so not found at {path}')
        lib = ctypes.CDLL(str(path))
        _configure(lib)
        version = int(lib.neubox_scheduler_abi_version())
        if version != ABI_VERSION:
            raise RuntimeError(
                f'unsupported scheduler native ABI {version}; '
                f'expected {ABI_VERSION}'
            )
        _LIBRARY = lib
        return lib


def _ptr(typecode: str, ctype, values, keep: list):
    if not values:
        return None
    arr = array.array(typecode, values)
    keep.append(arr)
    view = (ctype * len(arr)).from_buffer(arr)
    keep.append(view)
    return view


def schedule(
    config: tuple[float, float, float, float],
    state: tuple[float, float, int, int, int, int, float],
    pending: tuple[list, list, list | None, list | None, list | None],
    running: tuple[list | None, list | None, list, list, list | None],
    cards: tuple[list[int], list[int], list[int]],
    managed_ids: list[int],
    call: tuple[float, int, int, int, int],
) -> ScheduleOutput:
    """Run one schedule/observe call with caller-owned typed output."""
    pending_num, pending_timeout, pending_offsets, pending_lens, pending_flat = pending
    run_offsets, run_lens, run_deadline, run_dispatch, run_flat = running
    free_ids, free_nodes, free_minors = cards
    now, head_enqueue_seq, high_count, mode, device_count = call
    pending_len = len(pending_num)
    running_len = len(run_deadline)
    free_len = len(free_ids)
    managed_len = len(managed_ids)
    pending_flat_len = len(pending_flat) if pending_flat else 0
    running_flat_len = len(run_flat) if run_flat else 0
    if len(pending_timeout) != pending_len:
        raise ValueError('pending timeout/num length mismatch')
    if len(run_dispatch) != running_len:
        raise ValueError('running dispatch/deadline length mismatch')
    if len(free_nodes) != free_len or len(free_minors) != free_len:
        raise ValueError('free card arrays length mismatch')
    # Only rows with explicit device IDs need offset/length columns.
    for size, offsets, lengths, flat in (
        (pending_len, pending_offsets, pending_lens, pending_flat),
        (running_len, run_offsets, run_lens, run_flat),
    ):
        if not flat and offsets is None and lengths is None:
            continue
        if offsets is None or lengths is None or len(offsets) != size or len(lengths) != size:
            raise ValueError('device offset/length column mismatch')
    if (
        pending_len > MAX_ROWS
        or running_len > MAX_ROWS
        or free_len > MAX_DEVICES
        or managed_len > MAX_DEVICES
        or device_count > MAX_DEVICES
        or pending_flat_len > MAX_IDS
        or running_flat_len > MAX_IDS
    ):
        raise ValueError('native scheduling input exceeds data limits')
    keep: list = []
    inp = ScheduleInput()
    inp.initial, inp.maximum, inp.growth, inp.margin = config
    (
        inp.state_width,
        inp.state_deadline,
        inp.state_has_deadline,
        inp.state_draining,
        inp.state_mode,
        inp.state_growth_count,
        inp.state_max_width_seen,
    ) = state
    inp.now = now
    inp.head_enqueue_seq = head_enqueue_seq
    inp.high_count = high_count
    inp.mode = mode
    inp.pending_len = pending_len
    inp.running_len = running_len
    inp.free_len = free_len
    inp.managed_len = managed_len
    inp.device_count = device_count
    inp.pending_flat_len = pending_flat_len
    inp.running_flat_len = running_flat_len
    inp.pending_ids_offset = _ptr('I', ctypes.c_uint32, pending_offsets, keep)
    inp.pending_ids_len = _ptr('I', ctypes.c_uint32, pending_lens, keep)
    inp.pending_device_num = _ptr('q', ctypes.c_int64, pending_num, keep)
    inp.pending_timeout = _ptr('d', ctypes.c_double, pending_timeout, keep)
    inp.pending_device_ids = _ptr('I', ctypes.c_uint32, pending_flat, keep)
    inp.running_ids_offset = _ptr('I', ctypes.c_uint32, run_offsets, keep)
    inp.running_ids_len = _ptr('I', ctypes.c_uint32, run_lens, keep)
    inp.running_deadline = _ptr('d', ctypes.c_double, run_deadline, keep)
    inp.running_dispatch_seq = _ptr('q', ctypes.c_int64, run_dispatch, keep)
    inp.running_device_ids = _ptr('I', ctypes.c_uint32, run_flat, keep)
    inp.free_ids = _ptr('I', ctypes.c_uint32, free_ids, keep)
    inp.free_nodes = _ptr('q', ctypes.c_int64, free_nodes, keep)
    inp.free_minors = _ptr('q', ctypes.c_int64, free_minors, keep)
    inp.managed_ids = _ptr('I', ctypes.c_uint32, managed_ids, keep)

    out = ScheduleOutput()
    status = int(library().neubox_scheduler_schedule(
        ctypes.byref(inp), ctypes.byref(out),
    ))
    if status != 0:
        raise RuntimeError(f'scheduler native call failed (status={status})')
    if out.chosen_index < -1 or out.chosen_index >= pending_len:
        raise RuntimeError('native scheduler returned an invalid row')
    return out


def select_devices(
    explicit_ids: list[int],
    device_num: int,
    free_ids: list[int],
    free_nodes: list[int],
    free_minors: list[int],
    device_count: int,
) -> list[int]:
    """Select numeric device ids into a caller-owned output array."""
    explicit_len = len(explicit_ids)
    free_len = len(free_ids)
    if len(free_nodes) != free_len or len(free_minors) != free_len:
        raise ValueError('free card arrays length mismatch')
    if explicit_len > MAX_IDS or free_len > MAX_DEVICES:
        raise ValueError('native selection input exceeds data limits')
    if explicit_len:
        capacity = explicit_len
    elif device_num > 0:
        capacity = min(device_num, free_len)
    else:
        capacity = 0
    keep: list = []
    out_array = (ctypes.c_uint32 * capacity)() if capacity else None
    out_len = ctypes.c_uint32(0)
    inp = SelectInput()
    inp.explicit_ids = _ptr('I', ctypes.c_uint32, explicit_ids, keep)
    inp.free_ids = _ptr('I', ctypes.c_uint32, free_ids, keep)
    inp.free_nodes = _ptr('q', ctypes.c_int64, free_nodes, keep)
    inp.free_minors = _ptr('q', ctypes.c_int64, free_minors, keep)
    inp.out_ids = (
        ctypes.cast(out_array, ctypes.POINTER(ctypes.c_uint32))
        if out_array is not None else None
    )
    inp.out_len = ctypes.cast(
        ctypes.pointer(out_len), ctypes.POINTER(ctypes.c_uint32),
    )
    inp.device_num = device_num
    inp.explicit_len = explicit_len
    inp.free_len = free_len
    inp.device_count = device_count
    inp.out_cap = capacity
    status = int(library().neubox_scheduler_select(ctypes.byref(inp)))
    if status != 0:
        raise RuntimeError(f'scheduler native select failed (status={status})')
    count = int(out_len.value)
    if count == 0 or out_array is None:
        return []
    return list(out_array[:count])


__all__ = [
    'ABI_VERSION',
    'library',
    'schedule',
    'select_devices',
]

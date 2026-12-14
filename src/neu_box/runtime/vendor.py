"""Vendor identity mapping kept separate from generic NUMA topology.

The device info script may expose ``pci_bus_id`` for cards whose character
device sysfs link does not identify the PCI function.  That is vendor data, not
NUMA knowledge: :mod:`neu_box.runtime.numa` consumes the resulting mapping but
does all node lookup itself.

Two vendor shapes are supported without guessing:

* NVIDIA: an explicit physical ``minor`` is authoritative; BDF is normalized to
  the generic ``0000:bb:dd.f`` form that sysfs uses.
* Ascend: actual ``npu_info.sh`` emits ``npu_id`` (not ``minor``).  The repo's
  documented single-chip contract maps ``npu_id`` to the physical
  ``/dev/davinci<npu_id>`` minor.  This is accepted only when the row explicitly
  says ``mapping_certain: true``; ambiguous/multichip/conflicting rows are
  dropped rather than guessed.

Invalid/empty/partial probe results are not cached as a permanent empty answer.
A complete, conflict-free mapping is cached because it is stable topology.
"""

from __future__ import annotations

import logging
import re
import threading

from neu_box.runtime import devices, numa

logger = logging.getLogger(__name__)

_BDF_SHORT = re.compile(r'^[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$')
_BDF_FULL = re.compile(r'^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$')
_MAX_ID = 0xFFFFFFFF

_cache: dict[str, str] | None = None
_cache_lock = threading.Lock()


def reset_cache() -> None:
    global _cache
    with _cache_lock:
        _cache = None


def normalize_bdf(value) -> str | None:
    """Shared canonical BDF form; see :func:`neu_box.runtime.numa.normalize_bdf`."""
    return numa.normalize_bdf(value)

def _parse_id(value, name: str) -> int | None:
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
    if not 0 <= number <= _MAX_ID:
        return None
    return number


def _entry_minor(entry: dict) -> int | None:
    """Resolve one row to a physical minor, or None when uncertain/conflicting."""
    if entry.get('identity_ambiguous') is True:
        return None
    has_minor = 'minor' in entry and entry.get('minor') is not None
    has_npu = 'npu_id' in entry and entry.get('npu_id') is not None
    if not has_minor and not has_npu:
        return None
    minor = _parse_id(entry.get('minor'), 'minor') if has_minor else None
    npu = _parse_id(entry.get('npu_id'), 'npu_id') if has_npu else None
    if has_minor and minor is None:
        return None
    if has_npu and npu is None:
        return None
    if minor is not None and npu is not None and minor != npu:
        # Conflicting vendor identities: do not guess which one is the card.
        return None
    if entry.get('mapping_certain') is False:
        return None
    if minor is not None:
        # NVIDIA explicit minor semantics; mapping_certain may be absent.
        return minor
    # Ascend npu_id-only is the documented single-chip mapping, but only with
    # explicit certainty evidence.
    if entry.get('mapping_certain') is not True:
        return None
    return npu


def pci_bus_ids() -> dict[str, str]:
    """Return ``major:minor -> canonical PCI BDF`` for managed cards.

    A complete conflict-free mapping is cached.  A failed/empty/partial probe
    returns only what it proved and leaves unknown cards retryable (no permanent
    empty cache).
    """
    global _cache
    with _cache_lock:
        if _cache is not None:
            return dict(_cache)

    data = devices.info_script_data(details=True)
    if not isinstance(data, dict):
        return {}
    entries = data.get('devices')
    if not isinstance(entries, list) or not entries:
        return {}
    managed = devices.discover_nodes()

    by_minor: dict[str, str] = {}
    conflicts: set[str] = set()
    bdf_owners: dict[str, set[str]] = {}
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        minor = _entry_minor(entry)
        if minor is None:
            continue
        bdf = normalize_bdf(entry.get('pci_bus_id'))
        if bdf is None:
            continue
        key = str(minor)
        previous = by_minor.get(key)
        if previous is not None and previous != bdf:
            conflicts.add(key)
        else:
            by_minor[key] = bdf
        bdf_owners.setdefault(bdf, set()).add(key)

    # Two different minors claiming the same PCI function is ambiguous too.
    for owners in bdf_owners.values():
        if len(owners) > 1:
            conflicts.update(owners)

    mapping: dict[str, str] = {}
    for device in managed:
        try:
            minor = str(int(str(device).split(':', 1)[1]))
        except (IndexError, TypeError, ValueError):
            continue
        if minor in conflicts:
            continue
        bdf = by_minor.get(minor)
        if bdf is not None:
            mapping[device] = bdf

    if managed and len(mapping) == len(managed) and not conflicts:
        with _cache_lock:
            _cache = dict(mapping)
    return mapping


__all__ = ['normalize_bdf', 'pci_bus_ids', 'reset_cache']

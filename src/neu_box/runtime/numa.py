"""Generic Linux NUMA topology for accelerator character devices.

This module knows nothing about a vendor: it maps ``major:minor`` to the PCI
BDF exposed by generic sysfs and reads that PCI device's ``numa_node``.  Vendor
identity data is supplied by :mod:`neu_box.runtime.vendor` and is only used as
a fallback when sysfs cannot identify the card.

Only the stable card -> NUMA-node mapping is cached.  Occupancy itself is never
cached here; callers pass the fresh free set on every decision.
"""

from __future__ import annotations

import os
import re
import threading
from typing import Iterable, Mapping

PCI_BDF = re.compile(r'^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]$')
_BDF_SHORT = re.compile(r'^[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]$')

_cache: dict[str, int] = {}
_cache_lock = threading.Lock()

_UNKNOWN = None


def normalize_bdf(value: str | None) -> str | None:
    """Return canonical ``dddd:bb:dd.f`` sysfs form, or None when malformed.

    Accepts short vendor BDFs (``01:00.0``), the normal 4-hex domain form, and
    the 8-hex-domain form emitted by some tooling (``00000000:01:00.0``).
    Missing/malformed values stay unknown; this never guesses a domain.
    """
    if not isinstance(value, str):
        return None
    text = value.strip().lower()
    while text.startswith('00000000:'):
        text = text[len('00000000:'):]
    if PCI_BDF.fullmatch(text):
        return text
    if _BDF_SHORT.fullmatch(text):
        return '0000:' + text
    return None


def reset_cache() -> None:
    """Test hook: forget stable topology learned in this process."""
    with _cache_lock:
        _cache.clear()


def _minor(device: str) -> int:
    try:
        return int(str(device).split(':', 1)[1])
    except (IndexError, TypeError, ValueError):
        return 1 << 30


def bdf_from_sysfs(device: str, sys_root: str = '/sys') -> str | None:
    """Resolve a character device's PCI BDF through generic sysfs, if any."""
    path = os.path.join(sys_root, 'dev', 'char', str(device), 'device')
    try:
        resolved = os.path.realpath(path)
    except OSError:
        return None
    name = os.path.basename(resolved.rstrip('/'))
    return name if PCI_BDF.fullmatch(name) else None


def numa_node_for_bdf(bdf: str, sys_root: str = '/sys') -> int | None:
    """Read ``numa_node`` for a BDF.  Missing, unreadable and -1 are unknown."""
    canonical = normalize_bdf(bdf)
    if canonical is None:
        return None
    path = os.path.join(sys_root, 'bus', 'pci', 'devices', canonical, 'numa_node')
    try:
        with open(path, encoding='ascii') as handle:
            text = handle.read().strip()
    except (OSError, UnicodeError):
        return None
    try:
        node = int(text)
    except ValueError:
        return None
    return node if node >= 0 else None


def device_numa_node(
    device: str,
    *,
    vendor_bdf: str | None = None,
    sys_root: str = '/sys',
) -> int | None:
    """Resolve one card to a real NUMA node, or ``None`` when unknown."""
    bdfs = [bdf_from_sysfs(device, sys_root=sys_root)]
    if vendor_bdf:
        bdfs.append(vendor_bdf)
    for bdf in bdfs:
        if not bdf:
            continue
        node = numa_node_for_bdf(bdf, sys_root=sys_root)
        if node is not None:
            return node
    return None


def device_numa_nodes(
    devices: Iterable[str],
    *,
    vendor_bdf: Mapping[str, str] | None = None,
    sys_root: str = '/sys',
) -> dict[str, int | None]:
    """Return the current topology view for ``devices``.

    Known nodes are cached because physical card topology is stable.  Unknown
    cards are deliberately not cached: a later driver/sysfs change may make
    them resolvable, and an unknown node must never be promoted to a real one.
    """
    result: dict[str, int | None] = {}
    for device in devices:
        with _cache_lock:
            cached = _cache.get(device)
        if cached is not None:
            result[device] = cached
            continue
        node = device_numa_node(
            device,
            vendor_bdf=(vendor_bdf or {}).get(device),
            sys_root=sys_root,
        )
        if node is not None:
            with _cache_lock:
                _cache[device] = node
        result[device] = node
    return result


def node_text(node: int | None) -> str:
    return 'unknown' if node is None else str(node)


__all__ = [
    'PCI_BDF',
    'bdf_from_sysfs',
    'device_numa_node',
    'device_numa_nodes',
    'node_text',
    'normalize_bdf',
    'numa_node_for_bdf',
    'reset_cache',
    '_minor',
]

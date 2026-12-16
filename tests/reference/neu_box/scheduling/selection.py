"""The one automatic device selector shared by prediction and allocation.

Explicit ``device_ids`` are returned unchanged.  For an automatic request the
selector first tries to fit the whole request on one known NUMA node (lowest
node id wins).  If no single known node has enough free cards it immediately
falls back to a deterministic cross-node order: known nodes ascending by node
id and minor, then unknown-node cards by minor.  Unknown/``-1`` nodes are never
grouped together as if they were a real node.

Only the stable topology is cached in :mod:`neu_box.runtime.numa`; the ``free``
set is supplied by the caller for every decision.  Topology discovery stays in
Python, while the deterministic card choice itself runs in Rust.
"""

from __future__ import annotations

from typing import Iterable

from neu_box.runtime import numa, vendor
from neu_box.scheduling import _native


def _minor(device: str) -> int:
    return numa._minor(device)


def _topology(devices: Iterable[str]) -> dict[str, int | None]:
    devices = list(devices)
    try:
        topology = numa.device_numa_nodes(devices)
        missing = [device for device in devices if topology.get(device) is None]
        if missing:
            # Vendor identity is only a fallback for cards generic sysfs could
            # not resolve; keep it out of the generic query path otherwise.
            topology.update(numa.device_numa_nodes(
                missing, vendor_bdf=vendor.pci_bus_ids(),
            ))
        return topology
    except Exception:
        # Missing/unreadable topology must fall back safely, never fake a node.
        return {device: None for device in devices}


def card_metadata(devices, topology):
    """Use the same normalized topology for prediction and allocation."""
    nodes, minors = [], []
    for device in devices:
        try:
            node = int(topology.get(device, -1))
        except (ValueError, TypeError):
            node = -1
        nodes.append(max(node, -1))
        minors.append(_minor(device))
    return nodes, minors


def select_devices(
    device_ids: Iterable[str] | None,
    device_num: int,
    free: Iterable[str],
    *,
    topology: dict[str, int | None] | None = None,
) -> list[str]:
    """Choose the actual card list for one request.

    Returns ``[]`` when an automatic request cannot be satisfied from ``free``.
    """
    chosen = list(device_ids or [])
    if chosen:
        return chosen
    try:
        count = int(device_num)
    except (TypeError, ValueError):
        return []
    if count <= 0:
        return []
    available = list(free)
    if len(available) < count:
        return []
    if topology is None:
        topology = _topology(available)

    nodes, minors = card_metadata(available, topology)
    # The free list itself is the numeric ID table for an allocation.
    size = len(available)
    selected = _native.select_devices([], count, list(range(size)), nodes, minors, size)
    return [available[index] for index in selected]


__all__ = ['select_devices']

"""The one automatic device selector shared by prediction and allocation.

Explicit ``device_ids`` are returned unchanged.  For an automatic request the
selector first tries to fit the whole request on one known NUMA node (lowest
node id wins).  If no single known node has enough free cards it immediately
falls back to a deterministic cross-node order: known nodes ascending by node
id and minor, then unknown-node cards by minor.  Unknown/``-1`` nodes are never
grouped together as if they were a real node.

Only the stable topology is cached in :mod:`neu_box.runtime.numa`; the ``free``
set is supplied by the caller for every decision.
"""

from __future__ import annotations

from typing import Iterable

from neu_box.runtime import numa, vendor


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


def select_devices(
    device_ids: Iterable[str] | None,
    device_num: int,
    free: Iterable[str],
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

    topology = _topology(available)

    def known(device: str) -> int | None:
        node = topology.get(device)
        try:
            value = int(node) if node is not None else -1
        except (TypeError, ValueError):
            return None
        # -1 is Linux's "no NUMA node" sentinel, not a real group.
        return value if value >= 0 else None

    groups: dict[int, list[str]] = {}
    for device in available:
        node = known(device)
        if node is not None:
            groups.setdefault(node, []).append(device)
    for node in sorted(groups):
        cards = sorted(groups[node], key=_minor)
        if len(cards) >= count:
            return cards[:count]

    # No single node can hold the request.  Do not wait for it: take the
    # deterministic cross-node prefix immediately.
    ordered = sorted(
        available,
        key=lambda device: (
            0, known(device), _minor(device),
        ) if known(device) is not None else (
            1, 0, _minor(device),
        ),
    )
    return ordered[:count]


__all__ = ['select_devices']

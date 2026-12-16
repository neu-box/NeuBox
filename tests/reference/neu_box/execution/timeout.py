"""Optional per-task execution timeout parsing.

The HTTP API accepts ``timeout`` in seconds; the CLI accepts a Go duration and
serialises it to the same seconds value.  A missing/``null`` value means no
*request-level* limit.  A non-zero ``NEU_BOX_COMMAND_TIMEOUT`` is an optional
administrator cap: the effective limit is the smaller finite value of the
request and the cap, and an omitted request still uses the cap.  The effective
value is persisted with the task and is the only one used by the scheduler and
executor.

This value bounds *command execution* only.  Queue waiting, HTTP request
timeouts, node maintenance waits and Docker API calls have their own limits.
"""

from __future__ import annotations

import math
from typing import Any

# Ten years.  Larger values are rejected rather than risking arithmetic
# overflow in monotonic deadline calculations or a misleading persisted value.
MAX_TASK_TIMEOUT_SECONDS = 10 * 365 * 24 * 60 * 60


class TaskTimeoutError(ValueError):
    """The requested execution timeout is not a finite positive duration."""


def parse_task_timeout(raw: Any) -> float | None:
    """Validate an API/DB timeout value.

    ``None`` is the backwards-compatible "no limit" value.  Booleans are
    rejected explicitly (Python's ``bool`` is an ``int`` subclass); strings,
    ``NaN``, infinities, zero, negative values and values above the supported
    upper bound are also rejected.
    """
    if raw is None:
        return None
    if isinstance(raw, bool) or not isinstance(raw, (int, float)):
        raise TaskTimeoutError('timeout 必须是正数秒（不能是布尔值或字符串）')
    try:
        value = float(raw)
    except (OverflowError, ValueError) as exc:
        raise TaskTimeoutError('timeout 必须是有限正数秒') from exc
    if not math.isfinite(value) or value <= 0:
        raise TaskTimeoutError('timeout 必须是有限正数秒')
    if value > MAX_TASK_TIMEOUT_SECONDS:
        raise TaskTimeoutError(
            f'timeout 不能超过 {MAX_TASK_TIMEOUT_SECONDS} 秒'
        )
    return value


def configured_command_timeout() -> float | None:
    """Administrator-wide execution cap from ``NEU_BOX_COMMAND_TIMEOUT``.

    ``0`` (or a negative value, as the historical implementation treated it)
    means no node cap.  This is an optional *cap*, not a per-task default: the
    effective limit is the smaller finite value of the request timeout and this
    cap.  Read it once when the Worker queue starts and store the resulting
    effective value per task so a live config change cannot alter a running or
    queued task's supervision.
    """
    from neu_box.config import env_int

    value = env_int("NEU_BOX_COMMAND_TIMEOUT", 0)
    return float(value) if value > 0 else None


def effective_task_timeout(requested: float | None,
                           node_cap: float | None) -> float | None:
    """Return the single effective hard limit, or ``None`` if unlimited."""
    requested = parse_task_timeout(requested)
    if node_cap is not None:
        node_cap = parse_task_timeout(node_cap)
    if requested is None:
        return node_cap
    if node_cap is None:
        return requested
    return min(requested, node_cap)


def deadline_from_start(started_at: float, timeout_seconds: float | None) -> float | None:
    """Wall-clock deadline metadata for a task that just started."""
    if timeout_seconds is None:
        return None
    return float(started_at) + float(timeout_seconds)

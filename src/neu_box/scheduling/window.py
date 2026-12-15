"""Bounded trial-window scheduling for blocked FIFO heads.

The default policy is a strict FIFO window (not a budget): fitting heads start
immediately.  A blocked head is protected by the earliest *provable* finite
release time derived from running tasks that have a finite hard timeout.  Later
tasks are admitted only when their own hard-runtime bound (timeout plus the
configured setup/cleanup margin) fits that window and they fit currently free
cards.  A task with no timeout may start only as the fitting FIFO head.

When no finite head start can be proved the head gets a fixed speculative
window ``W0``.  The window grows by the configured factor only when its
deadline expires; dispatches, ticks, early finishes and new arrivals never
slide it.  It is capped at ``Wmax`` and subsequent windows stay fixed at the
cap.  The policy itself is implemented and tested in Rust; this module keeps
the existing Python interface and maps queue entries to numeric columns.
"""

from __future__ import annotations

import math
import time
from dataclasses import dataclass, field
from typing import Any, Callable

from neu_box.config import ConfigError, env_float
from neu_box.scheduling import _native, entries, selection
from neu_box.scheduling.selection import select_devices

_NAN = float('nan')
_SEQ_NONE = -(1 << 63)
_MODE_CODES = {None: 0, 'known': 1, 'speculative': 2, 'drain': 3}
_MODE_NAMES = {code: name for name, code in _MODE_CODES.items()}


@dataclass(frozen=True)
class WindowConfig:
    initial: float = 300.0       # 5 minutes, not 5 seconds
    maximum: float = 1200.0      # 20 minutes
    growth: float = 1.5
    margin: float = 30.0         # setup/cleanup slack for release prediction

    @classmethod
    def from_env(cls) -> "WindowConfig":
        config = cls(
            initial=env_float("NEU_BOX_SCHED_WINDOW_INITIAL", cls.initial),
            maximum=env_float("NEU_BOX_SCHED_WINDOW_MAX", cls.maximum),
            growth=env_float("NEU_BOX_SCHED_WINDOW_GROWTH", cls.growth),
            margin=env_float("NEU_BOX_SCHED_WINDOW_MARGIN", cls.margin),
        )
        config.validate()
        return config

    def validate(self) -> None:
        values = {
            'NEU_BOX_SCHED_WINDOW_INITIAL': self.initial,
            'NEU_BOX_SCHED_WINDOW_MAX': self.maximum,
            'NEU_BOX_SCHED_WINDOW_GROWTH': self.growth,
            'NEU_BOX_SCHED_WINDOW_MARGIN': self.margin,
        }
        for name, value in values.items():
            if not math.isfinite(value):
                raise ConfigError(f"{name} 必须是有限数字")
        if self.initial <= 0:
            raise ConfigError("NEU_BOX_SCHED_WINDOW_INITIAL 必须大于 0")
        if self.maximum <= 0:
            raise ConfigError("NEU_BOX_SCHED_WINDOW_MAX 必须大于 0")
        if self.maximum < self.initial:
            raise ConfigError(
                "NEU_BOX_SCHED_WINDOW_MAX 不能小于 "
                "NEU_BOX_SCHED_WINDOW_INITIAL"
            )
        if self.growth <= 1.0:
            raise ConfigError("NEU_BOX_SCHED_WINDOW_GROWTH 必须大于 1")
        if self.margin < 0:
            raise ConfigError("NEU_BOX_SCHED_WINDOW_MARGIN 不能为负")


@dataclass
class WindowDecision:
    """Result of one policy observation."""

    draining: bool = False
    dispatch: tuple[str, str] | None = None
    mode: str | None = None
    head_id: str | None = None
    width: float | None = None
    deadline: float | None = None
    protected_time: float | None = None

    @property
    def dispatch_identifier(self) -> str | None:
        return None if self.dispatch is None else self.dispatch[1]


def _candidate_devices(
    value: Any,
    free: list[str],
    *,
    topology: dict[str, int | None] | None = None,
) -> list[str]:
    device_ids, device_num = entries.device_request(value)
    return select_devices(device_ids, device_num, free, topology=topology)


@dataclass
class TrialWindow:
    config: WindowConfig = field(default_factory=WindowConfig)
    clock: Callable[[], float] = time.monotonic

    head_key: tuple[str, str] | None = None
    width: float = 0.0
    deadline: float | None = None
    draining: bool = False
    mode: str | None = None
    growth_count: int = 0
    max_width_seen: float = 0.0

    def _reset(self):
        self.head_key = None
        self.width = 0.0
        self.deadline = None
        self.draining = False
        self.mode = None

    def _sync_head(self, pending):
        if not pending:
            self._reset()
            return ('', '')
        kind, value = pending[0]
        key = (kind, entries.identifier(value))
        if key != self.head_key:
            self._reset()
            self.head_key = key
        return kind, value

    def _release_deadline(self, value: Any) -> float | None:
        return entries.scheduled_release_deadline(value, self.config.margin)

    def _run_native(
        self,
        pending,
        running,
        free,
        managed,
        *,
        now: float,
        mode: int,
        high_count: int = 0,
        topology: dict[str, int | None] | None = None,
    ):
        # Dense IDs are local to this observation. Reuse the mapping for
        # free, managed, requested and allocated devices, even during outages.
        device_map = {}

        def device_id(device):
            return device_map.setdefault(device, len(device_map))

        free_ids = [device_id(device) for device in free]
        free_nodes, free_minors = selection.card_metadata(free, topology or {})
        managed_ids = [device_id(device) for device in managed]

        # The native ABI borrows flat ID arrays. For the common case of
        # automatic requests no per-row ID metadata is needed.
        run_deadline, run_dispatch = [], []
        run_offsets, run_lens, run_flat = [], [], []
        for item in running:
            deadline = self._release_deadline(item)
            run_deadline.append(_NAN if deadline is None else deadline)
            seq = entries.dispatch_seq(item)
            run_dispatch.append(_SEQ_NONE if seq is None else seq)
            devices = entries.running_devices(item)
            run_offsets.append(len(run_flat))
            run_lens.append(len(devices))
            run_flat.extend(device_id(device) for device in devices)

        pending_num, pending_timeout, pending_flat = [], [], []
        pending_offsets = pending_lens = None
        head_seq = entries.enqueue_seq(pending[0][1])
        for index, (_kind, value) in enumerate(pending):
            ids, num = entries.device_request(value)
            pending_num.append(num)
            timeout = entries.timeout_seconds(value)
            pending_timeout.append(_NAN if timeout is None else timeout)
            if ids:
                if pending_offsets is None:
                    pending_offsets = [0] * len(pending)
                    pending_lens = [0] * len(pending)
                pending_offsets[index] = len(pending_flat)
                pending_lens[index] = len(ids)
                pending_flat.extend(device_id(device) for device in ids)

        state = (
            self.width,
            self.deadline if self.deadline is not None else 0.0,
            1 if self.deadline is not None else 0,
            1 if self.draining else 0,
            _MODE_CODES[self.mode],
            self.growth_count,
            self.max_width_seen,
        )
        return _native.schedule(
            (
                self.config.initial,
                self.config.maximum,
                self.config.growth,
                self.config.margin,
            ),
            state,
            (
                pending_num,
                pending_timeout,
                pending_offsets,
                pending_lens,
                pending_flat,
            ),
            (
                run_offsets,
                run_lens,
                run_deadline,
                run_dispatch,
                run_flat,
            ),
            (free_ids, free_nodes, free_minors),
            managed_ids,
            (
                now,
                _SEQ_NONE if head_seq is None else head_seq,
                high_count,
                mode,
                len(device_map),
            ),
        )

    def _apply_state(self, result: _native.ScheduleOutput):
        self.width = result.state_width
        self.deadline = result.state_deadline if result.state_has_deadline else None
        self.draining = bool(result.state_draining)
        self.mode = _MODE_NAMES[result.state_mode]
        self.growth_count = result.state_growth_count
        self.max_width_seen = result.state_max_width_seen

    def observe(
        self,
        pending: list[tuple[str, Any]],
        running: list[Any],
        free: list[str],
        managed: list[str],
        *,
        now: float | None = None,
    ) -> WindowDecision:
        """Update per-head state and optionally choose a bounded backfill."""
        now = self.clock() if now is None else float(now)
        self._sync_head(pending)
        if not pending:
            return WindowDecision()
        result = self._run_native(
            pending, running, free, managed,
            now=now, mode=0, high_count=0, topology=None,
        )
        self._apply_state(result)
        mode = _MODE_NAMES[result.decision_mode]
        dispatch = None
        if result.chosen_index >= 0:
            kind, value = pending[result.chosen_index]
            dispatch = (kind, entries.identifier(value))
        return WindowDecision(
            draining=bool(result.decision_draining),
            dispatch=dispatch,
            mode=mode,
            head_id=entries.identifier(pending[0][1]),
            width=result.decision_width if mode in ('speculative', 'drain') else None,
            deadline=self.deadline,
            protected_time=result.decision_protected if mode == 'known' else None,
        )

    def schedule_pick(
        self,
        pending,
        running,
        free,
        managed,
        *,
        high_count: int,
        topology: dict[str, int | None] | None = None,
        now: float | None = None,
    ) -> int:
        """Run window + blocked-head arbitration and return a row index."""
        now = self.clock() if now is None else float(now)
        self._sync_head(pending)
        if not pending:
            return -1
        result = self._run_native(
            pending, running, free, managed,
            now=now, mode=1, high_count=high_count, topology=topology,
        )
        self._apply_state(result)
        return result.chosen_index

    def status(self) -> dict:
        """Ephemeral scheduler state for tests/observability (not persisted)."""
        return {
            'head_id': None if self.head_key is None else self.head_key[1],
            'mode': self.mode,
            'draining': self.draining,
            'width': self.width,
            'deadline': self.deadline,
            'growth_count': self.growth_count,
            'max_width_seen': self.max_width_seen,
            'config': {
                'initial': self.config.initial,
                'maximum': self.config.maximum,
                'growth': self.config.growth,
                'margin': self.config.margin,
            },
        }

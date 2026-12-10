"""Bounded trial-window scheduling for blocked FIFO heads.

The default policy is a strict FIFO window (not a budget): fitting heads start
immediately.  A blocked head is protected by the earliest *provable* finite
release time derived from running tasks that have a finite hard timeout.  Later
tasks are admitted only when their own hard-runtime bound (timeout plus the
configured setup/cleanup margin) fits that window and they fit currently free
cards.  A task with no timeout may start only as the fitting FIFO head.

When no finite head start can be proved (for example an older running task with
no timeout, or a finite task that has been dispatched but has not yet reported
its actual execution start), the head gets a fixed speculative window ``W0``.
The window grows by the configured factor only when its deadline expires;
dispatches, ticks, early finishes and new arrivals never slide it.  It is
capped at ``Wmax`` and subsequent windows stay fixed at the cap.  This cap is a
speculative window width, not a bound on a job's actual FIFO wait.

Candidate admission uses ``dispatch time + effective timeout + margin`` as a
planning bound.  The margin is intended to cover setup/cleanup, but it is an
assumption, not a guarantee: if Docker/sandbox setup takes longer, the
candidate's actual execution start (and therefore its hard deadline) can be
later than the predicted window.  The scheduler notices the actual start when
the executor callback arrives and stops claiming that earlier finite release;
it cannot retroactively undo an admission.  Operators should size the margin
above their worst normal setup time.

The policy keeps only per-head ephemeral state (width, deadline, drain flag).
It is reset on an actual head change or removal, never on a tick.
"""

from __future__ import annotations

import math
import time
from dataclasses import dataclass, field
from typing import Any, Callable, Iterable

from neu_box.config import ConfigError, env_float
from neu_box.scheduling import entries

EPS = 1e-9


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


def _fits(request: tuple[list[str], int], available: Iterable[str]) -> bool:
    device_ids, device_num = request
    available = set(available)
    if device_ids:
        return all(device in available for device in device_ids)
    return device_num <= 0 or len(available) >= device_num


def _candidate_devices(value: Any, free: list[str]) -> list[str]:
    device_ids, device_num = entries.device_request(value)
    if device_ids:
        return list(device_ids)
    if device_num > 0:
        return list(free[:device_num])
    return []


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

    def _sync_head(self, pending: list[tuple[str, Any]]) -> tuple[str, Any]:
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

    def _earliest_head_start(
        self,
        now: float,
        head: Any,
        running: list[Any],
        free: list[str],
        managed: list[str],
        extra: list[tuple[float, list[str]]] | None = None,
    ) -> float | None:
        """Earliest conservative time the head can fit, or ``None``.

        Unknown running occupancy (including external busy devices) is forever.
        Known finite releases are used as release bounds.  Explicit IDs are
        checked against the resulting device set, so a finite start is not
        claimed merely because enough *unrelated* cards release.
        """
        managed_set = set(managed)
        if not managed_set:
            return now if _fits(entries.device_request(head), []) else None
        permanent: set[str] = set()
        known: list[tuple[float, list[str]]] = []
        allocated_running: set[str] = set()
        for item in running:
            devices = set(entries.running_devices(item))
            allocated_running.update(devices & managed_set)
            deadline = self._release_deadline(item)
            if deadline is None:
                permanent.update(devices & managed_set)
            else:
                known.append((deadline, sorted(devices & managed_set)))
        # Everything managed but neither currently free nor allocated to a
        # running entry is external/unknown occupancy and never releases by a
        # managed deadline.
        permanent.update(managed_set - set(free) - allocated_running)
        for deadline, devices in extra or []:
            known.append((float(deadline), list(devices)))
        times = [now] + sorted({
            deadline for deadline, _devices in known if deadline > now
        })
        request = entries.device_request(head)
        for moment in times:
            unavailable = set(permanent)
            for deadline, devices in known:
                if deadline > moment + EPS:
                    unavailable.update(devices)
            if _fits(request, managed_set - unavailable):
                return moment
        return None

    def observe(
        self,
        pending: list[tuple[str, Any]],
        running: list[Any],
        free: list[str],
        managed: list[str],
        *,
        now: float | None = None,
    ) -> WindowDecision:
        """Update per-head state and optionally choose a bounded backfill.

        ``pending`` must be in scheduler order with the protected head first.
        The caller has already tried to dispatch a fitting head (and safe CPU /
        existing high-priority-disjoint work), so this method starts from "the
        head does not fit the current free pool".
        """
        now = self.clock() if now is None else float(now)
        kind, head = self._sync_head(pending)
        if not pending:
            return WindowDecision()
        head_id = entries.identifier(head)

        head_sequence = entries.enqueue_seq(head)
        # Overtakers are identified by permanent enqueue/dispatch sequence,
        # never by priority sort key.  An older low-priority job that was
        # already running when a new high-priority head arrived must not be
        # mistaken for an overtaker merely because its sort key is "later".
        later_running = [
            item for item in running
            if head_sequence is not None
            and entries.dispatch_seq(item) is not None
            and entries.dispatch_seq(item) > head_sequence
        ]
        if self.draining:
            return WindowDecision(
                draining=True, mode='drain', head_id=head_id,
                width=self.width, deadline=self.deadline,
            )
        if later_running:
            baseline = set(free)
            managed_set = set(managed)
            for item in later_running:
                baseline.update(
                    device for device in entries.running_devices(item)
                    if device in managed_set
                )
            if _fits(entries.device_request(head), baseline):
                # Later overtakers are the only thing blocking the head.  Stop
                # new admissions/growth and let the existing ones drain.
                self.draining = True
                self.mode = 'drain'
                self.deadline = None
                return WindowDecision(
                    draining=True, mode='drain', head_id=head_id,
                    width=self.width,
                )

        protected = self._earliest_head_start(
            now, head, running, free, managed,
        )
        if protected is not None:
            # A finite release makes speculative windows unnecessary.  A head
            # that previously had one stops growing immediately.
            self.mode = 'known'
            self.deadline = None
            for candidate_kind, candidate in pending[1:]:
                timeout = entries.timeout_seconds(candidate)
                if timeout is None:
                    continue
                if now + timeout + self.config.margin > protected + EPS:
                    continue
                if not _fits(entries.device_request(candidate), free):
                    continue
                candidate_devices = _candidate_devices(candidate, free)
                release = now + timeout + self.config.margin
                after = self._earliest_head_start(
                    now, head, running, free, managed,
                    extra=[(release, candidate_devices)],
                )
                if after is None or after > protected + EPS:
                    continue
                return WindowDecision(
                    dispatch=(candidate_kind, entries.identifier(candidate)),
                    mode='known', head_id=head_id,
                    protected_time=protected,
                )
            return WindowDecision(
                mode='known', head_id=head_id, protected_time=protected,
            )

        if self.mode != 'speculative' or self.deadline is None:
            self.width = self.config.initial
            self.deadline = now + self.width
            self.mode = 'speculative'
            self.max_width_seen = max(self.max_width_seen, self.width)
        elif now >= self.deadline:
            previous = self.width
            self.width = min(
                self.config.maximum, previous * self.config.growth,
            )
            self.deadline = now + self.width
            if self.width > previous + EPS:
                self.growth_count += 1
            self.max_width_seen = max(self.max_width_seen, self.width)

        for candidate_kind, candidate in pending[1:]:
            timeout = entries.timeout_seconds(candidate)
            if timeout is None:
                continue
            if now + timeout + self.config.margin > self.deadline + EPS:
                continue
            if not _fits(entries.device_request(candidate), free):
                continue
            return WindowDecision(
                dispatch=(candidate_kind, entries.identifier(candidate)),
                mode='speculative', head_id=head_id,
                width=self.width, deadline=self.deadline,
            )
        return WindowDecision(
            mode='speculative', head_id=head_id,
            width=self.width, deadline=self.deadline,
        )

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

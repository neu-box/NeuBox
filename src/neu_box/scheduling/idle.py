"""Node-wide sustained-idle reclamation policy for running command tasks.

This module deliberately contains no database state.  The policy is read once
when the Worker queue starts; per-task observation counters live only in the
Worker process and disappear on restart.  The sampler is request-independent:
the queue watchdog asks for exactly one fresh vendor snapshot per interval and
feeds it to every eligible task.  It never uses the WebUI telemetry cache.

Only a NeuBox-managed command task that has actually started execution and owns
at least one assigned accelerator card is eligible.  A low utilisation sample is
an enforcement policy, not proof that the workload is dead: waiting training
jobs and inference services are intentionally covered as well.  There is no
CPU, TTY, process-name, log-writing or per-task opt-out exemption.
"""

from __future__ import annotations

import math
import time
from dataclasses import dataclass, field
from typing import Callable, Mapping

from neu_box.config import env_text
from neu_box.execution.timeout import MAX_TASK_TIMEOUT_SECONDS
from neu_box.runtime import telemetry

# ── Environment keys ─────────────────────────────────────────────────
TIMEOUT_ENV = 'NEU_BOX_TASK_IDLE_TIMEOUT'
WARMUP_ENV = 'NEU_BOX_TASK_IDLE_WARMUP'
SAMPLE_INTERVAL_ENV = 'NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL'
WARNING_ENV = 'NEU_BOX_TASK_IDLE_WARNING'
UTILIZATION_ENV = 'NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD'

DEFAULT_TIMEOUT_SECONDS = 900.0
DEFAULT_WARMUP_SECONDS = 600.0
DEFAULT_SAMPLE_INTERVAL_SECONDS = 30.0
DEFAULT_WARNING_SECONDS = 300.0
DEFAULT_UTILIZATION_THRESHOLD_PERCENT = 1.0

# One missed background cycle is tolerated; a longer sampling hole invalidates
# the accumulated observation instead of pretending it was continuous.
OBSERVATION_GAP_MULTIPLIER = 3.0
MIN_SAMPLE_INTERVAL_SECONDS = 1.0

PHASE_WARMUP = 'warmup'
PHASE_ACTIVE = 'active'
PHASE_IDLE = 'idle'
PHASE_WARNING = 'warning'
PHASE_UNKNOWN = 'unknown'
PHASE_TERMINATING = 'terminating'


class IdlePolicyError(ValueError):
    """An idle-watchdog environment value is not safe to use."""


def _env_number(name: str, default: float) -> float:
    raw = env_text(name, str(default))
    try:
        value = float(raw)
    except (TypeError, ValueError) as exc:
        raise IdlePolicyError(f'{name} 必须是有限数字，实际为 {raw!r}') from exc
    if not math.isfinite(value):
        raise IdlePolicyError(f'{name} 必须是有限数字，实际为 {raw!r}')
    return value


@dataclass(frozen=True)
class IdlePolicy:
    """Validated node policy.  ``timeout_seconds == 0`` disables it globally."""

    enabled: bool
    timeout_seconds: float
    warmup_seconds: float
    sample_interval_seconds: float
    warning_seconds: float
    utilization_threshold_percent: float

    @property
    def max_observation_gap_seconds(self) -> float:
        return self.sample_interval_seconds * OBSERVATION_GAP_MULTIPLIER

    @classmethod
    def from_env(cls) -> 'IdlePolicy':
        return cls.from_mapping(None)

    @classmethod
    def from_mapping(cls, values: Mapping[str, str] | None) -> 'IdlePolicy':
        """Build from an explicit mapping (tests) or the process environment."""
        def read(name: str, default: float) -> float:
            if values is None:
                return _env_number(name, default)
            raw = values.get(name)
            if raw is None:
                return default
            try:
                value = float(str(raw).strip().strip('"').strip("'"))
            except (TypeError, ValueError) as exc:
                raise IdlePolicyError(
                    f'{name} 必须是有限数字，实际为 {raw!r}') from exc
            if not math.isfinite(value):
                raise IdlePolicyError(f'{name} 必须是有限数字，实际为 {raw!r}')
            return value

        timeout = read(TIMEOUT_ENV, DEFAULT_TIMEOUT_SECONDS)
        warmup = read(WARMUP_ENV, DEFAULT_WARMUP_SECONDS)
        interval = read(
            SAMPLE_INTERVAL_ENV, DEFAULT_SAMPLE_INTERVAL_SECONDS)
        warning = read(WARNING_ENV, DEFAULT_WARNING_SECONDS)
        threshold = read(
            UTILIZATION_ENV, DEFAULT_UTILIZATION_THRESHOLD_PERCENT)

        if not 0 <= timeout <= MAX_TASK_TIMEOUT_SECONDS:
            raise IdlePolicyError(
                f'{TIMEOUT_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内'
                f'（0 表示关闭），实际为 {timeout!r}')
        if not 0 <= warmup <= MAX_TASK_TIMEOUT_SECONDS:
            raise IdlePolicyError(
                f'{WARMUP_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内，'
                f'实际为 {warmup!r}')
        if not MIN_SAMPLE_INTERVAL_SECONDS <= interval <= MAX_TASK_TIMEOUT_SECONDS:
            raise IdlePolicyError(
                f'{SAMPLE_INTERVAL_ENV} 必须在 '
                f'{MIN_SAMPLE_INTERVAL_SECONDS:g}..{MAX_TASK_TIMEOUT_SECONDS} 秒内，'
                f'实际为 {interval!r}')
        if not 0 <= warning <= MAX_TASK_TIMEOUT_SECONDS:
            raise IdlePolicyError(
                f'{WARNING_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内，'
                f'实际为 {warning!r}')
        if not 0 <= threshold <= 100:
            raise IdlePolicyError(
                f'{UTILIZATION_ENV} 必须在 0..100 百分比内，实际为 {threshold!r}')
        if timeout > 0:
            if warning > timeout:
                raise IdlePolicyError(
                    f'{WARNING_ENV} 不能大于 {TIMEOUT_ENV}')
            if interval > timeout:
                raise IdlePolicyError(
                    f'{SAMPLE_INTERVAL_ENV} 不能大于 {TIMEOUT_ENV}')

        return cls(
            enabled=timeout > 0,
            timeout_seconds=timeout,
            warmup_seconds=warmup,
            sample_interval_seconds=interval,
            warning_seconds=warning,
            utilization_threshold_percent=threshold,
        )

    def status(self) -> dict:
        return {
            'enabled': self.enabled,
            'scope': 'neu_box_tasks_with_allocated_devices',
            'timeout_seconds': self.timeout_seconds,
            'warmup_seconds': self.warmup_seconds,
            'sample_interval_seconds': self.sample_interval_seconds,
            'warning_seconds': self.warning_seconds,
            'utilization_threshold_percent':
                self.utilization_threshold_percent,
            'max_observation_gap_seconds':
                self.max_observation_gap_seconds,
            'per_task_opt_out': False,
            'service_or_cpu_exemption': False,
        }


@dataclass(frozen=True)
class CardUtilization:
    device: str
    known: bool
    utilization_percent: float | None
    fingerprint: str | None
    reason: str | None = None


@dataclass(frozen=True)
class UtilizationSample:
    collected_mono: float
    collected_wall: float
    available: bool
    cards: Mapping[str, CardUtilization]
    reason: str | None = None


@dataclass(frozen=True)
class IdleDecision:
    phase: str
    warning_started: bool = False
    expired: bool = False


def _fingerprint(card: dict) -> str | None:
    for key in ('uuid', 'pci_bus_id'):
        value = card.get(key)
        if isinstance(value, str) and value:
            return f'{key}:{value}'
    return None


def sample_from_snapshot(
    snapshot: dict,
    *,
    collected_mono: float | None = None,
    collected_wall: float | None = None,
) -> UtilizationSample:
    """Normalise a *fresh, trustworthy* telemetry snapshot for enforcement.

    A caller that supplies a snapshot must also supply the monotonic collection
    time.  Without it the evidence is deliberately marked unavailable instead
    of being stamped with the current time (which could turn an old cached
    sample into a kill decision).  Per-card mapping, metrics and visibility
    flags must be explicitly true; ``None``/missing means unknown.
    """
    if collected_mono is None or collected_wall is None:
        return UtilizationSample(
            collected_mono=float('-inf'),
            collected_wall=float('-inf'),
            available=False,
            cards={},
            reason='missing_collection_time',
        )
    available = (
        snapshot.get('available') is True
        and snapshot.get('stale') is not True
    )
    reason = None if available else str(
        snapshot.get('reason')
        or ('stale_snapshot' if snapshot.get('stale') is True
            else 'unavailable')
    )
    cards: dict[str, CardUtilization] = {}
    duplicates: set[str] = set()
    for card in snapshot.get('devices') or []:
        if not isinstance(card, dict):
            continue
        device = card.get('device')
        if not isinstance(device, str) or not device:
            continue
        if device in cards:
            duplicates.add(device)
        metric = card.get('utilization_percent')
        mapping_certain = card.get('mapping_certain') is True
        metrics_available = card.get('metrics_available') is True
        ambiguous = card.get('identity_ambiguous') is True
        visible = card.get('vendor_visible') is True
        valid_number = (
            isinstance(metric, (int, float))
            and not isinstance(metric, bool)
            and math.isfinite(float(metric))
            and 0 <= float(metric) <= 100
        )
        card_reason = None
        if not available:
            card_reason = reason or 'vendor_unavailable'
        elif ambiguous:
            card_reason = 'identity_ambiguous'
        elif not mapping_certain:
            card_reason = 'mapping_uncertain'
        elif not metrics_available:
            card_reason = 'metrics_unknown'
        elif not visible:
            card_reason = 'vendor_hidden'
        elif not valid_number:
            card_reason = 'utilization_unknown'
        known = card_reason is None
        cards[device] = CardUtilization(
            device=device,
            known=known,
            utilization_percent=float(metric) if valid_number else None,
            fingerprint=_fingerprint(card),
            reason=card_reason,
        )
    for device in duplicates:
        cards[device] = CardUtilization(
            device=device,
            known=False,
            utilization_percent=None,
            fingerprint=None,
            reason='duplicate_card_entry',
        )
    return UtilizationSample(
        collected_mono=float(collected_mono),
        collected_wall=float(collected_wall),
        available=available,
        cards=cards,
        reason=reason,
    )


def collect_utilization_sample(
    *,
    collector: Callable[[], dict] | None = None,
    monotonic: Callable[[], float] = time.monotonic,
    wall: Callable[[], float] = time.time,
) -> UtilizationSample:
    """Run ONE fresh vendor collection for all eligible tasks.

    Reservations are intentionally not loaded here: they are irrelevant to
    utilisation.  Passing an empty list prevents an unrelated DB read and keeps
    the vendor command count at one per interval.  The timestamp is captured
    after the collection, so a slow script is old evidence from the first
    tracker observation rather than pretending it was instantaneous.

    ``collector`` is an injection point for fixture tests only; production uses
    exactly one ``telemetry.collect_snapshot`` call.
    """
    snapshot = (
        collector() if collector is not None
        else telemetry.collect_snapshot(reservations=[])
    )
    return sample_from_snapshot(
        snapshot, collected_mono=monotonic(), collected_wall=wall(),
    )


@dataclass
class IdleTracker:
    """Volatile per-task observation state (never persisted).

    A Worker restart creates a new tracker; the first post-restart sample starts
    the timer at that sample, never from the old wall-clock start time.
    """

    task_id: str
    execution_started_mono: float
    dispatch_seq: int | None
    sandbox_name: str
    devices: tuple[str, ...]
    phase: str = PHASE_WARMUP
    idle_since_mono: float | None = None
    idle_since_wall: float | None = None
    last_sample_mono: float | None = None
    last_observation_wall: float | None = None
    last_activity_mono: float | None = None
    warning_emitted: bool = False
    fingerprints: dict[str, str | None] = field(default_factory=dict)
    last_reason: str | None = None

    def matches(self, *, execution_started_mono: float,
                dispatch_seq: int | None, sandbox_name: str,
                devices: tuple[str, ...]) -> bool:
        return (
            self.execution_started_mono == execution_started_mono
            and self.dispatch_seq == dispatch_seq
            and self.sandbox_name == sandbox_name
            and self.devices == devices
        )

    def _reset(self, phase: str, reason: str) -> None:
        self.phase = phase
        self.idle_since_mono = None
        self.idle_since_wall = None
        self.warning_emitted = False
        self.last_reason = reason

    def invalidate(self, reason: str) -> None:
        """Clear accumulated idle/warning after a failed observation cycle.

        The last successful sample timestamp is retained so the next fresh
        sample is still subject to the normal maximum-gap check; the idle timer
        itself always restarts at that next sample.
        """
        self._reset(PHASE_UNKNOWN, reason)

    def _invalid(self, reason: str) -> IdleDecision:
        self._reset(PHASE_UNKNOWN, reason)
        return IdleDecision(PHASE_UNKNOWN)

    def _remember_fingerprints(self, sample: UtilizationSample) -> None:
        for device in self.devices:
            card = sample.cards.get(device)
            fingerprint = None if card is None else card.fingerprint
            if fingerprint is not None:
                self.fingerprints[device] = fingerprint

    def _card_replaced(self, sample: UtilizationSample) -> bool:
        for device in self.devices:
            card = sample.cards.get(device)
            if card is None or card.fingerprint is None:
                continue
            previous = self.fingerprints.get(device)
            if previous is not None and previous != card.fingerprint:
                return True
        return False

    def observe(self, *, now: float, sample: UtilizationSample,
                policy: IdlePolicy) -> IdleDecision:
        """Consume one fresh sample.

        Invalid/unknown/stale evidence, card replacement and long observation
        gaps clear accumulated idle/warning time.  A valid low-utilisation
        sample after a reset starts a new timer at that sample's observation
        time; it never inherits earlier elapsed time.
        """
        if not self.devices:
            return self._invalid('no_allocated_device')
        if now < self.execution_started_mono:
            return self._invalid('clock_before_execution_start')

        sample_time = sample.collected_mono
        if not math.isfinite(sample_time):
            return self._invalid('invalid_sample_time')
        if sample_time > now:
            # A timestamp from the future is not usable evidence and must not
            # poison the next real sample's monotonic ordering.
            return self._invalid('sample_from_future')

        # A sample older than (or equal to) the last consumed sample is cached
        # evidence.  It must not advance a countdown.
        previous_sample = self.last_sample_mono
        if previous_sample is not None and sample_time <= previous_sample:
            return self._invalid('stale_sample')
        if now - sample_time > policy.max_observation_gap_seconds:
            # A sample can be fresh when collected but be consumed much later
            # (event-loop stall).  Do not kill from old evidence.
            return self._invalid('sample_too_old')
        if (previous_sample is not None
                and sample_time - previous_sample
                > policy.max_observation_gap_seconds):
            # Throw away the old interval, then evaluate this fresh sample
            # from zero.  It can start a new observation but cannot inherit
            # the duration before the gap.
            self._reset(PHASE_UNKNOWN, 'sampling_gap')

        self.last_sample_mono = sample_time
        self.last_observation_wall = sample.collected_wall

        warmup_end = (
            self.execution_started_mono + policy.warmup_seconds
        )
        if now < warmup_end:
            self.phase = PHASE_WARMUP
            self.idle_since_mono = None
            self.idle_since_wall = None
            self.warning_emitted = False
            self.last_reason = 'warmup'
            self._remember_fingerprints(sample)
            return IdleDecision(PHASE_WARMUP)

        if not sample.available:
            return self._invalid(str(sample.reason or 'vendor_unavailable'))

        readings: list[CardUtilization] = []
        for device in self.devices:
            card = sample.cards.get(device)
            if card is None:
                return self._invalid('allocated_card_missing')
            if not card.known or card.utilization_percent is None:
                return self._invalid(card.reason or 'utilization_unknown')
            readings.append(card)

        replaced = self._card_replaced(sample)
        self._remember_fingerprints(sample)
        if replaced:
            return self._invalid('card_replaced')

        if any(card.utilization_percent > policy.utilization_threshold_percent
               for card in readings):
            self._reset(PHASE_ACTIVE, 'activity')
            self.last_activity_mono = now
            return IdleDecision(PHASE_ACTIVE)

        # Every assigned card is known and at/below the threshold.
        if self.idle_since_mono is None:
            self.idle_since_mono = now
            self.idle_since_wall = sample.collected_wall
            self.warning_emitted = False

        elapsed = max(0.0, now - self.idle_since_mono)
        if elapsed >= policy.timeout_seconds:
            self.phase = PHASE_TERMINATING
            self.warning_emitted = True
            self.last_reason = 'idle_timeout'
            return IdleDecision(PHASE_TERMINATING, expired=True)

        warning_start = max(0.0, policy.timeout_seconds - policy.warning_seconds)
        if policy.warning_seconds > 0 and elapsed >= warning_start:
            self.phase = PHASE_WARNING
            self.last_reason = 'idle_warning'
            started = not self.warning_emitted
            self.warning_emitted = True
            return IdleDecision(PHASE_WARNING, warning_started=started)

        self.phase = PHASE_IDLE
        self.last_reason = 'idle'
        return IdleDecision(PHASE_IDLE)

    def public(self, policy: IdlePolicy, now: float) -> dict:
        idle_seconds = 0.0
        if self.idle_since_mono is not None:
            idle_seconds = max(0.0, now - self.idle_since_mono)
        remaining = None
        expires_at = None
        if self.idle_since_mono is not None:
            remaining = max(0.0, policy.timeout_seconds - idle_seconds)
            if self.idle_since_wall is not None:
                expires_at = self.idle_since_wall + policy.timeout_seconds
        warmup_remaining = max(
            0.0, self.execution_started_mono + policy.warmup_seconds - now,
        )
        return {
            'phase': self.phase,
            'observed_idle_seconds': round(idle_seconds, 3),
            'remaining_seconds': (
                None if remaining is None else round(remaining, 3)
            ),
            'warmup_remaining_seconds': round(warmup_remaining, 3),
            'timeout_seconds': policy.timeout_seconds,
            'warning_seconds': policy.warning_seconds,
            'sample_interval_seconds': policy.sample_interval_seconds,
            'utilization_threshold_percent':
                policy.utilization_threshold_percent,
            'last_observation_at': self.last_observation_wall,
            'idle_since_at': self.idle_since_wall,
            'expires_at': expires_at,
            'reason': self.last_reason,
        }


__all__ = [
    'CardUtilization', 'IdleDecision', 'IdlePolicy', 'IdlePolicyError',
    'IdleTracker', 'UtilizationSample', 'collect_utilization_sample',
    'sample_from_snapshot', 'PHASE_ACTIVE', 'PHASE_IDLE', 'PHASE_TERMINATING',
    'PHASE_UNKNOWN', 'PHASE_WARMUP', 'PHASE_WARNING',
    'DEFAULT_TIMEOUT_SECONDS', 'DEFAULT_WARMUP_SECONDS',
    'DEFAULT_SAMPLE_INTERVAL_SECONDS', 'DEFAULT_WARNING_SECONDS',
    'DEFAULT_UTILIZATION_THRESHOLD_PERCENT',
]

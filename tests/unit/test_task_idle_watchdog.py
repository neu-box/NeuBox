"""Sustained-idle policy, volatile tracker and queue watchdog.

All vendor/executor/sandbox interactions are fake.  No real GPU command,
Docker call, BPF/native operation or workload process is used.
"""

from __future__ import annotations

import asyncio
import os
import threading
import time
from types import SimpleNamespace

import pytest

from neu_box.execution import host as host_execution
from neu_box.execution.docker import DockerCommandExecutor
from neu_box.runtime import telemetry
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling import idle
from neu_box.scheduling.queue import TaskQueue


def _current_user():
    import pwd
    return pwd.getpwuid(os.getuid()).pw_name


def _policy(*, timeout=10, warmup=0, interval=1, warning=3,
            threshold=1.0):
    return idle.IdlePolicy.from_mapping({
        idle.TIMEOUT_ENV: timeout,
        idle.WARMUP_ENV: warmup,
        idle.SAMPLE_INTERVAL_ENV: interval,
        idle.WARNING_ENV: warning,
        idle.UTILIZATION_ENV: threshold,
    })


def _sample(now, utils, *, available=True, reason=None,
            fingerprints=None, mapping_certain=True, metrics_available=True,
            ambiguous=False, visible=True, stale=False):
    fingerprints = fingerprints or {}
    devices = []
    for device, value in utils.items():
        entry = {
            'device': device,
            'vendor_visible': visible,
            'mapping_certain': mapping_certain,
            'metrics_available': metrics_available,
            'identity_ambiguous': ambiguous,
            'utilization_percent': value,
        }
        if device in fingerprints:
            entry['uuid'] = fingerprints[device]
        devices.append(entry)
    snapshot = {
        'available': available,
        'reason': reason,
        'stale': stale,
        'devices': devices,
    }
    return idle.sample_from_snapshot(
        snapshot, collected_mono=now, collected_wall=now,
    )


def _tracker(*, start=0.0, devices=('234:0',), dispatch=1):
    return idle.IdleTracker(
        task_id='t1', execution_started_mono=start, dispatch_seq=dispatch,
        sandbox_name='sbx_alice_t1.slice', devices=tuple(devices),
    )


# ── policy ───────────────────────────────────────────────────────────

def test_policy_defaults_and_disable_switch():
    default = idle.IdlePolicy.from_mapping({})
    assert default.enabled is True
    assert default.timeout_seconds == 900
    assert default.warmup_seconds == 600
    assert default.sample_interval_seconds == 30
    assert default.warning_seconds == 300
    assert default.utilization_threshold_percent == 1.0
    assert default.status()['per_task_opt_out'] is False

    disabled = _policy(timeout=0)
    assert disabled.enabled is False


@pytest.mark.parametrize('field,value', [
    (idle.TIMEOUT_ENV, -1),
    (idle.TIMEOUT_ENV, 'nan'),
    (idle.TIMEOUT_ENV, 'inf'),
    (idle.WARMUP_ENV, -1),
    (idle.SAMPLE_INTERVAL_ENV, 0),
    (idle.SAMPLE_INTERVAL_ENV, 0.5),
    (idle.WARNING_ENV, -1),
    (idle.UTILIZATION_ENV, -0.1),
    (idle.UTILIZATION_ENV, 100.1),
    (idle.UTILIZATION_ENV, 'NaN'),
])
def test_invalid_policy_is_rejected_not_treated_as_disabled(field, value):
    values = {
        idle.TIMEOUT_ENV: 10,
        idle.WARMUP_ENV: 0,
        idle.SAMPLE_INTERVAL_ENV: 1,
        idle.WARNING_ENV: 1,
        idle.UTILIZATION_ENV: 1,
    }
    values[field] = value
    with pytest.raises(idle.IdlePolicyError):
        idle.IdlePolicy.from_mapping(values)


def test_warning_or_sample_interval_larger_than_timeout_is_rejected():
    with pytest.raises(idle.IdlePolicyError):
        _policy(timeout=10, warning=11)
    with pytest.raises(idle.IdlePolicyError):
        _policy(timeout=10, interval=11)


def test_env_defaults_disable_switch_and_invalid_value(monkeypatch):
    keys = (
        idle.TIMEOUT_ENV, idle.WARMUP_ENV, idle.SAMPLE_INTERVAL_ENV,
        idle.WARNING_ENV, idle.UTILIZATION_ENV,
    )
    for key in keys:
        monkeypatch.delenv(key, raising=False)
    defaults = idle.IdlePolicy.from_env()
    assert defaults.enabled is True
    assert defaults.timeout_seconds == 900
    assert defaults.utilization_threshold_percent == 1.0

    monkeypatch.setenv(idle.TIMEOUT_ENV, '0')
    assert idle.IdlePolicy.from_env().enabled is False

    monkeypatch.setenv(idle.TIMEOUT_ENV, 'NaN')
    with pytest.raises(idle.IdlePolicyError):
        idle.IdlePolicy.from_env()


# ── tracker ──────────────────────────────────────────────────────────

def test_warmup_does_not_count_setup_and_first_valid_sample_starts_timer():
    policy = _policy(timeout=10, warmup=5, warning=3)
    tracker = _tracker(start=0)

    assert tracker.observe(now=1, sample=_sample(1, {'234:0': 0}),
                           policy=policy).phase == idle.PHASE_WARMUP
    assert tracker.idle_since_mono is None
    assert tracker.observe(now=4, sample=_sample(4, {'234:0': 0}),
                           policy=policy).phase == idle.PHASE_WARMUP
    assert tracker.idle_since_mono is None

    decision = tracker.observe(
        now=5, sample=_sample(5, {'234:0': 1.0}), policy=policy)
    assert decision.phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 5
    assert tracker.public(policy, 7)['observed_idle_seconds'] == 2


def test_threshold_boundary_is_inclusive_and_activity_resets():
    policy = _policy(timeout=10, warning=3, threshold=1.0)
    tracker = _tracker(start=0)

    assert tracker.observe(
        now=0, sample=_sample(0, {'234:0': 1.0}),
        policy=policy).phase == idle.PHASE_IDLE
    assert tracker.observe(
        now=1, sample=_sample(1, {'234:0': 1.0001}),
        policy=policy).phase == idle.PHASE_ACTIVE
    assert tracker.idle_since_mono is None
    assert tracker.observe(
        now=2, sample=_sample(2, {'234:0': 1.0}),
        policy=policy).phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 2


def test_any_assigned_card_activity_resets_multi_card_task():
    policy = _policy(timeout=10, warning=3)
    tracker = _tracker(devices=('234:0', '234:1'))

    assert tracker.observe(
        now=0,
        sample=_sample(0, {'234:0': 0, '234:1': 0}),
        policy=policy).phase == idle.PHASE_IDLE
    decision = tracker.observe(
        now=1,
        sample=_sample(1, {'234:0': 0, '234:1': 2}),
        policy=policy,
    )
    assert decision.phase == idle.PHASE_ACTIVE
    assert tracker.idle_since_mono is None
    assert tracker.observe(
        now=2,
        sample=_sample(2, {'234:0': 0, '234:1': 1.0}),
        policy=policy).phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 2


@pytest.mark.parametrize('sample,reason', [
    (_sample(1, {'234:1': 0}), 'allocated_card_missing'),
    (_sample(1, {'234:0': None}), 'utilization_unknown'),
    (_sample(1, {'234:0': 0}, mapping_certain=False), 'mapping_uncertain'),
    (_sample(1, {'234:0': 0}, mapping_certain=None), 'mapping_uncertain'),
    (_sample(1, {'234:0': 0}, metrics_available=False), 'metrics_unknown'),
    (_sample(1, {'234:0': 0}, metrics_available=None), 'metrics_unknown'),
    (_sample(1, {'234:0': 0}, ambiguous=True), 'identity_ambiguous'),
    (_sample(1, {'234:0': 0}, visible=False), 'vendor_hidden'),
    (_sample(1, {'234:0': 0}, visible=None), 'vendor_hidden'),
    (_sample(1, {'234:0': 0}, stale=True), 'stale_snapshot'),
    (_sample(1, {'234:0': 0}, available=False, reason='vendor_unavailable'),
     'vendor_unavailable'),
])
def test_missing_unknown_ambiguous_or_unavailable_sample_resets(sample, reason):
    policy = _policy(timeout=10, warning=3)
    tracker = _tracker(start=0)
    assert tracker.observe(
        now=0, sample=_sample(0, {'234:0': 0}),
        policy=policy).phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 0

    decision = tracker.observe(now=1, sample=sample, policy=policy)
    assert decision.phase == idle.PHASE_UNKNOWN
    assert tracker.idle_since_mono is None
    assert tracker.last_reason == reason


def test_repeated_cached_sample_cannot_accumulate():
    policy = _policy(timeout=10, warning=3)
    tracker = _tracker(start=0)
    cached = _sample(0, {'234:0': 0})
    assert tracker.observe(now=0, sample=cached,
                           policy=policy).phase == idle.PHASE_IDLE

    decision = tracker.observe(now=5, sample=cached, policy=policy)
    assert decision.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'stale_sample'
    assert tracker.idle_since_mono is None


def test_long_sampling_gap_clears_old_duration_and_starts_fresh():
    policy = _policy(timeout=10, warning=3, interval=1)
    tracker = _tracker(start=0)
    assert tracker.observe(
        now=0, sample=_sample(0, {'234:0': 0}),
        policy=policy).phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 0

    # max gap is 3 * interval.  This is a new observation, not a continuous
    # ten-second idle interval.
    decision = tracker.observe(
        now=10, sample=_sample(10, {'234:0': 0}), policy=policy)
    assert decision.phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 10
    assert tracker.public(policy, 10)['observed_idle_seconds'] == 0


def test_card_replacement_fingerprint_resets_observation():
    policy = _policy(timeout=10, warning=3)
    tracker = _tracker(start=0)
    assert tracker.observe(
        now=0,
        sample=_sample(0, {'234:0': 0}, fingerprints={'234:0': 'old'}),
        policy=policy).phase == idle.PHASE_IDLE

    decision = tracker.observe(
        now=1,
        sample=_sample(1, {'234:0': 0}, fingerprints={'234:0': 'new'}),
        policy=policy,
    )
    assert decision.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'card_replaced'
    assert tracker.idle_since_mono is None


def test_continuous_idle_warning_then_expiry_at_exact_boundaries():
    policy = _policy(timeout=10, warning=3, interval=10)
    tracker = _tracker(start=0)
    assert tracker.observe(
        now=0, sample=_sample(0, {'234:0': 0}),
        policy=policy).phase == idle.PHASE_IDLE

    warning = tracker.observe(
        now=7, sample=_sample(7, {'234:0': 0}), policy=policy)
    assert warning.phase == idle.PHASE_WARNING
    assert warning.warning_started is True
    assert tracker.public(policy, 7)['remaining_seconds'] == 3
    assert tracker.observe(
        now=8, sample=_sample(8, {'234:0': 0}),
        policy=policy).warning_started is False

    expired = tracker.observe(
        now=10, sample=_sample(10, {'234:0': 0}), policy=policy)
    assert expired.phase == idle.PHASE_TERMINATING
    assert expired.expired is True


def test_restart_reaobservation_does_not_inherit_old_duration():
    policy = _policy(timeout=10, warmup=0, warning=3)
    # New tracker after a Worker restart, while the task actually started a
    # long time ago.
    tracker = _tracker(start=0)
    decision = tracker.observe(
        now=9, sample=_sample(9, {'234:0': 0}), policy=policy)
    assert decision.phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 9
    assert tracker.public(policy, 9)['observed_idle_seconds'] == 0


# ── queue watchdog ───────────────────────────────────────────────────

class _Executor:
    def __init__(self, result=None):
        self.cancelled = 0
        self.stop_requests = 0
        self.result = result or {
            'returncode': 0, 'timed_out': False, 'error': None,
        }

    async def run(self, _timeout):
        return dict(self.result)

    def cancel(self):
        self.cancelled += 1

    def stop_for_idle(self):
        self.stop_requests += 1


class _Db:
    def __init__(self):
        self.results = []

    def update_task_result(self, task_id, status, returncode, stdout, stderr,
                           timed_out=False, error=None, finished_at=None):
        self.results.append({
            'task_id': task_id, 'status': status,
            'returncode': returncode, 'timed_out': timed_out,
            'error': error,
        })

    def cleanup_old_tasks(self, keep):
        return 0

    def cleanup_old_sessions(self, keep):
        return 0


class _Sandbox:
    def __init__(self, ok=True, hard_kill_ok=True):
        self.ok = ok
        self.hard_kill_ok = hard_kill_ok
        self.destroyed = []
        self.hard_killed = []

    def destroy_sandbox(self, name):
        self.destroyed.append(name)
        return self.ok

    def hard_kill_sandbox(self, name):
        self.hard_killed.append(name)
        return self.hard_kill_ok


def _queue(policy, sample_fn, *, db=None, sandbox=None, clock=None):
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._round_lock = threading.Lock()
    queue._running = {}
    queue._idle_policy = policy
    queue._idle_trackers = {}
    queue._idle_sample_fn = sample_fn
    queue._maintenance_errors = {}
    queue._db = db or _Db()
    idle_clock = clock if clock is not None else [0.0]
    queue._idle_clock = lambda: idle_clock[0]
    queue._idle_logs = []
    queue._idle_log = lambda task_id, text: queue._idle_logs.append(
        (task_id, text))
    queue._sandbox = sandbox or _Sandbox()
    return queue


def _task(task_id, *, start=0.0, dispatch=1, devices=('234:0',),
          command='python train.py', target='host'):
    return {
        'task_id': task_id, 'user_id': 'alice', 'command': command,
        'command_mode': 'command', 'target': {'type': target},
        'status': 'running', 'devices': list(devices),
        'device_ids': list(devices), 'device_num': len(devices),
        'execution_started_at': start, 'deadline_at': None,
        'timeout_seconds': None, 'effective_timeout_seconds': None,
        '_execution_started_mono': start,
        '_dispatch_seq': dispatch,
        '_executor': _Executor(),
    }


def test_watchdog_does_no_vendor_batch_without_eligible_task():
    calls = []

    def sample_fn():
        calls.append(1)
        return _sample(0, {})

    policy = _policy()
    queue = _queue(policy, sample_fn)
    queue._running['queued'] = {
        'task_id': 'queued', 'status': 'queued', 'devices': [],
        '_execution_started_mono': None, '_dispatch_seq': 1,
        '_executor': _Executor(),
    }
    queue._running['cpu'] = _task('cpu', devices=())
    queue._running['setup'] = _task('setup', start=0)
    queue._running['setup']['_execution_started_mono'] = None

    assert asyncio.run(queue._run_idle_watchdog_once()) is None
    assert calls == []


def test_watchdog_uses_one_fresh_batch_for_all_eligible_host_and_docker_tasks():
    calls = []

    def sample_fn():
        calls.append(1)
        return _sample(0, {'234:0': 0})

    policy = _policy(timeout=10, warmup=0, warning=3)
    queue = _queue(policy, sample_fn)
    host = _task('host')
    docker = _task('docker', target='docker_existing')
    queue._running = {'host': host, 'docker': docker}

    result = asyncio.run(queue._run_idle_watchdog_once())
    assert result['sampled'] is True
    assert result['processed'] == 2
    assert calls == [1]
    assert queue._idle_trackers['host'].phase == idle.PHASE_IDLE
    assert queue._idle_trackers['docker'].phase == idle.PHASE_IDLE


def test_watchdog_warns_then_expires_with_existing_executor_stop_path(
        monkeypatch):
    clock = [0.0]
    calls = []

    def sample_fn():
        calls.append(clock[0])
        return _sample(clock[0], {'234:0': 0})

    policy = _policy(timeout=2, warmup=0, warning=1)
    sandbox = _Sandbox()
    queue = _queue(policy, sample_fn, clock=clock, sandbox=sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    queue._running['t1'] = task

    async def main():
        await queue._run_idle_watchdog_once()  # t=0 idle
        clock[0] = 1
        warning = await queue._run_idle_watchdog_once()
        clock[0] = 2
        expiry = await queue._run_idle_watchdog_once()
        await queue._wait_idle_expiry_actions()
        return warning, expiry

    warning, expiry = asyncio.run(main())
    assert warning['warnings'] == ['t1']
    assert queue._idle_trackers['t1'].phase == idle.PHASE_TERMINATING
    assert expiry['expired'] == ['t1']
    assert task['_stop_reason'] == 'idle_timeout'
    assert task['_idle_expired'] is True
    assert task['_executor'].cancelled == 0
    assert task['_executor'].stop_requests == 1
    assert sandbox.hard_killed == ['sbx_alice_t1.slice']
    assert calls == [0, 1, 2]
    assert any('idle_timeout' in text for _task_id, text in queue._idle_logs)


def test_watchdog_ignores_cpu_busy_data_waiting_and_serving_names():
    # CPU/I/O/log activity and a serving/WAITING FOR DATA command are not part
    # of the evidence and therefore cannot exempt a device-owning task.
    policy = _policy(timeout=2, warmup=0, warning=1)
    queue = _queue(policy, lambda: _sample(0, {'234:0': 0}))
    task = _task(
        'waiting', command='python serve.py --waiting-for-data',
    )
    task['cpu'] = 64
    queue._running['waiting'] = task

    asyncio.run(queue._run_idle_watchdog_once())
    assert queue._idle_trackers['waiting'].phase == idle.PHASE_IDLE


@pytest.mark.parametrize('target', ['host', 'docker_existing'])
def test_idle_terminal_result_is_failed_124_and_distinguishable(
        monkeypatch, target):
    db = _Db()
    sandbox = _Sandbox()
    queue = _queue(_policy(), lambda: _sample(0, {}), db=db,
                   sandbox=sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1', target=target)
    task['_stop_reason'] = 'idle_timeout'
    task['_idle_expired'] = True

    asyncio.run(queue._execute_one(task))

    assert db.results[-1] == {
        'task_id': 't1', 'status': 'failed', 'returncode': 124,
        'timed_out': True, 'error': 'idle_timeout',
    }
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_idle_cleanup_failure_keeps_allocation_and_reason(monkeypatch):
    db = _Db()
    sandbox = _Sandbox(ok=False)
    queue = _queue(_policy(), lambda: _sample(0, {}), db=db,
                   sandbox=sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    task['_stop_reason'] = 'idle_timeout'

    asyncio.run(queue._execute_one(task))

    assert db.results[-1]['status'] == 'failed'
    assert db.results[-1]['error'] == (
        'idle_timeout; sandbox_cleanup_failed')
    # A failed destroy is exactly what keeps the sandbox/device reservation for
    # the existing reaper to retry; the queue did not report success.
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_first_stop_reason_wins_and_generation_mismatch_skips_kill(
        monkeypatch):
    sandbox = _Sandbox()
    queue = _queue(_policy(), lambda: _sample(0, {}), sandbox=sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)

    # Manual cancel already claimed the task: idle must not overwrite it.
    task['_stop_reason'] = 'cancelled'
    task['_canceled'] = True
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is False
    assert task['_executor'].cancelled == 0

    # Normal completion already returned.
    task['_stop_reason'] = None
    task['_canceled'] = False
    task['_executor_finished'] = True
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is False
    assert task['_executor'].cancelled == 0

    # Replacement assignment/dispatch generation must not inherit the old ref.
    task['_executor_finished'] = False
    task['_dispatch_seq'] = 99
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is False
    assert task['_executor'].cancelled == 0


def test_hard_timeout_result_is_not_rewritten_by_a_late_idle_attempt(
        monkeypatch):
    db = _Db()
    sandbox = _Sandbox()
    queue = _queue(_policy(), lambda: _sample(0, {}), db=db,
                   sandbox=sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    task['_executor'].result = {
        'returncode': 124, 'timed_out': True, 'error': 'execution_timeout',
    }
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)

    asyncio.run(queue._execute_one(task))
    assert db.results[-1]['error'] == 'execution_timeout'
    assert db.results[-1]['timed_out'] is True

    # _execute_one marked the executor finished and removed the running task;
    # a late idle expiry cannot replace that terminal result.
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is False
    assert db.results[-1]['error'] == 'execution_timeout'


def test_watchdog_start_is_idempotent_and_stops_cleanly():
    policy = _policy(interval=1)
    queue = _queue(policy, lambda: _sample(0, {'234:0': 0}))

    async def main():
        await queue._start_idle_watchdog()
        first = queue._idle_watchdog_task
        await queue._start_idle_watchdog()
        second = queue._idle_watchdog_task
        assert first is second
        assert first is not None and not first.done()
        await queue._stop_idle_watchdog()
        assert queue._idle_watchdog_task is None

    asyncio.run(main())


def test_delayed_and_future_samples_do_not_become_enforceable():
    policy = _policy(timeout=10, warning=3, interval=1)
    tracker = _tracker(start=0)

    # Collected at t=0 but consumed at t=10: too old to prove continuous idle.
    delayed = tracker.observe(
        now=10, sample=_sample(0, {'234:0': 0}), policy=policy)
    assert delayed.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'sample_too_old'
    assert tracker.idle_since_mono is None

    future = tracker.observe(
        now=11, sample=_sample(12, {'234:0': 0}), policy=policy)
    assert future.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'sample_from_future'

    # The future timestamp did not poison the next real sample.
    fresh = tracker.observe(
        now=11.5, sample=_sample(11.5, {'234:0': 0}), policy=policy)
    assert fresh.phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 11.5


def test_snapshot_without_collection_time_is_not_enforceable():
    snapshot = {
        'available': True,
        'devices': [{
            'device': '234:0', 'vendor_visible': True,
            'mapping_certain': True, 'metrics_available': True,
            'identity_ambiguous': False, 'utilization_percent': 0,
        }],
    }
    sample = idle.sample_from_snapshot(snapshot)
    assert sample.available is False
    assert sample.reason == 'missing_collection_time'

    policy = _policy()
    tracker = _tracker(start=0)
    decision = tracker.observe(now=0, sample=sample, policy=policy)
    assert decision.phase == idle.PHASE_UNKNOWN
    assert tracker.idle_since_mono is None


def test_duplicate_card_entries_are_unknown_not_last_write_wins():
    snapshot = {
        'available': True,
        'devices': [
            {
                'device': '234:0', 'vendor_visible': True,
                'mapping_certain': True, 'metrics_available': True,
                'identity_ambiguous': False, 'utilization_percent': 0,
            },
            {
                'device': '234:0', 'vendor_visible': True,
                'mapping_certain': True, 'metrics_available': True,
                'identity_ambiguous': False, 'utilization_percent': 90,
            },
        ],
    }
    sample = idle.sample_from_snapshot(
        snapshot, collected_mono=0, collected_wall=0)
    card = sample.cards['234:0']
    assert card.known is False
    assert card.utilization_percent is None
    assert card.reason == 'duplicate_card_entry'

    tracker = _tracker(start=0)
    decision = tracker.observe(
        now=0, sample=sample, policy=_policy())
    assert decision.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'duplicate_card_entry'


def test_delayed_watchdog_decision_uses_real_clock_not_sample_timestamp():
    clock = [0.0]
    policy = _policy(timeout=5, warmup=0, warning=1, interval=1)
    queue = _queue(
        policy,
        lambda: _sample(0, {'234:0': 0}),
        clock=clock,
    )
    queue._running['t1'] = _task('t1')
    clock[0] = 10  # sample was collected at 0, decision happens at 10

    result = asyncio.run(queue._run_idle_watchdog_once())
    assert result['processed'] == 1
    assert result['expired'] == []
    tracker = queue._idle_trackers['t1']
    assert tracker.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'sample_too_old'
    assert tracker.idle_since_mono is None


def test_idle_expiry_does_not_claim_after_hard_runtime_deadline():
    clock = [0.0]
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), clock=clock,
    )
    task = _task('t1')
    task['effective_timeout_seconds'] = 2.0
    task['timeout_seconds'] = 2.0
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)

    asyncio.run(queue._run_idle_watchdog_once())  # idle at t=0
    assert queue._idle_trackers['t1'].idle_since_mono == 0

    # The hard deadline has arrived; the executor's execution_timeout kill may
    # still be in progress and _executor_finished is intentionally still false.
    clock[0] = 2.0
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is False
    assert task.get('_stop_reason') is None
    assert task['_executor'].cancelled == 0
    assert task['_executor'].stop_requests == 0


def test_idle_expiry_does_not_wait_for_scheduler_round_lock(monkeypatch):
    clock = [0.0]
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    sandbox = _Sandbox()
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), clock=clock,
        sandbox=sandbox,
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)
    asyncio.run(queue._run_idle_watchdog_once())  # idle at t=0
    clock[0] = 2.0

    locked = threading.Event()
    release = threading.Event()

    def hold_scheduler_round_lock():
        with queue._round_lock:
            locked.set()
            release.wait(timeout=5)

    holder = threading.Thread(target=hold_scheduler_round_lock)
    holder.start()
    assert locked.wait(timeout=5)
    try:
        async def main():
            # A synchronous round-lock acquisition here would block the event
            # loop forever because the holder thread cannot release while this
            # coroutine is stuck.
            return await asyncio.wait_for(
                queue._expire_idle_task('t1', generation), timeout=1)

        assert asyncio.run(main()) is True
        assert task['_stop_reason'] == 'idle_timeout'
        assert task['_executor'].cancelled == 0
        assert sandbox.hard_killed == ['sbx_alice_t1.slice']
    finally:
        release.set()
        holder.join(timeout=5)


def test_idle_hard_kill_failure_keeps_allocation_and_marks_result(monkeypatch):
    clock = [0.0]
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    db = _Db()
    sandbox = _Sandbox(ok=False, hard_kill_ok=False)
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), db=db,
        sandbox=sandbox, clock=clock,
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)

    asyncio.run(queue._run_idle_watchdog_once())
    clock[0] = 2.0
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is True
    assert task['_idle_hard_kill_failed'] is True
    assert queue._maintenance_errors['t1'] == 'idle_hard_kill_failed'

    # The executor observed the termination and returned, but destroy could
    # not confirm an empty scope: keep the sticky failure/allocation.
    asyncio.run(queue._execute_one(task))
    assert db.results[-1]['status'] == 'failed'
    assert db.results[-1]['timed_out'] is True
    assert db.results[-1]['error'] == 'idle_timeout;hard_kill_failed; sandbox_cleanup_failed'
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_idle_hard_kill_false_negative_is_cleared_by_confirmed_destroy(monkeypatch):
    clock = [0.0]
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    db = _Db()
    sandbox = _Sandbox(ok=True, hard_kill_ok=False)
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), db=db,
        sandbox=sandbox, clock=clock,
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    queue._running['t1'] = task
    generation = queue._idle_task_generation(task)

    asyncio.run(queue._run_idle_watchdog_once())
    clock[0] = 2.0
    assert asyncio.run(queue._expire_idle_task('t1', generation)) is True
    assert task['_idle_hard_kill_failed'] is True
    assert queue._maintenance_errors['t1'] == 'idle_hard_kill_failed'

    asyncio.run(queue._execute_one(task))
    # destroy_sandbox True is authoritative: cgroup/containers/rows are gone.
    assert db.results[-1]['status'] == 'failed'
    assert db.results[-1]['error'] == 'idle_timeout'
    assert task['_idle_hard_kill_failed'] is False
    assert 't1' not in queue._maintenance_errors
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_host_idle_stop_uses_sandbox_hard_kill_not_raw_process_cancel(
        monkeypatch):
    sandbox = _Sandbox()
    queue = _queue(
        _policy(timeout=2, warning=1, interval=2), lambda: _sample(0, {}),
        sandbox=sandbox, clock=[2.0],
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    task['_executor'] = host_execution.HostCommandExecutor(
        task=task, sandbox_name='sbx_alice_t1.slice',
    )
    queue._running['t1'] = task
    tracker = idle.IdleTracker(
        task_id='t1', execution_started_mono=0, dispatch_seq=1,
        sandbox_name='sbx_alice_t1.slice', devices=('234:0',),
        idle_since_mono=0, last_sample_mono=0, phase=idle.PHASE_WARNING,
    )
    queue._idle_trackers['t1'] = tracker

    def forbidden(*_args, **_kwargs):
        raise AssertionError('idle path must not raw-signal a process')

    monkeypatch.setattr(host_execution.os, 'kill', forbidden)
    monkeypatch.setattr(host_execution.os, 'killpg', forbidden)
    assert asyncio.run(queue._expire_idle_task(
        't1', queue._idle_task_generation(task))) is True
    assert sandbox.hard_killed == ['sbx_alice_t1.slice']


def test_docker_idle_stop_uses_event_and_docker_api_kill_not_raw_pid(
        monkeypatch):
    class Container:
        def __init__(self):
            self.signals = []

        def kill(self, signal=None):
            self.signals.append(signal)

    class Client:
        def __init__(self, container):
            self.container = container
            self.containers = self

        def get(self, _ref):
            return self.container

    container = Container()
    client = Client(container)
    executor = DockerCommandExecutor.__new__(DockerCommandExecutor)
    executor._cancel_event = threading.Event()
    executor._container_id = 'container-id'
    executor._client = client
    executor._init_host_pid = 12345
    executor._init_start_time = 999
    executor._state = lambda _client: {'Running': True, 'ExitCode': 0}
    executor.log = SimpleNamespace(write=lambda _text: None)
    monkeypatch.setattr(
        'neu_box.execution.docker.time.sleep', lambda _seconds: None,
    )

    def forbidden(*_args, **_kwargs):
        raise AssertionError('idle stop must not raw-signal init PID')

    monkeypatch.setattr('neu_box.execution.docker.os.kill', forbidden)
    executor.stop_for_idle()
    result = executor._wait_container(client, 1)
    assert result == (-1, False, '用户手动取消')
    assert container.signals == ['SIGKILL'], 'must use Docker API SIGKILL'


# ── realistic vendor payload -> telemetry -> idle tracker ────────────

def _nvidia_payload():
    return {
        'total': 1, 'idle': 1, 'busy_ids': [], 'vendor': 'nvidia',
        'devices': [{
            'minor': 0, 'pci_bus_id': '0000:3b:00.0',
            'uuid': 'GPU-11111111-2222-3333-4444-555555555555',
            'visible': True, 'busy': False, 'mapping_certain': True,
            'memory_total_mb': 24576, 'memory_used_mb': 128,
            'utilization_percent': 0, 'processes_known': True,
            'processes_coverage': 'compute',
            'processes': [{'pid': 4242, 'memory_mb': 128}],
        }],
    }


def _ascend_payload():
    return {
        'total': 1, 'idle': 1, 'busy_ids': [], 'vendor': 'ascend',
        'devices': [{
            'npu_id': 0, 'chip_id': 0, 'minor': 0,
            'pci_bus_id': '0000:81:00.0',
            'visible': True, 'busy': False, 'mapping_certain': True,
            'memory_total_mb': 32768, 'memory_used_mb': 512,
            'utilization_percent': 0, 'processes_known': True,
            'processes_coverage': 'compute',
            'processes': [{'pid': 4343, 'memory_mb': 512, 'chip_id': 0}],
        }],
    }


@pytest.mark.parametrize('payload', [_nvidia_payload(), _ascend_payload()])
def test_realistic_vendor_payload_becomes_enforceable_idle_evidence(payload):
    managed = [('/dev/accelerator0', '234:0')]
    identities = {
        4242: {'pid': 4242, 'uid': 1000, 'user': 'alice',
               'user_available': True, 'name': 'python',
               'name_available': True, 'alive': True},
        4343: {'pid': 4343, 'uid': 1000, 'user': 'alice',
               'user_available': True, 'name': 'python',
               'name_available': True, 'alive': True},
    }

    def collector():
        return telemetry.collect_snapshot(
            script_data=payload,
            managed=managed,
            reservations=[],
            proc_identity=lambda pid: dict(identities[pid]),
        )

    sample = idle.collect_utilization_sample(
        collector=collector, monotonic=lambda: 0.0, wall=lambda: 0.0,
    )
    card = sample.cards['234:0']
    assert sample.available is True
    assert card.known is True, card
    assert card.utilization_percent == 0.0

    policy = _policy(timeout=10, warmup=0, warning=3)
    tracker = _tracker(start=0)
    assert tracker.observe(
        now=0, sample=sample, policy=policy).phase == idle.PHASE_IDLE
    assert tracker.idle_since_mono == 0


def test_terminating_tracker_stays_visible_until_terminal_bookkeeping():
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    queue = _queue(policy, lambda: _sample(0, {'234:0': 0}))
    task = _task('t1')
    queue._running['t1'] = task
    tracker = idle.IdleTracker(
        task_id='t1', execution_started_mono=0, dispatch_seq=1,
        sandbox_name='sbx_alice_t1.slice', devices=('234:0',),
        idle_since_mono=0, last_sample_mono=0,
        phase=idle.PHASE_TERMINATING,
    )
    queue._idle_trackers['t1'] = tracker
    task['_stop_reason'] = 'idle_timeout'
    task['_idle_expired'] = True

    assert queue._idle_snapshot_tasks() == []
    assert 't1' in queue._idle_trackers
    status = queue.idle_status('t1')
    assert status['phase'] == idle.PHASE_TERMINATING


def test_slow_idle_cleanup_does_not_delay_next_sampling_cycle():
    clock = [0.0]
    calls = []
    started = threading.Event()
    release = threading.Event()

    class SlowSandbox(_Sandbox):
        def hard_kill_sandbox(self, name):
            self.hard_killed.append(name)
            started.set()
            release.wait(timeout=5)
            return True

    def sample_fn():
        calls.append(clock[0])
        return _sample(clock[0], {'234:0': 0, '234:1': 0})

    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    sandbox = SlowSandbox()
    queue = _queue(policy, sample_fn, sandbox=sandbox, clock=clock)
    queue._running['t1'] = _task('t1')
    other = _task('other', start=3, dispatch=2, devices=('234:1',))
    queue._running['other'] = other

    async def main():
        import neu_box.scheduling.queue as queue_module
        original = queue_module.SbxManager.get_instance
        queue_module.SbxManager.get_instance = staticmethod(lambda: sandbox)
        try:
            await queue._run_idle_watchdog_once()  # t=0 idle
            clock[0] = 2
            await queue._run_idle_watchdog_once()  # claim + schedule
            deadline = time.monotonic() + 1
            while not started.is_set() and time.monotonic() < deadline:
                await asyncio.sleep(0.01)
            assert started.is_set()
            clock[0] = 4
            # A slow hard-kill action is still running, but the sampler gets to
            # produce the next interval for other tasks immediately.
            second = await queue._run_idle_watchdog_once()
            assert second['sampled'] is True
            assert calls == [0, 2, 4]
            release.set()
            await queue._wait_idle_expiry_actions()
        finally:
            release.set()
            queue_module.SbxManager.get_instance = original

    asyncio.run(main())


def test_real_host_run_returns_bounded_idle_failure_on_unconfirmed_kill(
        monkeypatch, tmp_path):
    class Sandbox:
        def __init__(self):
            self.leader = 0

        def join_sandbox(self, _name, pid):
            self.leader = pid
            return True

        def hard_kill_sandbox(self, _name):
            return False

        def destroy_sandbox(self, _name):
            return False

    sandbox = Sandbox()
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    monkeypatch.setattr(
        host_execution.logs, 'log_path',
        lambda task_id: str(tmp_path / f'{task_id}.log'),
    )
    (tmp_path / '.bashrc').write_text('', encoding='utf-8')
    monkeypatch.setattr(
        host_execution.pwd, 'getpwnam',
        lambda _name: SimpleNamespace(
            pw_uid=os.geteuid(), pw_gid=os.getegid(), pw_dir=str(tmp_path),
        ),
    )
    monkeypatch.setattr(host_execution, 'IDLE_STOP_CONFIRM_TIMEOUT', 0.15)

    task = {
        'task_id': 'idlehost', 'user_id': _current_user(),
        'command': 'sleep 60', 'command_mode': 'command',
        'target': {'type': 'host'}, 'timeout_seconds': None,
        'effective_timeout_seconds': None,
    }
    executor = host_execution.HostCommandExecutor(
        task=task, sandbox_name='sbx_alice_idlehost.slice',
        on_started=lambda: (executor.stop_for_idle(), time.monotonic())[1],
    )
    async def run():
        try:
            return await executor.run(None)
        finally:
            if sandbox.leader:
                try:
                    os.killpg(sandbox.leader, 9)
                except ProcessLookupError:
                    pass
                # Let the child watcher reap the harmless isolated sleep before
                # the test event loop closes.
                await asyncio.sleep(0.2)

    outcome = asyncio.run(run())
    assert outcome['timed_out'] is True
    assert outcome['returncode'] == 124
    assert outcome['error'] == 'idle_timeout;hard_kill_failed'


def test_finalizer_waits_for_background_idle_kill_before_result():
    clock = [0.0]
    started = threading.Event()
    release = threading.Event()

    class SlowFailSandbox(_Sandbox):
        def __init__(self):
            super().__init__(ok=False, hard_kill_ok=False)

        def hard_kill_sandbox(self, name):
            self.hard_killed.append(name)
            started.set()
            release.wait(timeout=5)
            return False

    db = _Db()
    sandbox = SlowFailSandbox()
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), db=db,
        sandbox=sandbox, clock=clock,
    )
    task = _task('t1')
    queue._running['t1'] = task

    async def main():
        import neu_box.scheduling.queue as queue_module
        original = queue_module.SbxManager.get_instance
        queue_module.SbxManager.get_instance = staticmethod(lambda: sandbox)
        try:
            await queue._run_idle_watchdog_once()  # t=0 idle
            clock[0] = 2
            await queue._run_idle_watchdog_once()  # claim + schedule action
            deadline = time.monotonic() + 1
            while not started.is_set() and time.monotonic() < deadline:
                await asyncio.sleep(0.01)
            assert started.is_set()

            execution = asyncio.create_task(queue._execute_one(task))
            await asyncio.sleep(0.05)
            # Executor already returned, but the in-flight hard kill has not
            # published its failure yet: no terminal result may be persisted.
            assert db.results == []

            release.set()
            await execution
        finally:
            release.set()
            queue_module.SbxManager.get_instance = original

    asyncio.run(main())
    assert db.results[-1]['status'] == 'failed'
    assert db.results[-1]['timed_out'] is True
    assert db.results[-1]['returncode'] == 124
    assert db.results[-1]['error'] == (
        'idle_timeout;hard_kill_failed; sandbox_cleanup_failed')
    # destroy_sandbox returned False, so the allocation/sandbox record was not
    # reported as released; the existing reaper can retry.
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_sampling_exception_resets_idle_and_next_sample_starts_at_zero():
    clock = [0.0]
    calls = []
    fail = [False]

    def sample_fn():
        calls.append(clock[0])
        if fail[0]:
            raise RuntimeError('vendor collection exploded')
        return _sample(clock[0], {'234:0': 0})

    policy = _policy(timeout=2, warmup=0, warning=1, interval=1)
    sandbox = _Sandbox()
    queue = _queue(policy, sample_fn, sandbox=sandbox, clock=clock)
    task = _task('t1')
    queue._running['t1'] = task

    async def main():
        import neu_box.scheduling.queue as queue_module
        original = queue_module.SbxManager.get_instance
        queue_module.SbxManager.get_instance = staticmethod(lambda: sandbox)
        try:
            await queue._run_idle_watchdog_once()  # idle at t=0
            assert queue._idle_trackers['t1'].idle_since_mono == 0

            clock[0] = 1
            fail[0] = True
            failed = await queue._run_idle_watchdog_once()
            assert failed['error'] == 'sampling_error'
            tracker = queue._idle_trackers['t1']
            assert tracker.idle_since_mono is None
            assert tracker.phase == idle.PHASE_UNKNOWN
            assert tracker.last_reason == 'sampling_error'

            clock[0] = 2  # within the 3-interval gap
            fail[0] = False
            fresh = await queue._run_idle_watchdog_once()
            assert fresh['expired'] == []
            tracker = queue._idle_trackers['t1']
            assert tracker.idle_since_mono == 2
            assert tracker.phase == idle.PHASE_IDLE
            assert task.get('_stop_reason') is None
            assert task['_executor'].stop_requests == 0
            assert sandbox.hard_killed == []
        finally:
            queue_module.SbxManager.get_instance = original

    asyncio.run(main())
    assert calls == [0, 1, 2]


def test_per_cycle_evaluation_error_invalidates_partial_counters(monkeypatch):
    policy = _policy(timeout=10, warmup=0, warning=3, interval=2)
    queue = _queue(policy, lambda: _sample(0, {'234:0': 0}))
    task = _task('t1')
    queue._running['t1'] = task
    asyncio.run(queue._run_idle_watchdog_once())
    assert queue._idle_trackers['t1'].idle_since_mono == 0

    def broken(*_args, **_kwargs):
        raise RuntimeError('tracker bug')

    monkeypatch.setattr(idle.IdleTracker, 'observe', broken)
    outcome = asyncio.run(queue._run_idle_watchdog_once())
    assert outcome['error'] == 'evaluation_error'
    tracker = queue._idle_trackers['t1']
    assert tracker.idle_since_mono is None
    assert tracker.phase == idle.PHASE_UNKNOWN
    assert tracker.last_reason == 'evaluation_error'
    assert task.get('_stop_reason') is None


def test_idle_cleanup_does_not_clear_replacement_task_error(monkeypatch):
    clock = [0.0]
    policy = _policy(timeout=2, warmup=0, warning=1, interval=2)
    db = _Db()
    sandbox = _Sandbox(ok=True, hard_kill_ok=False)
    queue = _queue(
        policy, lambda: _sample(clock[0], {'234:0': 0}), db=db,
        sandbox=sandbox, clock=clock,
    )
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: sandbox))
    task = _task('t1')
    task['_idle_hard_kill_failed'] = True
    replacement = _task('t1')
    replacement['_idle_hard_kill_failed'] = True
    queue._running['t1'] = replacement
    queue._maintenance_errors['t1'] = 'idle_hard_kill_failed'
    class _Exec:
        async def run(self, _timeout):
            return {'returncode': 124, 'timed_out': True, 'error': 'idle_timeout'}
    task['_executor'] = _Exec()
    task['_executor_finished'] = True
    task['_stop_reason'] = 'idle_timeout'
    asyncio.run(queue._execute_one(task))
    assert replacement['_idle_hard_kill_failed'] is True
    assert queue._maintenance_errors['t1'] == 'idle_hard_kill_failed'

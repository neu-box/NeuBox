"""Bounded trial-window scheduler: known windows, growth, drain, priorities."""

from __future__ import annotations

import threading

import pytest

from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling import resources
from neu_box.scheduling.queue import TaskQueue
from neu_box.scheduling.window import TrialWindow, WindowConfig

MANAGED = ['234:0', '234:1', '234:2', '234:3', '234:4']


def _pending(task_id, *, created, device_ids=(), device_num=0, timeout=None,
             priority=0):
    return {
        'task_id': task_id, 'user_id': 'u', 'command': 'true',
        'priority': priority, 'created_at': created,
        'device_ids': list(device_ids), 'device_num': device_num,
        'timeout_seconds': timeout, 'devices': [],
    }


def _running(task_id, *, created, devices, timeout=None, start=0.0,
             scheduled=None, priority=0):
    item = {
        'task_id': task_id, 'priority': priority, 'created_at': created,
        'devices': list(devices), 'timeout_seconds': timeout,
    }
    if start is not None:
        item['_execution_started_mono'] = start
    if scheduled is not None:
        item['_scheduled_release_mono'] = scheduled
    return item


def _pairs(*tasks):
    return [('task', task) for task in tasks]


def _policy(**kwargs):
    config = WindowConfig(
        initial=kwargs.pop('initial', 5.0),
        maximum=kwargs.pop('maximum', 20.0),
        growth=kwargs.pop('growth', 1.5),
        margin=kwargs.pop('margin', 0.0),
    )
    return TrialWindow(config=config, clock=lambda: 0.0)


def test_known_window_admits_only_finite_candidates_that_fit():
    policy = _policy()
    head = _pending('head', created=1, device_ids=['234:0', '234:1', '234:2'])
    fitting = _pending('b8', created=2, device_ids=['234:2'], timeout=8)
    too_long = _pending('b11', created=3, device_ids=['234:2'], timeout=11)
    unknown = _pending('bnone', created=4, device_ids=['234:2'])

    decision = policy.observe(
        _pairs(head, fitting, too_long, unknown),
        [_running('r', created=0, devices=['234:0', '234:1'], timeout=10)],
        free=['234:2', '234:3'], managed=MANAGED, now=0,
    )
    assert decision.dispatch == ('task', 'b8')
    assert decision.mode == 'known'
    assert decision.protected_time == 10

    # The same queue with no finite candidate still proves T and admits
    # nothing; a None-timeout candidate is never eligible for backfill.
    decision = policy.observe(
        _pairs(head, too_long, unknown),
        [_running('r', created=0, devices=['234:0', '234:1'], timeout=10)],
        free=['234:2', '234:3'], managed=MANAGED, now=0,
    )
    assert decision.dispatch is None
    assert decision.protected_time == 10


def test_known_window_accounts_for_cleanup_margin_and_explicit_ids():
    policy = _policy(margin=2.0)
    # R releases card 0 at 10+2. Head also needs free card 1.
    head = _pending('head', created=1, device_ids=['234:0', '234:1'])
    fits = _pending('fits', created=2, device_ids=['234:1'], timeout=6)
    too_long = _pending('long', created=3, device_ids=['234:1'], timeout=11)
    busy_explicit = _pending('busy', created=4, device_ids=['234:0'], timeout=2)

    decision = policy.observe(
        _pairs(head, fits, too_long, busy_explicit),
        [_running('r', created=0, devices=['234:0'], timeout=10)],
        free=['234:1', '234:2'], managed=MANAGED, now=0,
    )
    assert decision.protected_time == 12
    assert decision.dispatch == ('task', 'fits')


def test_mixed_unknown_and_known_occupancy_can_still_prove_head_start():
    policy = _policy()
    head = _pending('head', created=1, device_ids=['234:1', '234:2', '234:3'])
    candidate = _pending('cand', created=2, device_ids=['234:2'], timeout=8)
    decision = policy.observe(
        _pairs(head, candidate),
        [
            _running('unknown', created=0, devices=['234:0']),
            _running('known', created=0.5, devices=['234:1'], timeout=10),
        ],
        free=['234:2', '234:3'], managed=MANAGED, now=0,
    )
    assert decision.protected_time == 10
    assert decision.dispatch == ('task', 'cand')


def test_unknown_occupancy_opens_speculative_window_for_finite_backfill():
    policy = _policy()
    head = _pending('head', created=1, device_num=4)
    candidate = _pending('b2', created=2, device_num=2, timeout=4)
    unknown = _pending('n', created=3, device_num=1)
    decision = policy.observe(
        _pairs(head, candidate, unknown),
        [_running('r2', created=0, devices=['234:0', '234:1'])],
        free=['234:2', '234:3', '234:4'], managed=MANAGED, now=0,
    )
    assert decision.mode == 'speculative'
    assert decision.width == 5
    assert decision.dispatch == ('task', 'b2')


def test_candidate_without_timeout_is_never_trial_admitted():
    policy = _policy()
    head = _pending('head', created=1, device_num=4)
    later = _pending('later', created=2, device_num=1)
    decision = policy.observe(
        _pairs(head, later),
        [_running('r2', created=0, devices=['234:0', '234:1'])],
        free=['234:2', '234:3', '234:4'], managed=MANAGED, now=0,
    )
    assert decision.dispatch is None
    assert decision.mode == 'speculative'


def test_all_none_queue_has_no_speculative_work():
    policy = _policy()
    head = _pending('head', created=1, device_num=4)
    later = _pending('later', created=2, device_num=1)
    decision = policy.observe(
        _pairs(head, later),
        [_running('r2', created=0, devices=['234:0', '234:1'])],
        free=['234:2'], managed=['234:0', '234:1', '234:2'], now=0,
    )
    assert decision.dispatch is None


def test_window_grows_only_at_expiry_and_caps_without_sliding():
    policy = _policy()
    head = _pending('head', created=1, device_num=4)
    running = [_running('unknown', created=0, devices=['234:0', '234:1'])]
    free = ['234:2', '234:3', '234:4']
    managed = MANAGED[:5]

    assert policy.observe(_pairs(head), running, free, managed, now=0).width == 5
    assert policy.observe(_pairs(head), running, free, managed, now=4.9).width == 5
    # A new arrival / no-dispatch tick does not slide the deadline.
    later = _pending('later', created=2, device_num=1, timeout=1)
    assert policy.observe(
        _pairs(head, later), running, free, managed, now=4.95,
    ).deadline == 5

    grown = policy.observe(_pairs(head), running, free, managed, now=5)
    assert grown.width == 7.5
    assert grown.deadline == 12.5
    assert policy.observe(
        _pairs(head), running, free, managed, now=6,
    ).deadline == 12.5

    assert policy.observe(_pairs(head), running, free, managed, now=12.5).width == 11.25
    assert policy.observe(_pairs(head), running, free, managed, now=23.75).width == 16.875
    capped = policy.observe(_pairs(head), running, free, managed, now=40.625)
    assert capped.width == 20
    assert capped.deadline == 60.625
    assert policy.observe(_pairs(head), running, free, managed, now=80).width == 20
    assert policy.growth_count == 4


def test_early_finish_and_new_arrival_do_not_grow_window():
    policy = _policy()
    head = _pending('head', created=1, device_num=4)
    unknown = [_running('unknown', created=0, devices=['234:0', '234:1'])]
    free = ['234:2', '234:3', '234:4']
    policy.observe(_pairs(head), unknown, free, MANAGED[:5], now=0)
    before = policy.status()

    # A capped finite task finishes before the deadline; nothing should extend
    # the window merely because the queue changed.
    decision = policy.observe(
        _pairs(head, _pending('arrival', created=2, device_num=1, timeout=1)),
        unknown, free, MANAGED[:5], now=2,
    )
    assert decision.deadline == before['deadline']
    assert decision.width == before['width']


def test_head_change_resets_width_and_draining_state():
    policy = _policy()
    head_a = _pending('a', created=1, device_num=4)
    unknown = [_running('unknown', created=0, devices=['234:0', '234:1'])]
    free = ['234:2', '234:3', '234:4']
    policy.observe(_pairs(head_a), unknown, free, MANAGED[:5], now=0)
    policy.observe(_pairs(head_a), unknown, free, MANAGED[:5], now=5)
    assert policy.width == 7.5

    head_b = _pending('b', created=2, device_num=4)
    reset = policy.observe(_pairs(head_b), unknown, free, MANAGED[:5], now=6)
    assert reset.width == 5
    assert reset.deadline == 11
    assert reset.head_id == 'b'


def test_drain_blocks_new_device_backfill_until_head_can_run():
    policy = _policy()
    head = _pending('head', created=1, device_ids=['234:0', '234:1'])
    head['_enqueue_seq'] = 5
    candidate = _pending('cand', created=3, device_ids=['234:1'], timeout=1)
    overtaker = _running('over', created=2, devices=['234:0'], timeout=10)
    overtaker['_dispatch_seq'] = 6

    decision = policy.observe(
        _pairs(head, candidate), [overtaker],
        free=['234:1'], managed=['234:0', '234:1'], now=0,
    )
    assert decision.draining is True
    assert decision.dispatch is None

    # The flag persists across ticks even when a new finite candidate arrives.
    assert policy.observe(
        _pairs(head, candidate), [overtaker],
        free=['234:1'], managed=['234:0', '234:1'], now=1,
    ).draining is True

    # Once the head is removed/dispatched, state resets for the next head.
    next_head = _pending('next', created=4, device_ids=['234:1'])
    assert policy.observe(
        _pairs(next_head), [], ['234:1'], ['234:0', '234:1'], now=2,
    ).draining is False


def test_unstarted_finite_task_is_unknown_until_executor_callback():
    """A dispatched-but-not-started task must not publish a guessed release."""
    unstarted = _running(
        'dispatched', created=1, devices=['234:0'], timeout=10,
        start=None, scheduled=13,
    )
    assert policy_release(unstarted, margin=0) is None

    unstarted['_execution_started_mono'] = 2
    assert policy_release(unstarted, margin=0) == 12

    unstarted.update(timeout_seconds=None, effective_timeout_seconds=None)
    unstarted.pop('_execution_started_mono')
    assert policy_release(unstarted, margin=0) is None


def test_preexisting_low_priority_running_job_is_not_an_overtaker():
    """Priority sort alone must not mark an older running job as an overtaker."""
    policy = _policy()
    head = _pending('high', created=1, device_ids=['234:0', '234:1'],
                    priority=1)
    head['_enqueue_seq'] = 5
    earlier = _running('earlier-low', created=0, devices=['234:0'])
    earlier['_dispatch_seq'] = 2
    candidate = _pending('cand', created=2, device_ids=['234:1'], timeout=4)

    decision = policy.observe(
        _pairs(head, candidate), [earlier],
        free=['234:1'], managed=['234:0', '234:1'], now=0,
    )
    assert decision.draining is False
    # It can use the free disjoint card within the fixed window.
    assert decision.dispatch == ('task', 'cand')


def policy_release(task, margin):
    return TrialWindow(WindowConfig(margin=margin))._release_deadline(task)


# ── queue-level integration ─────────────────────────────────────


class _Sbx:
    def allocations_paused(self):
        return False


def _queue():
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._round_lock = threading.Lock()
    queue._dispatching = 0
    queue._queues = {1: {}, 0: {}}
    queue._running = {}
    queue._running_acquires = {}
    queue._trial_window = TrialWindow(
        WindowConfig(initial=5, maximum=20, growth=1.5, margin=0),
        clock=lambda: 0.0,
    )
    return queue


def _install_queue_env(monkeypatch, free):
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))
    monkeypatch.setattr(resources, 'free_devices', lambda *a, **k: list(free))
    monkeypatch.setattr(
        'neu_box.scheduling.scheduler.devices.discover_nodes',
        lambda: list(MANAGED),
    )


def test_queue_admits_unknown_head_with_finite_backfill(monkeypatch):
    _install_queue_env(monkeypatch, ['234:2', '234:3', '234:4'])
    queue = _queue()
    queue._running['unknown'] = _running(
        'unknown', created=0, devices=['234:0', '234:1'],
    )
    head = _pending('head', created=1, device_num=4)
    backfill = _pending('b2', created=2, device_num=2, timeout=4)
    queue._enqueue('task', 'head', head, 0)
    queue._enqueue('task', 'b2', backfill, 0)

    assert queue._pick_schedulable() == ('task', 'b2')


def test_queue_does_not_admit_none_timeout_backfill(monkeypatch):
    _install_queue_env(monkeypatch, ['234:2', '234:3', '234:4'])
    queue = _queue()
    queue._running['unknown'] = _running(
        'unknown', created=0, devices=['234:0', '234:1'],
    )
    queue._enqueue('task', 'head', _pending('head', created=1, device_num=4), 0)
    queue._enqueue('task', 'later', _pending('later', created=2, device_num=1), 0)

    assert queue._pick_schedulable() is None


def test_cpu_tasks_still_run_while_a_device_head_is_blocked(monkeypatch):
    _install_queue_env(monkeypatch, ['234:2', '234:3', '234:4'])
    queue = _queue()
    queue._running['unknown'] = _running(
        'unknown', created=0, devices=['234:0', '234:1'],
    )
    queue._enqueue('task', 'head', _pending('head', created=1, device_num=4), 0)
    queue._enqueue('task', 'cpu', _pending('cpu', created=2), 0)

    assert queue._pick_schedulable() == ('task', 'cpu')


def test_high_priority_head_reserves_cards_but_allows_bounded_backfill(
        monkeypatch):
    _install_queue_env(monkeypatch, ['234:2', '234:3', '234:4'])
    queue = _queue()
    queue._running['unknown'] = _running(
        'unknown', created=0, devices=['234:0', '234:1'],
    )
    head = _pending('high', created=1, device_num=4, priority=1)
    low = _pending('low', created=2, device_num=1, timeout=4)
    queue._enqueue('task', 'high', head, 1)
    queue._enqueue('task', 'low', low, 0)

    # The high head cannot fit yet, but the finite low job fits the fixed
    # speculative window and cannot push the head's reservation.
    assert queue._pick_schedulable() == ('task', 'low')


def test_explicit_device_affinity_is_respected_for_backfill(monkeypatch):
    _install_queue_env(monkeypatch, ['234:1'])
    queue = _queue()
    queue._running['unknown'] = _running(
        'unknown', created=0, devices=['234:0'],
    )
    head = _pending('head', created=1, device_ids=['234:0', '234:1'])
    wrong = _pending('wrong', created=2, device_ids=['234:0'], timeout=2)
    right = _pending('right', created=3, device_ids=['234:1'], timeout=2)
    queue._enqueue('task', 'head', head, 0)
    queue._enqueue('task', 'wrong', wrong, 0)
    queue._enqueue('task', 'right', right, 0)

    assert queue._pick_schedulable() == ('task', 'right')


def test_window_config_defaults_are_minutes_and_validation_is_strict(monkeypatch):
    from neu_box.config import ConfigError

    for name in (
        'NEU_BOX_SCHED_WINDOW_INITIAL', 'NEU_BOX_SCHED_WINDOW_MAX',
        'NEU_BOX_SCHED_WINDOW_GROWTH', 'NEU_BOX_SCHED_WINDOW_MARGIN',
    ):
        monkeypatch.delenv(name, raising=False)
    config = WindowConfig.from_env()
    assert (config.initial, config.maximum, config.growth, config.margin) == (
        300.0, 1200.0, 1.5, 30.0,
    )

    monkeypatch.setenv('NEU_BOX_SCHED_WINDOW_INITIAL', '0')
    with pytest.raises(ConfigError):
        WindowConfig.from_env()
    monkeypatch.setenv('NEU_BOX_SCHED_WINDOW_INITIAL', '300')
    monkeypatch.setenv('NEU_BOX_SCHED_WINDOW_GROWTH', '1')
    with pytest.raises(ConfigError):
        WindowConfig.from_env()
    monkeypatch.setenv('NEU_BOX_SCHED_WINDOW_GROWTH', '1.5')
    monkeypatch.setenv('NEU_BOX_SCHED_WINDOW_MAX', '10')
    with pytest.raises(ConfigError):
        WindowConfig.from_env()

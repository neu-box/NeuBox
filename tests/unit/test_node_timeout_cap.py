"""Administrator timeout cap and request-vs-effective semantics."""

from __future__ import annotations

import asyncio
import threading

import pytest

from neu_box.execution.timeout import (
    TaskTimeoutError,
    configured_command_timeout,
    effective_task_timeout,
)
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling.queue import TaskQueue
from neu_box.scheduling.window import TrialWindow, WindowConfig


class _Sbx:
    def allocations_paused(self):
        return False


class _Db:
    def __init__(self):
        self.inserted = []
        self.results = []

    def insert_task(self, *args, **kwargs):
        self.inserted.append((args, kwargs))

    def update_task_result(self, task_id, status, returncode, stdout, stderr,
                           timed_out=False, error=None, finished_at=None):
        self.results.append({
            'task_id': task_id, 'status': status, 'returncode': returncode,
            'timed_out': timed_out, 'error': error,
        })

    def cleanup_old_tasks(self, keep):
        return 0

    def cleanup_old_sessions(self, keep):
        return 0


def _queue(monkeypatch, node_cap):
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._round_lock = threading.Lock()
    queue._queues = {1: {}, 0: {}}
    queue._sequence = 0
    queue._db = _Db()
    queue._node_command_timeout = node_cap
    queue._trial_window = TrialWindow(
        WindowConfig(initial=5, maximum=20, growth=1.5, margin=0),
    )
    queue._wake_scheduler = lambda: None
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))
    return queue


@pytest.mark.parametrize(
    'node_cap,requested,effective',
    [
        (60.0, 300.0, 60.0),   # request above cap is clamped
        (60.0, 30.0, 30.0),    # smaller request wins
        (60.0, None, 60.0),    # omitted request still honors node cap
        (None, 90.0, 90.0),    # no node cap
        (None, None, None),    # fully unlimited
    ],
)
def test_effective_timeout_is_min_of_request_and_node_cap(
        monkeypatch, node_cap, requested, effective):
    queue = _queue(monkeypatch, node_cap)
    task_id = queue.submit(
        'alice', 'echo hi', timeout_seconds=requested,
    )
    task = queue._lookup('task', task_id)
    assert task['timeout_seconds'] == requested
    assert task['effective_timeout_seconds'] == effective
    args, kwargs = queue._db.inserted[-1]
    assert kwargs['timeout_seconds'] == requested
    assert kwargs['effective_timeout_seconds'] == effective


def test_executor_uses_the_persisted_effective_timeout(monkeypatch):
    queue = _queue(monkeypatch, 60.0)
    queue._running = {}
    queue._maintenance_errors = {}
    seen = {}

    class Executor:
        async def run(self, timeout):
            seen['timeout'] = timeout
            return {'returncode': 0, 'timed_out': False, 'error': None}

    class Sandbox:
        def destroy_sandbox(self, _name):
            return True

    monkeypatch.setattr(SbxManager, 'get_instance', lambda: Sandbox())
    task = {
        'task_id': 't1', 'user_id': 'alice',
        'timeout_seconds': 300.0, 'effective_timeout_seconds': 60.0,
        '_executor': Executor(),
    }
    asyncio.run(queue._execute_one(task))
    assert seen['timeout'] == 60.0


def test_configured_cap_zero_or_negative_means_no_cap(monkeypatch):
    monkeypatch.setenv('NEU_BOX_COMMAND_TIMEOUT', '0')
    assert configured_command_timeout() is None
    monkeypatch.setenv('NEU_BOX_COMMAND_TIMEOUT', '-1')
    assert configured_command_timeout() is None
    monkeypatch.setenv('NEU_BOX_COMMAND_TIMEOUT', '45')
    assert configured_command_timeout() == 45.0
    monkeypatch.setenv('NEU_BOX_COMMAND_TIMEOUT', 'not-a-number')
    with pytest.raises(Exception):
        configured_command_timeout()


def test_effective_timeout_rejects_bad_cap_and_request():
    with pytest.raises(TaskTimeoutError):
        effective_task_timeout(0, 60)
    with pytest.raises(TaskTimeoutError):
        effective_task_timeout(10, -1)
    with pytest.raises(TaskTimeoutError):
        effective_task_timeout(True, None)


def test_recovery_applies_cap_to_legacy_queued_once_but_not_to_new_unlimited(
        tmp_path):
    import os
    import pwd

    from neu_box.migrations.engine import migrate_database
    from neu_box.storage import (
        Database, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS, REQUIRED_INDEXES,
    )

    path = tmp_path / 'worker.db'
    migrate_database(path, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS,
                     REQUIRED_INDEXES)
    db = Database(str(path))
    user = pwd.getpwuid(os.getuid()).pw_name

    # Simulate a row migrated from a pre-timeout schema: all timeout metadata
    # columns exist but metadata version is still 0 and effective is NULL.
    db.insert_task('legacy-queued', user, 'echo legacy')
    db.update_task_timeout_metadata('legacy-queued', None, None, version=0)

    # A row written by the new code is already explicitly unlimited (cap was
    # 0 at submit).  Recovery must not apply a later cap to it.
    db.insert_task('new-unlimited', user, 'echo new')

    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._queues = {1: {}, 0: {}}
    queue._sequence = 0
    queue._db = db
    queue._node_command_timeout = 60.0

    queue._recover_orphaned()

    legacy = db.get_task('legacy-queued')
    assert legacy['effective_timeout_seconds'] == 60.0
    assert legacy['timeout_metadata_version'] == 1
    current = db.get_task('new-unlimited')
    assert current['effective_timeout_seconds'] is None
    assert current['timeout_metadata_version'] == 1
    assert queue._lookup('task', 'legacy-queued')[
        'effective_timeout_seconds'
    ] == 60.0


def test_recovery_does_not_refresh_running_timeout_metadata(
        tmp_path, monkeypatch):
    import os
    import pwd

    from neu_box.migrations.engine import migrate_database
    from neu_box.storage import (
        Database, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS, REQUIRED_INDEXES,
    )

    path = tmp_path / 'worker.db'
    migrate_database(path, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS,
                     REQUIRED_INDEXES)
    db = Database(str(path))
    user = pwd.getpwuid(os.getuid()).pw_name
    db.insert_task('legacy-running', user, 'sleep 60')
    db.update_task_timeout_metadata('legacy-running', None, None, version=0)
    db.update_task_status('legacy-running', 'running', started_at=1.0)

    class Sandbox:
        def destroy_sandbox(self, _name):
            return True

    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: Sandbox()))
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._queues = {1: {}, 0: {}}
    queue._sequence = 0
    queue._db = db
    queue._node_command_timeout = 60.0
    queue._maintenance_errors = {}

    queue._recover_orphaned()

    row = db.get_task('legacy-running')
    assert row['status'] == 'failed'
    assert row['effective_timeout_seconds'] is None
    assert row['timeout_metadata_version'] == 0
    assert queue._lookup('task', 'legacy-running') is None

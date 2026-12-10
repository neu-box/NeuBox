"""Slow setup/probe/cleanup must not freeze the shared asyncio deadline loop."""

from __future__ import annotations

import asyncio
import os
import threading
import time
from types import SimpleNamespace

from neu_box.execution import host as host_execution
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling import resources
from neu_box.scheduling.queue import TaskQueue
from neu_box.scheduling.window import TrialWindow, WindowConfig


CARD = '234:0'


class _Sbx:
    def allocations_paused(self):
        return False


def _queue():
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._queues = {1: {}, 0: {}}
    queue._running = {}
    queue._running_acquires = {}
    queue._sequence = 0
    queue._trial_window = TrialWindow(
        WindowConfig(initial=5, maximum=20, growth=1.5, margin=0),
    )
    return queue


def _task(task_id, *, timeout=None, effective=None):
    return {
        'task_id': task_id, 'user_id': 'alice', 'command': 'true',
        'priority': 0, 'created_at': 1.0, 'device_ids': [CARD],
        'device_num': 0, 'devices': [], 'timeout_seconds': timeout,
        'effective_timeout_seconds': effective,
    }


def _current_user() -> str:
    import pwd
    return pwd.getpwuid(os.getuid()).pw_name


def test_slow_device_probe_is_offloaded_from_event_loop(monkeypatch):
    queue = _queue()
    queue._enqueue('task', 't1', _task('t1'), 0)
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))
    monkeypatch.setattr(
        resources, 'free_devices',
        lambda *a, **k: (time.sleep(0.5), [CARD])[1],
    )
    monkeypatch.setattr(
        'neu_box.scheduling.scheduler.devices.discover_nodes',
        lambda: [CARD],
    )

    async def main():
        started = time.monotonic()
        picked = asyncio.create_task(queue._pick_schedulable_async())
        await asyncio.sleep(0.1)
        tick = time.monotonic() - started
        assert await picked == ('task', 't1')
        return tick

    assert asyncio.run(main()) < 0.3


def test_slow_native_allocation_is_offloaded_from_event_loop(monkeypatch):
    queue = _queue()
    queue._enqueue('task', 't1', _task('t1'), 0)
    queue._active = set()
    queue._maintenance_errors = {}
    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: _Sbx()))

    class Db:
        def update_task_status(self, *_args, **_kwargs):
            return None

    queue._db = Db()
    queue._build_executor = lambda _task, _sandbox: object()

    async def noop(_task):
        return None

    queue._execute_one = noop

    def slow_allocate(*_args, **_kwargs):
        time.sleep(0.5)
        return {'sandbox_name': 'sbx_alice_t1.slice', 'devices': [CARD]}

    monkeypatch.setattr(resources, 'allocate', slow_allocate)

    async def main():
        started = time.monotonic()
        dispatched = asyncio.create_task(queue._dispatch('task', 't1'))
        await asyncio.sleep(0.1)
        tick = time.monotonic() - started
        await dispatched
        return tick

    assert asyncio.run(main()) < 0.3


def test_slow_host_join_is_offloaded_from_event_loop(monkeypatch, tmp_path):
    joined = threading.Event()

    class Sandbox:
        def join_sandbox(self, _name, _pid):
            joined.set()
            time.sleep(0.5)
            return True

        def hard_kill_sandbox(self, _name):
            return True

    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: Sandbox()))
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

    async def main():
        execution = asyncio.create_task(host_execution._execute_in_sandbox(
            'true', 'sbx_test.slice', timeout=10,
            username=_current_user(), target={'type': 'host'},
            command_mode='command',
        ))
        while not joined.is_set():
            await asyncio.sleep(0.01)
        started = time.monotonic()
        await asyncio.sleep(0.1)
        tick = time.monotonic() - started
        outcome = await execution
        assert outcome['returncode'] == 0, outcome
        return tick

    assert asyncio.run(main()) < 0.3


def test_short_deadline_fires_while_other_task_cleanup_blocks(
        monkeypatch, tmp_path):
    class Sandbox:
        def __init__(self):
            self.leader = None

        def join_sandbox(self, _name, pid):
            self.leader = pid
            return True

        def hard_kill_sandbox(self, _name):
            if self.leader:
                try:
                    os.killpg(self.leader, 9)
                except ProcessLookupError:
                    pass
            return True

        def destroy_sandbox(self, name):
            if name == 'sbx_alice_slow1.slice':
                time.sleep(1.5)
            return True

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

    class Db:
        def __init__(self):
            self.results = []

        def update_task_result(self, task_id, status, returncode, stdout,
                               stderr, timed_out=False, error=None,
                               finished_at=None):
            self.results.append({
                'task_id': task_id, 'status': status,
                'returncode': returncode, 'timed_out': timed_out,
                'error': error,
            })

        def cleanup_old_tasks(self, keep):
            return 0

        def cleanup_old_sessions(self, keep):
            return 0

    class SlowExecutor:
        async def run(self, timeout):
            return {'returncode': 0, 'timed_out': False, 'error': None}

    queue = _queue()
    queue._db = Db()
    queue._maintenance_errors = {}

    short = {
        'task_id': 'short1', 'user_id': 'alice', 'command': 'sleep 60',
        'command_mode': 'command', 'target': {'type': 'host'},
        'timeout_seconds': 0.25, 'effective_timeout_seconds': 0.25,
    }
    short['_executor'] = host_execution.HostCommandExecutor(
        task=short, sandbox_name='sbx_alice_short1.slice',
        on_started=lambda: time.monotonic(),
    )
    slow = {
        'task_id': 'slow1', 'user_id': 'alice',
        'timeout_seconds': None, 'effective_timeout_seconds': None,
        '_executor': SlowExecutor(),
    }

    async def main():
        started = time.monotonic()
        slow_task = asyncio.create_task(queue._execute_one(slow))
        await queue._execute_one(short)
        short_elapsed = time.monotonic() - started
        await slow_task
        return short_elapsed

    elapsed = asyncio.run(main())
    short_result = next(
        row for row in queue._db.results if row['task_id'] == 'short1'
    )
    assert short_result['timed_out'] is True
    assert short_result['returncode'] == 124
    assert elapsed < 1.0, (
        f'slow sandbox cleanup blocked the short deadline: {elapsed:.2f}s'
    )

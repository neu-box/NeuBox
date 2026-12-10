"""Hard timeout enforcement: cgroup fallback, host subprocesses, Docker, queue."""

from __future__ import annotations

import asyncio
import os
import shlex
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

from neu_box.execution import host as host_execution
from neu_box.execution import kill as kill_module
from neu_box.execution.docker import DockerCommandExecutor, _ExecutionTimeout
from neu_box.execution.kill import hard_kill_cgroup
from neu_box.scheduling.queue import TaskQueue
from neu_box.runtime.sandbox import SbxManager


def _pid_alive(pid: int) -> bool:
    """True only for a live (not zombie) process."""
    if pid <= 0:
        return False
    try:
        stat = open(f'/proc/{pid}/stat', encoding='ascii').read()
    except OSError:
        return False
    try:
        state = stat.rsplit(')', 1)[1].split()[0]
    except (IndexError, ValueError):
        return False
    return state != 'Z'


def _wait_for_exit(pid: int, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _pid_alive(pid):
            return True
        time.sleep(0.02)
    return False




def _real_pidfd_open(pid):
    """Use the kernel pidfd API even when this test interpreter lacks it.

    The supported Worker interpreters are 3.11/3.12 and provide
    ``os.pidfd_open``.  The local 3.13 test venv was built without
    ``SYS_pidfd_open``; call the same syscall through libc so fallback tests
    still exercise the real kernel primitive instead of a raw-PID mock.
    """
    opener = getattr(os, 'pidfd_open', None)
    if opener is not None:
        return opener(pid)
    import ctypes

    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.syscall(434, int(pid), 0)  # SYS_pidfd_open on supported arches
    if fd < 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))
    return fd


def _install_real_pidfd(monkeypatch):
    monkeypatch.setattr(kill_module, 'pidfd_open', _real_pidfd_open)


def test_hard_kill_cgroup_writes_kernel_kill_and_accepts_empty(tmp_path):
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()
    (cgroup / 'cgroup.kill').write_text('0', encoding='ascii')
    (cgroup / 'cgroup.events').write_text(
        'populated 0\nfrozen 0\n', encoding='ascii',
    )

    assert hard_kill_cgroup(cgroup, timeout=0.1) is True
    assert (cgroup / 'cgroup.kill').read_text(encoding='ascii') == '1'


def test_hard_kill_cgroup_fallback_really_kills_ignoring_processes(
        tmp_path, monkeypatch):
    """Real SIGKILL fallback for kernels/filesystems without cgroup.kill."""
    _install_real_pidfd(monkeypatch)
    child = subprocess.Popen([
        sys.executable, '-c',
        'import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); '
        'time.sleep(60)',
    ], start_new_session=True)
    parent = subprocess.Popen([
        sys.executable, '-c',
        'import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); '
        'time.sleep(60)',
    ], start_new_session=True)
    try:
        cgroup = tmp_path / 'cgroup'
        cgroup.mkdir()
        (cgroup / 'cgroup.procs').write_text(
            f'{child.pid}\n{parent.pid}\n', encoding='ascii',
        )

        def populated(_path):
            return 1 if (_pid_alive(child.pid) or _pid_alive(parent.pid)) else 0

        monkeypatch.setattr(kill_module, '_read_populated', populated)
        assert hard_kill_cgroup(cgroup, timeout=2) is True
        assert _wait_for_exit(child.pid)
        assert _wait_for_exit(parent.pid)
    finally:
        for process in (child, parent):
            if process.poll() is None:
                process.kill()
            process.wait()


def test_hard_kill_cgroup_reports_remaining_process(tmp_path, monkeypatch):
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()
    (cgroup / 'cgroup.procs').write_text('424242\n', encoding='ascii')
    monkeypatch.setattr(kill_module, '_read_populated', lambda _path: 1)

    assert hard_kill_cgroup(
        cgroup, timeout=0, sleep=lambda _seconds: None,
    ) is False


def test_host_executor_deadline_hard_kills_detached_child_and_pipes(
        monkeypatch, tmp_path):
    """A child that ignores TERM and detaches from the process group is killed."""
    _install_real_pidfd(monkeypatch)
    child_file = tmp_path / 'child.pid'
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()
    (cgroup / 'cgroup.procs').write_text('', encoding='ascii')
    leader = {'pid': 0}

    class Sandbox:
        def join_sandbox(self, _name, pid):
            leader['pid'] = pid
            return True

        def hard_kill_sandbox(self, _name):
            pids = [leader['pid']]
            try:
                pids.append(int(child_file.read_text().strip()))
            except (OSError, ValueError):
                pass
            (cgroup / 'cgroup.procs').write_text(
                ''.join(f'{pid}\n' for pid in pids), encoding='ascii',
            )

            def populated(path):
                try:
                    values = [
                        int(line) for line in
                        (path / 'cgroup.procs').read_text().split()
                    ]
                except OSError:
                    return 0
                return 1 if any(_pid_alive(pid) for pid in values) else 0

            monkeypatch.setattr(kill_module, '_read_populated', populated)
            return hard_kill_cgroup(cgroup, timeout=2)

    monkeypatch.setattr(SbxManager, 'get_instance', staticmethod(lambda: Sandbox()))
    monkeypatch.setattr(
        host_execution.logs, 'log_path',
        lambda task_id: str(tmp_path / f'{task_id}.log'),
    )
    # Avoid a user .bashrc delaying the payload on the timeout test's short
    # deadline; the command itself is still a real subprocess tree.
    (tmp_path / '.bashrc').write_text('', encoding='utf-8')
    monkeypatch.setattr(
        host_execution.pwd, 'getpwnam',
        lambda _name: SimpleNamespace(
            pw_uid=os.geteuid(), pw_gid=os.getegid(), pw_dir=str(tmp_path),
        ),
    )

    command = (
        "trap '' TERM\n"
        f"setsid sh -c 'trap \"\" TERM; sleep 60' &\n"
        f"echo $! > {shlex.quote(str(child_file))}\n"
        "wait\n"
    )

    outcome = asyncio.run(host_execution._execute_in_sandbox(
        command,
        'sbx_test.slice', timeout=3.0,
        username=_current_user(),
        target={'type': 'host'},
        command_mode='command',
    ))

    assert outcome['timed_out'] is True
    assert outcome['returncode'] == 124
    assert outcome['error'] == 'execution_timeout'
    child_pid = int(child_file.read_text().strip())
    assert _wait_for_exit(child_pid), 'detached child survived hard timeout'
    assert _wait_for_exit(leader['pid']), 'leader survived hard timeout'


def _current_user() -> str:
    import pwd
    return pwd.getpwuid(os.getuid()).pw_name


class _KillContainer:
    def __init__(self):
        self.kills = 0
        self.signals = []

    def kill(self, signal=None):
        self.kills += 1
        self.signals.append(signal)


class _KillClient:
    def __init__(self, container):
        self.container = container
        self.containers = self

    def get(self, _ref):
        return self.container


def test_docker_timeout_kills_container_target_and_returns_124(monkeypatch):
    container = _KillContainer()
    client = _KillClient(container)
    executor = DockerCommandExecutor.__new__(DockerCommandExecutor)
    executor._container_id = 'container-id'
    executor._cancel_event = threading.Event()
    executor._state = lambda _client: {'Running': True, 'ExitCode': 0}
    executor.log = SimpleNamespace(write=lambda _text: None)
    monkeypatch.setattr(
        'neu_box.execution.docker.time.sleep', lambda _seconds: None,
    )

    result = executor._wait_container(client, 0.01)

    assert result == (124, True, 'execution_timeout')
    assert container.kills == 1
    assert container.signals == ['SIGKILL'], (
        'docker timeout must SIGKILL the target container, not just let the '
        'launcher go away'
    )


def test_docker_registration_wait_respects_execution_deadline(monkeypatch):
    executor = DockerCommandExecutor.__new__(DockerCommandExecutor)
    executor._container_id = 'container-id'
    monkeypatch.setattr(
        'neu_box.execution.docker.container_identity',
        lambda *_a, **_k: pytest.fail('deadline must stop before identity poll'),
    )
    with pytest.raises(_ExecutionTimeout):
        executor._wait_identity(None, deadline=time.monotonic() - 1)


class _Executor:
    def __init__(self, result):
        self.result = result
        self.timeout = 'unset'

    async def run(self, timeout):
        self.timeout = timeout
        return dict(self.result)


class _Sandbox:
    def __init__(self, ok=True):
        self.ok = ok
        self.destroyed = []

    def destroy_sandbox(self, name):
        self.destroyed.append(name)
        return self.ok


class _Db:
    def __init__(self):
        self.results = []

    def update_task_result(self, task_id, status, returncode, stdout, stderr,
                           timed_out=False, error=None, finished_at=None):
        self.results.append({
            'task_id': task_id, 'status': status,
            'returncode': returncode, 'timed_out': timed_out, 'error': error,
        })

    def cleanup_old_tasks(self, keep):
        return 0

    def cleanup_old_sessions(self, keep):
        return 0


def _queue(db, sandbox):
    queue = TaskQueue.__new__(TaskQueue)
    queue._lock = threading.RLock()
    queue._db = db
    queue._running = {}
    queue._maintenance_errors = {}
    queue._sandbox = sandbox
    return queue


def test_timeout_result_is_failed_124_and_timed_out(monkeypatch):
    db = _Db()
    sandbox = _Sandbox()
    queue = _queue(db, sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', lambda: sandbox)
    executor = _Executor({
        'returncode': 124, 'timed_out': True, 'error': 'execution_timeout',
    })
    task = {
        'task_id': 't1', 'user_id': 'alice',
        'timeout_seconds': 2.0, 'effective_timeout_seconds': 2.0,
        '_executor': executor,
    }

    asyncio.run(queue._execute_one(task))

    assert executor.timeout == 2.0
    assert db.results == [{
        'task_id': 't1', 'status': 'failed', 'returncode': 124,
        'timed_out': True, 'error': 'execution_timeout',
    }]
    assert sandbox.destroyed == ['sbx_alice_t1.slice']


def test_cancel_wins_timeout_race_and_keeps_timed_out_false(monkeypatch):
    db = _Db()
    queue = _queue(db, _Sandbox())
    monkeypatch.setattr(SbxManager, 'get_instance', lambda: queue._sandbox)
    executor = _Executor({
        'returncode': 124, 'timed_out': True, 'error': 'execution_timeout',
    })
    task = {'task_id': 't2', 'user_id': 'alice', '_executor': executor,
            '_canceled': True, 'timeout_seconds': 1.0,
            'effective_timeout_seconds': 1.0}

    asyncio.run(queue._execute_one(task))

    assert db.results[-1]['status'] == 'cancelled'
    assert db.results[-1]['timed_out'] is False


def test_timeout_cleanup_failure_keeps_visible_failure_and_allocation(
        monkeypatch):
    db = _Db()
    sandbox = _Sandbox(ok=False)
    queue = _queue(db, sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', lambda: sandbox)
    task = {
        'task_id': 't3', 'user_id': 'alice',
        'timeout_seconds': 1.0, 'effective_timeout_seconds': 1.0,
        '_executor': _Executor({
            'returncode': 124, 'timed_out': True,
            'error': 'execution_timeout',
        }),
    }

    asyncio.run(queue._execute_one(task))

    result = db.results[-1]
    assert result['status'] == 'failed'
    assert result['timed_out'] is True
    assert result['error'] == 'execution_timeout; sandbox_cleanup_failed'
    # destroy_sandbox returning False is exactly the signal that keeps the DB
    # sandbox row/device reservation for the reaper; the queue must not report
    # success or release it through another path.
    assert sandbox.destroyed == ['sbx_alice_t3.slice']


def test_execution_start_callback_persists_wall_deadline(monkeypatch):
    from neu_box.scheduling.window import TrialWindow, WindowConfig

    class Db:
        def __init__(self):
            self.rows = []

        def update_task_execution_start(self, task_id, started_at, deadline_at):
            self.rows.append((task_id, started_at, deadline_at))

    db = Db()
    queue = _queue(db, _Sandbox())
    queue._trial_window = TrialWindow(
        WindowConfig(initial=5, maximum=20, growth=1.5, margin=30),
    )
    task = {'task_id': 't4', 'timeout_seconds': 90.0,
            'effective_timeout_seconds': 90.0}
    started = queue._mark_execution_started(task)

    assert db.rows[0][0] == 't4'
    assert started == task['_execution_started_mono']
    assert db.rows[0][2] - db.rows[0][1] == 90.0
    assert task['_execution_started_mono'] > 0
    assert 'deadline_at' in task


def test_early_shell_exit_still_cleans_detached_background_process(
        monkeypatch, tmp_path):
    """Shell exit ends the task; sandbox cleanup kills a detached daemon.

    The background process redirects its inherited stdout, so this is not the
    pipe-hang path: it must still be stopped by the task's sandbox scope.
    """
    _install_real_pidfd(monkeypatch)
    child_file = tmp_path / 'early-child.pid'
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()

    class Sandbox:
        def join_sandbox(self, _name, _pid):
            return True

        def hard_kill_sandbox(self, _name):
            return self._kill_child()

        def destroy_sandbox(self, _name):
            return self._kill_child()

        def _kill_child(self):
            pid = int(child_file.read_text().strip())
            (cgroup / 'cgroup.procs').write_text(f'{pid}\n', encoding='ascii')

            def populated(path):
                values = [
                    int(line) for line in
                    (path / 'cgroup.procs').read_text().split()
                ]
                return 1 if any(_pid_alive(item) for item in values) else 0

            monkeypatch.setattr(kill_module, '_read_populated', populated)
            return hard_kill_cgroup(cgroup, timeout=2)

    sandbox = Sandbox()
    monkeypatch.setattr(SbxManager, 'get_instance', lambda: sandbox)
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

    command = (
        f"setsid sh -c 'exec sleep 60' >/dev/null 2>&1 &\n"
        f"echo $! > {shlex.quote(str(child_file))}\n"
    )
    task = {
        'task_id': 'early1', 'user_id': _current_user(),
        'command': command, 'command_mode': 'command',
        'target': {'type': 'host'}, 'timeout_seconds': None,
        'effective_timeout_seconds': None,
    }
    task['_executor'] = host_execution.HostCommandExecutor(
        task=task, sandbox_name='sbx_alice_early1.slice',
        on_started=lambda: time.monotonic(),
    )
    db = _Db()
    queue = _queue(db, sandbox)
    asyncio.run(queue._execute_one(task))

    child_pid = int(child_file.read_text().strip())
    assert _wait_for_exit(child_pid), (
        'detached background process survived normal task cleanup'
    )
    assert db.results[-1]['status'] == 'completed'
    assert db.results[-1]['returncode'] == 0


def test_hard_kill_and_cleanup_failure_are_both_visible_and_not_released(
        monkeypatch):
    db = _Db()
    sandbox = _Sandbox(ok=False)
    queue = _queue(db, sandbox)
    monkeypatch.setattr(SbxManager, 'get_instance', lambda: sandbox)
    task = {
        'task_id': 't5', 'user_id': 'alice',
        'timeout_seconds': 1.0, 'effective_timeout_seconds': 1.0,
        '_executor': _Executor({
            'returncode': 124, 'timed_out': True,
            'error': 'execution_timeout;hard_kill_failed',
        }),
    }

    asyncio.run(queue._execute_one(task))

    result = db.results[-1]
    assert result['status'] == 'failed'
    assert result['timed_out'] is True
    assert result['error'] == (
        'execution_timeout;hard_kill_failed; sandbox_cleanup_failed'
    )
    assert sandbox.destroyed == ['sbx_alice_t5.slice']


def test_pidfd_signal_closes_fd_and_only_signals_after_membership_check(
        monkeypatch):
    sent = []
    closed = []

    monkeypatch.setattr(kill_module, 'pidfd_open', lambda _pid: 77)
    monkeypatch.setattr(
        kill_module, 'pidfd_send_signal',
        lambda fd, sig: sent.append((fd, sig)),
    )
    monkeypatch.setattr(kill_module.os, 'close', lambda fd: closed.append(fd))
    monkeypatch.setattr(kill_module, '_pid_in_cgroup', lambda _pid, _cg: True)

    assert kill_module._signal_pid_if_member(123, Path('/tmp/fake-cgroup'))
    assert sent == [(77, signal.SIGKILL)]
    assert closed == [77]


def test_pidfd_membership_change_skips_signal(monkeypatch):
    sent = []
    closed = []
    monkeypatch.setattr(kill_module, 'pidfd_open', lambda _pid: 88)
    monkeypatch.setattr(
        kill_module, 'pidfd_send_signal',
        lambda fd, sig: sent.append((fd, sig)),
    )
    monkeypatch.setattr(kill_module.os, 'close', lambda fd: closed.append(fd))
    monkeypatch.setattr(kill_module, '_pid_in_cgroup', lambda _pid, _cg: False)

    assert kill_module._signal_pid_if_member(123, Path('/tmp/fake-cgroup'))
    assert sent == []
    assert closed == [88]


def test_pidfd_disappearance_is_safe_success(monkeypatch):
    def gone(_pid):
        raise ProcessLookupError

    monkeypatch.setattr(kill_module, 'pidfd_open', gone)
    assert kill_module._signal_pid_if_member(123, Path('/tmp/fake-cgroup'))


def test_pidfd_unavailable_retains_allocation(tmp_path, monkeypatch):
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()
    (cgroup / 'cgroup.procs').write_text('123\n', encoding='ascii')
    monkeypatch.setattr(kill_module, '_read_populated', lambda _path: 1)
    monkeypatch.setattr(kill_module, 'pidfd_open', None)
    monkeypatch.setattr(kill_module, 'pidfd_send_signal', None)

    assert hard_kill_cgroup(
        cgroup, timeout=0, sleep=lambda _seconds: None,
    ) is False


def test_early_shell_exit_with_inherited_pipe_kills_child_promptly(
        monkeypatch, tmp_path):
    """A detached child holding stdout must not add a 5-second drain delay."""
    _install_real_pidfd(monkeypatch)
    child_file = tmp_path / 'inherited-child.pid'
    cgroup = tmp_path / 'cgroup'
    cgroup.mkdir()

    class Sandbox:
        def join_sandbox(self, _name, _pid):
            return True

        def hard_kill_sandbox(self, _name):
            return self._kill_child()

        def destroy_sandbox(self, _name):
            return self._kill_child()

        def _kill_child(self):
            pid = int(child_file.read_text().strip())
            (cgroup / 'cgroup.procs').write_text(f'{pid}\n', encoding='ascii')

            def populated(path):
                values = [
                    int(line) for line in
                    (path / 'cgroup.procs').read_text().split()
                ]
                return 1 if any(_pid_alive(item) for item in values) else 0

            monkeypatch.setattr(kill_module, '_read_populated', populated)
            return hard_kill_cgroup(cgroup, timeout=2)

    monkeypatch.setattr(
        SbxManager, 'get_instance', staticmethod(lambda: Sandbox()),
    )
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

    command = (
        "setsid sh -c 'exec sleep 60' &\n"
        f"echo $! > {shlex.quote(str(child_file))}\n"
    )
    started = time.monotonic()
    outcome = asyncio.run(host_execution._execute_in_sandbox(
        command, 'sbx_test.slice', timeout=10,
        username=_current_user(), target={'type': 'host'},
        command_mode='command',
    ))
    elapsed = time.monotonic() - started

    child_pid = int(child_file.read_text().strip())
    assert outcome['returncode'] == 0, outcome
    assert outcome['timed_out'] is False
    assert _wait_for_exit(child_pid), 'detached child survived normal scope cleanup'
    assert elapsed < 2.0, (
        f'inherited pipe delayed normal cleanup for {elapsed:.2f}s'
    )


def test_hard_kill_signals_containers_without_waiting_for_host_cgroup(monkeypatch):
    manager = SbxManager.__new__(SbxManager)
    events = []
    started = time.monotonic()

    def slow_processes(_name):
        events.append(('process-start', time.monotonic() - started))
        time.sleep(0.5)
        events.append(('process-end', time.monotonic() - started))
        return True

    def containers(_name):
        events.append(('container', time.monotonic() - started))
        return True

    manager.hard_kill_sandbox_processes = slow_processes
    manager._hard_kill_registered_containers = containers

    assert manager.hard_kill_sandbox('sbx_test.slice') is True
    by_name = {name: offset for name, offset in events}
    assert by_name['process-start'] < 0.2
    assert by_name['container'] < 0.2, (
        'container SIGKILL was delayed behind host cgroup confirmation'
    )
    assert by_name['process-end'] >= 0.45

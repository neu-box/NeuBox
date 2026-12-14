"""Host 命令执行器。

任务排队和 HTTP 路由分别位于 ``task_queue``、``task_api``；本模块只负责
在已创建的 sandbox 中启动一个 Host 进程并异步收集输出。
"""

from __future__ import annotations

import asyncio
import logging
import os
import pwd
import signal
import threading
import time
from typing import Callable

from neu_box.runtime.sandbox import SbxManager
from neu_box.runtime.libraries import sanitize_execution_environment
from neu_box.execution import logs
from neu_box.execution.process import CommandBackend, result

logger = logging.getLogger(__name__)

IDLE_STOP_CONFIRM_TIMEOUT = 5.0


def _cgroup_procs_path(sandbox_name: str) -> str:
    return f"/sys/fs/cgroup/sandbox_{sandbox_name}/cgroup.procs"


def _process_state(pid: int) -> str:
    """Return the Linux process state (``T`` means stopped)."""
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as stream:
            for line in stream:
                if line.startswith("State:"):
                    return line.split()[1]
    except FileNotFoundError:
        return ""
    return ""




async def _wait_process_or_idle_stop(
    proc, *, deadline: float | None, stop_event,
) -> str:
    """Wait for exit, hard deadline, or an executor-owned idle stop event."""
    while proc.returncode is None:
        if stop_event.is_set():
            return 'idle'
        if deadline is not None and time.monotonic() >= deadline:
            return 'timeout'
        await asyncio.sleep(0.01)
    return 'exit'


async def _wait_process(proc, timeout: float | None = None, *,
                        deadline: float | None = None) -> bool:
    """Poll the asyncio child transport instead of waiting on SIGCHLD.

    Some supported Python/event-loop combinations can leave ``Process.wait``
    pending even after ``returncode`` has been populated.  Polling keeps task
    completion deterministic while still yielding to output consumption.
    Returns ``True`` when the timeout elapsed.
    """
    if deadline is None and timeout is not None:
        deadline = time.monotonic() + timeout
    while proc.returncode is None:
        if deadline is not None and time.monotonic() >= deadline:
            return True
        await asyncio.sleep(0.01)
    return False


async def _execute_in_sandbox(
    command: str,
    sandbox_name: str,
    timeout: int | None = None,
    username: str = '',
    target: dict | None = None,
    command_mode: str = 'command',
    command_argv: list[str] | None = None,
    on_spawn: Callable[[asyncio.subprocess.Process], bool] | None = None,
    on_exit: Callable[[asyncio.subprocess.Process], None] | None = None,
    on_started: Callable[[], float | None] | None = None,
    idle_stop_event=None,
) -> dict:
    """异步执行 Host 命令；输出写入任务日志，不创建读流线程。"""
    target_uid = target_gid = None
    target_dir = None
    if username:
        try:
            account = pwd.getpwnam(username)
        except KeyError:
            return result(stderr=f'Unknown user: {username}', error='unknown_user')
        target_uid, target_gid, target_dir = account.pw_uid, account.pw_gid, account.pw_dir

    proc = None
    reader = None
    script_fd = None
    output: list[str] = []
    log = logs.TaskLog(logs.log_path(logs.task_id_of(sandbox_name)))

    async def consume_output():
        try:
            while True:
                chunk = await proc.stdout.read(4096)
                if not chunk:
                    return
                text = chunk.decode('utf-8', errors='replace')
                output.append(text)
                log.write(text)
        except Exception as exc:
            logger.warning('读取 Host stdout 流异常: %s', exc)

    try:
        if command_mode == 'script':
            # Bash reads the exact snapshot from an anonymous, sealed file.
            # It is created only when the queued task starts, so no script
            # pathname or data needs to survive a Worker restart.
            import fcntl

            script_fd = os.memfd_create('neubox-task-script', os.MFD_ALLOW_SEALING)
            script_bytes = command.encode('utf-8')
            with os.fdopen(os.dup(script_fd), 'wb') as stream:
                stream.write(script_bytes)
            os.lseek(script_fd, 0, os.SEEK_SET)
            if username:
                os.fchown(script_fd, target_uid, target_gid)
            os.fchmod(script_fd, 0o400)
            seals = (fcntl.F_SEAL_WRITE | fcntl.F_SEAL_GROW |
                     fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_SEAL)
            fcntl.fcntl(script_fd, fcntl.F_ADD_SEALS, seals)
            shell_args = (
                '/bin/sh', '-c',
                'kill -STOP "$$"; exec /bin/bash -i "$1"',
                'neu-box', f'/proc/self/fd/{script_fd}',
            )
        elif command_mode == 'argv':
            if not command_argv:
                raise ValueError('argv 任务缺少 command_argv')
            # Let interactive Bash initialize the user's PATH, then exec the
            # exact argv. No user argument is parsed as shell source.
            shell_args = (
                '/bin/sh', '-c',
                'kill -STOP "$$"; exec /bin/bash -i -c \'exec "$@"\' '
                'neu-box "$@"',
                'neu-box', *command_argv,
            )
        elif command_mode == 'command':
            # Preserve the old shell command behavior for existing callers.
            shell_args = (
                '/bin/sh', '-c',
                'kill -STOP "$$"; exec /bin/bash -i -c "$1"',
                'neu-box', command,
            )
        else:
            raise ValueError(f'未知的任务执行模式: {command_mode}')
        target = target or {}
        environment = {**os.environ, **(target.get('env') or {}), 'PYTHONUNBUFFERED': '1'}
        # The frozen Worker keeps its private PyInstaller libraries on
        # LD_LIBRARY_PATH.  A user task must inherit the unit/caller-provided
        # value, not our private _internal directory.
        environment = sanitize_execution_environment(environment)
        if username:
            environment['HOME'] = target_dir
            # The Worker normally runs as root. A task may run as another
            # user, but inherited USER/LOGNAME would still name root; neubox
            # uses NEU_BOX_USER (then USER) for start-intent ownership checks.
            environment.update(USER=username, LOGNAME=username,
                               NEU_BOX_USER=username)
        # The gate shell must not source a caller-controlled BASH_ENV before
        # it has joined the sandbox.  The actual command runs in the inner
        # bash after the parent explicitly opens the gate.
        environment.pop('BASH_ENV', None)
        environment.pop('ENV', None)
        logger.warning(
            '启动进程, cgroup=%s, user=%s',
            _cgroup_procs_path(sandbox_name), username or '(root)',
        )
        spawn_kwargs = {
            # The stop gate below makes stdin setup unnecessary.  DEVNULL
            # preserves the historical non-interactive command semantics.
            'stdin': asyncio.subprocess.DEVNULL,
            'stdout': asyncio.subprocess.PIPE,
            'stderr': asyncio.subprocess.STDOUT,
            'env': environment,
            'start_new_session': True,
        }
        if script_fd is not None:
            spawn_kwargs['pass_fds'] = (script_fd,)
        if username:
            spawn_kwargs['cwd'] = target.get('workdir') or target_dir
            if (target_uid, target_gid) != (os.geteuid(), os.getegid()):
                spawn_kwargs.update({
                    'user': target_uid,
                    'group': target_gid,
                    'extra_groups': os.getgrouplist(username, target_gid),
                })
        proc = await asyncio.create_subprocess_exec(
            # Stop before evaluating the command.  The parent can then join
            # the exact PID into the sandbox without a create→join race,
            # while avoiding Python's unsafe preexec_fn in a multithreaded
            # worker.  This also works for malformed shell commands.
            # -i lets Bash source ~/.bashrc and preserve the user's PATH.
            *shell_args,
            **spawn_kwargs,
        )
        if on_spawn is not None and not on_spawn(proc):
            # Cancellation won the spawn race. The gate shell has not been
            # admitted to the sandbox or allowed to run user code.
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            await _wait_process(proc, 5)
            return result(error='cancelled')
        deadline = time.monotonic() + 5
        while _process_state(proc.pid) not in {'T', 't'}:
            if proc.returncode is not None:
                return result(stderr='sandbox_gate_failed',
                               error='sandbox_gate_failed')
            if time.monotonic() >= deadline:
                raise RuntimeError('sandbox gate timeout')
            await asyncio.sleep(0.01)
        try:
            # Native sandbox join is a synchronous helper process (bounded by
            # its own timeout).  Offload it so this task's setup cannot delay
            # other tasks' asyncio timeout watchdogs.
            joined = await asyncio.to_thread(
                SbxManager.get_instance().join_sandbox, sandbox_name, proc.pid,
            )
        except Exception as exc:
            logger.error('join_sandbox 异常，终止未受约束进程: %s', exc)
            joined = False
        if not joined:
            logger.error('join_sandbox 返回失败，终止未受约束进程: %s', sandbox_name)
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            await _wait_process(proc, 5)
            return result(stderr='sandbox_join_failed', error='sandbox_join_failed')

        # Continuing the stopped process is the linearization point for
        # command execution.
        try:
            os.kill(proc.pid, signal.SIGCONT)
        except ProcessLookupError:
            await _wait_process(proc, 5)
            return result(stderr='sandbox_join_failed', error='sandbox_join_failed')

        started_mono = (
            on_started() if on_started is not None else time.monotonic()
        )
        if started_mono is None:
            started_mono = time.monotonic()
        execution_deadline = (
            started_mono + timeout if timeout is not None else None
        )
        reader = asyncio.create_task(consume_output())
        timed_out = False
        idle_stopped = False
        if idle_stop_event is None:
            timed_out = await _wait_process(
                proc, deadline=execution_deadline)
        else:
            outcome = await _wait_process_or_idle_stop(
                proc, deadline=execution_deadline,
                stop_event=idle_stop_event,
            )
            timed_out = outcome == 'timeout'
            idle_stopped = outcome == 'idle'

        if idle_stopped:
            logger.warning(
                '任务 %s 收到空闲回收停止通知，使用沙盒 scope 硬终止',
                sandbox_name,
            )
            hard_kill_ok = False
            try:
                hard_kill_ok = await asyncio.to_thread(
                    SbxManager.get_instance().hard_kill_sandbox, sandbox_name,
                )
            except Exception:
                logger.exception('空闲回收硬杀沙盒 %s 失败', sandbox_name)
            # Never fall back to a raw PID/process-group kill here.  Wait only
            # for a bounded confirmation that the scoped kill emptied the task.
            confirm_deadline = time.monotonic() + IDLE_STOP_CONFIRM_TIMEOUT
            while (proc.returncode is None
                   and time.monotonic() < confirm_deadline):
                await asyncio.sleep(0.01)
            error = 'idle_timeout'
            if not hard_kill_ok or proc.returncode is None:
                error += ';hard_kill_failed'
                if reader is not None and not reader.done():
                    reader.cancel()
                    await asyncio.gather(reader, return_exceptions=True)
                logger.error(
                    '任务 %s 空闲终止未能确认进程退出；保留 sandbox/allocation '
                    '等待清理重试', sandbox_name,
                )
                return result(
                    124, ''.join(output), timed_out=True, error=error,
                )
            try:
                await asyncio.wait_for(reader, timeout=5 if hard_kill_ok else 1)
            except asyncio.TimeoutError:
                reader.cancel()
                await asyncio.gather(reader, return_exceptions=True)
            return result(
                proc.returncode, ''.join(output), timed_out=True, error=error,
            )

        if timed_out:
            timed_out = True
            logger.warning('PID=%s 超过执行时限，正在强制终止整个沙盒进程树', proc.pid)
            # Deadline enforcement is a hard kill, never a graceful TERM
            # handler: the task cgroup may contain detached descendants and
            # registered containers whose launcher has already exited.  The
            # sandbox primitive only targets this task's own cgroup/containers;
            # an unconfirmed kill is reported so cleanup/allocation is retained.
            hard_kill_ok = False
            try:
                hard_kill_ok = await asyncio.to_thread(
                    SbxManager.get_instance().hard_kill_sandbox, sandbox_name,
                )
            except Exception:
                logger.exception('硬杀沙盒 %s 失败', sandbox_name)
            # The child handle is still a live waitable process here, so this
            # exact PID cannot have been reused; it is only a fallback for a
            # cgroup kill that could not be requested.
            if proc.returncode is None:
                try:
                    proc.kill()
                except ProcessLookupError:
                    pass
            await _wait_process(proc, 5)
            try:
                await asyncio.wait_for(reader, timeout=5)
            except asyncio.TimeoutError:
                reader.cancel()
                await asyncio.gather(reader, return_exceptions=True)
                logger.warning(
                    '任务日志输出流未在硬杀后结束: %s', sandbox_name,
                )
            error = 'execution_timeout'
            if not hard_kill_ok:
                error += ';hard_kill_failed'
            return result(124, ''.join(output), timed_out=True, error=error)
        # The entry shell/script has ended, so surviving background children
        # are no longer part of the task.  Stop the task scope *before* waiting
        # for inherited pipes: otherwise a detached child can keep the pipe
        # open (and keep running) for the full reader grace period.  This is
        # cleanup after normal completion, not a timeout result.
        hard_kill_ok = False
        try:
            hard_kill_ok = await asyncio.to_thread(
                SbxManager.get_instance().hard_kill_sandbox, sandbox_name,
            )
        except Exception:
            logger.exception(
                '任务 %s 正常结束后清理后台进程/容器失败', sandbox_name,
            )
        if not hard_kill_ok:
            logger.warning(
                '任务 %s 正常结束后未能确认后台 scope 硬终止，'
                '交给 sandbox 销毁路径重试', sandbox_name,
            )
        try:
            # If scoped cleanup could not even be requested, do not pay a full
            # 5-second pipe grace before the authoritative destroy path runs.
            await asyncio.wait_for(reader, timeout=5 if hard_kill_ok else 1)
        except asyncio.TimeoutError:
            reader.cancel()
            await asyncio.gather(reader, return_exceptions=True)
            logger.warning('任务日志输出流未在进程退出后结束: %s', sandbox_name)
        return result(proc.returncode, ''.join(output))
    except Exception as exc:
        logger.exception('Host 命令执行异常')
        if proc is not None and proc.returncode is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
                await _wait_process(proc, 5)
            except (ProcessLookupError, OSError):
                pass
        if reader is not None and not reader.done():
            reader.cancel()
            await asyncio.gather(reader, return_exceptions=True)
        return result(stderr=f'Execution error: {exc}', error='exception')
    finally:
        if proc is not None and on_exit is not None:
            on_exit(proc)
        if script_fd is not None:
            os.close(script_fd)


class HostCommandExecutor(CommandBackend):
    """Host 目标的执行器。"""

    def __init__(self, *, task: dict, sandbox_name: str,
                 on_started: Callable[[], float | None] | None = None):
        self.task = task
        self.sandbox_name = sandbox_name
        self.on_started = on_started
        self._process_lock = threading.Lock()
        self._process: asyncio.subprocess.Process | None = None
        self._cancelled = False
        self._idle_stop_event = threading.Event()

    def _on_spawn(self, proc: asyncio.subprocess.Process) -> bool:
        with self._process_lock:
            if self._cancelled:
                return False
            self._process = proc
            return True

    def _on_exit(self, proc: asyncio.subprocess.Process) -> None:
        with self._process_lock:
            if self._process is proc:
                self._process = None

    async def run(self, timeout: int | None) -> dict:
        return await _execute_in_sandbox(
            self.task['command'], self.sandbox_name, timeout,
            self.task['user_id'],
            self.task.get('target') or self.task.get('target_spec'),
            self.task.get('command_mode') or 'command',
            self.task.get('command_argv'),
            self._on_spawn, self._on_exit, self.on_started,
            idle_stop_event=self._idle_stop_event,
        )

    def stop_for_idle(self):
        # Wake the existing run loop without signalling a PID.  The run loop
        # then calls SbxManager.hard_kill_sandbox and waits only boundedly for
        # confirmed exit; on failure it returns idle_timeout;hard_kill_failed so
        # the queue can keep the allocation for cleanup retry instead of
        # waiting forever on a D-state process.
        self._idle_stop_event.set()

    def cancel(self):
        # Stop the script before Docker cleanup can take time. Otherwise a
        # script whose current docker exec is interrupted by docker stop may
        # continue into its next line while cancellation is in progress.
        with self._process_lock:
            self._cancelled = True
            proc = self._process
        if proc is not None and proc.returncode is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError as exc:
                logger.warning('取消任务时终止进程组 %s 失败: %s', proc.pid, exc)
        SbxManager.get_instance().destroy_sandbox(self.sandbox_name)


def execute_in_sandbox(command: str, sandbox_name: str,
                       timeout: int | None = None,
                       username: str = '') -> dict:
    """同步调用入口（测试、外部脚本用）。"""
    return asyncio.run(_execute_in_sandbox(command, sandbox_name, timeout, username))


def __getattr__(name: str):
    """Lazy compatibility export for the pre-refactor command blueprint.

    Older integrations imported ``command_bp`` from ``execution.host``.  A
    regular import here would cycle through ``TaskQueue → host`` while the
    new API module is being initialized, so resolve it only when an external
    caller asks for the attribute.
    """
    if name == 'command_bp':
        from neu_box.api import tasks
        return tasks.command_bp
    raise AttributeError(name)

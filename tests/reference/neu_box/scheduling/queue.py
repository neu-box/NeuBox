"""Worker 的异步调度器。

调度器只有一个后台事件循环；命令执行是 asyncio task，不再为每个任务
创建 Python 线程。SQLite 保存任务结果和恢复所需的最小状态，队列顺序只
存在内存中，队列重排不会逐条 UPDATE 数据库。
"""

from __future__ import annotations

import asyncio
import logging
import sqlite3
import threading
import time
import uuid
from typing import Callable

from neu_box.config import env_int
from neu_box.execution import logs
from neu_box.execution.host import HostCommandExecutor
from neu_box.execution.docker import DockerCommandExecutor
from neu_box.execution.timeout import (
    configured_command_timeout,
    deadline_from_start,
    effective_task_timeout,
    parse_task_timeout,
)
from neu_box.execution.target import TARGET_HOST
from neu_box.storage import (
    Database,
    SESSION_ACTIVE,
    SESSION_ALLOCATING,
    SESSION_CANCELLED,
    SESSION_FAILED,
    SESSION_QUEUED,
    SESSION_RELEASED,
)
from neu_box.runtime import devices
from neu_box.runtime.sandbox import SandboxAllocationPaused, SbxManager
from neu_box.scheduling import entries, idle as idle_watchdog, resources, tasks as task_shape
from neu_box.scheduling import sessions as session_shape
from neu_box.scheduling.scheduler import SchedulerMixin
from neu_box.scheduling.sessions import AcquireFailure, AcquireRequest
from neu_box.scheduling.window import TrialWindow, WindowConfig
from neu_box.task_identity import RootTaskUserError, require_non_root_task_user

logger = logging.getLogger(__name__)
MAX_COMPLETED_TASKS = env_int("NEU_BOX_COMMAND_MAX_COMPLETED", 200)
QUEUE_RECENT_LIMIT = env_int("NEU_BOX_COMMAND_QUEUE_RECENT", 30)


def _task_public(task: dict) -> dict:
    """任务在统一视图里的对外表示：沿用 ``task_shape.public``，补 ``kind``/``id``。

    老字段一个都不动（master/webui 已经按那套渲染），只多两个字段。
    """
    item = task_shape.public(task)
    item['kind'] = 'task'
    item['id'] = item.get('task_id')
    return item


class TaskQueue(SchedulerMixin):
    """单 Worker 调度队列，任务和 acquire 共用一个异步出队循环。"""

    _instance = None

    def __init__(self):
        self._lock = threading.RLock()
        # 调度回合锁：**一整个调度回合**（探设备池 → 扫队列 → allocate → 摘队 +
        # 置 running）期间不允许任何人改变队列，于是"选中了却在派发前被摘掉"这种
        # 中间状态从构造上不存在 —— `_dispatch` 里那些"分配完再复查、再回滚"的
        # 分支因此可以删掉，取消 pending 也退化成"排队等回合结束再摘条目"。
        #
        # 两条纪律：
        #   1. 锁序固定 ``_round_lock → _lock → SbxManager.lock``，任何持
        #      ``_lock`` 的代码不许反过来拿回合锁；
        #   2. 回合锁内**不许出现没有超时的等待**。dispatch/release 里的 native 调用
        #      都有超时（sandbox helper 30s、docker client 10s），最坏情况是"变更方
        #      多等几十秒"；一旦有人往这条路径塞裸 subprocess 或 Event.wait()，
        #      就会从"慢"变成"整个调度冻死"。
        # 纯读路径（get_queue / position / maintenance_status）不拿回合锁，所以监控
        # 和 /status 不会被派发拖延。
        self._round_lock = threading.Lock()
        # 排队顺序**就是**这里：priority=1 桶整桶先于 priority=0 桶，桶内是插入序。
        #
        # 用 dict 而不是 list/deque：需要按 (kind, identifier) 随机删（删任务、
        # 取消、acquire release），而 Python 3.7+ 的 dict 保插入序、删除是 O(1)。
        # 键是 ``(kind, identifier)``：kind 取 ``'task'`` 或 ``'acquire'``，
        # 两类共用同一套队列顺序，只在派发时分支。
        self._queues: dict[int, dict[tuple[str, str], object]] = {1: {}, 0: {}}
        self._acquire_results: dict[str, tuple[dict | None, Exception | None]] = {}
        # acquire 成功后并不是一次性请求：终端会一直占用 sandbox，直到
        # release 或 reaper 回收。这里保留活跃记录，避免 pause 只看到命令
        # 任务已经清空就误判为 quiet。
        self._running_acquires: dict[str, dict] = {}
        self._running: dict[str, dict] = {}
        self._active: set[asyncio.Task] = set()
        self._maintenance_errors: dict[str, str] = {}
        self._sequence = 0
        # 显式 pause 请求之后置位，直到进程退出（见 set_paused）。
        self._pause_in_progress = False
        self._dispatching = 0
        self._running_flag = False
        self._scheduler_thread: threading.Thread | None = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._wake: asyncio.Event | None = None
        self._db = Database.get_instance()
        # Node-wide sustained-idle policy is read once per Worker process.
        # Invalid configuration fails startup; it is never treated as disabled.
        self._idle_policy = idle_watchdog.IdlePolicy.from_env()
        self._idle_trackers: dict[str, idle_watchdog.IdleTracker] = {}
        self._idle_sample_fn = idle_watchdog.collect_utilization_sample
        self._idle_clock = time.monotonic
        self._idle_watchdog_task: asyncio.Task | None = None
        self._idle_expiry_tasks: dict[str, asyncio.Task] = {}
        # Validate scheduling window configuration at start-up; an invalid env
        # value must stop the Worker instead of killing the scheduler thread.
        self._trial_window = TrialWindow(WindowConfig.from_env())
        # Administrator cap is read once per Worker process.  Every task gets
        # its effective value persisted at submit; scheduler/executor never
        # re-read the environment for an in-flight task.
        self._node_command_timeout = configured_command_timeout()
        self._recover_orphaned()
        self._recover_sessions()

    @classmethod
    def get_instance(cls) -> 'TaskQueue':
        if cls._instance is None:
            cls._instance = cls()
        return cls._instance

    # ── 队列结构 ─────────────────────────────────────────────────────
    # 只有四个操作：入队、出队（按 id）、查找（按 id）、按顺序遍历。
    # 顺序在**入队时**就定死了，调度时只读不动。

    def _next_sequence(self) -> int:
        sequence = getattr(self, '_sequence', 0) + 1
        self._sequence = sequence
        return sequence

    def _enqueue(self, kind: str, identifier: str, value, priority: int = 0):
        """入队。``priority`` 非 0 进高优先桶（1），否则进普通桶（0）。"""
        sequence = self._next_sequence()
        if isinstance(value, dict):
            value.setdefault('_enqueue_seq', sequence)
        else:
            setattr(value, '_enqueue_seq', sequence)
        self._queues[1 if priority else 0][(kind, identifier)] = value

    def _dequeue(self, kind: str, identifier: str) -> bool:
        """按 id 出队；不在队列里返回 False。"""
        for bucket in self._queues.values():
            if bucket.pop((kind, identifier), None) is not None:
                return True
        return False

    def _lookup(self, kind: str, identifier: str):
        """按 id 取条目（不出队）；不在队列里返回 None。"""
        for priority in (1, 0):
            value = self._queues[priority].get((kind, identifier))
            if value is not None:
                return value
        return None

    def _ordered(self) -> list[tuple[tuple[str, str], object]]:
        """全部条目，按调度顺序（1 桶整桶在前，桶内插入序）。"""
        return list(self._queues[1].items()) + list(self._queues[0].items())

    def _pending_items(self, kind: str) -> list[tuple[str, object]]:
        """某一类条目，按调度顺序：``[(identifier, value), ...]``。"""
        return [
            (identifier, value)
            for (entry_kind, identifier), value in self._ordered()
            if entry_kind == kind
        ]

    def _count(self, kind: str) -> int:
        return sum(
            1 for bucket in self._queues.values()
            for entry_kind, _identifier in bucket if entry_kind == kind
        )

    def _recover_orphaned(self):
        """只将 pending task 重新入队；遗留 running task 标记失败并收尾。"""
        recovered = []
        for task in self._db.get_queue_tasks():
            if task['status'] == 'running':
                logger.warning('恢复: 标记孤儿任务 %s 为 failed', task['task_id'])
                self._db.update_task_result(
                    task['task_id'], 'failed', -1, '', '',
                    error='Worker 可能在执行过程中重启',
                )
                # The worker may have died while the command process was
                # still inside its sandbox.  Marking the DB row failed alone
                # would leave a populated cgroup that the normal empty-only
                # reaper can never collect.  Task sandboxes are disposable
                # after an orphaned execution, so terminate and destroy them
                # during recovery; a failure remains visible to maintenance.
                sandbox_name = task_shape.sandbox_name(task)
                try:
                    if not SbxManager.get_instance().destroy_sandbox(sandbox_name):
                        self._maintenance_errors[sandbox_name] = (
                            '孤儿任务 sandbox 清理失败，将在后续维护中重试'
                        )
                except Exception as exc:
                    self._maintenance_errors[sandbox_name] = (
                        f'孤儿任务 sandbox 清理异常: {exc}'
                    )
                    logger.exception('恢复时清理孤儿 sandbox 失败: %s', sandbox_name)
                continue
            try:
                require_non_root_task_user(
                    task.get('user_id') or '', require_exists=False,
                )
            except RootTaskUserError as exc:
                # Never revive a queued root task.  Keep the historical row,
                # terminal fail it, and do not create execution-start/deadline
                # metadata as if it had been scheduled.
                logger.warning('恢复: 拒绝 root 普通任务 %s: %s',
                               task['task_id'], exc)
                self._db.update_task_result(
                    task['task_id'], 'failed', -1, '', '',
                    error=str(exc),
                )
                continue
            # Legacy/migrated queued rows have no timeout metadata version.
            # Apply the current administrator cap once and persist the result;
            # rows written by this version already have a fixed effective value
            # and are never refreshed.  Running rows were failed above and are
            # deliberately not re-timed.
            if int(task.get('timeout_metadata_version') or 0) < 1:
                requested = task.get('timeout_seconds')
                effective = effective_task_timeout(
                    requested, getattr(self, '_node_command_timeout', None),
                )
                try:
                    self._db.update_task_timeout_metadata(
                        task['task_id'], requested, effective, version=1,
                    )
                except Exception:
                    logger.exception(
                        '恢复: 保存任务 %s 的生效超时失败，将使用内存值',
                        task['task_id'],
                    )
                task['timeout_seconds'] = requested
                task['effective_timeout_seconds'] = effective
                task['timeout_metadata_version'] = 1
            task['target'] = task.get('target_spec') or {'type': TARGET_HOST}
            task['devices'] = []
            recovered.append(task)
        # 队列顺序是「优先级 DESC → FIFO」，而 DB 的返回顺序不保证；重启恢复是
        # 唯一不走 submit() 的入队路径，所以在这里自己排一遍。
        for task in sorted(recovered, key=task_shape.sort_key):
            self._enqueue('task', task['task_id'], task, task.get('priority', 0))

    def _recover_sessions(self):
        """启动时修一次 acquire 会话账本，并按仍活着的沙盒重建运行中的记账。

        只"修表"、不做恢复：排队中的请求本就是内存态（重启即消失），标成
        ``interrupted`` 只是让账本自洽，不重建请求、不重跑校验。而
        ``state='active'`` 且沙盒**还在**的会话是真活着的 —— 把它装回
        ``_running_acquires``，顺手补掉"重启后运行中的 acquire 记账为空"这个缺口
        （否则 release / pause 的 quiet 判断都看不到它）。
        """
        try:
            closed = self._db.close_interrupted_sessions()
            if closed:
                logger.warning('恢复: 收尾 %s 条没有终态的 acquire 会话', closed)
            for session in self._db.list_active_sessions():
                if session.get('state') != SESSION_ACTIVE:
                    continue
                name = session.get('sandbox_name')
                if not name or self._db.get_sandbox(name) is None:
                    continue
                self._running_acquires[name] = {
                    'request_id': session['request_id'],
                    'owner': session['owner'],
                    'pid': session['pid'],
                    'sandbox_name': name,
                    'devices': list(session.get('devices') or []),
                    'created_at': session.get('requested_at') or 0.0,
                    'acquired_at': session.get('acquired_at') or 0.0,
                    'priority': session.get('priority', 0) or 0,
                }
        except sqlite3.Error:
            logger.exception('恢复: 会话账本对账失败，跳过（不影响本次启动）')

    def submit(self, user_id: str, command: str, cpu: int = 0,
               mem: str = '0', device_num: int = 0,
               device_ids: list | None = None, target: dict | None = None,
               est_time: int = 0, priority: int = 0, *,
               command_mode: str = 'command',
               command_argv: list[str] | None = None,
               timeout_seconds: float | None = None) -> str:
        require_non_root_task_user(user_id, require_exists=False)
        requested_timeout = parse_task_timeout(timeout_seconds)
        timeout_seconds = effective_task_timeout(
            requested_timeout, getattr(self, '_node_command_timeout', None),
        )
        if SbxManager.get_instance().allocations_paused():
            raise SandboxAllocationPaused('Worker 处于暂停维护状态，暂不接受新任务')
        task_id = uuid.uuid4().hex[:12]
        task = {
            'task_id': task_id, 'user_id': user_id, 'command': command,
            'command_mode': command_mode, 'command_argv': command_argv,
            'cpu': cpu, 'mem': mem, 'device_num': device_num,
            'device_ids': list(device_ids or []),
            'target': dict(target or {'type': TARGET_HOST}),
            'est_time': est_time, 'priority': priority, 'devices': [],
            'status': 'queued', 'position': 0, 'created_at': time.time(),
            'started_at': None, 'finished_at': None, 'result': None,
            'timeout_seconds': requested_timeout,
            'effective_timeout_seconds': timeout_seconds,
            'execution_started_at': None, 'deadline_at': None,
        }
        # 入队属于"改变队列"，与调度回合互斥（见 __init__ 的回合锁注释）。
        with self._round_lock, self._lock:
            if SbxManager.get_instance().allocations_paused():
                raise SandboxAllocationPaused('Worker 处于暂停维护状态，暂不接受新任务')
            self._db.insert_task(
                task_id, user_id, command, cpu, mem, [], 0, device_num,
                device_ids or [], task['target'], est_time, priority,
                command_mode=command_mode, command_argv=command_argv,
                timeout_seconds=requested_timeout,
                effective_timeout_seconds=timeout_seconds,
            )
            self._enqueue('task', task_id, task, priority)
        self._wake_scheduler()
        logger.info('任务入队: %s user=%s priority=%s', task_id, user_id, priority)
        return task_id

    def enqueue_acquire(self, owner: str, pid: int, cpu: int, mem: str,
                        device_num: int, device_ids: list[str] | None = None,
                        device_root: str | None = None,
                        validator: Callable[[], None] | None = None,
                        priority: int = 0) -> AcquireRequest:
        """把 acquire 放入同一调度队列，返回可轮询的请求对象。"""
        if not self._running_flag:
            raise AcquireFailure('Worker 调度器尚未启动', 'scheduler_unavailable')
        if SbxManager.get_instance().allocations_paused():
            raise SandboxAllocationPaused('Worker 处于暂停维护状态，暂不创建新沙盒')
        request = AcquireRequest(
            request_id=uuid.uuid4().hex[:12], owner=owner, pid=pid,
            cpu=cpu, mem=mem, device_num=device_num,
                device_ids=list(device_ids or []), device_root=device_root,
            validator=validator,
            created_at=time.time(),
            priority=priority,
        )
        with self._round_lock, self._lock:
            if SbxManager.get_instance().allocations_paused():
                raise SandboxAllocationPaused('Worker 处于暂停维护状态，暂不创建新沙盒')
            # 先落账再入队：账写不进去就直接失败，不留"有请求没账"的状态。
            self._db.insert_session(
                request.request_id, owner, pid,
                device_num=request.device_num, device_ids=request.device_ids,
                priority=request.priority, requested_at=request.created_at,
            )
            self._enqueue(
                'acquire', request.request_id, request, request.priority,
            )
        self._wake_scheduler()
        return request

    def acquire(self, owner: str, pid: int, cpu: int, mem: str,
                device_num: int, device_ids: list[str] | None = None,
                device_root: str | None = None,
                validator: Callable[[], None] | None = None,
                priority: int = 0) -> dict:
        """同步适配入口；HTTP API 使用 ``enqueue_acquire`` 避免占满服务线程。"""
        request = self.enqueue_acquire(
            owner, pid, cpu, mem, device_num, device_ids, device_root, validator,
            priority,
        )
        return request.result.result()

    def acquire_result(self, request_id: str, consume: bool = False):
        """返回 acquire 状态：queued、completed 或 failed。"""
        with self._lock:
            request = self._lookup('acquire', request_id)
            if request is not None:
                return {
                    'status': 'queued',
                    'queue_position': self.priority_rank(request_id),
                }
            result = self._acquire_results.get(request_id)
            if result is None:
                return None
            value, error = result
            if consume:
                self._acquire_results.pop(request_id, None)
        if error is not None:
            return {
                'status': 'failed',
                'error': str(error),
                'code': getattr(error, 'code', 'sandbox_acquire_failed'),
            }
        return {'status': 'completed', 'result': value}

    async def _dispatch(self, kind: str, identifier: str):
        """派发一个条目；调用方必须持有回合锁。

        Native allocation/join and Docker visibility checks are blocking and can
        take seconds.  They are offloaded with ``asyncio.to_thread`` so another
        running task's deadline watchdog and output consumption keep running.
        The decision/queue mutations remain on the loop under the existing
        locks; no new lock is introduced.
        """
        sbx = SbxManager.get_instance()
        if kind == 'acquire':
            with self._lock:
                request = self._lookup('acquire', identifier)
            if request is None:
                return
            allocated = None
            try:
                if request.validator:
                    await asyncio.to_thread(request.validator)
                self._db.update_session_state(identifier, SESSION_ALLOCATING)
                allocated = await asyncio.to_thread(
                    resources.allocate,
                    request.owner, str(request.pid), request.cpu, request.mem,
                    request.device_num, request.device_ids or None,
                )
                if allocated is None:
                    # 预判过了、分配时又拿不到（探测到分配之间的窗口）：这一轮
                    # 跳过它，下一轮重扫。**不打退避** —— 队列里的条目原样留着。
                    self._db.update_session_state(identifier, SESSION_QUEUED)
                    return
                if request.device_root:
                    visible = set(await asyncio.to_thread(
                        devices.discover_nodes, request.device_root,
                    ))
                    missing = sorted(set(allocated['devices']) - visible)
                    if missing:
                        raise AcquireFailure(
                            f'目标容器没有挂载沙盒设备节点: {missing}',
                            'docker_devices_not_visible',
                        )
                # join 是 native 调用（慢），放在 `_lock` 外面；与 pause 的互斥由
                # 回合锁负责（pause 也要拿回合锁才能改队列）。
                joined = await asyncio.to_thread(
                    sbx.join_sandbox,
                    allocated['sandbox_name'], request.pid, True,
                )
                if not joined:
                    raise AcquireFailure('加入沙盒失败', 'sandbox_join_failed')
                with self._lock:
                    self._dequeue('acquire', identifier)
                    acquired_at = time.time()
                    self._running_acquires[allocated['sandbox_name']] = {
                        'request_id': identifier,
                        'owner': request.owner,
                        'pid': request.pid,
                        'sandbox_name': allocated['sandbox_name'],
                        'devices': list(allocated.get('devices') or []),
                        'created_at': request.created_at,
                        'acquired_at': acquired_at,
                        'priority': request.priority,
                        'dispatch_seq': self._next_sequence(),
                    }
                    self._acquire_results[identifier] = (allocated, None)
                self._db.update_session_state(
                    identifier, SESSION_ACTIVE,
                    sandbox_name=allocated['sandbox_name'],
                    devices=allocated.get('devices') or [],
                    acquired_at=acquired_at,
                )
                request.result.set_result(allocated)
            except Exception as exc:
                if isinstance(exc, SandboxAllocationPaused):
                    return
                if allocated is not None:
                    try:
                        await asyncio.to_thread(
                            sbx.destroy_sandbox, allocated['sandbox_name'],
                        )
                    except Exception:
                        logger.exception('acquire 失败后的 sandbox 回收失败')
                with self._lock:
                    self._dequeue('acquire', identifier)
                    self._acquire_results[identifier] = (None, exc)
                self._db.update_session_state(
                    identifier, SESSION_FAILED,
                    code=getattr(exc, 'code', 'sandbox_acquire_failed'),
                    finished_at=time.time(),
                )
                if not request.result.done():
                    request.result.set_exception(exc)
            return

        with self._lock:
            task = self._lookup('task', identifier)
        if task is None:
            return
        allocated = None
        try:
            allocated = await asyncio.to_thread(
                resources.allocate,
                task['user_id'], task['task_id'], task.get('cpu', 0),
                task.get('mem', '0'), task.get('device_num', 0),
                task.get('device_ids') or None,
            )
            if allocated is None:
                # 同 acquire：预判过了又拿不到 → 这轮跳过，下轮重扫，不打退避。
                return
            with self._lock:
                task['status'] = 'running'
                task['started_at'] = time.time()
                task['devices'] = allocated['devices']
                task['_dispatch_seq'] = self._next_sequence()
                task['_executor'] = self._build_executor(
                    task, allocated['sandbox_name'],
                )
                self._dequeue('task', identifier)
                self._running[identifier] = task
            self._db.update_task_status(
                identifier, 'running', started_at=task['started_at'],
                devices=task['devices'],
            )
            execution = asyncio.create_task(self._execute_one(task))
            self._active.add(execution)
            execution.add_done_callback(self._execution_done)
        except Exception as exc:
            if isinstance(exc, SandboxAllocationPaused):
                return
            logger.exception('任务 %s 启动失败', identifier)
            try:
                sandbox_name = (allocated['sandbox_name'] if allocated
                                else task_shape.sandbox_name(task))
                await asyncio.to_thread(sbx.destroy_sandbox, sandbox_name)
            except Exception:
                logger.exception('任务 %s 启动失败后的 sandbox 回收失败', identifier)
            self._finish_start_failure(task, exc)

    def _execution_done(self, execution: asyncio.Task):
        self._active.discard(execution)
        try:
            execution.result()
        except Exception:
            logger.exception('异步任务执行协程异常')

    def _mark_execution_started(self, task: dict):
        """Persist the actual workload start; enforcement uses monotonic time."""
        timeout_seconds = task.get('effective_timeout_seconds')
        monotonic_start = time.monotonic()
        wall_start = time.time()
        deadline = deadline_from_start(wall_start, timeout_seconds)
        with self._lock:
            task['_execution_started_mono'] = monotonic_start
            task['_execution_started_at'] = wall_start
            task['deadline_at'] = deadline
            self._idle_track_started_locked(task, monotonic_start)
        try:
            self._db.update_task_execution_start(
                task['task_id'], wall_start, deadline,
            )
        except Exception as exc:
            logger.exception('保存任务 %s 执行开始时间失败', task['task_id'])
            with self._lock:
                self._maintenance_errors[task['task_id']] = (
                    f'保存任务执行开始时间失败: {exc}'
                )
        return monotonic_start

    # ── 持续空闲回收（节点策略，只存在于内存） ─────────────────────

    @staticmethod
    def _idle_task_generation(task: dict) -> tuple:
        return (
            task.get('_execution_started_mono'),
            task.get('_dispatch_seq'),
            task_shape.sandbox_name(task),
            tuple(str(item) for item in (task.get('devices') or [])),
        )

    @staticmethod
    def _idle_eligible_task(task: dict) -> bool:
        return bool(
            task
            and task.get('status', 'running') == 'running'
            and task.get('_execution_started_mono') is not None
            and task.get('_executor') is not None
            and task.get('devices')
            and not task.get('_canceled')
            and not task.get('_stop_reason')
            and not task.get('_executor_finished')
        )

    def _idle_track_started_locked(self, task: dict,
                                   started_mono: float) -> None:
        policy = getattr(self, '_idle_policy', None)
        if policy is None or not policy.enabled:
            return
        devices = tuple(str(item) for item in (task.get('devices') or []))
        if not devices:
            return
        task_id = task.get('task_id')
        if not task_id:
            return
        trackers = getattr(self, '_idle_trackers', None)
        if trackers is None:
            trackers = {}
            self._idle_trackers = trackers
        trackers[task_id] = idle_watchdog.IdleTracker(
            task_id=task_id,
            execution_started_mono=float(started_mono),
            dispatch_seq=task.get('_dispatch_seq'),
            sandbox_name=task_shape.sandbox_name(task),
            devices=devices,
        )

    def _idle_drop_tracker(self, task_id: str) -> None:
        trackers = getattr(self, '_idle_trackers', None)
        if trackers is not None:
            trackers.pop(task_id, None)

    def idle_status(self, task_id: str) -> dict | None:
        """Read-only volatile idle countdown for one running task."""
        policy = getattr(self, '_idle_policy', None)
        trackers = getattr(self, '_idle_trackers', None)
        if policy is None or not policy.enabled or not trackers:
            return None
        with self._lock:
            tracker = trackers.get(task_id)
            if tracker is None:
                return None
            now = getattr(self, '_idle_clock', time.monotonic)()
            return tracker.public(policy, now)

    def idle_policy_status(self) -> dict:
        policy = getattr(self, '_idle_policy', None)
        if policy is None:
            return {'enabled': False, 'reason': 'not_initialized'}
        return policy.status()

    async def _start_idle_watchdog(self) -> None:
        policy = getattr(self, '_idle_policy', None)
        if policy is None or not policy.enabled:
            return
        current = getattr(self, '_idle_watchdog_task', None)
        if current is not None and not current.done():
            return
        self._idle_watchdog_task = asyncio.create_task(
            self._idle_watchdog_loop(), name='task-idle-watchdog',
        )

    async def _stop_idle_watchdog(self) -> None:
        current = getattr(self, '_idle_watchdog_task', None)
        if current is not None:
            self._idle_watchdog_task = None
            current.cancel()
            await asyncio.gather(current, return_exceptions=True)
        await self._wait_idle_expiry_actions()

    async def _wait_idle_expiry_actions(self) -> None:
        tasks = list(getattr(self, '_idle_expiry_tasks', {}).values())
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _await_idle_expiry_action(self, task_id: str) -> None:
        """Let an in-flight idle hard-kill publish its outcome before settle.

        This is called outside queue locks by the task's own finalizer.  The
        action never waits for the finalizer, so there is no cyclic wait; the
        sampler remains independent because only this task's finalizer joins.
        """
        action = getattr(self, '_idle_expiry_tasks', {}).get(task_id)
        if action is None or action is asyncio.current_task():
            return
        await asyncio.gather(action, return_exceptions=True)

    async def _idle_watchdog_loop(self) -> None:
        policy = getattr(self, '_idle_policy', None)
        if policy is None or not policy.enabled:
            return
        interval = policy.sample_interval_seconds
        logger.info(
            '任务空闲看门狗已启动: timeout=%ss warmup=%ss interval=%ss '
            'warning=%ss util<=%s%%',
            policy.timeout_seconds, policy.warmup_seconds, interval,
            policy.warning_seconds, policy.utilization_threshold_percent,
        )
        while True:
            await asyncio.sleep(interval)
            try:
                await self._run_idle_watchdog_once()
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.exception('任务空闲看门狗采样失败，等待下一轮')

    def _idle_snapshot_tasks(self) -> list[dict]:
        with self._lock:
            refs = []
            current_ids = set()
            for task_id, task in list(self._running.items()):
                if not self._idle_eligible_task(task):
                    # Keep a claimed terminating tracker visible until the
                    # executor settles or terminal cleanup bookkeeping removes
                    # it; do not hide the quarantine from API/status.
                    if (task_id in getattr(self, '_idle_trackers', {})
                            and task.get('_stop_reason') == 'idle_timeout'):
                        current_ids.add(task_id)
                    else:
                        self._idle_drop_tracker(task_id)
                    continue
                current_ids.add(task_id)
                refs.append({
                    'task_id': task_id,
                    'task': task,
                    'generation': self._idle_task_generation(task),
                })
            trackers = getattr(self, '_idle_trackers', {})
            for task_id in list(trackers):
                if task_id not in current_ids:
                    trackers.pop(task_id, None)
        return refs

    def _invalidate_idle_refs(self, refs: list[dict], reason: str) -> None:
        """Invalidate still-matching eligible trackers after a failed cycle.

        Terminating tasks are intentionally excluded: their hard-kill/cleanup
        action is already authoritative and keeps its own visible outcome.
        """
        with self._lock:
            trackers = getattr(self, '_idle_trackers', {})
            for ref in refs:
                task_id = ref['task_id']
                task = self._running.get(task_id)
                if task is not ref['task']:
                    continue
                if task.get('_stop_reason') == 'idle_timeout':
                    continue
                if not self._idle_eligible_task(task):
                    continue
                tracker = trackers.get(task_id)
                if tracker is not None and tracker.matches(
                        execution_started_mono=task['_execution_started_mono'],
                        dispatch_seq=task.get('_dispatch_seq'),
                        sandbox_name=task_shape.sandbox_name(task),
                        devices=tuple(
                            str(item) for item in (task.get('devices') or []))):
                    tracker.invalidate(reason)

    def _idle_log(self, task_id: str, message: str) -> None:
        try:
            logs.TaskLog(logs.log_path(task_id)).write(message)
        except Exception:
            logger.exception('写入任务 %s 的空闲回收日志失败', task_id)

    async def _run_idle_watchdog_once(self) -> dict | None:
        """One fresh vendor batch for all eligible tasks.

        No queue lock is held while the vendor script runs.  The same sample is
        then evaluated per task under the normal queue lock only for in-memory
        bookkeeping.  Warning/expiry/cleanup actions run after that lock is
        released.
        """
        policy = getattr(self, '_idle_policy', None)
        if policy is None or not policy.enabled:
            return None
        refs = self._idle_snapshot_tasks()
        if not refs:
            return None

        sample_fn = getattr(
            self, '_idle_sample_fn',
            idle_watchdog.collect_utilization_sample,
        )
        try:
            sample = await asyncio.to_thread(sample_fn)
        except Exception:
            logger.exception(
                '任务空闲采样失败，清空所有合格任务的累计空闲/警告')
            self._invalidate_idle_refs(refs, 'sampling_error')
            return {
                'sampled': False, 'processed': 0,
                'warnings': [], 'expired': [], 'error': 'sampling_error',
            }
        clock = getattr(self, '_idle_clock', time.monotonic)
        now = clock()

        warnings: list[tuple[str, dict]] = []
        expired: list[tuple[str, tuple, dict]] = []
        try:
            with self._lock:
                trackers = getattr(self, '_idle_trackers', None)
                if trackers is None:
                    trackers = {}
                    self._idle_trackers = trackers
                for ref in refs:
                    task_id = ref['task_id']
                    task = self._running.get(task_id)
                    if (task is not ref['task']
                            or not self._idle_eligible_task(task)
                            or self._idle_task_generation(task) != ref['generation']
                            or self._idle_hard_deadline_passed(task, now)):
                        trackers.pop(task_id, None)
                        continue
                    devices = tuple(
                        str(item) for item in (task.get('devices') or []))
                    tracker = trackers.get(task_id)
                    if tracker is None or not tracker.matches(
                            execution_started_mono=task['_execution_started_mono'],
                            dispatch_seq=task.get('_dispatch_seq'),
                            sandbox_name=task_shape.sandbox_name(task),
                            devices=devices):
                        tracker = idle_watchdog.IdleTracker(
                            task_id=task_id,
                            execution_started_mono=float(
                                task['_execution_started_mono']),
                            dispatch_seq=task.get('_dispatch_seq'),
                            sandbox_name=task_shape.sandbox_name(task),
                            devices=devices,
                        )
                        trackers[task_id] = tracker
                    decision = tracker.observe(
                        now=now, sample=sample, policy=policy,
                    )
                    if decision.warning_started:
                        warnings.append((task_id, tracker.public(policy, now)))
                    if decision.expired:
                        expired.append((
                            task_id, ref['generation'],
                            tracker.public(policy, now),
                        ))
        except Exception:
            # A partial evaluation must not leave some trackers advanced and
            # others not.  No warning/expiry decided in this cycle is acted on.
            logger.exception(
                '任务空闲状态评估异常，清空本轮所有累计空闲/警告')
            self._invalidate_idle_refs(refs, 'evaluation_error')
            return {
                'sampled': True, 'processed': 0,
                'warnings': [], 'expired': [], 'error': 'evaluation_error',
            }

        for task_id, status in warnings:
            self._idle_log(
                task_id,
                '\n[neu-box] 检测到分配的加速卡持续低利用率（'
                f'<= {status["utilization_threshold_percent"]:g}%），'
                f'任务已空闲 {status["observed_idle_seconds"]:.0f} 秒，'
                f'约 {status["remaining_seconds"]:.0f} 秒后将由节点策略终止 '
                '(idle_timeout)。低利用率是回收策略判据，不代表进程已死亡；'
                '如有数据等待请及时保存。\n',
            )

        for task_id, generation, status in expired:
            if self._claim_idle_expiry(task_id, generation):
                # Do not await slow Docker/native cleanup here: one D-state
                # task must not stop the next sample interval for everyone
                # else.  Bounded actions are deduplicated per task.
                self._schedule_idle_expiry(task_id)
                self._idle_log(
                    task_id,
                    '\n[neu-box] 分配的加速卡持续空闲达到节点上限 '
                    f'{status["timeout_seconds"]:.0f} 秒，按策略终止任务 '
                    '(idle_timeout)。\n',
                )

        return {
            'sampled': True,
            'processed': len(refs),
            'warnings': [task_id for task_id, _status in warnings],
            'expired': [task_id for task_id, _gen, _status in expired],
        }

    @staticmethod
    def _idle_hard_deadline_passed(task: dict, now: float) -> bool:
        timeout = task.get('effective_timeout_seconds')
        started = task.get('_execution_started_mono')
        if timeout is None or started is None:
            return False
        try:
            return now >= float(started) + float(timeout)
        except (TypeError, ValueError):
            return False

    def _claim_idle_expiry(self, task_id: str, generation: tuple) -> bool:
        """Atomically claim an idle stop under ``_lock`` only.

        ``_round_lock`` is deliberately not taken: the scheduler holds it across
        await points, so a synchronous acquire from this event-loop coroutine
        could deadlock the whole scheduler.  A later manual cancel, completion
        or hard timeout cannot overwrite an already claimed reason.
        """
        now = getattr(self, '_idle_clock', time.monotonic)()
        with self._lock:
            task = self._running.get(task_id)
            if (task is None or not self._idle_eligible_task(task)
                    or self._idle_task_generation(task) != generation
                    or task.get('_stop_reason') or task.get('_canceled')
                    or self._idle_hard_deadline_passed(task, now)):
                return False
            policy = getattr(self, '_idle_policy', None)
            tracker = getattr(self, '_idle_trackers', {}).get(task_id)
            if policy is None or tracker is None:
                return False
            if tracker.idle_since_mono is None:
                return False
            # Re-read the real clock at the kill boundary.  Expiry decided on a
            # sample that is now stale must not be acted on.
            if now - tracker.idle_since_mono < policy.timeout_seconds:
                return False
            if (tracker.last_sample_mono is None
                    or now - tracker.last_sample_mono
                    > policy.max_observation_gap_seconds):
                return False
            if task.get('_executor') is None:
                return False
            task['_stop_reason'] = 'idle_timeout'
            task['_idle_expired'] = True
            tracker.phase = idle_watchdog.PHASE_TERMINATING
            tracker.last_reason = 'idle_timeout'
        return True

    def _schedule_idle_expiry(self, task_id: str) -> asyncio.Task:
        tasks = getattr(self, '_idle_expiry_tasks', None)
        if tasks is None:
            tasks = {}
            self._idle_expiry_tasks = tasks
        existing = tasks.get(task_id)
        if existing is not None and not existing.done():
            return existing
        action = asyncio.create_task(
            self._run_idle_expiry_action(task_id),
            name=f'idle-expiry-{task_id}',
        )
        tasks[task_id] = action

        def _done(done: asyncio.Task, task_id=task_id):
            if tasks.get(task_id) is done:
                tasks.pop(task_id, None)
            if not done.cancelled():
                try:
                    done.result()
                except Exception:
                    logger.exception('任务 %s 空闲终止动作异常', task_id)

        action.add_done_callback(_done)
        return action

    async def _run_idle_expiry_action(self, task_id: str) -> None:
        with self._lock:
            task = self._running.get(task_id)
            if (task is None
                    or task.get('_stop_reason') != 'idle_timeout'
                    or task.get('_canceled')):
                return
            executor = task.get('_executor')
            sandbox_name = task_shape.sandbox_name(task)
        if executor is None:
            return

        # Executor-specific stop is only a notification/event.  It must never
        # raw-signal a PID: the authoritative scoped kill below uses the
        # sandbox cgroup.kill/pidfd path plus verified registered containers.
        stop_for_idle = getattr(executor, 'stop_for_idle', None)
        if stop_for_idle is not None:
            try:
                await asyncio.to_thread(stop_for_idle)
            except Exception:
                logger.exception('任务 %s 空闲终止通知执行器失败', task_id)

        hard_kill_ok = False
        try:
            hard_kill_ok = await asyncio.to_thread(
                SbxManager.get_instance().hard_kill_sandbox, sandbox_name,
            )
        except Exception:
            logger.exception(
                '任务 %s 空闲终止的沙盒硬杀异常，保留分配等待清理重试',
                task_id,
            )
        if not hard_kill_ok:
            with self._lock:
                current = self._running.get(task_id)
                if current is not None:
                    current['_idle_hard_kill_failed'] = True
                errors = getattr(self, '_maintenance_errors', None)
                if errors is not None:
                    errors[task_id] = 'idle_hard_kill_failed'
            self._idle_log(
                task_id,
                '\n[neu-box] 空闲终止未能确认任务 scope 已清空；设备分配保留，'
                '等待现有清理/收尸路径重试 (idle_timeout;hard_kill_failed)。\n',
            )

    async def _expire_idle_task(self, task_id: str,
                                generation: tuple) -> bool:
        """Claim an idle stop and await its bounded cleanup action.

        The background watcher uses :meth:`_claim_idle_expiry` plus
        :meth:`_schedule_idle_expiry` so slow cleanup cannot delay the next
        sample.  This direct form is kept for focused callers/tests.
        """
        if not self._claim_idle_expiry(task_id, generation):
            return False
        await self._run_idle_expiry_action(task_id)
        return True

    def _build_executor(self, task: dict, sandbox_name: str):
        on_started = lambda: self._mark_execution_started(task)
        if task.get('target', {}).get('type', TARGET_HOST) == TARGET_HOST:
            return HostCommandExecutor(
                task=task, sandbox_name=sandbox_name, on_started=on_started,
            )
        return DockerCommandExecutor(
            task=task, sandbox_name=sandbox_name,
            devices=task.get('devices', []),
            log_path=logs.log_path(task['task_id']),
            on_started=on_started,
        )

    async def _execute_one(self, task: dict):
        task_id = task['task_id']
        sandbox_name = task_shape.sandbox_name(task)
        try:
            executor = task['_executor']
            # 两个后端形状一样（execution/process.py 的 CommandBackend）：
            # host 本来就跑在事件循环里，docker 自己把阻塞调用包进线程。
            result = await executor.run(task.get('effective_timeout_seconds'))
        except Exception as exc:
            logger.exception('任务 %s 异常', task_id)
            result = {
                'returncode': -1, 'timed_out': False,
                'error': f'执行器异常: {exc}',
            }
        # From this point the executor has returned.  A later idle sample must
        # not overwrite this already-finished execution with a new stop reason.
        with self._lock:
            task['_executor_finished'] = True

        # A stop-notified executor can return before the background idle
        # action's authoritative hard kill finishes.  Join that one action now
        # (outside locks) so its hard_kill_failed/maintenance outcome is part of
        # the terminal result and cannot race a later duplicate cleanup.
        if task.get('_stop_reason') == 'idle_timeout':
            await self._await_idle_expiry_action(task_id)

        try:
            cleanup_ok = await asyncio.to_thread(
                SbxManager.get_instance().destroy_sandbox, sandbox_name,
            )
        except Exception as exc:
            cleanup_ok = False
            logger.exception('任务 %s 清理 sandbox 失败', task_id)
        stop_reason = task.get('_stop_reason')
        if stop_reason is None and task.get('_canceled'):
            stop_reason = 'cancelled'
        if stop_reason == 'cancelled':
            result = {**(result or {}), 'timed_out': False,
                      'error': '用户手动取消'}
        elif stop_reason == 'idle_timeout':
            # Idle reclamation has its own terminal reason but keeps the same
            # hard-timeout-like metadata shape (124/timed_out=true).
            previous_error = (result or {}).get('error')
            error = 'idle_timeout'
            if (task.get('_idle_hard_kill_failed')
                    or (previous_error
                        and 'hard_kill_failed' in str(previous_error))):
                error += ';hard_kill_failed'
            result = {
                **(result or {}), 'returncode': 124, 'timed_out': True,
                'error': error,
            }
        if stop_reason == 'idle_timeout' and cleanup_ok:
            # destroy_sandbox returning True is the authoritative confirmation
            # that this task generation's cgroup/containers/rows are gone.  A
            # prior hard-kill request failure was a false negative (already
            # stopped container/cgroup race); do not leave a sticky error or
            # clear it without this confirmation.
            with self._lock:
                if self._running.get(task_id) is task:
                    task['_idle_hard_kill_failed'] = False
                    errors = getattr(self, '_maintenance_errors', None)
                    if errors is not None:
                        errors.pop(task_id, None)
                    previous_error = (result or {}).get('error')
                    if previous_error and 'hard_kill_failed' in str(previous_error):
                        result = {
                            **(result or {}),
                            'error': 'idle_timeout',
                        }
        if not cleanup_ok:
            previous_error = (result or {}).get('error')
            cleanup_error = 'sandbox_cleanup_failed'
            result = {
                **(result or {}),
                'error': (f'{previous_error}; {cleanup_error}'
                          if previous_error else cleanup_error),
            }
        if stop_reason == 'cancelled':
            # 取消是独立终态：以前混在 failed 里靠 error 文案区分，统一队列视图
            # 里有 acquire 的 cancelled，任务这边也用同一个词。
            status = 'cancelled'
        else:
            status = ('completed' if result.get('returncode') == 0
                      and not result.get('timed_out')
                      and not result.get('error') else 'failed')
        finished_at = time.time()
        try:
            self._db.update_task_result(
                task_id, status, result.get('returncode', -1), '', '',
                result.get('timed_out', False), result.get('error'), finished_at,
            )
            self._db.cleanup_old_tasks(keep=MAX_COMPLETED_TASKS)
            self._db.cleanup_old_sessions(keep=MAX_COMPLETED_TASKS)
        except Exception as exc:
            with self._lock:
                self._maintenance_errors[task_id] = f'保存任务结果失败: {exc}'
            logger.exception('保存任务 %s 结果失败', task_id)
        with self._lock:
            task.update(result=result, status=status, finished_at=finished_at)
            self._running.pop(task_id, None)
            self._idle_drop_tracker(task_id)
        logger.info('执行完成: %s status=%s', task_id, status)

    def _finish_start_failure(self, task: dict, exc: Exception):
        if not task:
            return
        task_id = task['task_id']
        error = ('用户手动取消' if task.get('_canceled')
                 else 'sandbox 或执行器启动失败: ' + str(exc))
        try:
            self._db.update_task_result(
                task_id, 'cancelled' if task.get('_canceled') else 'failed',
                -1, '', '', error=error,
            )
        except Exception as db_exc:
            with self._lock:
                self._maintenance_errors[task_id] = f'保存任务结果失败: {db_exc}'
        with self._lock:
            self._dequeue('task', task_id)
            self._running.pop(task_id, None)
            self._idle_drop_tracker(task_id)

    def delete_tasks(self, task_ids: list[str]) -> int:
        """删除或取消任务（`DELETE /tasks` 的兼容入口）。

        queued / running → 走 :meth:`cancel`（**留痕**：记录保留、终态 ``cancelled``，
        日志保留），跟取消 acquire 会话同一套语义；
        终态（completed/failed/cancelled）→ 仍然真的删记录 + 删日志。
        """
        count = 0
        for task_id in task_ids:
            outcome = self.cancel(entries.KIND_TASK, task_id)
            if outcome['status'] == 'terminal':
                self.delete_task_record(task_id)
            count += 1
        self._wake_scheduler()
        return count

    def delete_task_record(self, task_id: str) -> None:
        """删掉任务记录与日志（终态任务用；排队中/运行中请用 :meth:`cancel`）。"""
        self._db.delete_task(task_id)
        self._remove_log(task_id)

    def cancel(self, kind: str, identifier: str, *,
               host_pid: int | None = None) -> dict:
        """统一取消入口：命令任务和 acquire 会话共用一套"判定 + 动作"。

        返回 ``{'status': ...}``，可能的取值：

          * ``'cancelled'``  —— 排队中的条目被摘出队列（任务留痕为 cancelled，
            会话写 cancelled），不会再有执行体跑起来；
          * ``'cancelling'`` —— 正在运行的任务已发取消信号，终态由执行体落成
            ``cancelled``；
          * ``'released'``   —— 已经拿到卡的 acquire 会话被就地释放（等于 release
            的语义：归还借出的进程、收掉长出来的进程与容器、还卡）；
          * ``'terminal'``   —— 任务已经是终态（调用方决定是否删除记录）；
          * ``'unknown'``    —— 这个 id 既不在队列里、也不在运行中。

        整段在回合锁里跑完（判定与改账在同一临界区），所以不存在"既不在队列、
        也不在 running"的中间态；重复调用天然幂等。

        ``host_pid`` 只有 acquire 用得上：释放时先把调用方自己搬出沙盒 cgroup，
        否则 ``cgroup.kill`` 会把发起释放的那个进程一起带走。
        """
        if kind not in entries.KINDS:
            raise ValueError(f'未知的条目类型: {kind!r}')
        with self._round_lock:
            if kind == entries.KIND_ACQUIRE:
                return self._cancel_acquire_locked(identifier, host_pid)

            with self._lock:
                task = self._lookup('task', identifier)
                running = self._running.get(identifier)
            if task is not None:
                self._dequeue('task', identifier)
                self._db.update_task_result(
                    identifier, 'cancelled', -1, '', '',
                    error='用户手动取消（排队中）',
                )
                return {'status': 'cancelled', 'id': identifier, 'kind': kind}
            if running is not None:
                # First stop reason wins.  An idle timeout that already claimed
                # this execution must not be rewritten as a manual cancel (and
                # vice versa).
                if not running.get('_stop_reason'):
                    running['_stop_reason'] = 'cancelled'
                    running['_canceled'] = True
                try:
                    running['_executor'].cancel()
                except Exception:
                    logger.exception('取消任务 %s 失败', identifier)
                return {'status': 'cancelling', 'id': identifier, 'kind': kind}
            return {'status': 'terminal', 'id': identifier, 'kind': kind}

    def _cancel_acquire_locked(self, request_id: str,
                               host_pid: int | None = None) -> dict:
        """取消一个 acquire 会话；调用方必须持有回合锁。"""
        with self._lock:
            pending = self._lookup('acquire', request_id) is not None
            sandbox_name = None
            for name, record in self._running_acquires.items():
                if record.get('request_id') == request_id:
                    sandbox_name = name
                    break

        if pending:
            # 还在排队：直接摘出队列，不再派发。Ctrl-C 之后没人再轮询这个 id，
            # 所以不用（也不该）往 _acquire_results 里留失败结果；账本留痕即可。
            with self._lock:
                self._dequeue('acquire', request_id)
            self._db.update_session_state(
                request_id, SESSION_CANCELLED,
                code='client_cancelled', finished_at=time.time(),
            )
            return {'status': 'cancelled', 'id': request_id,
                    'kind': entries.KIND_ACQUIRE}

        if sandbox_name:
            # 已经拿到卡：在同一个调用里做释放（= release 的语义），不让调用方再补
            # 一次请求。host_pid 是发起方自报的 PID，先把它搬出沙盒 cgroup。
            if host_pid:
                try:
                    SbxManager.get_instance().evacuate_caller(
                        sandbox_name, int(host_pid))
                except Exception:
                    logger.exception(
                        "取消 acquire '%s' 时搬出调用方 %s 失败",
                        sandbox_name, host_pid,
                    )
            ok = self._release_acquire_locked(sandbox_name)
            if ok is False:
                return {'status': 'release_failed', 'id': request_id,
                        'kind': entries.KIND_ACQUIRE,
                        'sandbox_name': sandbox_name}
            return {'status': 'released', 'id': request_id,
                    'kind': entries.KIND_ACQUIRE,
                    'sandbox_name': sandbox_name}

        return {'status': 'unknown', 'id': request_id,
                'kind': entries.KIND_ACQUIRE}

    @staticmethod
    def _remove_log(task_id: str):
        logs.remove(task_id)

    def get_queue(self, kind: str | None = None,
                  state: str | None = None) -> list[dict]:
        """统一队列视图：命令任务 + acquire 会话。

        顺序：先"在跑的"（任务的 running + 会话的 active），再"排队中的"（任务的
        queued + 会话的 queued/allocating，**两类一起**按 :func:`entries.sort_key`
        编号 ``position``/``eta``），最后是最近的终态（两类各取
        ``QUEUE_RECENT_LIMIT`` 条，按收尾时间倒序合并去重）。

        每条都带 ``kind``（``task``/``acquire``）和 ``id``：master 之类的消费者只
        要按 kind 分支渲染就能同时显示两类条目 —— 以前 acquire 根本不在这个列表
        里，排队中的会话甚至没有任何列表接口。
        """
        active_tasks = self._db.get_queue_tasks()
        active_sessions = self._db.list_active_sessions()
        recent_tasks = self._db.get_recent_tasks(limit=QUEUE_RECENT_LIMIT)
        recent_sessions = self._db.list_recent_sessions(limit=QUEUE_RECENT_LIMIT)

        running = []
        for task in active_tasks:
            if task['status'] != 'running':
                continue
            item = _task_public(task)
            idle_status = self.idle_status(task['task_id'])
            if idle_status is not None:
                item['idle_watchdog'] = idle_status
            running.append((item, 'task'))
        running += [
            (session_shape.public(session), 'acquire')
            for session in active_sessions if session['state'] == SESSION_ACTIVE
        ]

        waiting = [
            (task, 'task') for task in active_tasks if task['status'] == 'queued'
        ] + [
            (session, 'acquire') for session in active_sessions
            if session['state'] != SESSION_ACTIVE
        ]
        waiting.sort(key=lambda pair: entries.sort_key(pair[0]))
        eta = 0
        queued: list[tuple[dict, str]] = []
        ranks: dict[int, int] = {}
        for position, (value, entry_kind) in enumerate(waiting, 1):
            item = dict(value)
            item['position'] = position
            priority = entries.priority(value)
            ranks[priority] = ranks.get(priority, 0) + 1
            item['queue_position'] = {
                'priority': priority, 'rank': ranks[priority],
            }
            item['eta'] = eta
            model = _task_public if entry_kind == 'task' else session_shape.public
            queued.append((model(item), entry_kind))
            eta += (value.get('est_time', 0) or 0) if entry_kind == 'task' else 0

        recent: list[tuple[dict, str]] = [
            (_task_public(task), 'task') for task in recent_tasks
        ] + [
            (session_shape.public(session), 'acquire')
            for session in recent_sessions
        ]
        recent.sort(
            key=lambda pair: pair[0].get('finished_at') or 0, reverse=True,
        )
        recent = recent[:QUEUE_RECENT_LIMIT]

        items = running + queued + recent
        if kind:
            items = [pair for pair in items if pair[1] == kind]
        if state:
            items = [
                pair for pair in items if (pair[0].get('status') or '') == state
            ]
        return [item for item, _entry_kind in items]

    def position(self, task_id: str) -> int:
        """条目在"等待中"队列里的位置 —— 两类条目一起编号。

        以前只数任务，master 看到的排队位置会和统一视图对不上；现在统一用
        :func:`entries.sort_key` 在同一条队列上编号。
        """
        with self._lock:
            waiting = [(identifier, value) for (_kind, identifier), value
                       in self._ordered()]
        waiting.sort(key=lambda pair: entries.sort_key(pair[1]))
        for position, (identifier, _value) in enumerate(waiting, 1):
            if identifier == task_id:
                return position
        return 0

    def priority_rank(self, identifier: str) -> dict | None:
        """返回队列内的两级位置；task 与 acquire 在同一优先级内混排。"""
        with self._lock:
            waiting = [(item_id, value) for (_kind, item_id), value
                       in self._ordered()]
        waiting.sort(key=lambda pair: entries.sort_key(pair[1]))
        ranks: dict[int, int] = {}
        for item_id, value in waiting:
            priority = entries.priority(value)
            ranks[priority] = ranks.get(priority, 0) + 1
            if item_id == identifier:
                return {'priority': priority, 'rank': ranks[priority]}
        return None

    def pending_count(self) -> int:
        with self._lock:
            return self._count('task') + self._count('acquire')

    def get_result(self, task_id: str) -> dict | None:
        task = self._db.get_task(task_id)
        if task is None:
            return None
        result = task_shape.public(task)
        result['result'] = {
            'returncode': task.get('returncode'),
            'timed_out': bool(task.get('timed_out')),
            'error': task.get('error'),
        }
        idle_status = self.idle_status(task_id)
        if idle_status is not None:
            result['idle_watchdog'] = idle_status
        return result

    def set_paused(self, paused: bool, maintenance_request: bool = False) -> dict:
        """暂停/恢复调度。

        ``maintenance_request`` 只在收到显式的 pause 请求时为真：那表示
        一次停机维护已经开始，这一次 pause 之后本进程不再接受 resume ——
        运维要么等 pause 走完停服，要么重启服务（重启后看到 .paused 标记
        会自己起来处于暂停态，那时 resume 才是合法的）。服务启动时按标记
        恢复暂停态不经过这里，所以不算"维护进行中"。
        """
        with self._round_lock, self._lock:
            if paused and maintenance_request:
                self._pause_in_progress = True
            SbxManager.get_instance().set_allocations_paused(paused)
            if paused:
                self._cancel_pending_acquires_locked()
        self._wake_scheduler()
        return self.maintenance_status()

    def maintenance_in_progress(self) -> bool:
        with self._lock:
            return self._pause_in_progress

    def _cancel_pending_acquires_locked(self):
        """取消尚未分配 sandbox 的 acquire。

        acquire 绑定了调用方的 PID，不能像 queued task 一样跨停机恢复。
        pause 时将它们转为可轮询的失败结果，客户端可在 setup/resume 后
        重新发起申请。调用者必须持有 ``_lock``。
        """
        pending = list(self._pending_items('acquire'))
        for request_id, request in pending:
            error = AcquireFailure(
                'Worker 进入暂停维护，acquire 请求已取消',
                'worker_paused',
            )
            self._dequeue('acquire', request_id)
            self._acquire_results[request_id] = (None, error)
            self._db.update_session_state(
                request_id, SESSION_CANCELLED,
                code='worker_paused', finished_at=time.time(),
            )
            if not request.result.done():
                request.result.set_exception(error)
        if pending:
            self._db.cleanup_old_sessions(keep=MAX_COMPLETED_TASKS)

    def _reconcile_running_acquires(self):
        """移除已被 sandbox reaper 清理的 acquire 记录，并把账本收尾。

        沙盒不在 `sandboxes` 里说明它已经被收尸回收（终端退出、或者停机维护），
        这种会话不该一直挂在 active 上。
        """
        with self._lock:
            stale = [
                name for name in self._running_acquires
                if self._db.get_sandbox(name) is None
            ]
            for name in stale:
                record = self._running_acquires.pop(name, None)
                request_id = (record or {}).get('request_id')
                if request_id:
                    self._db.update_session_state(
                        request_id, SESSION_RELEASED,
                        code='reaped', finished_at=time.time(),
                    )

    def has_running_acquire(self, sandbox_name: str) -> bool:
        self._reconcile_running_acquires()
        with self._lock:
            return sandbox_name in self._running_acquires

    def release_acquire(self, sandbox_name: str):
        """释放由 acquire 持有的 sandbox，并在成功后结束 running 状态。

        归还借来的终端、收掉沙盒里长出来的进程和挂靠的容器，全部在
        ``SbxManager.destroy_sandbox`` 内部按顺序完成 —— 调用方只需要报
        沙盒名。返回 ``None`` 表示该 sandbox 不是活跃 acquire，
        ``True``/``False`` 表示已知 acquire 的销毁结果。
        """
        # 释放也是"改变队列"（要摘 _running_acquires），而且它和取消 pending 是
        # 同一类操作，统一拿回合锁：判定与摘记录在同一个临界区里，不存在"既不在
        # 队列、也不在 running"的中间态。
        with self._round_lock:
            return self._release_acquire_locked(sandbox_name)

    def _release_acquire_locked(self, sandbox_name: str):
        """:meth:`release_acquire` 的锁内实现；调用方必须持有回合锁。"""
        self._reconcile_running_acquires()
        with self._lock:
            record = self._running_acquires.get(sandbox_name)
        if record is None:
            return None

        ok = SbxManager.get_instance().destroy_sandbox(sandbox_name)
        if ok:
            with self._lock:
                self._running_acquires.pop(sandbox_name, None)
            self._db.update_session_state(
                record['request_id'], SESSION_RELEASED,
                code='released', finished_at=time.time(),
            )
            self._db.cleanup_old_sessions(keep=MAX_COMPLETED_TASKS)
        return bool(ok)

    def maintenance_status(self) -> dict:
        self._reconcile_running_acquires()
        with self._lock:
            pending = self._count('task')
            pending_acquires = self._count('acquire')
            running = len(self._running)
            running_acquires = len(self._running_acquires)
            dispatching = self._dispatching
            errors = dict(self._maintenance_errors)
            pause_in_progress = self._pause_in_progress
        allocation = SbxManager.get_instance().allocation_status()
        try:
            lifecycle = SbxManager.get_instance().lifecycle_status()
        except (OSError, sqlite3.Error, RuntimeError) as exc:
            lifecycle = None
            errors['lifecycle'] = str(exc)
        return {
            'pending_tasks': pending,
            'pending_acquires': pending_acquires,
            'running_tasks': running,
            'running_acquires': running_acquires,
            'running_total': running + running_acquires,
            # 兼容维护脚本使用的聚合字段；running_tasks 仍只表示命令任务。
            'running': running + running_acquires,
            'dispatching': dispatching,
            'maintenance_errors': errors,
            'pause_in_progress': pause_in_progress,
            'paused': allocation['paused'],
            'allocations_in_flight': allocation['in_flight'],
            'sandbox_lifecycle': lifecycle,
            'idle_watchdog': self.idle_policy_status(),
            'quiet': (
                allocation['paused'] and allocation['in_flight'] == 0
                and running == 0 and running_acquires == 0
                and dispatching == 0
                and not errors and lifecycle is not None
                and not lifecycle['residuals']
            ),
        }

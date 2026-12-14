"""调度循环：唤醒、投放、让权、收割。

只有一个后台事件循环；命令执行是 asyncio task，不为每个任务开线程。队列状态
（两个有序桶、running、锁）仍然归 ``queue.py`` 的 ``TaskQueue`` —— 这里只负责
"什么时候取下一个、取哪个、取不到怎么办"，两者合成一个类。

每轮先探测一次设备池（昂贵，所以只跑一次），再按「优先级 DESC → FIFO」
寻找当前能分配的条目。高优先级请求等卡时，普通请求只能使用不会延长它等待
时间的设备；不需要设备的普通请求照常运行。已在运行的任务不被抢占。

两条硬约束（都是踩过坑换来的）：

  1. **探测必须在锁外做**。跑一次 npu-smi 要几百毫秒，持锁会把提交路径一起堵住。
  2. **每轮必须让一次权**。``_dispatch`` 里的 ``create_task`` 只是把协程放进
     就绪队列，要等当前协程让出控制权它才会跑；而这个循环又在同步地做探测和
     扫描。只让权一次也是挡不住的——必须每轮都让。
"""

from __future__ import annotations

import asyncio
import logging
import threading

from neu_box.runtime import devices
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling import resources
from neu_box.scheduling.selection import select_devices
from neu_box.scheduling.window import TrialWindow, WindowConfig

logger = logging.getLogger(__name__)


class SchedulerMixin:
    """挂在 TaskQueue 上的调度循环；所有状态都还是 TaskQueue 的。"""

    def _wake_scheduler(self):
        loop, wake = self._loop, self._wake
        if loop is not None and wake is not None:
            loop.call_soon_threadsafe(wake.set)

    def start(self):
        with self._lock:
            if self._running_flag:
                return
            self._running_flag = True
        self._scheduler_thread = threading.Thread(
            target=self._run_scheduler,
            daemon=True,
            name='task-queue-scheduler',
        )
        self._scheduler_thread.start()
        logger.info('异步任务调度器已启动')

    def _run_scheduler(self):
        asyncio.run(self._consume_loop())

    # ── 挑一个能投的 ────────────────────────────────────────────────

    def _window_policy(self) -> TrialWindow:
        """Lazy policy state (tests may inject a fake clock/config)."""
        policy = getattr(self, '_trial_window', None)
        if policy is None:
            policy = TrialWindow(WindowConfig.from_env())
            self._trial_window = policy
        return policy

    def window_status(self) -> dict:
        return self._window_policy().status()

    def _pick_safe_later(self, high, normal, free):
        """Immediate non-window admissions while the high bucket head waits.

        This preserves the pre-existing high-priority reservation semantics:
        CPU-only work may always run, and a normal request may use a card set
        disjoint from every waiting high-priority request.  Device work behind a
        blocked normal head is not admitted here; it must fit the bounded
        window below.
        """
        reserved = set()
        reserve_all = False
        for _key, value in high:
            ids, num = resources.device_request(value)
            reserved.update(ids)
            if num > 0 and not ids:
                reserve_all = True
        for (kind, identifier), value in high[1:]:
            ids, num = resources.device_request(value)
            if not ids and num <= 0:
                return kind, identifier
        for (kind, identifier), value in normal:
            if not resources.is_schedulable(value, free):
                continue
            ids, num = resources.device_request(value)
            if not ids and num <= 0:
                return kind, identifier
            if ids and (reserve_all or reserved.intersection(ids)):
                continue
            if num > 0 and (reserve_all or reserved.intersection(
                    select_devices(None, num, free))):
                continue
            return kind, identifier
        return None

    def _pick_cpu_later(self, pairs, free):
        for (kind, identifier), value in pairs:
            if not resources.is_schedulable(value, free):
                continue
            ids, num = resources.device_request(value)
            if not ids and num <= 0:
                return kind, identifier
        return None

    def _needs_probe(self) -> bool:
        with self._lock:
            return any(
                any(resources.device_request(value))
                for _key, value in self._ordered()
            )

    def _pick_schedulable(self):
        """Synchronous selection helper for tests and pure callers."""
        if SbxManager.get_instance().allocations_paused():
            return None
        needs_probe = self._needs_probe()
        free = resources.free_devices() if needs_probe else []
        managed = devices.discover_nodes() if needs_probe else []
        return self._select_schedulable(free, managed)

    async def _pick_schedulable_async(self):
        """Probe off-loop, then select under the caller's round lock.

        Device status probes run vendor tools (``npu-smi``/``nvidia-smi``) with
        multi-second timeouts.  Running them on the event-loop thread would also
        delay every task's timeout watchdog, so the blocking probe is offloaded;
        selection itself stays on the loop and takes ``self._lock`` exactly as
        before.
        """
        if SbxManager.get_instance().allocations_paused():
            return None
        needs_probe = self._needs_probe()
        if needs_probe:
            free = await asyncio.to_thread(resources.free_devices)
            managed = await asyncio.to_thread(devices.discover_nodes)
        else:
            free, managed = [], []
        return self._select_schedulable(free, managed)

    def _select_schedulable(self, free, managed):
        with self._lock:
            high = list(self._queues[1].items())
            normal = list(self._queues[0].items())
            pending_pairs = high + normal
            pending = [(kind, value) for ((kind, _id), value) in pending_pairs]
            running = list(getattr(self, '_running', {}).values())
            running += list(getattr(self, '_running_acquires', {}).values())

            if high:
                head_key, head = high[0]
                if resources.is_schedulable(head, free):
                    return head_key
                decision = self._window_policy().observe(
                    pending, running, free, managed,
                )
                if decision.draining:
                    return self._pick_cpu_later(pending_pairs[1:], free)
                safe = self._pick_safe_later(high, normal, free)
                if safe is not None:
                    return safe
                return decision.dispatch

            if not normal:
                self._window_policy().observe(
                    pending, running, free, managed,
                )
                return None
            head_key, head = normal[0]
            if resources.is_schedulable(head, free):
                return head_key
            decision = self._window_policy().observe(
                pending, running, free, managed,
            )
            if decision.draining:
                return self._pick_cpu_later(pending_pairs[1:], free)
            cpu_only = self._pick_cpu_later(pending_pairs[1:], free)
            if cpu_only is not None:
                return cpu_only
            return decision.dispatch

    async def _consume_loop(self):
        self._loop = asyncio.get_running_loop()
        self._wake = asyncio.Event()
        await self._start_idle_watchdog()
        try:
            while self._running_flag:
                # 一整个回合（探设备池 → 扫队列 → allocate → 摘队 + 置 running）都在
                # 回合锁里，期间没人能改队列：既不用复查"条目还在不在"，取消 pending
                # 也只要等回合结束再摘。详见 TaskQueue.__init__ 的回合锁注释。
                with self._round_lock:
                    entry = await self._pick_schedulable_async()
                    if entry is not None:
                        with self._lock:
                            self._dispatching += 1
                        try:
                            await self._dispatch(*entry)
                        finally:
                            with self._lock:
                                self._dispatching -= 1

                if self._active:
                    # ★ 每轮让一次权。``_dispatch`` 里的 ``create_task`` 只是入队，
                    #   必须让出控制权它才会跑；顺手把跑完的收掉。
                    done, _pending = await asyncio.wait(
                        tuple(self._active), timeout=0.05,
                    )
                    for task in done:
                        try:
                            task.result()
                        except Exception:
                            logger.exception('调度队列处理失败')
                elif entry is None:
                    # 没有在跑的任务：等唤醒（新提交 / 卡释放），超时兜底。
                    self._wake.clear()
                    try:
                        await asyncio.wait_for(self._wake.wait(), timeout=1)
                    except asyncio.TimeoutError:
                        pass
                else:
                    # 刚投放了一个条目，但它没留下协程（acquire 是同步完成的）。
                    # 让一次权就够，别在这里睡满 1 秒 —— 那会把队列吞吐压到 1/s。
                    await asyncio.sleep(0)

            if self._active:
                await asyncio.gather(
                    *tuple(self._active), return_exceptions=True)
        finally:
            await self._stop_idle_watchdog()

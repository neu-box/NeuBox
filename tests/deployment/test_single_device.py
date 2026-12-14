"""第 3 层 · 单卡（manifest 19-29）。

组 fixture ``single_card`` 已经确认至少有一张空闲设备且 /dev 下节点齐全 —— 这
一组不再判断"有没有卡"，全部当真跑，缺什么就直接失败。
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import os
import re
import secrets
import time

import pytest

from deployment_support import (
    OPEN_DENIED,
    OPEN_INCONCLUSIVE,
    OPEN_OK,
    OPEN_TIMEOUT,
)


def test_device_task_allocates_and_releases(single_card):
    """19 · 分配与完成后释放。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]
    marker = f"neu-box-device-{secrets.token_hex(4)}"

    task_id = single_card.submit(
        f"printf '%s-start\\n' {marker!r}; sleep 4; printf '%s-done\\n' {marker!r}",
        device_ids=[device],
    )
    running = single_card.wait_task_running(task_id)
    assert running["devices"], (
        f"申请了设备 {device} 的任务没有分配到任何设备: {running}"
    )
    assert len(running["devices"]) == 1, running["devices"]
    assert _minor(running["devices"][0]) == device, (
        f"指定设备 {device}，实际分配 {running['devices']}"
    )
    single_card.wait_idle_at_most(baseline - 1)

    task = single_card.wait_task(task_id)
    assert task["status"] == "completed", (
        f"设备任务未正常完成（状态 {task['status']}）: {task.get('result')}"
    )
    single_card.wait_idle_at_least(baseline)


def test_device_saturated_task_queues_instead_of_failing(single_card):
    """20 · 占满时排队而非失败。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    blocker = single_card.submit("sleep 8", device_ids=[device])
    single_card.wait_task_running(blocker)

    queued = single_card.submit("sleep 1", device_ids=[device])
    task = single_card.get_task(queued)
    assert task["status"] == "queued", (
        f"设备被占满时新任务状态为 {task['status']}，应当排队等待而不是失败: {task}"
    )
    entry = single_card.queue_entry(queued)
    assert entry is not None, f"排队中的任务没有出现在 /tasks 队列里: {queued}"
    assert entry["position"] >= 1, entry

    single_card.wait_task(blocker)
    assert single_card.wait_task(queued)["status"] == "completed", (
        "排队任务在设备释放后没有跑起来"
    )
    single_card.wait_idle_at_least(baseline)


def test_unknown_device_id_is_rejected(single_card):
    """21 · 申请不存在的卡号。"""
    missing = single_card.total_devices() + 999
    result = single_card.client.create_task(
        single_card.task_payload("true", device_ids=[missing]),
    )
    assert result.status == 400, (
        f"申请不存在的卡号 {missing} 返回 HTTP {result.status}，应为 400:\n"
        f"{result.text[:500]}"
    )
    error = result.value("error")
    assert str(missing) in error, f"错误信息没有指出是哪张卡: {error!r}"

    removed = single_card.client.post(
        '/sandbox/acquire', {'username': single_card.user, 'pid': os.getpid()},
    )
    assert removed.status == 410, (
        f"已移除的 acquire 入口返回 HTTP {removed.status}，应为 410:\n"
        f"{removed.text[:500]}"
    )
    assert removed.value("code") == "interactive_terminal_removed", removed.text


def test_device_num_beyond_total_is_rejected(single_card):
    """22 · 申请超过卡数的数量。"""
    total = single_card.total_devices()
    wanted = total + 1
    result = single_card.client.create_task(
        single_card.task_payload("true", device_num=wanted),
    )
    assert result.status == 400, (
        f"申请 {wanted} 张卡（共 {total} 张）返回 HTTP {result.status}，应为 400:\n"
        f"{result.text[:500]}"
    )
    error = result.value("error")
    assert "设备不足" in error, f"错误信息没有说明设备不足: {error!r}"


def test_same_device_not_handed_to_two_sandboxes(single_card):
    """23 · 同一张卡不同时给两个任务沙盒。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    first = single_card.submit("sleep 300", device_ids=[device])
    first_state = single_card.wait_task_running(first)
    assert [ _minor(item) for item in first_state["devices"] ] == [device], first_state

    second = single_card.submit("sleep 300", device_ids=[device])
    try:
        deadline = time.time() + single_card.task_timeout
        while time.time() < deadline:
            state = single_card.get_task(second)
            if state["status"] == "running":
                pytest.fail(
                    f"同一张卡 {device} 被同时分配给了两个任务：{first} 与 {second}",
                    pytrace=False,
                )
            if state["status"] in single_card.TASK_TERMINAL_STATES:
                pytest.fail(f"等待中的任务提前结束: {state}", pytrace=False)
            time.sleep(single_card.poll)

        single_card.cancel_entry(first)
        single_card.wait_task(first)
        single_card.wait_task_running(second)
        single_card.cancel_entry(second)
        single_card.wait_task(second)
    finally:
        for task_id in (first, second):
            try:
                single_card.cancel_entry(task_id)
            except BaseException:
                pass
    single_card.wait_idle_at_least(baseline)


def test_concurrent_same_device_tasks_do_not_overlap(single_card):
    """并发提交同一张卡：调度/锁必须串行化，设备不能双重分配。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    with ThreadPoolExecutor(max_workers=4) as pool:
        futures = [
            pool.submit(single_card.submit, "sleep 2", device_ids=[device])
            for _ in range(4)
        ]
        task_ids = [future.result() for future in futures]

    tasks = [single_card.wait_task(task_id) for task_id in task_ids]
    for task in tasks:
        assert task["status"] == "completed", (
            f"并发任务没有正常完成: {task}\n"
            f"{single_card.task_log_text(task['task_id'])[:1000]}"
        )
        assert task["started_at"] is not None and task["finished_at"] is not None, task

    windows = sorted(
        (task["started_at"], task["finished_at"]) for task in tasks
    )
    for earlier, later in zip(windows, windows[1:]):
        assert not (later[0] < earlier[1]), (
            f"同一张卡上的两个任务时间窗重叠：{earlier} 与 {later}；"
            f"设备被同时分配给了两个沙盒"
        )

    single_card.wait_idle_at_least(baseline)


def test_device_isolation_blocks_outside_open(single_card):
    """25 · 设备隔离：沙盒外 open 被阻断。"""
    if single_card.inside_sandbox():
        pytest.fail(
            "验收进程自己就在一个 Neu Box 沙盒里，没法充当沙盒外的对照组；"
            "请在部署机的普通会话（或 systemd-run 起的独立单元）里跑验收",
            pytrace=False,
        )

    baseline = single_card.idle_devices()
    protected = set(single_card.protected_minors())
    unprotected = [
        minor for minor in single_card.idle_minors() if minor not in protected
    ]
    device = (unprotected or single_card.idle_minors())[0]
    node = single_card.device_node(device)
    expect_idle_open = OPEN_OK if device not in protected else OPEN_DENIED

    _assert_open_state(
        single_card.probe_device_open(node), node,
        expect=expect_idle_open,
        context=(
            f"设备空闲时从宿主机非 root 用户 {single_card.user} 打开它"
            f"（protected={device in protected}）"
        ),
        hint=(
            "这说明验收用户连未预留的非保护设备节点都打不开 —— 是设备节点的"
            "权限位、用户组、驱动或 SELinux 之类的问题，不是隔离本身的问题。"
            "保护池内的空闲卡则应当被拒绝。"
        ),
    )

    hold = 10
    task_id = single_card.submit(
        single_card.probe_command(node, hold=hold), device_ids=[device],
    )
    single_card.wait_log_contains(task_id, "INSIDE_OPEN_OK", timeout=60)

    # 此刻 node 已被这个任务的沙盒预留：宿主机上的新进程必须被拒。
    _assert_open_state(
        single_card.probe_device_open(node), node,
        expect=OPEN_DENIED,
        context=f"沙盒持有设备时，从宿主机非 root 用户 {single_card.user} 打开同一节点",
        hint=(
            "非 root 宿主机进程仍然能打开已被沙盒预留的设备 —— 设备预留没有生效，"
            "沙盒隔离形同虚设"
        ),
    )

    # 同一时刻，宿主 root 是明确例外：可以打开任意受管设备，包括别人已预留的卡。
    if os.geteuid() == 0:
        _assert_open_state(
            single_card.probe_device_open_as_root(node), node,
            expect=OPEN_OK,
            context="沙盒持有设备时，从宿主 root（匹配宿主 mnt/user namespace）打开同一节点",
            hint=(
                "宿主 root 例外没有生效；请检查 BPF host_user_ns 装载值与宿主 "
                "cred.euid/user namespace 身份，以及 pinned ABI 是否为最新"
            ),
        )

    # 同一时刻，另一个"没有申请这张卡"的沙盒也必须被拒。
    assert single_card.get_task(task_id)["status"] == "running", (
        f"任务 {task_id} 在对照探测之前就结束了，{hold}s 的观察窗口不够用"
    )
    bystander = single_card.submit(single_card.probe_command(node), device_num=0)
    single_card.wait_log_contains(bystander, "INSIDE_OPEN_DENIED", timeout=30)

    task = single_card.wait_task(task_id)
    assert task["status"] == "completed", (
        f"设备隔离任务未正常完成（状态 {task['status']}）: {task.get('result')}\n"
        f"{single_card.task_log_text(task_id)[:2000]}"
    )
    assert [_minor(item) for item in task["devices"]] == [device], task["devices"]
    single_card.wait_idle_at_least(baseline)


def test_priority_jump_and_fifo(single_card):
    """26 · 高优先级插队 + 同级 FIFO。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    # 四条都指定同一张卡，排位就只由 priority 和提交顺序决定（否则 position
    # 会掺进"某个任务其实根本拿不到这张卡"的干扰）。
    blocker = single_card.submit("sleep 8", device_ids=[device])
    single_card.wait_task_running(blocker)

    normal = single_card.submit("sleep 1", device_ids=[device], priority=0)
    high_first = single_card.submit("sleep 1", device_ids=[device], priority=1)
    high_second = single_card.submit("sleep 1", device_ids=[device], priority=1)

    entries = {}
    for task_id in (normal, high_first, high_second):
        entry = single_card.queue_entry(task_id)
        assert entry is not None, f"任务 {task_id} 不在 /tasks 队列里"
        entries[task_id] = entry
    assert entries[high_first]["priority"] == 1, entries[high_first]
    assert entries[high_second]["priority"] == 1, entries[high_second]
    assert entries[normal]["priority"] == 0, entries[normal]
    assert (
        entries[high_first]["position"]
        < entries[high_second]["position"]
        < entries[normal]["position"]
    ), (
        f"优先级排位错误：高1={entries[high_first]['position']}，"
        f"高2={entries[high_second]['position']}，普通={entries[normal]['position']}"
    )

    started = {}
    for task_id in (blocker, high_first, high_second, normal):
        task = single_card.wait_task(task_id)
        assert task["status"] == "completed", (
            f"优先级用例的任务 {task_id} 状态为 {task['status']}: {task.get('result')}"
        )
        started[task_id] = task["started_at"]
    assert started[high_first] < started[high_second] < started[normal], (
        f"实际启动顺序错误：高1={started[high_first]}，"
        f"高2={started[high_second]}，普通={started[normal]}"
    )
    single_card.wait_idle_at_least(baseline)


def test_cancel_running_task_releases_device(single_card):
    """27 · 运行中取消 → 设备释放。"""
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    task_id = single_card.submit("sleep 300", device_ids=[device])
    single_card.wait_task_running(task_id)

    result = single_card.client.delete_tasks([task_id])
    assert result.status == 200, result.text
    assert result.value("deleted") == 1, result.text

    task = single_card.wait_task(task_id)
    assert task["status"] == "cancelled", (
        f"取消后的任务状态应为 cancelled（取消是独立终态，不再混在 failed 里），"
        f"实际为 {task['status']}"
    )
    assert "手动取消" in (task["result"].get("error") or ""), (
        f"取消原因不明确: {task['result']}"
    )
    single_card.wait_idle_at_least(baseline)
    assert device in single_card.idle_minors(), (
        f"取消之后卡 {device} 没有回到空闲池: {single_card.idle_minors()}"
    )


def test_memory_limit_blocks_overcommit(single_card):
    """29 · 内存上限真的挡住超额分配。"""
    baseline = single_card.idle_devices()
    # dd 在读之前会真的分配 bs 大小的缓冲区：256 MiB 在 128 MiB 上限下必然
    # 失败（malloc 直接失败，或写页触发 cgroup OOM kill），两条路径都非零退出。
    task_id = single_card.submit(
        "dd if=/dev/zero of=/dev/null bs=256M count=1",
        device_ids=[single_card.idle_minors()[0]], memory=128, mem_unit="MB",
    )
    task = single_card.wait_task(task_id)
    assert task["status"] == "failed", (
        f"256 MiB 的分配在 128 MiB 上限下仍然成功了（状态 {task['status']}）: "
        f"{task.get('result')}"
    )
    assert task["result"]["returncode"] != 0, task["result"]
    single_card.wait_idle_at_least(baseline)


# ── 小工具 ──────────────────────────────────────────────────────


def _minor(device: str) -> int:
    return int(str(device).split(":")[-1])


def _assert_open_state(state: int, node: str, *, expect: int, context: str,
                       hint: str) -> None:
    if state == expect:
        return
    names = {
        OPEN_OK: "打开成功",
        OPEN_DENIED: "被拒绝（EPERM/EACCES）",
        OPEN_INCONCLUSIVE: "无从判断（非权限类错误）",
        OPEN_TIMEOUT: "超时（10s）",
    }
    pytest.fail(
        f"{context}：结果是 {names.get(state, state)}，期望 {names[expect]}"
        f"（节点 {node}）。{hint}",
        pytrace=False,
    )



def test_protected_idle_card_denies_outside_open_but_remains_schedulable(
        single_card):
    """Protected pool is an isolation policy, not an occupied allocation."""
    if single_card.inside_sandbox():
        pytest.fail("验收进程不能在沙盒内充当宿主机对照组", pytrace=False)
    protected = set(single_card.protected_minors())
    if not protected:
        pytest.skip("当前 profile/配置未启用 NEU_BOX_PROTECTED_DEVICES")
    idle_protected = [m for m in single_card.idle_minors() if m in protected]
    if not idle_protected:
        pytest.fail(
            f"保护池 {sorted(protected)} 没有空闲卡可验证；当前空闲 "
            f"{single_card.idle_minors()}",
            pytrace=False,
        )
    device = idle_protected[0]
    node = single_card.device_node(device)
    baseline = single_card.idle_devices()

    _assert_open_state(
        single_card.probe_device_open(node), node, expect=OPEN_DENIED,
        context=f"保护池卡 {device} 空闲时，宿主机普通用户不得打开",
        hint="保护池 map 未生效，或该卡没有进入配置的保护清单",
    )
    # The same idle protected card must still be schedulable by NeuBox.
    marker = "PROTECTED_IDLE_TASK_OK"
    task_id = single_card.submit(
        f"echo {marker}; sleep 2", device_ids=[device],
    )
    single_card.wait_log_contains(task_id, marker, timeout=60)
    single_card.wait_idle_at_most(baseline - 1)
    task = single_card.wait_task(task_id)
    assert task["status"] == "completed", task
    assert [_minor(item) for item in task["devices"]] == [device], task["devices"]
    single_card.wait_idle_at_least(baseline)


def test_protected_pool_telemetry_separates_membership_from_owner(single_card):
    status = single_card.status()
    telemetry = status.get("device_telemetry") or {}
    protected = set(single_card.protected_minors())
    if not protected:
        pytest.skip("当前 profile/配置未启用 NEU_BOX_PROTECTED_DEVICES")
    assert telemetry.get("protected_pool_known") is True, telemetry
    cards = {int(card["minor"]): card for card in telemetry.get("devices") or []}
    for minor in sorted(protected):
        assert minor in cards, f"保护池卡 {minor} 不在遥测明细里: {cards.keys()}"
        assert cards[minor].get("protected") is True, cards[minor]
    # Pool membership alone must not turn an otherwise idle card busy.
    idle = status.get("dev_status") or {}
    for minor in sorted(protected):
        if cards[minor].get("protected_idle") is True:
            assert int(idle.get(str(minor), 1)) == 0, (minor, idle)

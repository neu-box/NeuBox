"""第 3 层 · 调度（manifest 52、76-79）。

这一组验的是"卡什么时候发出去"，而不是卡本身：优先级只分两档（0 普通 /
1 赶论文），同一档内按提交顺序；高优先级等待设备时保留所需的卡，其他空闲卡
仍可分给普通任务。调度顺序的纯逻辑在
``tests/unit/test_scheduler_order.py`` 里逐条覆盖，这里验的是同一套语义在真
Worker + 真卡上的表现。
"""

from __future__ import annotations



def _minor(device: str) -> int:
    return int(str(device).split(":")[-1])


def test_priority_does_not_leave_a_free_device_idle(multi_card):
    """52 · 高优先级要的卡被占，不能让另一张空闲卡陪着等。"""
    first, second = multi_card.require_idle(2)
    baseline = multi_card.idle_devices()

    blocker = multi_card.submit("sleep 20", device_ids=[first])
    multi_card.wait_task_running(blocker)

    high = multi_card.submit("sleep 1", device_ids=[first], priority=1)
    low = multi_card.submit("sleep 1", device_ids=[second], priority=0)

    low_task = multi_card.wait_task(low)
    assert low_task["status"] == "completed", (
        f"卡 {second} 一直空着，低优先级任务 {low} 却没跑起来 —— 调度把整条队列"
        f"堵在高优先级那条后面了: {low_task}"
    )
    assert [_minor(item) for item in low_task["devices"]] == [second], low_task
    entry = multi_card.queue_entry(high)
    assert entry is not None and entry["status"] == "queued", (
        f"卡 {first} 还被 {blocker} 占着，高优先级任务 {high} 不该起: {entry}"
    )

    multi_card.client.delete_tasks([blocker])
    multi_card.wait_task(blocker)
    high_task = multi_card.wait_task(high)
    assert high_task["status"] == "completed", high_task.get("result")
    multi_card.wait_idle_at_least(baseline)


def test_card_less_tasks_are_not_blocked_by_a_queued_card_task(multi_card):
    """76 · 队首要卡但卡被占时，不占卡的任务照样跑。

    队列分两档（要卡的 / 不要卡的），每轮扫一遍、取第一个能分配的。这条盯的是
    档位边界：前一档里排着一条等卡的，不能把后一档一起拖住 —— 它是"卡不够时
    机器仍然能被用来写代码/搬数据"的全部理由。
    """
    first = multi_card.require_idle(1)[0]
    baseline = multi_card.idle_devices()

    blocker = multi_card.submit("sleep 10", device_ids=[first])
    multi_card.wait_task_running(blocker)

    blocked = multi_card.submit("sleep 1", device_ids=[first])
    card_less = [
        multi_card.submit(f"printf 'bucket0-{index}\\n'", device_num=0)
        for index in range(3)
    ]
    entry = multi_card.queue_entry(blocked)
    assert entry is not None and entry["status"] == "queued", entry

    for task_id in card_less:
        task = multi_card.wait_task(task_id, timeout=60)
        assert task["status"] == "completed", (task_id, task.get("result"))
        assert task.get("devices") == [], task

    entry = multi_card.queue_entry(blocked)
    assert entry is not None and entry["status"] == "queued", (
        f"不占卡的任务都跑完了，卡还被 {blocker} 占着，{blocked} 应当还在排队: {entry}"
    )

    multi_card.client.delete_tasks([blocker])
    multi_card.wait_task(blocker)
    assert multi_card.wait_task(blocked)["status"] == "completed"
    multi_card.wait_idle_at_least(baseline)


def test_priority_multi_card_request_is_not_half_allocated(multi_card):
    """77 · 高优先级要 2 张、只有 1 张空：整单排队，并为它保留目标卡。

    45/46 验的是同一条规则的单卡版本；这条加上"高优先级"，盯的是最容易被写漏的
    组合分支：整单分配失败时不能半分配；空闲的目标卡应为高优先级保留。

    判据必须只依赖**我们自己**的占位：早先这版想把"除一张以外的空闲卡全占住"
    来制造"只有 1 张空"，但机器的空闲卡是活的 —— 有外部作业在跑时，它中途结束会
    凭空多出一张空卡，高优先级那条就真的起来了（真机踩过两次）。所以改成显式
    指定要哪两张：其中一张被我们自己的 blocker 占着，只有删掉它才可能满足。
    """
    free, busy = multi_card.require_idle(2)
    baseline = multi_card.idle_devices()

    # 占位任务要明显长于这条用例的耗时（sleep 10 时它会在中途自己结束）。
    blocker = multi_card.submit("sleep 120", device_ids=[busy])
    multi_card.wait_task_running(blocker)
    multi_card.wait_idle_at_most(baseline - 1)

    high = multi_card.submit(
        "sleep 1", device_num=2, device_ids=[free, busy], priority=1,
    )
    low = multi_card.submit("sleep 1", device_ids=[free], priority=0)

    entry = multi_card.queue_entry(high)
    assert entry is not None and entry["status"] == "queued", entry
    assert entry["devices"] == [], f"整单排队的任务不该预占设备: {entry}"

    low_entry = multi_card.queue_entry(low)
    assert low_entry is not None and low_entry["status"] == "queued", low_entry

    entry = multi_card.queue_entry(high)
    assert entry is not None and entry["status"] == "queued", (
        f"卡 {busy} 还被 {blocker} 占着，要 [{free}, {busy}] 的高优先级任务 "
        f"{high} 不该起: {entry}"
    )
    assert entry["devices"] == [], entry

    multi_card.client.delete_tasks([blocker])
    multi_card.wait_task(blocker)
    high_task = multi_card.wait_task(high)
    assert high_task["status"] == "completed", (
        "两张卡都空出来之后，整单排队的任务还没跑"
    )
    assert sorted(_minor(item) for item in high_task["devices"]) == sorted([free, busy])
    low_task = multi_card.wait_task(low)
    assert low_task["status"] == "completed", low_task.get("result")
    assert [_minor(item) for item in low_task["devices"]] == [free], low_task
    multi_card.wait_idle_at_least(baseline)


def test_queue_positions_stay_contiguous_after_cancel(single_card):
    """78 · 队列账：取消一条排队任务之后 position 连续、顺序不变。

    `position` 是调度器每轮重算后写进统一视图的（master 就靠它显示队列）。
    取消/释放之后留下空洞或重复，界面上看到的队列就是错的。
    """
    device = single_card.idle_minors()[0]
    blocker = single_card.submit("sleep 120", device_ids=[device])
    single_card.wait_task_running(blocker)

    first = single_card.submit("printf 'first\n'", device_ids=[device])
    second = single_card.submit("printf 'second\n'", device_ids=[device])

    def waiting_entries() -> list[dict]:
        entries = [
            entry for entry in single_card.queue()
            if entry.get("status") in {"queued", "allocating"}
        ]
        assert [entry.get("position") for entry in entries] == list(
            range(1, len(entries) + 1)
        ), entries
        ranks: dict[int, int] = {}
        for entry in entries:
            priority = entry.get("priority", 0)
            ranks[priority] = ranks.get(priority, 0) + 1
            assert entry.get("queue_position") == {
                "priority": priority, "rank": ranks[priority],
            }, entry
        return entries

    before = waiting_entries()
    before_ids = [entry["id"] for entry in before]
    assert first in before_ids and second in before_ids, before
    assert before_ids.index(first) < before_ids.index(second), before

    cancelled = single_card.client.delete_tasks([first])
    assert cancelled.status == 200, cancelled.text

    after = waiting_entries()
    after_ids = [entry["id"] for entry in after]
    assert first not in after_ids and second in after_ids, (before, after)
    common = set(before_ids) & set(after_ids)
    assert [entry_id for entry_id in before_ids if entry_id in common] == [
        entry_id for entry_id in after_ids if entry_id in common
    ], (before, after)

    single_card.wait_task(first)
    single_card.client.delete_tasks([second])
    single_card.wait_task(second)
    single_card.client.delete_tasks([blocker])
    single_card.wait_task(blocker)


def test_many_equal_priority_tasks_keep_submission_order(single_card):
    """79 · 同优先级 8 条任务严格按提交顺序上卡（FIFO 稳定性）。

    26 号只比了两条。队列是有序字典 + 每轮重算 position，条目一多，任何"用集合
    迭代顺序/漏排序"的写法都会在这里露出来 —— 表现出来就是任务乱序启动。
    """
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]

    tasks = [single_card.submit("sleep 0.3", device_ids=[device])
             for _ in range(8)]
    started = []
    for task_id in tasks:
        task = single_card.wait_task(task_id, timeout=120)
        assert task["status"] == "completed", (task_id, task.get("result"))
        started.append(task["started_at"])

    assert started == sorted(started), (
        f"同优先级任务的启动顺序不是提交顺序：{started}"
    )
    assert len(set(started)) == len(started), (
        f"有任务的时间戳完全相同，顺序无法判定：{started}"
    )
    single_card.wait_idle_at_least(baseline)

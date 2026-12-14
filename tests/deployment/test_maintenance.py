"""第 3 层 · 停机维护（manifest 17、18、36、43、54、81）。

这一组全是**会动服务**的用例：`POST /maintenance/pause`、SIGTERM MainPID、
`neubox node setup` 起服、停服窗口里的容器行为、以及重启时的对账。它们必须排在
整套验收的最后 —— 停服会把并发用例的沙盒和任务一起带走。

为什么单独成组：这些用例彼此之间是"先后顺序有意义"的，散在基本盘/容器/调度/
收尸四个文件里时，只能靠 ``deployment_restart`` 标记在收集阶段把它们拽到最后，
看输出的人完全读不出结构（旧版就是那样）。现在它们都在这个文件里，组顺序本身
就是执行顺序（见 ``conftest._FILE_ORDER``）。

停/起服的机制（全组共用）：单元是 ``RefuseManualStop=yes``，``systemctl
stop/restart`` 会被拒；所以停服是给 MainPID 发 SIGTERM（和 ``neubox node
pause`` 停服做的事一样），起服是 ``neubox node setup``（它会迁移配置与数据库、
清掉遗留的 ``.paused`` 标记、恢复调度）。
"""

from __future__ import annotations

import secrets

import pytest

from deployment_support import require_container_not_running, run_container


@pytest.mark.deployment_restart
def test_pause_refuses_new_work_until_restart(basic):
    """17 · pause 拒新请求 → resume。

    ``POST /maintenance/pause`` 是一次**停机维护**的开始：Worker 停止接受新任务
    和新沙盒，并且此后 ``resume`` 会被拒（409 ``maintenance_in_progress``）——
    恢复调度的唯一路径是让进程重启。所以这条用例以重启收尾，否则后面的用例全会
    撞在暂停态上。

    重启由 ``restart_worker()`` 完成：先给 MainPID 发 SIGTERM（``systemctl
    stop/restart`` 被单元的 ``RefuseManualStop=yes`` 拒绝），再用
    ``neubox node setup`` 拉起 —— 后者会清掉遗留的 ``.paused`` 标记并恢复
    调度，所以重启之后 Worker 一定能接任务。
    """
    health = basic.client.maintenance()
    assert health.status == 200, health.text
    assert health.value("maintenance").get("paused") is False, (
        "用例开始前 Worker 就已经是暂停态，无法验证 pause 的效果"
    )

    paused = basic.client.pause()
    assert paused.status == 200, paused.text
    state = paused.value("maintenance")
    assert state.get("paused") is True, state
    assert state.get("pause_in_progress") is True, state

    task = basic.client.create_task(basic.task_payload("true", device_num=0))
    assert task.status == 503, (
        f"暂停期间新任务没有被拒绝（HTTP {task.status}）:\n{task.text[:500]}"
    )
    assert task.value("code") == "worker_paused", task.text

    removed = basic.client.post(
        '/sandbox/acquire', {'username': 'nobody', 'pid': 1},
    )
    assert removed.status == 410, (
        f"暂停期间已移除的 acquire 不应产生别的状态（HTTP {removed.status}）:\n"
        f"{removed.text[:500]}"
    )
    assert removed.value("code") == "interactive_terminal_removed", removed.text

    resumed = basic.client.resume()
    assert resumed.status == 409, (
        f"维护进行中 resume 返回 HTTP {resumed.status}，应为 409；"
        f"暂停维护期间恢复调度会让 pause 等的那一堆状态重新动起来:\n"
        f"{resumed.text[:500]}"
    )
    assert resumed.value("code") == "maintenance_in_progress", resumed.text

    still = basic.client.maintenance().value("maintenance")
    assert still.get("paused") is True, (
        f"被拒绝的 resume 之后 Worker 竟然恢复调度了: {still}"
    )

    basic.restart_worker()
    restored = basic.client.create_task(basic.task_payload("true", device_num=0))
    assert restored.status == 202, (
        f"重启后 Worker 仍然不接受任务（HTTP {restored.status}）:\n"
        f"{restored.text[:500]}"
    )
    basic.wait_task(restored.value("task_id"))


@pytest.mark.deployment_restart
def test_restart_recovers_state(basic):
    """18 · 服务重启后状态恢复。

    重启的机制是 SIGTERM MainPID + ``neubox node setup``（见
    ``restart_worker()``）：``systemctl restart`` 被单元拒绝，也不用
    ``neubox node pause`` —— 那个会先等运行中的任务结束，而这条用例
    恰恰要在任务还在跑的时候把 Worker 停掉，看启动恢复怎么收尾它。
    """
    baseline_idle = basic.idle_devices()
    baseline_total = basic.total_devices()

    task_id = basic.submit("sleep 20", device_num=0)
    running = basic.wait_task_running(task_id)
    assert running["status"] == "running", running

    basic.restart_worker()

    task = basic.wait_task(task_id)
    assert task["status"] == "failed", (
        f"重启前仍在 running 的任务重启后应为 failed，实际为 {task['status']}"
    )
    assert "重启" in (task["result"].get("error") or ""), (
        f"孤儿任务的失败原因没有说明是 Worker 重启: {task['result']}"
    )

    status = basic.status()
    assert status["total_devices"] == baseline_total, (
        f"重启后 total_devices 从 {baseline_total} 变成 {status['total_devices']}"
    )
    assert status["maintenance"]["paused"] is False, status["maintenance"]
    basic.wait_idle_at_least(baseline_idle)

    assert basic.sandboxes() is not None  # /sandbox/list 必须可用
    for record in basic.sandboxes():
        assert record.get("state") in {"ACTIVE", "CREATING", "DESTROYING"}, (
            f"重启后沙盒 {record.get('name')} 的状态异常: {record.get('state')!r}"
        )

    fresh = basic.submit("printf 'after-restart\\n'", device_num=0)
    assert basic.wait_task(fresh)["status"] == "completed", "重启后新任务跑不通"

@pytest.mark.deployment_restart
def test_worker_down_blocks_annotated_container(container, container_image):
    """36 · Worker 停掉 → 容器起不来；恢复后新任务沙盒可正常登记。

    口径：Worker 返回拒绝（35、83）或无法连接时，hook 都必须阻止
    带受管 annotation 的容器启动。

    停服用 ``stop_worker()``（SIGTERM MainPID，和 ``pause`` 停服做的事一样；
    ``systemctl stop`` 被单元的 ``RefuseManualStop=yes`` 拒绝），恢复用
    ``start_worker()``（``neubox node setup``）。这里不能用
    ``neubox node pause`` 停：它要先等到 ``quiet=true``，而本用例手里
    还攥着一个 active 沙盒，pause 只会一直等。

    交互终端 acquire 已移除；这里用有界的 sleep 命令任务持有一个任务沙盒，
    不再借用任意 PID。Worker 重启会按设计清掉运行中的任务沙盒，所以恢复后的
    正例使用一个新的任务沙盒。
    """
    container.require_service_control()
    with container.task_sandbox(device_num=0) as name:
        container.stop_worker()
        try:
            reference, down = run_container(
                container, container_image, annotation=name, command="sleep 60",
                detach=False,
            )
            assert down.returncode != 0, (
                f"Worker 已经停了，带 annotation 的容器居然还能起来 —— hook 连不上 "
                f"Worker 时必须退非 0:\n{(down.stdout or '')[:2000]}"
            )
            require_container_not_running(
                container, reference,
                context="Worker 停着的时候 hook 连不上 Worker",
            )
            container.remove_container(reference)
        finally:
            container.start_worker()

    with container.task_sandbox(device_num=0) as recovered:
        reference, up = run_container(
            container, container_image, annotation=recovered, command="sleep 60",
        )
        assert up.returncode == 0, (
            f"Worker 恢复后容器仍然起不来（退出码 {up.returncode}）：\n"
            f"{(up.stdout or '')[:2000]}"
        )
        container_id = container.container_id_of(reference)
        assert container.wait_container_registered(container_id) == recovered
        container.remove_container(reference)


@pytest.mark.deployment_restart
def test_node_pause_setup_roundtrip(basic):
    """43 · 公开 `neubox node pause` / `neubox node setup` 的升级路径。"""
    before = basic.status()
    assert before["maintenance"]["paused"] is False, before["maintenance"]

    # "等运行中的任务结束"是 pause 的**产品行为**，要保留；但用例没必要陪它无限
    # 等：给它自己 60s 的等待预算，超了由 neubox node 报错退出（报错信息里带着
    # 当前 maintenance 状态，比被外面 SIGKILL 好查）。外层 90s 只是兜底 ——
    # 60s 等待之外还有备份库、sandbox cleanup、停服三段要做。
    paused = basic.run_node("pause", "--timeout", "60", timeout=90)
    assert "数据库备份:" in paused.stdout, paused.stdout
    assert "配置备份:" in paused.stdout, paused.stdout
    assert not basic.service_active(), "neubox node pause 返回后服务仍在运行"
    basic.wait_worker_down(timeout=20.0)

    basic.start_worker(timeout=90)
    health = basic.client.healthz()
    assert health.status == 200, health.text
    assert health.json()["status"] == "ok", health.text

    after = basic.status()
    assert after["maintenance"]["paused"] is False, after["maintenance"]
    assert after["active_sandboxes"] == 0, after

@pytest.mark.deployment_restart
def test_pause_keeps_queued_task_until_setup(basic):
    """54 · pause 期间已排队的任务保留，setup 之后继续跑。

    ``POST /maintenance/pause`` 的契约是"停止接收新任务、已经排队的 pending
    保留、不自动中断"。所以占卡的任务跑完、Worker 进入暂停之后，队列里那条仍
    然在；恢复调度的唯一路径是重启（``setup``），起来之后它才继续执行。
    """
    baseline = basic.idle_devices()
    device = basic.idle_minors()[0]
    marker = f"PAUSED_QUEUED_{secrets.token_hex(4)}"

    blocker = basic.submit("sleep 8", device_ids=[device])
    basic.wait_task_running(blocker)
    queued = basic.submit(
        f"printf '%s\\n' {marker!r}", device_ids=[device],
    )

    paused = basic.client.pause()
    assert paused.status == 200, paused.text
    assert paused.value("maintenance").get("paused") is True, paused.text

    # 占卡的跑完了（pause 不打断它），但暂停期间调度不会动队列里那条。
    basic.wait_task(blocker)
    entry = basic.queue_entry(queued)
    assert entry is not None and entry["status"] == "queued", (
        f"暂停期间排队任务 {queued} 被丢了或者被执行了: {entry}；"
        f"pause 的契约是 pending 保留、不自动中断"
    )
    assert basic.client.task(queued).status == 200, "暂停期间任务查询不该失败"

    basic.restart_worker()
    task = basic.wait_task(queued)
    assert task["status"] == "completed", task.get("result")
    assert marker in basic.task_log_text(queued), (
        f"恢复之后这条排队任务没有真的执行（日志里没有 {marker}）:\n"
        f"{basic.task_log_text(queued)[:1000]}"
    )
    basic.wait_idle_at_least(baseline)


@pytest.mark.deployment_restart
def test_restart_fails_running_task_and_cleans_its_sandbox(single_card):
    """81 · 崩溃重启：占卡的 running 任务标失败、任务沙盒被清、卡回池。

    18 号用的是一条**不占卡**的任务，只验了"标 failed"；这里把占卡那条走完 ——
    重启时那个任务的子进程可能还活在它的任务沙盒 cgroup 里，光把 DB 行标失败
    等于让一张"账面空闲"的卡继续被人用（cgroup.kill 之前它不会真的回来）。

    口径是"重启不原地恢复"：任务必须重新提交，等价于失败；它的沙盒是确定性的
    （``sbx_<user>_<task_id>.slice``）且可丢弃，所以启动恢复要连着 cgroup 一起清。
    """
    single_card.require_service_control()
    baseline = single_card.idle_devices()
    device = single_card.require_idle(1)[0]

    task_id = single_card.submit("sleep 600", device_ids=[device])
    single_card.wait_task_running(task_id)
    single_card.wait_idle_at_most(baseline - 1)

    single_card.restart_worker()

    task = single_card.wait_task(task_id)
    assert task["status"] == "failed", (
        f"重启前还在 running 的占卡任务，重启后应为 failed，实际 "
        f"{task['status']}: {task.get('result')}"
    )
    assert "重启" in (task["result"].get("error") or ""), (
        f"失败原因没有说明是 Worker 重启: {task['result']}"
    )

    sandbox = f"sbx_{single_card.user}_{task_id}.slice"
    single_card.wait_sandbox_gone(sandbox)
    single_card.wait_idle_at_least(baseline)
    status = single_card.client.maintenance().json() or {}
    errors = (status.get("maintenance") or {}).get("maintenance_errors") or {}
    assert sandbox not in errors, (
        f"孤儿任务沙盒 {sandbox} 没清干净，维护状态里还记着错：{errors}"
    )

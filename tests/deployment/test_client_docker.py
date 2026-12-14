"""第 3 层 · client(neubox) 的命令任务容器路径。

交互终端 acquire/shell 已移除，因此这一组不再借 shell 进入沙盒，而是用**有界
命令任务**持有沙盒：任务命令里运行 `neubox docker run/start`，外部只通过任务
日志、`/sandbox/status?container=` 和 Docker inspect 做断言。

覆盖点：client 注入 annotation → runtime hook 登记 → 容器能否打开自己任务沙盒
的卡 → 任务取消/结束后容器被停掉（不删）→ 跨任务 `neubox docker start` 借新
任务沙盒。容器不会住在沙盒 cgroup 里，隔离依赖 annotation + runtime hook，原理
见 `docs/isolation.md`。

前置：同一 RPM/DEB 安装的 ``neubox`` 必须存在且版本达标，否则部署验收失败。
"""

from __future__ import annotations

import re
import secrets
import shlex
import subprocess

from deployment_support import neubox_cli


def _docker_run_args(name: str, node: str, image: str, command: str) -> list[str]:
    return [
        "-d", "--name", name, "--device", node,
        "--entrypoint", "sh", image, "-c", command,
    ]


def _assert_open(single_card, reference: str, node: str, *, expect_ok: bool,
                 context: str) -> None:
    """在容器里 open 一个设备节点，只看退出码。"""
    probe = single_card.docker(
        "exec", reference, "sh", "-c",
        f"(exec 3<{node}) 2>/dev/null && echo OK || echo DENIED",
        timeout=60,
    )
    verdict = (probe.stdout or "").strip()
    if expect_ok:
        assert verdict == "OK", (
            f"{context}，但容器里打不开 {node}：verdict={verdict!r} "
            f"rc={probe.returncode} 输出={(probe.stdout or '')[:300]}"
        )
    else:
        assert "OK" not in verdict, (
            f"{context}，容器里却打开了 {node}：verdict={verdict!r} "
            f"输出={(probe.stdout or '')[:300]}"
        )


def _wait_device_idle(single_card, device: int, timeout: float = 60.0) -> None:
    import time
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if device in single_card.idle_minors():
            return
        time.sleep(single_card.poll)
    raise AssertionError(
        f"沙盒结束后卡 {device} 仍未回池："
        f"dev_status={single_card.status().get('dev_status')}"
    )


def _command(neubox_bin: str, *args: str) -> str:
    return shlex.join([str(neubox_bin), "docker", *args])


def _fields(output: str) -> dict[str, str]:
    """读取 CLI 的两列结果，空格对齐由 Go 输出单测单独验证。"""
    return dict(re.findall(r"(?m)^([a-z_]+):[ \t]+([^\r\n]+)$", output))


def test_client_docker_run_in_command_task_registers_and_sees_card(
        neubox_bin, single_card, container_image):
    """67/69 · 命令任务里 `neubox docker run`：annotation 正确、登记到任务沙盒、只能开自己的卡。"""
    device = single_card.require_idle(1)[0]
    other = [minor for minor in single_card.idle_minors() if minor != device]
    node = single_card.device_node(device)
    name = f"neu-box-client-{secrets.token_hex(4)}"
    single_card.created_containers.append(name)

    run = _command(
        neubox_bin, "run", *_docker_run_args(name, node, container_image, "sleep 600"),
    )
    task_id = single_card.submit(f"{run}\nsleep 600", device_ids=[device])
    sandbox = f"sbx_{single_card.user}_{task_id}.slice"
    try:
        single_card.wait_task_running(task_id)
        container_id = single_card.container_id_of(name)
        assert single_card.wait_container_registered(container_id) == sandbox, (
            f"容器没有登记到任务沙盒 {sandbox}"
        )
        annotations = single_card.docker(
            "inspect", "-f", '{{index .HostConfig.Annotations "sandbox_cgroup"}}',
            name, timeout=60,
        )
        assert annotations.returncode == 0, annotations.stderr[:500]
        assert annotations.stdout.strip() == sandbox, (
            f"容器 annotation 是 {annotations.stdout.strip()!r}，期望 {sandbox!r}"
        )

        _assert_open(single_card, name, node, expect_ok=True,
                     context=f"任务沙盒 {sandbox} 持有卡 {device}")
        if other:
            _assert_open(single_card, name, single_card.device_node(other[0]),
                         expect_ok=False,
                         context=f"任务沙盒 {sandbox} 只持有 {device}，卡 {other[0]} 是空闲的")
    finally:
        single_card.cancel_entry(task_id)
        single_card.wait_task(task_id)
        single_card.wait_container_stopped(name)
        single_card.wait_sandbox_gone(sandbox)
        single_card.remove_container(name)
    _wait_device_idle(single_card, device)


def test_client_docker_run_refuses_without_sandbox(neubox_bin, container_image):
    """68 · 不在任务沙盒里的 `neubox docker run`：拒绝启动，不降级成裸跑。"""
    result = subprocess.run(
        [neubox_bin, "docker", "run", "--rm", "--entrypoint", "true",
         container_image],
        capture_output=True, text=True, timeout=120,
    )
    output = f"{result.stdout}\n{result.stderr}"
    assert result.returncode != 0, (
        f"不在沙盒里竟然也起来了（rc=0）：\n{output[:1000]}"
    )
    assert "submit" in output and "沙盒" in output, (
        f"报错没有说清要在命令任务中提交：\n{output[:1000]}"
    )


def test_client_docker_start_in_new_command_task_rebinds_stopped_container(
        neubox_bin, single_card, container_image):
    """84 · 跨任务：`neubox docker start` 把当前任务沙盒借给停着的老容器。

    先用一个有界任务创建容器（任务结束后容器只停不删，annotation 仍指向旧
    沙盒），再在新任务里 `neubox docker start`；hook 认领 start 借条后，容器绑到
    新任务沙盒，容器 ID 与可写层不变。
    """
    device = single_card.require_idle(1)[0]
    node = single_card.device_node(device)
    name = f"neu-box-client-{secrets.token_hex(4)}"
    single_card.created_containers.append(name)

    run = _command(
        neubox_bin, "run", *_docker_run_args(name, node, container_image, "sleep 600"),
    )
    setup_task = single_card.submit(run, device_ids=[device])
    single_card.wait_task(setup_task)
    old_sandbox = f"sbx_{single_card.user}_{setup_task}.slice"
    single_card.wait_sandbox_gone(old_sandbox)
    single_card.wait_container_stopped(name)
    container_id = single_card.container_id_of(name)
    annotation = single_card.docker(
        "inspect", "-f", '{{index .HostConfig.Annotations "sandbox_cgroup"}}',
        name, timeout=60,
    )
    assert annotation.stdout.strip() == old_sandbox, annotation.stdout

    start = _command(neubox_bin, "start", name)
    task_id = single_card.submit(f"{start}\nsleep 600", device_ids=[device])
    new_sandbox = f"sbx_{single_card.user}_{task_id}.slice"
    try:
        single_card.wait_task_running(task_id)
        assert single_card.wait_container_registered(container_id) == new_sandbox, (
            f"容器没有绑到借条里的新任务沙盒 {new_sandbox}"
        )
        assert single_card.container_id_of(name) == container_id, (
            "借条改绑不该换容器：还是同一个容器，可写层不能丢"
        )
        assert single_card.docker(
            "inspect", "-f", '{{index .HostConfig.Annotations "sandbox_cgroup"}}',
            name, timeout=60,
        ).stdout.strip() == old_sandbox, "annotation 不该被改写"
        _assert_open(single_card, name, node, expect_ok=True,
                     context=f"借条生效后容器该能用任务沙盒 {new_sandbox} 的卡 {device}")
    finally:
        single_card.cancel_entry(task_id)
        single_card.wait_task(task_id)
        single_card.wait_container_stopped(name)
        single_card.wait_sandbox_gone(new_sandbox)
        single_card.remove_container(name)
    _wait_device_idle(single_card, device)

def test_client_docker_status_and_restart_rebind_running_container(
        neubox_bin, multi_card, container_image):
    """旧 84 的真实 Docker 改绑覆盖：status / restart 在命令任务里。

    任务 A 起一个容器占 device_a；任务 B 用 `neubox docker restart` 把同一个
    容器改绑到 B 的任务沙盒与 device_b。重启会重新走 OCI runtime hook、换
    mount namespace 登记，但容器 ID 与可写层不变。随后取消任务 A，不能误停已
    改绑到 B 的容器；取消 B 后容器被停掉（不删）、两个沙盒都被回收。
    """
    device_a, device_b = multi_card.require_idle(2)
    node_a = multi_card.device_node(device_a)
    node_b = multi_card.device_node(device_b)
    name = f"neu-box-client-{secrets.token_hex(4)}"
    multi_card.created_containers.append(name)

    run = _command(
        neubox_bin, "run", "-d", "--name", name,
        "--device", node_a, "--device", node_b,
        "--entrypoint", "sh", container_image, "-c", "sleep 600",
    )
    task_a = multi_card.submit(f"{run}\nsleep 600", device_ids=[device_a])
    sandbox_a = f"sbx_{multi_card.user}_{task_a}.slice"
    task_b = None
    sandbox_b = None
    try:
        multi_card.wait_task_running(task_a)
        container_id = multi_card.container_id_of(name)
        assert multi_card.wait_container_registered(container_id) == sandbox_a
        status_a = _fields(neubox_cli(neubox_bin, "docker", "status", name))
        assert status_a.get("sandbox") == sandbox_a and status_a.get("managed") == "yes", (
            f"运行中容器的 status 没报告原任务沙盒:\n{status_a}"
        )
        _assert_open(multi_card, name, node_a, expect_ok=True,
                     context=f"任务沙盒 {sandbox_a} 应能打开卡 {device_a}")
        _assert_open(multi_card, name, node_b, expect_ok=False,
                     context=f"任务沙盒 {sandbox_a} 不应打开卡 {device_b}")

        # exec 只复用既有授权；neubox 的同名子命令必须明确拒绝。
        rejected = subprocess.run(
            [neubox_bin, "docker", "exec", name, "sh"],
            capture_output=True, text=True, timeout=30,
        )
        assert rejected.returncode != 0 and "docker exec" in rejected.stderr, (
            f"neubox docker exec 没有拒绝：rc={rejected.returncode} "
            f"stderr={rejected.stderr[:500]}"
        )
        assert multi_card.sandbox_of_container(container_id).json().get(
            "sandbox_name") == sandbox_a, "拒绝 exec 后容器授权发生了变化"

        # 任务 B：真实 restart，把运行中容器改绑到 B 的任务沙盒。
        restart = _command(neubox_bin, "restart", name)
        task_b = multi_card.submit(f"{restart}\nsleep 600", device_ids=[device_b])
        sandbox_b = f"sbx_{multi_card.user}_{task_b}.slice"
        assert sandbox_b != sandbox_a
        multi_card.wait_task_running(task_b)
        assert multi_card.wait_container_registered(container_id) == sandbox_b, (
            f"restart 后容器没有绑到新任务沙盒 {sandbox_b}"
        )
        assert multi_card.container_id_of(name) == container_id, "restart 不应换容器 ID"
        rebound_status = _fields(neubox_cli(neubox_bin, "docker", "status", name))
        assert (rebound_status.get("container_state") == "running"
                and rebound_status.get("sandbox") == sandbox_b), (
            f"restart 后 status 没报告新任务沙盒:\n{rebound_status}"
        )
        _assert_open(multi_card, name, node_a, expect_ok=False,
                     context=f"restart 换到任务沙盒 {sandbox_b} 后旧卡 {device_a} 应被拒绝")
        _assert_open(multi_card, name, node_b, expect_ok=True,
                     context=f"restart 换到任务沙盒 {sandbox_b} 后新卡 {device_b} 应可用")

        # 取消旧任务 A：不能误停已经改绑到 B 的容器，不能带走 B 的授权。
        multi_card.cancel_entry(task_a)
        multi_card.wait_task(task_a)
        multi_card.wait_sandbox_gone(sandbox_a)
        assert multi_card.sandbox_of_container(container_id).json().get(
            "sandbox_name") == sandbox_b, "取消旧任务后容器登记被误清"
        _assert_open(multi_card, name, node_b, expect_ok=True,
                     context="取消旧任务后新任务沙盒的授权应保留")
    finally:
        for task_id, sandbox in ((task_b, sandbox_b), (task_a, sandbox_a)):
            if task_id:
                try:
                    multi_card.cancel_entry(task_id)
                except BaseException:
                    pass
                try:
                    multi_card.wait_task(task_id)
                except BaseException:
                    pass
            if sandbox:
                try:
                    multi_card.wait_sandbox_gone(sandbox)
                except BaseException:
                    pass
        multi_card.wait_container_stopped(name)
        multi_card.remove_container(name)
    _wait_device_idle(multi_card, device_a)
    _wait_device_idle(multi_card, device_b)

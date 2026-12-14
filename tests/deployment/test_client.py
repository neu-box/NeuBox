"""第 3 层 · client(neubox) 的命令任务基本路径（manifest 59-60、65 + 移除回归）。

这一组用**真 neubox 二进制**打真 Worker：别的组都绕过 client 直接调 HTTP / docker
CLI，所以 client 自己的参数拼装、退出码、轮询与取消逻辑一直没有真机覆盖（历史上
`docker run` 少传 argv[0] 就是只在这条路径上出现的）。

交互终端 acquire/shell 与其 SIGINT 用例已随入口移除而退役；这里保留一条
"移除命令必须本地失败并提示 submit"的回归。

容器路径（`neubox docker run` 与 stop / start / release / exec 生命周期）单独一组：
它要 dockerd + `neu-box-runtime`，见 `test_client_docker.py`。这一组只要卡。

前置：同一 RPM 安装的 ``neubox`` 必须存在且版本达标，否则部署验收失败。
"""

from __future__ import annotations

import re
import secrets
import subprocess

from deployment_support import neubox_cli


def _neubox(neubox_bin: str, *args: str, timeout: float = 120.0) -> str:
    """跑一条 neubox 命令；非 0 退出直接把 stdout/stderr 贴进失败信息。"""
    return neubox_cli(neubox_bin, *args, timeout=timeout)


def test_client_submit_and_result(neubox_bin, single_card):
    """59 · 真 neubox：submit 一个不占卡的任务并读到结果。"""
    marker = f"neubox-client-{secrets.token_hex(4)}"
    output = _neubox(
        neubox_bin, "submit", "--device-num", "0", "--",
        "sh", "-c", f"echo {marker}",
    )
    match = re.search(r"\b([0-9a-f]{12})\b", output)
    assert match, f"neubox submit 的输出里没有 task_id:\n{output}"
    task_id = match.group(1)

    result = _neubox(neubox_bin, "result", task_id)
    assert marker in result, f"结果里没有任务输出 {marker}:\n{result}"


def test_client_cancel_queued_task(neubox_bin, single_card):
    """60 · 真 neubox：取消一个排队中的任务（取消是独立终态、留痕）。"""
    device = single_card.idle_minors()[0]
    blocker = single_card.submit("sleep 30", device_ids=[device])
    single_card.wait_task_running(blocker)

    try:
        output = _neubox(
            neubox_bin, "submit", "--devices", str(device), "--",
            "sh", "-c", "echo should-not-run",
        )
        match = re.search(r"\b([0-9a-f]{12})\b", output)
        assert match, f"neubox submit 的输出里没有 task_id:\n{output}"
        queued = match.group(1)

        cancelled = _neubox(neubox_bin, "cancel", queued)
        assert "cancel" in cancelled.lower() or "取消" in cancelled, cancelled

        result = _neubox(neubox_bin, "result", queued)
        assert "cancelled" in result, (
            f"取消后的任务状态应当是 cancelled（留痕），实际:\n{result}"
        )
    finally:
        single_card.client.delete_tasks([blocker])
        single_card.wait_task(blocker)


def test_client_cancel_running_task_releases_device(neubox_bin, single_card):
    """65 · 真 neubox：取消**运行中**的任务 → 终态 cancelled、卡回空闲池。"""
    baseline = single_card.idle_devices()
    device = single_card.require_idle(1)[0]

    output = _neubox(
        neubox_bin, "submit", "--devices", str(device), "--",
        "sh", "-c", "sleep 300",
    )
    match = re.search(r"\b([0-9a-f]{12})\b", output)
    assert match, f"neubox submit 的输出里没有 task_id:\n{output}"
    task_id = match.group(1)
    single_card.wait_task_running(task_id)

    cancelled = _neubox(neubox_bin, "cancel", task_id)
    assert "cancel" in cancelled.lower() or "取消" in cancelled, cancelled

    task = single_card.wait_task(task_id)
    assert task["status"] == "cancelled", (
        f"取消后的任务状态应当是 cancelled，实际 {task['status']}: {task}"
    )
    single_card.wait_idle_at_least(baseline)
    assert device in single_card.idle_minors(), (
        f"取消运行中任务后卡 {device} 没有回到空闲池: {single_card.idle_minors()}"
    )


def test_client_interactive_terminal_commands_are_removed(neubox_bin):
    """已移除的 CLI 入口必须本地失败，并给出 submit 迁移提示。"""
    cases = [
        ["acquire", "--device-num", "1"],
        ["a"],
        ["shell", "--device-num", "1"],
        ["join", "sbx_user_1.slice"],
        ["j", "sbx_user_1.slice"],
        ["release"],
        ["r", "sbx_user_1.slice"],
        ["status"],
        ["st"],
    ]
    for args in cases:
        result = subprocess.run(
            [neubox_bin, *args], capture_output=True, text=True, timeout=30,
        )
        output = f"{result.stdout}\n{result.stderr}"
        assert result.returncode != 0, (
            f"`neubox {' '.join(args)}` 仍然成功（退出码 0）：\n{output[:1000]}"
        )
        assert "已移除" in output and "submit" in output, (
            f"`neubox {' '.join(args)}` 没有给出移除/迁移提示：\n{output[:1000]}"
        )

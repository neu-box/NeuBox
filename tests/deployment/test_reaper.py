"""第 3 层 · 收尸（manifest 40、42）。

组 fixture ``reaper_ready`` 已经确认 Worker 在跑、``/maintenance`` 可读、至少有
一张空闲设备。这一组每条都要等收尸周期（默认 30s），是整套验收里最慢的一组
—— 收尸周期调小，这一组就跟着变快。

Reaper 的实际判据（``runtime/reaper.py`` 的 ``run_once``）：

  * ``CREATING`` 跳过；``DESTROYING`` 重试；
  * 名下还有活着的容器 → 跳过（容器不住在沙盒 cgroup 里，"空"不等于"已结束"）；
  * cgroup 里还有进程（递归 ``populated``）→ 保留；
  * 空 cgroup 还要满足"创建时间超过一个收尸周期"且"连续两次确认是空的"才会
    被销毁。

所以这一组没有"等 30 秒就一定没了"的假设，全部是轮询 + 明确上限。
"""

from __future__ import annotations

from deployment_support import run_container

# 收尸周期之外再留一点余量，避免刚好压在周期边界上；轮询粒度 0.25s，
# 2s 足够跨过边界（这条用例的时长基本等于一个收尸周期，看 NEU_BOX_SANDBOX_
# REAPER_INTERVAL：默认 30s → 这条要 ~60s，验收环境调成 5s 就只要 ~12s）。
_PERSIST_MARGIN = 2.0


def test_release_stops_registered_container(
        reaper_ready, single_card, container_image):
    """42 · 销毁沙盒时容器被一并停掉（release 后看容器）。

    容器不住在沙盒 cgroup 里，所以 ``release`` 不能只 kill 一遍 cgroup 就完
    事 —— 它必须把名下登记过的容器真的停下，否则容器会带着已撤销的授权继续
    跑（表现成"驱动装了没生效"），而卡已经被放回空闲池。

    **只停不删**：删容器会连它的可写层一起销毁，用户可能还要 commit / cp 出
    产物；进程一没，那个 mnt ns 就死了，驱动按它缓存的 UDA 表也就没人能用。

    这一步要 dockerd + runtime，所以额外要容器组的 fixture；manifest 给这一行写
    的前置只有"1 卡"，实际还差一个容器运行时。
    """
    baseline = single_card.idle_devices()
    device = single_card.idle_minors()[0]
    # 用例本身要显式 release（那是被测行为），with 只是保证失败路径上不漏。
    with single_card.task_sandbox(device_ids=[device]) as name:
        reference, result = run_container(
            single_card, container_image, annotation=name, command="sleep 600",
        )
        assert result.returncode == 0, (result.stdout or "")[:2000]
        container_id = single_card.container_id_of(reference)
        assert single_card.wait_container_registered(container_id) == name
        single_card.wait_idle_at_most(baseline - 1)

        released = single_card.client.release(
            name, timeout=single_card.task_timeout,
        )
        assert released.status == 200, released.text

        single_card.wait_container_stopped(reference)
        assert single_card.sandbox_of_container(container_id).json().get(
            "sandbox_name") is None, (
            f"沙盒释放后容器 {container_id} 仍然有登记记录"
        )
        single_card.wait_sandbox_gone(name)
        # 旧沙盒和登记都已消失。释放后的卡可能立刻由其他用户重新借走，
        # 因而不能用全局 idle 快照断言这张卡仍空闲。

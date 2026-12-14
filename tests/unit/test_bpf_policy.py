"""BPF 受管范围策略：默认等价、显式空值、错误与超限。

两条主线：

* 默认配置（键不存在）必须与旧版 BPF 硬编码行为**等价**: 受管集合是
  ``discovered ∪ {195}``、共享是 ``195:255``；即使发现的 major 是 0（CPU-only
  但仍然加载 BPF 的旧路径）也仍然管控 195。
* 显式空值是真语义，不是"没配": 前者给空清单，后者回落到默认值。

测试只跑 ``bpf_policy`` 的真实解析/规范化代码，不断言源码字符串，也不复制
一份镜像算法。
"""

from __future__ import annotations

import pytest

from neu_box.config import ConfigError
from neu_box.runtime import bpf_policy

MANAGED = 'NEU_BOX_BPF_EXTRA_MAJORS'
SHARED = 'NEU_BOX_BPF_SHARED_DEVICES'


@pytest.fixture
def environment(monkeypatch):
    """清掉两个键，让"未配置"是真的未配置。"""

    class Env:
        def __init__(self):
            monkeypatch.delenv(MANAGED, raising=False)
            monkeypatch.delenv(SHARED, raising=False)
            self.monkeypatch = monkeypatch

        def set(self, **values):
            for name, value in values.items():
                self.monkeypatch.setenv(
                    {'managed': MANAGED, 'shared': SHARED}[name], value)

        def unset(self, *names):
            for name in names:
                self.monkeypatch.delenv(
                    {'managed': MANAGED, 'shared': SHARED}[name], raising=False)

    return Env()


# ── 默认 == 旧行为 ───────────────────────────────────────────────


def test_unconfigured_defaults_match_the_old_hard_coded_policy(environment):
    majors, shared = bpf_policy.policy(discovered_major=None)
    assert majors == (195,)
    assert shared == ((195, 255),)


def test_default_discovered_major_is_unioned_with_195(environment):
    majors, shared = bpf_policy.policy(discovered_major=236)
    assert majors == (195, 236)
    assert shared == ((195, 255),)


def test_default_program_arguments_are_the_old_policy(environment):
    """native 拿到的策略参数必须等于旧版行为（不受 major 0 影响）。"""
    assert bpf_policy.native_arguments(None) == [
        '--managed-majors', '195',
        '--shared-devices', '195:255',
    ]
    # CPU-only 但旧路径仍然加载 BPF: major 0 不能抹掉 195。
    assert bpf_policy.native_arguments(0) == [
        '--managed-majors', '195',
        '--shared-devices', '195:255',
    ]
    assert bpf_policy.native_arguments(236) == [
        '--managed-majors', '195,236',
        '--shared-devices', '195:255',
    ]


def test_discovered_major_already_in_default_is_deduped(environment):
    assert bpf_policy.policy(discovered_major=195) == ((195,), ((195, 255),))


# ── 显式空值 vs 未配置 ───────────────────────────────────────────


def test_explicit_empty_major_list_means_no_extra_major(environment):
    environment.set(managed='')
    majors, shared = bpf_policy.policy(discovered_major=None)
    assert majors == ()
    assert shared == ((195, 255),)
    assert bpf_policy.native_arguments(None) == [
        '--managed-majors', '', '--shared-devices', '195:255',
    ]


def test_explicit_empty_shared_list_means_no_shared_exception(environment):
    environment.set(shared='')
    majors, shared = bpf_policy.policy(discovered_major=None)
    assert majors == (195,)
    assert shared == ()
    assert bpf_policy.native_arguments(None)[-2:] == ['--shared-devices', '']


def test_explicit_empty_lists_only_judge_the_discovered_major(environment):
    environment.set(managed='', shared='')
    assert bpf_policy.native_arguments(236) == [
        '--managed-majors', '236', '--shared-devices', '',
    ]
    assert bpf_policy.native_arguments(None) == [
        '--managed-majors', '', '--shared-devices', '',
    ]
    assert bpf_policy.policy(discovered_major=None) == ((), ())


def test_removing_the_key_falls_back_to_the_default(environment):
    environment.set(managed='', shared='')
    assert bpf_policy.policy(None) == ((), ())
    environment.unset('managed', 'shared')
    assert bpf_policy.policy(None) == ((195,), ((195, 255),))


# ── 显式配置 ─────────────────────────────────────────────────────


def test_explicit_lists_are_normalised(environment):
    environment.set(managed='236, 195,236', shared='236:0, 195:255,236:0')
    assert bpf_policy.policy(None) == ((195, 236), ((195, 255), (236, 0)))
    assert bpf_policy.policy(7) == ((7, 195, 236), ((195, 255), (236, 0)))


def test_whitespace_is_a_separator_too(environment):
    environment.set(managed='195 236', shared='195:255 236:0')
    assert bpf_policy.policy(None) == ((195, 236), ((195, 255), (236, 0)))


def test_shared_device_may_name_an_unknown_vendor(environment):
    """共享设备不需要和受管 major 同厂商，也不要求出现在受管清单里。"""
    environment.set(managed='937', shared='937:255')
    assert bpf_policy.policy(None) == ((937,), ((937, 255),))


def test_uint32_boundaries_are_accepted(environment):
    environment.set(managed='4294967295', shared='4294967295:4294967295')
    assert bpf_policy.policy(None) == (
        (4294967295,), ((4294967295, 4294967295),))


# ── 错误与超限 ───────────────────────────────────────────────────


@pytest.mark.parametrize('value', ['abc', '-1', '4294967296', '195,,abc', '1.5'])
def test_bad_major_values_are_rejected(environment, value):
    environment.set(managed=value)
    with pytest.raises(ConfigError):
        bpf_policy.policy(None)


def test_zero_major_is_rejected_with_a_pointer_to_the_explicit_empty_form(
        environment):
    """0 是旧版"没有受管设备"的写法；关闭清单要用显式空值。"""
    environment.set(managed='0')
    with pytest.raises(ConfigError, match='留空'):
        bpf_policy.policy(None)


@pytest.mark.parametrize('value', ['195', '195:', ':255', '195:*', '195:255:1', 'a:b'])
def test_non_exact_shared_devices_are_rejected(environment, value):
    environment.set(shared=value)
    with pytest.raises(ConfigError):
        bpf_policy.policy(None)


def test_shared_device_with_major_zero_is_rejected(environment):
    environment.set(shared='0:255')
    with pytest.raises(ConfigError, match='留空'):
        bpf_policy.policy(None)


def test_capacity_is_counted_after_normalisation(environment):
    at_limit = ','.join(str(100 + index) for index in range(bpf_policy.MAX_MANAGED_MAJORS))
    # 重复项不该占用名额：原始 32 项、规范化后 16 项。
    environment.set(managed=','.join([at_limit, at_limit]))
    majors, _shared = bpf_policy.policy(None)
    assert len(majors) == bpf_policy.MAX_MANAGED_MAJORS

    environment.set(managed=f'{at_limit},999')
    with pytest.raises(ConfigError, match='上限'):
        bpf_policy.policy(None)


def test_shared_capacity_is_counted_after_normalisation(environment):
    at_limit = ','.join(
        f'{200 + index}:0' for index in range(bpf_policy.MAX_SHARED_DEVICES))
    environment.set(shared=f'{at_limit},{at_limit}')
    _majors, shared = bpf_policy.policy(None)
    assert len(shared) == bpf_policy.MAX_SHARED_DEVICES

    environment.set(shared=f'{at_limit},200:1')
    with pytest.raises(ConfigError, match='上限'):
        bpf_policy.policy(None)


def test_discovered_major_counts_towards_the_managed_limit(environment):
    """并集之后的集合才是容量口径 —— 发现的 major 也算一项。"""
    full = [str(100 + index) for index in range(bpf_policy.MAX_MANAGED_MAJORS - 1)]
    environment.set(managed=','.join(full))
    # 15 项 + 发现的 999 = 16 项，恰好在上限。
    assert len(bpf_policy.policy(999)[0]) == bpf_policy.MAX_MANAGED_MAJORS
    # 配置本身占满 16 项时，再并上发现的 major 就超限，失败而不是丢掉某一项。
    environment.set(managed=f"{','.join(full)},999")
    with pytest.raises(ConfigError, match='上限'):
        bpf_policy.policy(998)


def test_protected_devices_must_be_managed_and_not_shared(environment):
    with pytest.raises(ConfigError, match='major'):
        bpf_policy.full_policy(None, [(236, 0)])
    with pytest.raises(ConfigError, match='共享'):
        bpf_policy.full_policy(None, [(195, 255)])


def test_protected_devices_are_normalised_separately_from_rodata(environment):
    majors, shared, protected = bpf_policy.full_policy(
        None, [(195, 2), (195, 1), (195, 2)])
    assert majors == (195,)
    assert shared == ((195, 255),)
    assert protected == ((195, 1), (195, 2))
    assert bpf_policy.native_arguments(None, []) == [
        '--managed-majors', '195', '--shared-devices', '195:255',
    ]
    assert bpf_policy.native_arguments(None, [(195, 1), (195, 2)]) == [
        '--managed-majors', '195', '--shared-devices', '195:255',
        '--protected-devices', '195:1,195:2',
    ]

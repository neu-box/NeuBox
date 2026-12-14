"""BPF 受管范围策略：由部署配置算出，只有数字，没有厂商分支。

BPF 程序本身不认识任何厂商常量 —— 它只按 ``.rodata`` 里的一份清单回答
"这个 major 受管吗"和"这张卡是共享的吗"。清单在这里算出来，通过 native CLI
的私有参数传下去。

两个键的语义都是"未配置 → 用默认值；显式空值 → 空清单"：

* ``NEU_BOX_BPF_EXTRA_MAJORS``：额外受管的 major。默认 ``195``；
* ``NEU_BOX_BPF_SHARED_DEVICES``：精确共享的设备 ``major:minor``。默认
  ``195:255``。

默认值让"配置里没有这两个键"的老部署与旧版 BPF 完全等价：旧版硬编码
``195`` 受管、``195:255`` 共享，并且在发现 major 为 0 时仍然管控 195。

**受管范围不是可分配设备**：实际能分到哪几张卡仍由
``devices.discover_nodes()`` / ``NEU_BOX_DEVICE_FILTER`` 决定，这里只决定
BPF 判定覆盖哪些设备号。
"""

from __future__ import annotations

import os
from os import environ as _process_environ
from typing import Iterable, List, Tuple

from neu_box.config import ConfigError

# 与 native/sandbox/src/sandbox.hpp 的 kMaxManagedMajors / kMaxSharedDevices
# 一致。超限一律失败，绝不截断 —— 截断的清单会让剩下的设备变成"范围外放行"。
MAX_MANAGED_MAJORS = 16
MAX_SHARED_DEVICES = 16
MAX_PROTECTED_DEVICES = 16

EXTRA_MAJORS_ENV = 'NEU_BOX_BPF_EXTRA_MAJORS'
SHARED_DEVICES_ENV = 'NEU_BOX_BPF_SHARED_DEVICES'
PROTECTED_DEVICES_ENV = 'NEU_BOX_PROTECTED_DEVICES'

DEFAULT_EXTRA_MAJORS = '195'
DEFAULT_SHARED_DEVICES = '195:255'

_UINT32_MAX = 4294967295


def _configured_text(name: str, default: str) -> str:
    """读取配置值；未配置时返回默认值。

    必须区分"未配置"和"显式空值"：前者用默认值（兼容既有部署），后者表示
    这台机器不需要这一项。直接读进程环境，不经过模块级的 ``os``，因为
    ``devices.py`` 的测试会替换那个名字。
    """
    raw = _process_environ.get(name)
    if raw is None:
        return default
    # 与 config.env_text 同样的引号/空白处理，但不把空值折叠成默认值。
    return raw.strip().strip('"').strip("'")


def _tokens(text: str) -> List[str]:
    return [token for token in text.replace(',', ' ').split() if token]


def _parse_uint32(text: str, description: str) -> int:
    try:
        value = int(text, 10)
    except ValueError as exc:
        raise ConfigError(f'非法{description}: {text!r}') from exc
    if value < 0 or value > _UINT32_MAX:
        raise ConfigError(f'{description}超出 uint32 范围: {text!r}')
    return value


def parse_majors(text: str) -> List[int]:
    """``"195,236"`` → ``[195, 236]``；空串 → 空清单。"""
    majors = []
    for token in _tokens(text):
        major = _parse_uint32(token, '受管 major ')
        if major == 0:
            # 0 是"没有受管设备"的旧写法，不是真实的设备 major。显式空清单才
            # 是关闭受管范围的表达方式。
            raise ConfigError(
                f'{EXTRA_MAJORS_ENV} 不接受 0（0 表示没有受管设备）；'
                f'关闭额外受管 major 请显式留空')
        majors.append(major)
    return majors


def parse_shared_devices(text: str) -> List[Tuple[int, int]]:
    """``"195:255,236:0"`` → ``[(195, 255), (236, 0)]``；空串 → 空清单。

    只接受精确 ``major:minor``：通配（``195:*``）或裸 major 都会被拒绝，
    否则"共享这张卡"会变成一条范围极大的放行规则。
    """
    devices = []
    for token in _tokens(text):
        if token.count(':') != 1:
            raise ConfigError(f'非法共享设备（需要精确 major:minor）: {token!r}')
        major_text, minor_text = token.split(':', 1)
        major = _parse_uint32(major_text, '共享设备 major ')
        minor = _parse_uint32(minor_text, '共享设备 minor ')
        if major == 0:
            raise ConfigError(
                f'{SHARED_DEVICES_ENV} 不接受 major 0: {token!r}；'
                f'关闭共享例外请显式留空')
        devices.append((major, minor))
    return devices


def normalize(majors: Iterable[int],
              shared: Iterable[Tuple[int, int]],
              protected: Iterable[Tuple[int, int]] = (),
              ) -> Tuple[Tuple[int, ...],
                         Tuple[Tuple[int, int], ...],
                         Tuple[Tuple[int, int], ...]]:
    """去重排序并按最终集合校验容量。容量按规范化后的条数算。"""
    normalized_majors = tuple(sorted({int(major) for major in majors}))
    normalized_shared = tuple(sorted({(int(major), int(minor))
                                      for major, minor in shared}))
    normalized_protected = tuple(sorted({(int(major), int(minor))
                                        for major, minor in protected}))
    if len(normalized_majors) > MAX_MANAGED_MAJORS:
        raise ConfigError(
            f'受管 major 超过上限 {MAX_MANAGED_MAJORS} 项: 实际 '
            f'{len(normalized_majors)} 项 ({list(normalized_majors)})')
    if len(normalized_shared) > MAX_SHARED_DEVICES:
        raise ConfigError(
            f'共享设备超过上限 {MAX_SHARED_DEVICES} 项: 实际 '
            f'{len(normalized_shared)} 项 ({list(normalized_shared)})')
    if len(normalized_protected) > MAX_PROTECTED_DEVICES:
        raise ConfigError(
            f'保护设备超过上限 {MAX_PROTECTED_DEVICES} 项: 实际 '
            f'{len(normalized_protected)} 项 ({list(normalized_protected)})')
    managed = set(normalized_majors)
    shared_set = set(normalized_shared)
    for major, minor in normalized_protected:
        if major not in managed:
            raise ConfigError(
                f'保护设备的 major 不在受管清单内，BPF 不会拦截: {major}:{minor}')
        if (major, minor) in shared_set:
            raise ConfigError(
                f'保护设备同时被声明为共享设备，保护会被绕过: {major}:{minor}')
    return normalized_majors, normalized_shared, normalized_protected


def full_policy(discovered_major: int | None,
                protected_devices: Iterable[Tuple[int, int]] = (),
                ) -> Tuple[Tuple[int, ...], Tuple[Tuple[int, int], ...],
                           Tuple[Tuple[int, int], ...]]:
    """算出 ``(受管 major, 共享设备, 保护设备)`` 三份规范化清单。"""
    majors = parse_majors(_configured_text(EXTRA_MAJORS_ENV, DEFAULT_EXTRA_MAJORS))
    shared = parse_shared_devices(
        _configured_text(SHARED_DEVICES_ENV, DEFAULT_SHARED_DEVICES))
    if discovered_major:
        majors.append(int(discovered_major))
    return normalize(majors, shared, protected_devices)


def policy(discovered_major: int | None) -> Tuple[
        Tuple[int, ...], Tuple[Tuple[int, int], ...]]:
    """Backward-compatible ``(受管 major, 共享设备)`` view.

    ``discovered_major`` 是 ``NEU_BOX_DEVICE_FILTER`` 扫出来的单一 major，
    没有受管设备时是 ``None``（或 0）。它只是默认值的一部分：
    ``受管集合 = {discovered} ∪ extra``。
    """
    majors, shared, _protected = full_policy(discovered_major)
    return majors, shared


def native_arguments(
    discovered_major: int | None,
    protected_devices: Iterable[Tuple[int, int]] = (),
) -> List[str]:
    """native CLI 的私有策略参数（必须排在子命令之前）。

    显式空清单会变成 ``''``：它是"没有这一项"，而不是"没配"。保护设备参数
    只在启用时出现；缺失即空清单，保持旧配置的初始加载参数不变。
    """
    majors, shared, protected = full_policy(discovered_major, protected_devices)
    arguments = [
        '--managed-majors', ','.join(str(major) for major in majors),
        '--shared-devices', ','.join(f'{major}:{minor}'
                                     for major, minor in shared),
    ]
    if protected:
        arguments.extend([
            '--protected-devices',
            ','.join(f'{major}:{minor}' for major, minor in protected),
        ])
    return arguments

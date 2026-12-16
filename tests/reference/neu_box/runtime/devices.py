"""设备发现与外部占用采样。

"这台机器上有哪些受管卡"（扫 /dev 按 filter 匹配）和"卡上现在有谁"（跑
配置的信息脚本）—— 都是宿主机能力。给谁哪几张的决定不在这里（在
``scheduling/resources.py``）。
"""

from __future__ import annotations

import json
import logging
import os
from os import environ as _process_environ
from pathlib import Path
import re
import stat
import subprocess
from typing import List

from neu_box.config import env_text
from neu_box.runtime.libraries import sanitize_execution_environment

logger = logging.getLogger(__name__)


def scan_nodes(root: str = '/dev') -> List[tuple]:
    """扫描**受管设备节点**（"这台机器上有几张卡"），返回 [(路径, "major:minor"), ...]。

    这是**分配口径**: ``discover_nodes`` / 资源记账 / ``_device_major`` 都
    以它为准，所以这里只认 ``NEU_BOX_DEVICE_FILTER`` 匹配到的卡本身。容器要
    挂的辅助节点（manager / hdc / devmm_svm）**不在这里** —— 它们不是卡，
    混进来会让资源账多算出几张卡，见 :func:`node_paths`。

    .env 配置示例:
      device_filter=nvidia[0-9]+     # 只匹配 nvidia0, nvidia1, ...
      device_filter=davinci[0-9]+   # 只匹配 davinci0, davinci1, ...
    """
    pattern = env_text("NEU_BOX_DEVICE_FILTER")
    regex = re.compile(pattern) if pattern else None
    if not regex:
        return []

    nodes = []
    try:
        for entry in os.listdir(root):
            path = os.path.join(root, entry)
            try:
                if not regex.fullmatch(entry):
                    continue
                status = os.stat(path)
                if not stat.S_ISCHR(status.st_mode):
                    continue
                nodes.append((
                    path,
                    f"{os.major(status.st_rdev)}:"
                    f"{os.minor(status.st_rdev)}",
                ))
            except OSError:
                continue
    except OSError:
        pass
    nodes.sort(key=lambda item: int(item[1].split(':')[1]))
    return nodes


# 容器要挂、但**不是卡**的辅助设备节点。默认是**空**（NVIDIA 口径）。
#
# 空默认是因为新装/未显式指定的机器以 NVIDIA 为目标：官方 Container Toolkit
# 自己注入 /dev/nvidia* 与驱动库，不需要额外的辅助节点。用
# ``NEU_BOX_AUXILIARY_DEVICES`` 显式声明（逗号或空白分隔的节点名）。
#
# 昇腾节点必须**显式**配置下面的清单，它不再是泛用默认值：Ascend Docker Runtime
# 和官方容器示例都是把这三个和 davinciN 一起 ``--device`` / ``devices:`` 挂进去
# —— 驱动初始化（device manager / DCMI）要 ``davinci_manager``，SVM 内存要
# ``devmm_svm``，host-device 通道要 ``hisi_hdc``。缺了它们，容器里的第一次 NPU
# 初始化就失败（``execution/docker.py`` 模块注释里说的"驱动本身又必须拿到
# manager / hdc"）。写法：
#
#   NEU_BOX_AUXILIARY_DEVICES=davinci_manager,devmm_svm,hisi_hdc
#
# 它们**不能**进 ``NEU_BOX_DEVICE_FILTER``: 那个 filter 同时是分配口径，
# ``davinci_manager`` 会被记成多出来的一张卡。
AUXILIARY_DEVICE_NAMES: tuple = ()

# 包里选中的 Worker 默认配置模板（RPM 按 profile 装这一份）。它只用来给**没有
# 显式配置**的键补默认值，绝不写回 os.environ：旧 worker.env 的小写别名迁移
# 由 setup 的 migrate_config 负责，先把 canonical 默认值塞进环境会挡住它。
PACKAGED_WORKER_DEFAULT = Path('/usr/share/neu-box/worker.env.example')


def _packaged_worker_default(key: str) -> str | None:
    """从包内选中的 Worker 默认模板里取一个键；文件不在/没有这个键返回 None。"""
    try:
        text = PACKAGED_WORKER_DEFAULT.read_text(encoding='utf-8')
    except (OSError, UnicodeError):
        return None
    for line in text.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith('#') or '=' not in stripped:
            continue
        name, value = stripped.split('=', 1)
        if name.strip() != key:
            continue
        return value.strip().strip('"').strip("'")
    return None


def auxiliary_device_names() -> tuple:
    """返回生效的辅助节点名清单。

    ``NEU_BOX_AUXILIARY_DEVICES`` 是**可替换机制**，取值顺序：

      1. 进程环境/生效的 worker.env（``load_role_environment`` 已经把它加载
         进来）；
      2. 都没有时，用包里**选中的** Worker 默认模板
         （``/usr/share/neu-box/worker.env.example``，RPM 按 profile 装）；
      3. 模板也不可用时，模块自己的默认值（空）。

    所以 NVIDIA profile 的机器缺这个键 = 空清单，Ascend profile 的机器缺这个键
    = 三个管理设备。昇腾节点仍应显式写它（升级时旧 worker.env 被
    %config(noreplace) 保留，不会自动获得新默认值）。

    第 2 层只读文件、不写 os.environ：旧 worker.env 的小写别名迁移不能先被
    canonical 默认值挡住。

    这里的值只影响**挂载口径**（容器 ``--device`` 挂哪些节点），不影响分配口径
    （``scan_nodes`` / ``discover_nodes`` 只认 filter 匹配到的卡）。辅助节点永远
    不会因为出现在这个清单里而被记成一张卡。
    """
    # 直接读进程环境，不走本模块的 ``os``：测试会把这个模块的 ``os`` 换成只实现
    # listdir/stat 的替身，而"配没配这个键"是真实环境的事。
    raw = _process_environ.get('NEU_BOX_AUXILIARY_DEVICES')
    if raw is None:
        raw = _packaged_worker_default('NEU_BOX_AUXILIARY_DEVICES')
    if raw is None:
        return AUXILIARY_DEVICE_NAMES
    raw = raw.strip().strip('"').strip("'")
    # 显式空串 = 这台机器没有辅助节点。
    return tuple(
        name for name in re.split(r'[,\s]+', raw.strip()) if name
    )


def auxiliary_node_paths(root: str = '/dev') -> List[str]:
    """辅助节点的真实路径；只返回**存在且是字符设备**的那些。

    按名字逐个 ``stat``，不套 filter: 它们本来就匹配不上
    ``davinci[0-9]+``，而这正是这个函数存在的理由。节点不在（非昇腾机器 /
    驱动没装管理设备）就跳过，不影响受管卡。
    """
    paths = []
    for name in auxiliary_device_names():
        path = os.path.join(root, name)
        try:
            status = os.stat(path)
        except OSError:
            continue
        if stat.S_ISCHR(status.st_mode):
            paths.append(path)
    return paths


def discover_nodes(root: str = '/dev') -> List[str]:
    """返回受管**卡**的 major:minor 列表，如 ["195:0", "195:1", ...]。"""
    return [device for _path, device in scan_nodes(root)]


def node_paths(root: str = '/dev') -> List[str]:
    """容器 ``--device`` 要挂的节点路径 = 受管卡 + 辅助节点。

    容器拿到全部受管节点: 强制点是 BPF 对 davinciN 的 open 判定，不是
    "节点在不在容器的 /dev 里"；而驱动本身又必须拿到 manager / hdc 才
    能初始化。给全量不削弱隔离，反而免掉了"最小挂载集"这种依赖驱动
    内部行为的假设。

    这是**挂载口径**，和 ``scan_nodes`` 的分配口径是两个集合: 后者只数卡，
    前者还要带上辅助节点。辅助节点是别的 major（实测 234 卡 / 235 manager /
    510 hdc / 511 svm），默认不在 BPF 的受管 major 清单里（清单外的设备一律
    放行），所以给出去不削弱 davinciN 那层强制。受管卡一张都没有时返回空 ——
    没有受管 major 就没有 BPF，此时一个设备节点都不该给。

    ``NEU_BOX_BPF_EXTRA_MAJORS`` 可以把额外 major 加进 BPF 的判定范围，
    但那是**判定范围**，不是分配范围: 它们仍然不算卡。
    """
    nodes = [path for path, _device in scan_nodes(root)]
    if not nodes:
        return []
    # 去重：``NEU_BOX_AUXILIARY_DEVICES`` 是运维手写的，把一张卡的名字也放进去
    # 是很容易犯的错 —— 重复的 ``--device`` 没有意义，也不该让 Docker 那边看到。
    merged = list(nodes)
    for path in auxiliary_node_paths(root):
        if path not in merged:
            merged.append(path)
    return merged


def info_script_data(timeout: float = 10, details: bool = False) -> dict | None:
    """跑设备信息脚本并返回解析后的 JSON 对象；失败返回 ``None``。

    这是**原始采集**，不做 ``total``/``busy_ids`` 语义判断；分配路径
    (:func:`external_busy`) 与展示路径 (:mod:`neu_box.runtime.telemetry`)
    共用它，但各自保留自己的新鲜度/失败策略。``timeout`` 必须是有界正数。

    ``details=False`` 是默认的轻量口径：分配路径每次都要跑脚本，不能为
    展示多付一次厂商进程查询；``details=True`` 通过环境变量
    ``NEU_BOX_DEVICE_INFO_DETAILS=1`` 请求明细。这里**不改变 argv**，所以只接受
    无参数调用的旧自定义脚本仍然可用（它会忽略该环境变量，只返回旧协议）。
    最小口径显式写 0，避免父进程环境里的值让分配路径意外多跑查询。
    """
    path = env_text("NEU_BOX_DEVICE_INFO_SCRIPT")
    if not path:
        logger.error('未配置 NEU_BOX_DEVICE_INFO_SCRIPT')
        return None
    try:
        environment = sanitize_execution_environment(dict(_process_environ))
        environment['NEU_BOX_DEVICE_INFO_DETAILS'] = '1' if details else '0'
        output = subprocess.check_output(
            [path], timeout=timeout, stderr=subprocess.DEVNULL,
            env=environment,
        )
        data = json.loads(output.decode())
        if not isinstance(data, dict):
            raise ValueError('脚本输出不是 JSON 对象')
        return data
    except Exception as exc:
        logger.error('设备状态脚本失败: %s', exc)
        return None


def external_busy() -> set[str] | None:
    """跑配置的信息脚本，返回沙盒外已占用的设备；**查不到返回 None**。

    每次都重新跑脚本，不缓存 —— 外部占用是别人正在用的卡，拿旧结果当准
    会把卡分重。

    查不到 = 没配脚本 / 脚本失败 / 超时 / 返回 total=0。调用方必须当成
    "这台机器现在没有空闲卡"处理（fail-closed）
    """
    managed = set(discover_nodes())
    data = info_script_data()
    if data is None:
        return None
    try:
        # 有受管设备时脚本必须报出 total>0；否则视为查询失败（
        # npu-smi 不可用时脚本会输出 {"total":0,...}）。
        if managed and int(data.get('total', 0)) <= 0:
            logger.error('设备状态脚本返回 total=0，视为查询失败')
            return None
        busy = {
            device for device in managed
            if int(device.split(':', 1)[1]) in {
                int(value) for value in data.get('busy_ids', [])
            }
        }
        return busy
    except Exception as exc:
        logger.error('设备状态脚本失败: %s', exc)
        return None

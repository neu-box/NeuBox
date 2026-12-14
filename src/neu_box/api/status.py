"""Worker 节点状态 HTTP API：/status，以及它要的节点快照。（/healthz 在 app.py）"""

from __future__ import annotations

import logging

import psutil
from flask import Blueprint

from neu_box import API_VERSION
from neu_box.runtime import devices, telemetry
from neu_box.runtime.sandbox import SbxManager
from neu_box.scheduling import resources
from neu_box.scheduling.queue import TaskQueue

logger = logging.getLogger(__name__)

status_bp = Blueprint('status', __name__)


class NodeManager:
    """节点快照：CPU / 内存 / 设备空闲数 / 活跃沙盒数。

    只读汇总 —— 数据都来自 SbxManager 和 TaskQueue，自己不持有状态。
    """

    _instance = None

    def __init__(self):
        self._total_cpu = psutil.cpu_count(logical=True) or 0

    @classmethod
    def get_instance(cls) -> 'NodeManager':
        if cls._instance is None:
            cls._instance = cls()
        return cls._instance

    def cpu_info(self) -> tuple[int, float]:
        psutil.cpu_percent(interval=0.05)
        usage = psutil.cpu_percent(interval=0.05)
        return self._total_cpu, max(0.0, 100.0 - usage)

    @staticmethod
    def mem_info() -> tuple[int, int]:
        memory = psutil.virtual_memory()
        return memory.total, memory.available

    @staticmethod
    def device_info(telemetry_info: dict | None = None) -> dict:
        """旧字段 ``dev_status``：展示口径，不再在 HTTP 请求里重跑厂商脚本。

        数据来自缓存快照 + 当次 DB 预留读取。缓存过期/厂商不可用/预留读不到
        时一律按忙（unknown -> 1），绝不因为展示缓存把卡报成空闲。真正的
        分配准入仍在 :mod:`neu_box.scheduling.resources`，它继续每次干净重采
        ``devices.external_busy()``，与这里完全独立。
        """
        managed = devices.discover_nodes()
        minors = sorted({int(device.split(':')[1]) for device in managed})
        if not minors:
            return {'total': 0, 'idle': 0, 'dev_status': {}}

        try:
            allocated = {
                int(device.split(':', 1)[1])
                for device in resources.allocated_devices()
            }
            allocations_known = True
        except Exception:
            logger.exception('读取沙盒设备预留失败，状态按未知占用处理')
            allocated = set()
            allocations_known = False

        snapshot = telemetry_info
        if not isinstance(snapshot, dict):
            snapshot = NodeManager.telemetry_info()
        cards = {}
        for card in snapshot.get('devices') or []:
            try:
                cards[int(card['minor'])] = card
            except (KeyError, TypeError, ValueError):
                continue
        conservative = (
            not allocations_known
            or snapshot.get('available') is not True
            or bool(snapshot.get('stale'))
        )
        status = {}
        for minor in minors:
            card = cards.get(minor)
            if not allocations_known or minor in allocated:
                busy = 1
            elif conservative or card is None:
                busy = 1
            elif card.get('scheduler_free') is True:
                busy = 0
            else:
                busy = 1
            status[minor] = busy
        return {
            'total': len(minors),
            'idle': sum(value == 0 for value in status.values()),
            'dev_status': status,
        }

    @staticmethod
    def active_sandbox_count() -> int:
        try:
            return len(SbxManager.get_instance().list_sandboxes_via_native())
        except Exception:
            return 0

    @staticmethod
    def telemetry_info() -> dict:
        """展示用设备明细；任何异常都不能拖垮分配视角的 /status。"""
        try:
            return telemetry.get_snapshot()
        except Exception:
            logger.exception('读取设备遥测失败')
            return {
                'available': False,
                'reason': 'collection_failed',
                'vendor': None,
                'collected_at': None,
                'devices': [],
                'age_seconds': None,
                'stale': None,
            }

    def collect_status(self) -> dict:
        total_cpu, idle_cpu = self.cpu_info()
        total_mem, idle_mem = self.mem_info()
        telemetry_info = self.telemetry_info()
        node_devices = self.device_info(telemetry_info)
        return {
            'status': 'online',
            'total_cpu': total_cpu,
            'idle_cpu': round(idle_cpu, 1),
            'total_mem': total_mem,
            'idle_mem': idle_mem,
            'total_devices': node_devices['total'],
            'idle_devices': node_devices['idle'],
            'dev_status': node_devices['dev_status'],
            # 附加字段：旧客户端忽略即可；分配判定始终用上面的 dev_status。
            'device_telemetry': telemetry_info,
            'active_sandboxes': self.active_sandbox_count(),
            'maintenance': TaskQueue.get_instance().maintenance_status(),
            'api_version': API_VERSION,
        }


@status_bp.route('/status', methods=['GET'])
def node_status():
    return NodeManager.get_instance().collect_status(), 200

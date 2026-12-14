"""设备明细 API：每张物理卡的显存/利用率/实际用户/NeuBox 预留。

与 ``/status`` 的 ``dev_status`` 区别：

* ``/status.dev_status`` 是分配视角的忙/闲（干净重采、失败 fail-closed）；
* ``/devices`` 是展示视角的缓存明细，带采集时间/新鲜度，**不参与准入**。

``?refresh=1`` 只用于管理员/CLI 显式刷新；普通 WebUI 轮询走缓存，避免每个
请求都启动厂商工具。单次采集上限由 NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT
控制（1..30 秒；NVIDIA profile 为 10 秒，Ascend 为 3 秒）。
"""

from __future__ import annotations

from flask import Blueprint, request

from neu_box.runtime import telemetry

devices_bp = Blueprint('devices', __name__)


@devices_bp.route('/devices', methods=['GET'])
def device_telemetry():
    refresh = request.args.get('refresh', '').lower() in {'1', 'true', 'yes'}
    return telemetry.get_snapshot(force=refresh), 200

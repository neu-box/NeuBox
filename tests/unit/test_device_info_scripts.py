"""设备信息脚本的向后兼容 + 明细协议 fixture。

只跑 bash + 假厂商命令 + 假 /proc、/dev；不需要真卡、root 或 nvidia-smi。
"""

import json
import os
from pathlib import Path
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[2]
GPU_SCRIPT = ROOT / 'src/neu_box/resources/info/gpu_info.sh'
NPU_SCRIPT = ROOT / 'src/neu_box/resources/info/npu_info.sh'


def _env(tmp_path, extra=None):
    environment = os.environ.copy()
    environment.update(extra or {})
    return environment


def _make_executable(path: Path, text: str):
    path.write_text(text, encoding='utf-8')
    path.chmod(0o755)


def _run(script: Path, environment: dict, *args: str):
    result = subprocess.run(
        ['bash', str(script), *args],
        check=True, capture_output=True, text=True, env=environment,
        timeout=10,
    )
    return json.loads(result.stdout)


# ── NVIDIA ───────────────────────────────────────────────────


def _nvidia_fixture(tmp_path, proc_cards, gpu_rows, compute_rows,
                    compute_fails=False):
    proc_root = tmp_path / 'proc'
    for pci, minor in proc_cards.items():
        info_dir = proc_root / pci
        info_dir.mkdir(parents=True)
        (info_dir / 'information').write_text(
            f'Device Minor: {minor}\n', encoding='utf-8')
    gpu_fixture = tmp_path / 'gpu.csv'
    gpu_fixture.write_text('\n'.join(gpu_rows) + '\n', encoding='utf-8')
    compute_fixture = tmp_path / 'compute.csv'
    compute_fixture.write_text('\n'.join(compute_rows) + '\n', encoding='utf-8')
    calls = tmp_path / 'calls.txt'
    fake_bin = tmp_path / 'bin'
    fake_bin.mkdir()
    _make_executable(fake_bin / 'nvidia-smi', '''#!/bin/bash
printf '%s\\n' "$*" >> "$CALLS"
case "$*" in
  *query-compute-apps*)
    if [ "${COMPUTE_FAIL:-0}" = "1" ]; then exit 1; fi
    cat "$COMPUTE_FIXTURE"
    ;;
  *)
    cat "$GPU_FIXTURE"
    ;;
esac
''')
    environment = _env(tmp_path, {
        'PATH': f'{fake_bin}:{os.environ.get("PATH", "")}',
        'NVIDIA_PROC_ROOT': str(proc_root),
        'GPU_FIXTURE': str(gpu_fixture),
        'COMPUTE_FIXTURE': str(compute_fixture),
        'COMPUTE_FAIL': '1' if compute_fails else '0',
        'CALLS': str(calls),
    })
    return environment, calls


def test_nvidia_minimal_output_preserves_old_shape_and_skips_process_query(tmp_path):
    environment, calls = _nvidia_fixture(
        tmp_path,
        {'0000:3b:00.0': 0},
        ['0000:3B:00.0, GPU-aaa, 24576, 1024, 37'],
        ['GPU-aaa, 1234, 512'],
    )

    result = _run(GPU_SCRIPT, environment)

    assert result == {'total': 1, 'idle': 0, 'busy_ids': [0]}
    assert 'query-compute-apps' not in calls.read_text(encoding='utf-8')


def test_nvidia_details_keep_hidden_cards_unknown_not_free(tmp_path):
    environment, _calls = _nvidia_fixture(
        tmp_path,
        {'0000:3b:00.0': 0, '0000:3c:00.0': 1},
        ['0000:3B:00.0, GPU-aaa, 24576, 1024, 37'],
        ['GPU-aaa, 1234, 512', 'GPU-aaa, 1235, 256'],
    )

    result = _run(GPU_SCRIPT, environment, '--details')

    assert result['busy_ids'] == [0, 1]
    cards = {card['minor']: card for card in result['devices']}
    visible = cards[0]
    assert visible['pci_bus_id'] == '3b:00.0'
    assert visible['uuid'] == 'GPU-aaa'
    assert visible['visible'] is True
    assert visible['mapping_certain'] is True
    assert visible['memory_total_mb'] == 24576
    assert visible['memory_used_mb'] == 1024
    assert visible['utilization_percent'] == 37
    assert visible['processes_known'] is True
    assert visible['processes_coverage'] == 'compute'
    assert [process['pid'] for process in visible['processes']] == [1234, 1235]

    hidden = cards[1]
    assert hidden['visible'] is False
    assert hidden['busy'] is True
    assert hidden['memory_total_mb'] is None
    assert hidden['memory_used_mb'] is None
    assert hidden['utilization_percent'] is None
    # 不可见的卡不能因为进程表为空而被当成"没有用户"。
    assert hidden['processes_known'] is False
    assert hidden['processes'] == []


def test_nvidia_na_values_are_unknown_not_zero_and_failed_process_query_is_unknown(tmp_path):
    environment, _calls = _nvidia_fixture(
        tmp_path,
        {'0000:3b:00.0': 0},
        ['0000:3B:00.0, GPU-aaa, N/A, N/A, [N/A]'],
        [],
        compute_fails=True,
    )

    result = _run(GPU_SCRIPT, environment, '--details')
    card = result['devices'][0]

    assert card['memory_total_mb'] is None
    assert card['memory_used_mb'] is None
    assert card['utilization_percent'] is None
    assert card['processes_known'] is False
    assert card['processes_coverage'] is None
    # 指标未知时不能报空闲。
    assert result['idle'] == 0
    assert result['busy_ids'] == [0]


# ── Ascend ───────────────────────────────────────────────────

_NPU_OUTPUT = '''+------------------------------------------------------------------------------------------------+
| npu-smi 23.0.3                   Version: 23.0.3                                               |
+---------------------------+---------------+----------------------------------------------------+
| NPU     Name              | Health        | Power(W)    Temp(C)           Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB)  HBM-Usage(MB)         |
+===========================+===============+====================================================+
| 0       910B1             | OK            | 93.6        35                0    / 0             |
| 0                         | 0000:C1:00.0  | 25          0    / 0          4313 / 65536        |
+===========================+===============+====================================================+
| 1       910B1             | OK            | 88.1        36                0    / 0             |
| 0                         | 0000:C2:00.0  | 0           0    / 0          512 / 65536         |
+===========================+===============+====================================================+
| NPU     Chip        Process id      Process name       Process memory(MB)                     |
+===========================+===============+====================================================+
| 0       0           4321            python             1024                                     |
| 0       0           4322            python             256                                      |
| No running processes found in NPU 1                                                           |
+===========================+===============+====================================================+
'''


def _npu_fixture(tmp_path, devices, output):
    device_root = tmp_path / 'dev'
    device_root.mkdir()
    for npu_id in devices:
        (device_root / f'davinci{npu_id}').touch()
    output_file = tmp_path / 'npu.txt'
    output_file.write_text(output, encoding='utf-8')
    fake_bin = tmp_path / 'bin'
    fake_bin.mkdir()
    _make_executable(fake_bin / 'npu-smi', '#!/bin/bash\ncat "$NPU_SMI_FIXTURE"\n')
    environment = _env(tmp_path, {
        'PATH': f'{fake_bin}:{os.environ.get("PATH", "")}',
        'NPU_DEVICE_ROOT': str(device_root),
        'NPU_SMI_FIXTURE': str(output_file),
    })
    return environment


def test_npu_minimal_output_preserves_old_shape(tmp_path):
    environment = _npu_fixture(tmp_path, [0, 1], _NPU_OUTPUT)

    result = _run(NPU_SCRIPT, environment)

    assert result == {'total': 2, 'idle': 1, 'busy_ids': [0]}


def test_npu_details_prefer_hbm_and_attach_processes_by_npu_id(tmp_path):
    environment = _npu_fixture(tmp_path, [0, 1], _NPU_OUTPUT)

    result = _run(NPU_SCRIPT, environment, '--details')

    cards = {card['npu_id']: card for card in result['devices']}
    busy = cards[0]
    # 910/910B 的 Memory-Usage 是 0/0，真正占用在 HBM-Usage；不能读成 0。
    assert busy['memory_used_mb'] == 4313
    assert busy['memory_total_mb'] == 65536
    assert busy['utilization_percent'] == 25
    assert busy['chip_id'] == 0
    assert busy['pci_bus_id'] == 'c1:00.0'
    assert busy['processes_known'] is True
    assert busy['processes_coverage'] == 'process-table'
    assert [process['pid'] for process in busy['processes']] == [4321, 4322]

    idle = cards[1]
    assert idle['memory_used_mb'] == 512
    assert idle['utilization_percent'] == 0
    assert idle['processes_known'] is True
    assert idle['processes'] == []


def test_npu_hidden_allocated_cards_do_not_renumber_visible_cards(tmp_path):
    output = '''+---------------------------+---------------+----------------------+
| NPU     Name              | Health        | Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB) |
+===========================+===============+======================+
| 4       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C4:00.0  | 0           0 / 0    |
+===========================+===============+======================+
| 5       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C5:00.0  | 0           0 / 0    |
+===========================+===============+======================+
| 6       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C6:00.0  | 50          100 / 100 |
+===========================+===============+======================+
| 7       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C7:00.0  | 60          100 / 100 |
+===========================+===============+======================+
| NPU     Chip        Process id      Process name       Process memory(MB) |
+===========================+===============+======================+
| 6       0           6001            python             10       |
| 7       0           7001            python             10       |
| No running processes found in NPU 4                                                   |
| No running processes found in NPU 5                                                   |
+===========================+===============+======================+
'''
    environment = _npu_fixture(tmp_path, list(range(8)), output)

    result = _run(NPU_SCRIPT, environment, '--details')

    # 0-3 被隔离而不可见：必须保持 busy，不能把可见的 4-7 压成 0-3。
    assert result['total'] == 8
    assert result['idle'] == 2
    assert result['busy_ids'] == [0, 1, 2, 3, 6, 7]
    cards = {card['npu_id']: card for card in result['devices']}
    assert cards[6]['processes'][0]['pid'] == 6001
    assert cards[7]['processes'][0]['pid'] == 7001


def test_npu_multi_chip_bus_marks_mapping_uncertain(tmp_path):
    output = '''+---------------------------+---------------+----------------------+
| NPU     Name              | Health        | Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB) |
+===========================+===============+======================+
| 0       300I Duo          | OK            | 0    / 0             |
| 0                         | 0000:C1:00.0  | 10          1 / 2    |
+===========================+===============+======================+
| 1       300I Duo          | OK            | 0    / 0             |
| 1                         | 0000:C1:00.0  | 20          1 / 2    |
+===========================+===============+======================+
| NPU     Chip        Process id      Process name       Process memory(MB) |
+===========================+===============+======================+
| 0       0           100             python             10       |
| 1       1           200             python             10       |
+===========================+===============+======================+
'''
    environment = _npu_fixture(tmp_path, [0, 1], output)

    result = _run(NPU_SCRIPT, environment, '--details')

    cards = {card['npu_id']: card for card in result['devices']}
    assert cards[0]['mapping_certain'] is False
    assert cards[1]['mapping_certain'] is False
    # 进程仍按行内 NPU ID 归属，不按表格顺序交换。
    assert [p['pid'] for p in cards[0]['processes']] == [100]
    assert [p['pid'] for p in cards[1]['processes']] == [200]


def test_npu_missing_process_table_is_unknown_not_empty(tmp_path):
    output = '''+---------------------------+---------------+----------------------+
| NPU     Name              | Health        | Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB) |
+===========================+===============+======================+
| 0       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C1:00.0  | 0           0 / 0    |
+===========================+===============+======================+
'''
    environment = _npu_fixture(tmp_path, [0], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    card = result['devices'][0]

    assert card['processes'] == []
    assert card['processes_known'] is False
    assert card['processes_coverage'] is None
    # 没有进程表、也没有逐卡 none 标记时不能报空闲。
    assert card['busy'] is True
    assert result['idle'] == 0


# ── 真实 npu-smi 26.x 分列布局（本机 910B3 实测形状）──────────
#
# 与老 fixture 的差别：进程表每列由 '|' 分隔，空卡有显式的
# "No running processes found in NPU N"。进程名只做展示，测试只依赖 PID。

_NPU_26_1_1_OUTPUT = '''+------------------------------------------------------------------------------------------------------------------+
| npu-smi 26.1.1                              Version: 26.1.1                                                      |
+---------------------------+---------------+----------------------------------------------------------------------+
| NPU   Name                | Health        | Power(W)             Temp(C)                 Hugepages-Usage(page)   |
| Chip                      | Bus-Id        | AICore(%)            Memory-Usage(MB)        HBM-Usage(MB)           |
+===========================+===============+======================================================================+
| 0     910B3               | OK            | 97.9                 40                      0    / 0                |
| 0                         | 0000:C1:00.0  | 0                    0    / 0                35579/ 65536            |
+===========================+===============+======================================================================+
| 1     910B3               | OK            | 94.3                 39                      0    / 0                |
| 0                         | 0000:C2:00.0  | 0                    0    / 0                34552/ 65536            |
+===========================+===============+======================================================================+
| 2     910B3               | OK            | 109.8                40                      0    / 0                |
| 0                         | 0000:81:00.0  | 7                    0    / 0                34906/ 65536            |
+===========================+===============+======================================================================+
| 3     910B3               | OK            | 101.0                45                      0    / 0                |
| 0                         | 0000:82:00.0  | 0                    0    / 0                3412 / 65536            |
+===========================+===============+======================================================================+
| NPU     Chip              | Process id    | Process name       | Process memory(MB)    | Process id in container |
+===========================+===============+======================================================================+
| 0       0                 | 41001         | VLLMEngineCor      | 31494                 | NA                      |
+===========================+===============+======================================================================+
| 1       0                 | 41002         | VLLMEngineCor      | 31202                 | NA                      |
+===========================+===============+======================================================================+
| No running processes found in NPU 2                                                                              |
+===========================+===============+======================================================================+
| No running processes found in NPU 3                                                                              |
+===========================+===============+======================================================================+
'''


def test_npu_26_layout_parses_pipe_separated_process_rows(tmp_path):
    environment = _npu_fixture(tmp_path, [0, 1, 2, 3], _NPU_26_1_1_OUTPUT)

    result = _run(NPU_SCRIPT, environment, '--details')

    # 0/1 有进程，2 的 AICore=7>0（即使 none 标记也不能当空闲），3 真空闲。
    assert result['total'] == 4
    assert result['idle'] == 1
    assert result['busy_ids'] == [0, 1, 2]
    cards = {card['npu_id']: card for card in result['devices']}
    assert [p['pid'] for p in cards[0]['processes']] == [41001]
    assert [p['pid'] for p in cards[1]['processes']] == [41002]
    assert cards[0]['processes_known'] is True
    assert cards[0]['memory_used_mb'] == 35579
    assert cards[1]['memory_used_mb'] == 34552
    assert cards[2]['utilization_percent'] == 7
    assert cards[2]['busy'] is True
    assert cards[3]['busy'] is False
    assert cards[3]['processes_known'] is True
    assert cards[3]['processes'] == []


def test_npu_26_container_pid_column_never_replaces_host_pid(tmp_path):
    output = _NPU_26_1_1_OUTPUT.replace(
        '| 0       0                 | 41001         | VLLMEngineCor      | 31494                 | NA                      |',
        '| 0       0                 | N/A           | VLLMEngineCor      | 31494                 | 99999                   |',
    )
    environment = _npu_fixture(tmp_path, [0, 1, 2, 3], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    card = {c['npu_id']: c for c in result['devices']}[0]

    # HOST PID 列是 N/A，容器内 PID 99999 不能被当成宿主进程。
    assert card['processes'] == []
    assert card['processes_known'] is False
    assert card['busy'] is True


def test_npu_na_utilization_keeps_hbm_slots(tmp_path):
    output = _NPU_26_1_1_OUTPUT.replace(
        '| 0                         | 0000:C1:00.0  | 0                    0    / 0                35579/ 65536            |',
        '| 0                         | 0000:C1:00.0  | N/A                  0    / 0                4313 / 65536            |',
    )
    environment = _npu_fixture(tmp_path, [0, 1, 2, 3], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    card = {c['npu_id']: c for c in result['devices']}[0]

    # N/A 占住 AICore 槽，HBM 仍然读在 4313/65536，不能移位。
    assert card['utilization_percent'] is None
    assert card['memory_used_mb'] == 4313
    assert card['memory_total_mb'] == 65536
    assert [p['pid'] for p in card['processes']] == [41001]


def test_npu_known_utilization_with_unknown_memory_is_busy(tmp_path):
    output = _NPU_26_1_1_OUTPUT.replace(
        '| 0                         | 0000:C1:00.0  | 0                    0    / 0                35579/ 65536            |',
        '| 0                         | 0000:C1:00.0  | 37                   N/A / N/A            N/A / N/A               |',
    )
    environment = _npu_fixture(tmp_path, [0, 1, 2, 3], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    card = {c['npu_id']: c for c in result['devices']}[0]

    assert card['utilization_percent'] == 37
    assert card['memory_used_mb'] is None
    assert card['memory_total_mb'] is None
    assert card['busy'] is True


def test_npu_duplicate_npu_id_with_distinct_chips_is_ambiguous(tmp_path):
    output = '''+---------------------------+---------------+----------------------+
| NPU     Name              | Health        | Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB) |
+===========================+===============+======================+
| 0       300I Duo          | OK            | 0    / 0             |
| 0                         | 0000:C1:00.0  | 10          0 / 0    |
+===========================+===============+======================+
| 0       300I Duo          | OK            | 0    / 0             |
| 1                         | 0000:C1:00.0  | 20          0 / 0    |
+===========================+===============+======================+
| NPU     Chip              | Process id    | Process name       | Process memory(MB) |
+===========================+===============+======================+
| 0       1                 | 43001         | python             | 10                 | 99999 |
+===========================+===============+======================+
'''
    environment = _npu_fixture(tmp_path, [0], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    card = result['devices'][0]

    # 同一个 NPU ID 出现两颗不同 Chip：即使最终 Bus-Id 相同也不能声称映射
    # 确定，指标/进程归属不可信，且绝不能报空闲。
    assert card['mapping_certain'] is False
    assert card['chip_id'] is None
    assert card['processes_known'] is False
    assert card['memory_used_mb'] is None
    assert card['memory_total_mb'] is None
    assert card['utilization_percent'] is None
    assert card['busy'] is True
    assert result['idle'] == 0


def test_npu_visible_card_missing_process_evidence_is_unknown_not_idle(tmp_path):
    output = '''+---------------------------+---------------+----------------------+
| NPU     Name              | Health        | Hugepages-Usage(page)|
| Chip                      | Bus-Id        | AICore(%)   Memory-Usage(MB) |
+===========================+===============+======================+
| 0       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C1:00.0  | 0           0 / 0    |
+===========================+===============+======================+
| 1       910B1             | OK            | 0    / 0             |
| 0                         | 0000:C2:00.0  | 0           0 / 0    |
+===========================+===============+======================+
| NPU     Chip              | Process id    | Process name       | Process memory(MB) |
+===========================+===============+======================+
| 0       0                 | 44001         | python             | 10                 | NA |
+===========================+===============+======================+
'''
    environment = _npu_fixture(tmp_path, [0, 1], output)

    result = _run(NPU_SCRIPT, environment, '--details')
    cards = {c['npu_id']: c for c in result['devices']}

    # NPU1 既没有 PID 行也没有 none 标记：表不完整，只能当未知/忙碌。
    assert cards[0]['processes_known'] is True
    assert cards[1]['processes_known'] is False
    assert cards[1]['busy'] is True
    assert result['busy_ids'] == [0, 1]
    assert result['idle'] == 0

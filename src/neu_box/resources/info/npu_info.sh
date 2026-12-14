#!/bin/bash
# Ascend NPU 状态采集。
#
# 解析 npu-smi info 的设备表和进程表，输出与 gpu_info.sh 相同的协议：
# {"total":N,"idle":N,"busy_ids":[minor,...],"vendor":"ascend","devices":[...]}
# busy_ids 中的 NPU ID 对应 /dev/davinci<NPU ID> 的 minor（沿用既有分配口径）。
#
# 设备 cgroup/eBPF 会使已经分配的卡从 npu-smi 输出中消失，因此不能用
# npu-smi 当前可见的行数推导物理卡总数。以 /dev/davinciN 为完整清单；
# 清单中未出现在 npu-smi 设备表里的卡保持 busy（fail-closed）。
#
# 明细字段：
#   npu_id / chip_id / pci_bus_id：厂商表里的 NPU ID、Chip ID、Bus-Id，
#     三种 ID 不是同一个东西；这里不按表格顺序猜映射，进程只按行内
#     NPU ID（以及可选 Chip ID）归属。
#   memory_used_mb / memory_total_mb：优先 HBM-Usage(MB)（910/910B 的
#     Memory-Usage 常为 0/0），没有 HBM 列时用 Memory-Usage(MB)。
#     不累加 Hugepages；解析不到时写 null，不写 0。
#   AICore(%) 是计算利用率，和显存占用是两件事。
#   进程表只输出 PID；Linux 账户/名称由 Worker 读 /proc 补齐。进程内存列
#     在不同版本布局不同，无法可靠定位时保持 Unknown（JSON 里不输出），
#     不拿相邻列硬猜。

NPU_DEVICE_ROOT=${NPU_DEVICE_ROOT:-/dev}

# 默认保持旧的轻量输出；--details 才附加 devices 明细（不额外调命令）。
DETAILS=0
if [ "${1:-}" = "--details" ] || [ "${NEU_BOX_DEVICE_INFO_DETAILS:-0}" = "1" ]; then
    DETAILS=1
fi

trim() {
    local value="$1"
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    printf '%s' "$value"
}

normalize_pci() {
    local value
    value=$(trim "$1" | tr '[:upper:]' '[:lower:]')
    value="${value#00000000:}"
    value="${value#0000:}"
    printf '%s' "$value"
}

json_number_or_null() {
    local value
    value=$(trim "$1")
    if [[ "$value" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
        printf '%s' "$value"
    else
        printf 'null'
    fi
}

json_bool() {
    if [ "$1" = "1" ]; then printf 'true'; else printf 'false'; fi
}

if ! command -v npu-smi &>/dev/null; then
    if [ "$DETAILS" -eq 1 ]; then
        echo '{"total":0,"idle":0,"busy_ids":[],"vendor":"ascend","devices":[]}'
    else
        echo '{"total":0,"idle":0,"busy_ids":[]}'
    fi
    exit 0
fi

output=$(npu-smi info 2>/dev/null)
if [ $? -ne 0 ] || [ -z "$output" ]; then
    if [ "$DETAILS" -eq 1 ]; then
        echo '{"total":0,"idle":0,"busy_ids":[],"vendor":"ascend","devices":[]}'
    else
        echo '{"total":0,"idle":0,"busy_ids":[]}'
    fi
    exit 0
fi

# 收集完整设备清单。NPU_DEVICE_ROOT 仅用于测试或特殊挂载布局；生产默认 /dev。
declare -A all_npus
for device in "$NPU_DEVICE_ROOT"/davinci[0-9]*; do
    [ -e "$device" ] || continue
    name=${device##*/}
    if [[ "$name" =~ ^davinci([0-9]+)$ ]]; then
        all_npus["$((10#${BASH_REMATCH[1]}))"]=1
    fi
done

# 设备表里 HBM-Usage 和 Memory-Usage 的布局随型号不同：910/910B 的
# Memory-Usage 可能始终是 0/0，真正的显存占用在 HBM-Usage。只按表头
# 决定读哪一对，不把两对相加，也不碰 Hugepages。
has_hbm=0
while IFS= read -r line; do
    if [[ "$line" =~ HBM-Usage ]]; then
        has_hbm=1
        break
    fi
done <<< "$output"

declare -A visible_npus
declare -A npu_chip
declare -A npu_bus
declare -A npu_aicore
declare -A npu_mem_used
declare -A npu_mem_total
declare -A multi_chip_npu

# 设备表中每颗芯片占两行：第一行 NPU ID/名称/健康，第二行 Chip/Bus-Id/
# AICore/Memory-Usage/HBM-Usage。只从同一组两行里取指标。
in_device_table=0
row_idx=0
current_npu=""
while IFS= read -r line; do
    if [[ "$line" =~ Process[[:space:]]+id ]] \
        && [[ "$line" =~ Process[[:space:]]+name ]]; then
        in_device_table=0
        continue
    fi
    if [[ "$line" =~ ^\| ]] && [[ "$line" =~ NPU ]] \
        && [[ "$line" =~ Name ]] && [[ ! "$line" =~ Process ]]; then
        in_device_table=1
        row_idx=0
        current_npu=""
        continue
    fi
    [ "$in_device_table" -eq 0 ] && continue
    [[ "$line" =~ ^\+ ]] && continue
    [[ "$line" =~ ^\| ]] || continue
    [[ "$line" =~ NPU ]] && continue
    [[ "$line" =~ Name ]] && continue
    [[ "$line" =~ Chip ]] && continue

    if [ $((row_idx % 2)) -eq 0 ]; then
        first_column=${line#|}
        first_column=${first_column%%|*}
        read -r npu_id _unused <<< "$first_column"
        if [[ "$npu_id" =~ ^[0-9]+$ ]]; then
            current_npu=$((10#$npu_id))
            visible_npus["$current_npu"]=1
        else
            current_npu=""
        fi
    elif [ -n "$current_npu" ]; then
        cells=()
        rest=${line#|}
        rest=${rest%|}
        IFS='|' read -ra cells <<< "$rest"
        chip_id=""
        bus_value=""
        for cell in "${cells[@]}"; do
            cell=$(trim "$cell")
            if [[ "$cell" =~ ^[0-9]+$ ]] && [ -z "$chip_id" ]; then
                chip_id=$((10#$cell))
            fi
            if [[ "$cell" =~ ^[0-9A-Fa-f]{4}:[0-9A-Fa-f]{2}:[0-9A-Fa-f]{2}\.[0-7]$ ]]; then
                bus_value=$(normalize_pci "$cell")
            fi
        done
        # 同一个 NPU ID 第二次出现时，如果 Chip ID 变了（或 Bus-Id 变了），
        # /dev/davinciN 与单颗芯片的映射就不再唯一。这种重复行不能像以前
        # 那样用后一行静静覆盖前一行；整卡标为 ambiguous，指标与进程
        # 归属都不可信。
        previous_chip=${npu_chip[$current_npu]:-}
        previous_bus=${npu_bus[$current_npu]:-}
        if [ -n "$previous_chip" ] || [ -n "$previous_bus" ]; then
            if { [ -n "$previous_chip" ] && [ "$previous_chip" != "$chip_id" ]; } \
                || { [ -n "$previous_bus" ] && [ -n "$bus_value" ] && [ "$previous_bus" != "$bus_value" ]; }; then
                multi_chip_npu["$current_npu"]=1
            fi
        fi
        npu_chip["$current_npu"]="$chip_id"
        [ -n "$bus_value" ] && npu_bus["$current_npu"]="$bus_value"
        # 指标在最后一个单元格（Chip 与 Bus-Id 之后的列）。按空白切 token
        # 后再拆数字对里的 '/'：N/A 本身含斜杠，整体保留为一个占位 token，
        # 不能当成两个槽位，也不能被删掉把后面的值顶上来。
        metrics=${cells[$((${#cells[@]} - 1))]:-}
        tokens=()
        raw_tokens=()
        read -r -a raw_tokens <<< "$metrics"
        for raw_token in "${raw_tokens[@]}"; do
            if [ "${raw_token^^}" = "N/A" ]; then
                tokens+=("N/A")
            elif [[ "$raw_token" == */* ]]; then
                parts=()
                IFS='/' read -ra parts <<< "$raw_token"
                for part in "${parts[@]}"; do
                    [ -n "$part" ] && tokens+=("$part")
                done
            else
                tokens+=("$raw_token")
            fi
        done
        if [ "${#tokens[@]}" -ge 5 ] && [ "$has_hbm" -eq 1 ]; then
            # AICore, Memory-Usage used/total, HBM-Usage used/total
            npu_aicore["$current_npu"]="${tokens[0]}"
            npu_mem_used["$current_npu"]="${tokens[3]}"
            npu_mem_total["$current_npu"]="${tokens[4]}"
        elif [ "${#tokens[@]}" -ge 3 ]; then
            # AICore, Memory-Usage used/total（该行没有 HBM 槽位）
            npu_aicore["$current_npu"]="${tokens[0]}"
            npu_mem_used["$current_npu"]="${tokens[1]}"
            npu_mem_total["$current_npu"]="${tokens[2]}"
        elif [ "${#tokens[@]}" -ge 1 ]; then
            npu_aicore["$current_npu"]="${tokens[0]}"
        fi
    fi
    row_idx=$((row_idx + 1))
done <<< "$output"

# 进程表有两种真实布局：老版 npu-smi 把一行写成单个单元格（列之间只有
# 空白），26.x 则用 '|' 分隔每个单元格。两种都要解析，且只认表头里的
# "Process id" 列——"Process id in container" 是容器内 PID，绝不能顶替
# HOST PID。
#
# 证据口径（fail-closed）：只有"成功解析出 PID 行"或"显式 No running
# processes found in NPU N"才算这台可见卡的进程表 known。看到表头不算。
# 任何认不出/残缺的行都会把对应卡（认不出卡号时则是整张表）标成未知，
# 未知一律当忙碌，绝不因为"没解析到进程"就报空闲。
declare -A busy_npus
declare -A npu_procs
declare -A none_marker
declare -A malformed_npu
in_process_table=0
process_has_chip=0
process_table_found=0
process_layered=0
process_pid_column=-1
process_table_malformed=0
while IFS= read -r line; do
    if [[ "$line" =~ Process[[:space:]]+id ]] \
        && [[ "$line" =~ Process[[:space:]]+name ]]; then
        in_process_table=1
        process_table_found=1
        process_has_chip=0
        [[ "$line" =~ Chip ]] && process_has_chip=1
        header_rest=${line#|}
        header_rest=${header_rest%|}
        header_cells=()
        process_pid_column=-1
        if [[ "$header_rest" == *"|"* ]]; then
            process_layered=1
            IFS='|' read -ra header_cells <<< "$header_rest"
            for index in "${!header_cells[@]}"; do
                header_name=$(trim "${header_cells[$index]}")
                header_name=${header_name,,}
                if [ "$header_name" = "process id" ]; then
                    process_pid_column=$index
                fi
            done
            # 分列布局却找不到精确的 "Process id" 列：整张表不可信。
            [ "$process_pid_column" -lt 0 ] && process_table_malformed=1
        else
            process_layered=0
        fi
        continue
    fi
    [ "$in_process_table" -eq 0 ] && continue
    if [[ "$line" =~ No[[:space:]]+running[[:space:]]+processes[[:space:]]+found[[:space:]]+in[[:space:]]+NPU[[:space:]]+([0-9]+) ]]; then
        none_marker[$((10#${BASH_REMATCH[1]}))]=1
        continue
    fi
    [[ "$line" =~ ^\+ ]] && continue
    if [[ "$line" =~ ^\| ]]; then
        rest=${line#|}
        rest=${rest%|}
        npu_id=""
        chip=""
        pid=""
        if [ "$process_layered" -eq 1 ]; then
            if [ "$process_pid_column" -lt 0 ]; then
                # 表头都不可信，无法把行归到任何一张卡。
                process_table_malformed=1
                continue
            fi
            cells=()
            IFS='|' read -ra cells <<< "$rest"
            first_cell=$(trim "${cells[0]:-}")
            read -r npu_token chip_token _extra <<< "$first_cell"
            [[ "$npu_token" =~ ^[0-9]+$ ]] && npu_id=$((10#$npu_token))
            [[ "$chip_token" =~ ^[0-9]+$ ]] && chip=$((10#$chip_token))
            pid_value=$(trim "${cells[$process_pid_column]:-}")
            [[ "$pid_value" =~ ^[0-9]+$ ]] && pid=$((10#$pid_value))
        else
            # 老式单单元格布局：空白分列，字段顺序 NPU Chip PID ...。
            fields=()
            read -r -a fields <<< "$rest"
            [ "${#fields[@]}" -ge 2 ] || continue
            npu_id=${fields[0]}
            if [ "$process_has_chip" -eq 1 ] && [ "${#fields[@]}" -ge 3 ]; then
                pid=${fields[2]}
                chip=${fields[1]}
            else
                pid=${fields[1]}
                chip=""
            fi
            [[ "$npu_id" =~ ^[0-9]+$ ]] || npu_id=""
            [[ "$pid" =~ ^[0-9]+$ ]] || pid=""
            [[ "$chip" =~ ^[0-9]+$ ]] || chip=""
            [ -n "$npu_id" ] && npu_id=$((10#$npu_id))
            [ -n "$pid" ] && pid=$((10#$pid))
            [ -n "$chip" ] && chip=$((10#$chip))
        fi
        if [ -z "$npu_id" ]; then
            # 认不出归属的行：整张表都不能当作"其余卡确实空闲"的证据。
            process_table_malformed=1
            continue
        fi
        if [ -z "$pid" ]; then
            # 行属于这张卡但 PID 解析失败：这张卡未知（当忙碌）。
            malformed_npu["$npu_id"]=1
            process_table_malformed=1
            continue
        fi
        # 只按行内 NPU ID 归属；若行里带 Chip ID，也记下来供展示，绝不用
        # 表格行号去贴到别的卡上。
        busy_npus["$npu_id"]=1
        npu_procs["$npu_id"]+="$pid|$chip"$'\n'
    fi
done <<< "$output"

# 兼容没有 /dev/davinciN 节点的旧环境：至少保留 npu-smi 实际报告的 ID，
# 但不再把卡号错误地压缩为 0..count-1。
if [ "${#all_npus[@]}" -eq 0 ]; then
    for npu_id in "${!visible_npus[@]}" "${!busy_npus[@]}"; do
        [ -n "$npu_id" ] && all_npus["$npu_id"]=1
    done
fi

# Bus-Id 重复说明一台物理卡上有多个芯片；只有 NPU ID -> /dev/davinciN
# 的既有对应关系无法再证明是唯一映射。此时显式标 mapping_certain=false，
# 不按表格顺序把某个芯片的进程硬贴到别的设备节点上。
declare -A bus_count
for npu_id in "${!all_npus[@]}"; do
    bus=${npu_bus[$npu_id]:-}
    [ -n "$bus" ] && bus_count["$bus"]=$(( ${bus_count["$bus"]:-0} + 1 ))
done

total=${#all_npus[@]}
idle=0
busy_json="["
devices_json="["
first=1
first_device=1
while IFS= read -r npu_id; do
    [ -n "$npu_id" ] || continue
    is_visible=0
    [ -n "${visible_npus[$npu_id]:-}" ] && is_visible=1
    is_multi=0
    [ -n "${multi_chip_npu[$npu_id]:-}" ] && is_multi=1

    # 利用率 >0 本身就是占用证据，即使进程表里没有对应 PID。N/A 不是 0：
    # 只把它当作"没有利用率证据"，是否空闲仍由进程表证据决定。
    utilization_value=${npu_aicore[$npu_id]:-}
    util_nonzero=0
    if [ -n "$utilization_value" ]; then
        util_integer=${utilization_value%%.*}
        util_fraction=${utilization_value#*.}
        [ "$util_fraction" = "$utilization_value" ] && util_fraction=""
        if [[ "$util_integer" =~ ^[0-9]+$ ]] && [ $((10#$util_integer)) -gt 0 ]; then
            util_nonzero=1
        fi
        if [[ "$util_fraction" =~ [1-9] ]]; then
            util_nonzero=1
        fi
    fi

    # known 只来自"解析出的 PID 行"或"显式 No running processes…NPU N"。
    # 仅仅看到表头、或者某张卡既没行也没 none 标记，都不算 known。
    processes_known=0
    if [ "$is_visible" -eq 1 ] && [ "$process_table_found" -eq 1 ] \
        && [ "$process_table_malformed" -eq 0 ] && [ "$is_multi" -eq 0 ] \
        && [ -z "${malformed_npu[$npu_id]:-}" ]; then
        if [ -n "${npu_procs[$npu_id]:-}" ] || [ -n "${none_marker[$npu_id]:-}" ]; then
            processes_known=1
        fi
    fi

    if [ "$is_visible" -eq 1 ] && [ -z "${busy_npus[$npu_id]:-}" ] \
        && [ "$util_nonzero" -eq 0 ] && [ "$processes_known" -eq 1 ]; then
        idle=$((idle + 1))
        is_busy=0
    else
        is_busy=1
        if [ "$first" -eq 1 ]; then
            first=0
        else
            busy_json+=","
        fi
        busy_json+="$npu_id"
    fi

    if [ "$first_device" -eq 1 ]; then
        first_device=0
    else
        devices_json+=","
    fi
    chip_json="null"
    if [ "$is_multi" -eq 0 ] && [[ "${npu_chip[$npu_id]:-}" =~ ^[0-9]+$ ]]; then
        chip_json="${npu_chip[$npu_id]}"
    fi
    bus_json="null"
    if [ -n "${npu_bus[$npu_id]:-}" ]; then
        bus_json="\"${npu_bus[$npu_id]}\""
    fi
    processes_json="["
    first_process=1
    while IFS='|' read -r pid chip; do
        [ -n "$pid" ] || continue
        [[ "$pid" =~ ^[0-9]+$ ]] || continue
        if [ "$first_process" -eq 1 ]; then
            first_process=0
        else
            processes_json+=","
        fi
        chip_field="null"
        [[ "$chip" =~ ^[0-9]+$ ]] && chip_field="$chip"
        processes_json+="{\"pid\":$pid,\"chip_id\":$chip_field}"
    done <<< "${npu_procs[$npu_id]:-}"
    processes_json+="]"
    bus=${npu_bus[$npu_id]:-}
    mapping_certain=0
    if [ "$is_multi" -eq 0 ] && [ -n "$bus" ] && [ "${bus_count[$bus]:-0}" -eq 1 ]; then
        mapping_certain=1
    fi
    mem_used_json="null"
    mem_total_json="null"
    utilization_json="null"
    if [ "$is_multi" -eq 0 ]; then
        mem_used_json=$(json_number_or_null "${npu_mem_used[$npu_id]:-}")
        mem_total_json=$(json_number_or_null "${npu_mem_total[$npu_id]:-}")
        utilization_json=$(json_number_or_null "${npu_aicore[$npu_id]:-}")
    fi
    coverage_json="null"
    [ "$processes_known" -eq 1 ] && coverage_json='"process-table"'
    devices_json+="{\"npu_id\":$npu_id,\"chip_id\":$chip_json,\"pci_bus_id\":$bus_json,\"visible\":$(json_bool "$is_visible"),\"busy\":$(json_bool "$is_busy"),\"mapping_certain\":$(json_bool "$mapping_certain"),\"memory_total_mb\":$mem_total_json,\"memory_used_mb\":$mem_used_json,\"utilization_percent\":$utilization_json,\"processes_known\":$(json_bool "$processes_known"),\"processes_coverage\":$coverage_json,\"processes\":$processes_json}"
done < <(printf '%s\n' "${!all_npus[@]}" | sort -n)
busy_json+="]"
devices_json+="]"

if [ "$DETAILS" -eq 0 ]; then
    echo "{\"total\":$total,\"idle\":$idle,\"busy_ids\":$busy_json}"
else
    echo "{\"total\":$total,\"idle\":$idle,\"busy_ids\":$busy_json,\"vendor\":\"ascend\",\"devices\":$devices_json}"
fi

#!/bin/bash
# NVIDIA GPU 状态采集。
#
# 用 NVIDIA procfs 建立 device minor 与 PCI bus ID 的映射，再匹配
# nvidia-smi。procfs 在设备被 eBPF 隔离后仍包含完整物理卡清单。
# 被 neu_box eBPF 隔离而对 nvidia-smi 不可见的卡保持 busy。
#
# 输出协议（向后兼容）:
#   {"total":N,"idle":N,"busy_ids":[minor,...],
#    "vendor":"nvidia",
#    "devices":[{"minor":N,"pci_bus_id":"...","uuid":"...",
#                "visible":true/false,"busy":true/false,
#                "memory_total_mb":N|null,"memory_used_mb":N|null,
#                "utilization_percent":N|null,
#                "processes":[{"pid":N,"memory_mb":N|null},...]},...]}
#
# 旧调用方只读 total/idle/busy_ids，行为不变。devices 是展示用的附加明细：
# 指标拿不到时写 null（不是 0）；隐藏卡 visible=false 且 busy=true。
# 进程号来自 nvidia-smi --query-compute-apps（只有计算进程；没有该子命令或
# 权限不足时 processes 为空，由 Python 侧显示"用户未知"，不推断空闲）。
# PID 的 Linux 账户由 Worker 读 /proc 补齐；这里不解析进程名，避免 CSV
# 里名称含逗号时破坏列。

IDLE_MEM_MB=${IDLE_MEM_MB:-200}
NVIDIA_PROC_ROOT=${NVIDIA_PROC_ROOT:-/proc/driver/nvidia/gpus}

# 默认保持旧的轻量输出：分配路径每次都跑这个脚本，只应付出一次
# nvidia-smi 查询。展示路径显式传 --details 才额外查进程表并输出 devices。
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
    if [[ "$value" =~ ^[0-9]+$ ]]; then
        printf '%s' "$value"
    else
        printf 'null'
    fi
}

json_bool() {
    if [ "$1" = "1" ]; then printf 'true'; else printf 'false'; fi
}

declare -A minor_to_pci
declare -A pci_to_minor
all_minors=()
for info in "$NVIDIA_PROC_ROOT"/*/information; do
    [ -r "$info" ] || continue
    minor=$(awk '/^Device Minor:/ {print $3}' "$info")
    [ -n "$minor" ] || continue
    bus_id=$(basename "$(dirname "$info")" | tr '[:upper:]' '[:lower:]')
    bus_id="${bus_id#0000:}"
    minor_to_pci["$minor"]="$bus_id"
    pci_to_minor["$bus_id"]="$minor"
    all_minors+=("$minor")
done

total=${#all_minors[@]}
if [ "$total" -eq 0 ]; then
    if [ "$DETAILS" -eq 1 ]; then
        echo '{"total":0,"idle":0,"busy_ids":[],"vendor":"nvidia","devices":[]}'
    else
        echo '{"total":0,"idle":0,"busy_ids":[]}'
    fi
    exit 0
fi

declare -A minor_mem_total
declare -A minor_mem_used
declare -A minor_util
declare -A minor_uuid
declare -A minor_visible
declare -A minor_procs

# 默认不可见/忙碌：nvidia-smi 看不到的卡（多半是被 eBPF 隔离）不能报空闲。
for minor in "${all_minors[@]}"; do
    minor_visible["$minor"]=0
done

output=""
if command -v nvidia-smi &>/dev/null; then
    output=$(nvidia-smi \
        --query-gpu=pci.bus_id,uuid,memory.total,memory.used,utilization.gpu \
        --format=csv,noheader,nounits 2>/dev/null) || output=""
fi

while IFS=, read -r pci_bus gpu_uuid mem_total mem_used gpu_util; do
    pci_bus=$(normalize_pci "$pci_bus")
    [ -n "$pci_bus" ] || continue
    minor="${pci_to_minor[$pci_bus]:-}"
    [ -n "$minor" ] || continue
    minor_visible["$minor"]=1
    minor_uuid["$minor"]=$(trim "$gpu_uuid")
    mem_total=$(trim "$mem_total")
    mem_used=$(trim "$mem_used")
    gpu_util=$(trim "$gpu_util")
    minor_mem_total["$minor"]="$mem_total"
    minor_mem_used["$minor"]="$mem_used"
    minor_util["$minor"]="$gpu_util"
done <<< "$output"

# 计算进程表只覆盖 CUDA compute 进程；gpu_uuid 用于回到物理卡。
# 查询失败/不支持时 processes_known=false，不能让"空列表"被读成"没有用户"。
process_query_ok=0
if [ "$DETAILS" -eq 1 ] && command -v nvidia-smi &>/dev/null; then
    if proc_output=$(nvidia-smi \
        --query-compute-apps=gpu_uuid,pid,used_memory \
        --format=csv,noheader,nounits 2>/dev/null); then
        process_query_ok=1
        while IFS=, read -r gpu_uuid pid proc_mem; do
            gpu_uuid=$(trim "$gpu_uuid")
            pid=$(trim "$pid")
            proc_mem=$(trim "$proc_mem")
            [ -n "$gpu_uuid" ] || continue
            [[ "$pid" =~ ^[0-9]+$ ]] || continue
            for minor in "${all_minors[@]}"; do
                if [ "${minor_uuid[$minor]:-}" = "$gpu_uuid" ]; then
                    minor_procs["$minor"]+="$pid|$proc_mem"$'\n'
                    break
                fi
            done
        done <<< "$proc_output"
    fi
fi

declare -A minor_busy
for minor in "${all_minors[@]}"; do
    minor_busy["$minor"]=1
    if [ "${minor_visible[$minor]}" = "1" ]; then
        mem_used=${minor_mem_used[$minor]}
        gpu_util=${minor_util[$minor]}
        is_idle=0
        if [ "$gpu_util" = "0" ] || [ -z "$gpu_util" ]; then
            if [ "$mem_used" -le "$IDLE_MEM_MB" ] 2>/dev/null; then
                is_idle=1
            fi
        fi
        minor_busy["$minor"]=$((1 - is_idle))
    fi
done

idle=0
busy_json="["
devices_json="["
first=1
first_device=1
while read -r minor; do
    if [ "${minor_busy[$minor]}" = "0" ]; then
        idle=$((idle + 1))
    else
        if [ "$first" -eq 1 ]; then
            first=0
        else
            busy_json+=","
        fi
        busy_json+="$minor"
    fi

    if [ "$first_device" -eq 1 ]; then
        first_device=0
    else
        devices_json+=","
    fi
    uuid_json="null"
    if [ -n "${minor_uuid[$minor]:-}" ]; then
        uuid_json="\"${minor_uuid[$minor]}\""
    fi
    processes_json="["
    first_process=1
    while IFS='|' read -r pid proc_mem; do
        [ -n "$pid" ] || continue
        [[ "$pid" =~ ^[0-9]+$ ]] || continue
        if [ "$first_process" -eq 1 ]; then
            first_process=0
        else
            processes_json+=","
        fi
        processes_json+="{\"pid\":$pid,\"memory_mb\":$(json_number_or_null "$proc_mem")}"
    done <<< "${minor_procs[$minor]:-}"
    processes_json+="]"
    processes_known=0
    if [ "${minor_visible[$minor]}" = "1" ] && [ "$process_query_ok" -eq 1 ]; then
        processes_known=1
    fi
    coverage_json="null"
    [ "$processes_known" -eq 1 ] && coverage_json='"compute"'
    devices_json+="{\"minor\":$minor,\"pci_bus_id\":\"${minor_to_pci[$minor]}\",\"uuid\":$uuid_json,\"visible\":$(json_bool "${minor_visible[$minor]}"),\"busy\":$(json_bool "${minor_busy[$minor]}"),\"mapping_certain\":true,\"memory_total_mb\":$(json_number_or_null "${minor_mem_total[$minor]:-}"),\"memory_used_mb\":$(json_number_or_null "${minor_mem_used[$minor]:-}"),\"utilization_percent\":$(json_number_or_null "${minor_util[$minor]:-}"),\"processes_known\":$(json_bool "$processes_known"),\"processes_coverage\":$coverage_json,\"processes\":$processes_json}"
done < <(printf '%s\n' "${all_minors[@]}" | sort -n)
busy_json+="]"
devices_json+="]"

if [ "$DETAILS" -eq 0 ]; then
    echo "{\"total\":$total,\"idle\":$idle,\"busy_ids\":$busy_json}"
else
    echo "{\"total\":$total,\"idle\":$idle,\"busy_ids\":$busy_json,\"vendor\":\"nvidia\",\"devices\":$devices_json}"
fi

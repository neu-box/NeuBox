// Package nvidiaguard 是 NVIDIA GPU 的独立驱动处理程序（driver handler）。
//
// 它做的事只有一件：把容器的 **NVIDIA_VISIBLE_DEVICES 收敛到 Worker 已经确认的
// 那份租约上**，然后让 NVIDIA 官方工具链按这份租约做设备/驱动注入。它不自己
// 算驱动内部规则，也不假装 Linux capabilities 能隔离 GPU。
//
// ── 官方链路（依据）────────────────────────────────────────────────
// NVIDIA Container Toolkit 在 **legacy 模式**下的流程（docs.nvidia.com 的
// arch-overview.html、cdi-support.html 与 nvidia-container-toolkit 源码）：
//
//	nvidia-container-runtime（runc wrapper）
//	  → 往 OCI spec 注入 hooks.prestart:
//	        {path: /usr/bin/nvidia-container-runtime-hook,
//	         args: [nvidia-container-runtime-hook, prestart]}          ← internal/modifier/stable.go
//	  → runc 跑 prestart
//	  → nvidia-container-runtime-hook 读 spec 里的环境变量
//	        NVIDIA_VISIBLE_DEVICES / NVIDIA_DRIVER_CAPABILITIES / NVIDIA_REQUIRE_*
//	  → 调 nvidia-container-cli configure --device=<...> --pid=<pid> <rootfs>
//	  → libnvidia-container 把设备节点与驱动库注入容器
//
// 也就是说 **设备选择权在 spec 的环境变量里**，注入动作由官方 hook 完成。
// 本 handler 因此只做两件事：
//
//	① 把 NVIDIA_VISIBLE_DEVICES 改成租约里那几张卡的 GPU UUID
//	   （"all"、列表、或没有这个变量都改成精确列表；CPU-only 租约写 void）；
//	② 保证官方 prestart hook 在 spec 里（已在就不动），并把它排在登记 hook 之后。
//
// 设备注入、驱动库挂载、ldconfig 全部由官方工具链完成 —— 我们不复制那套逻辑，
// 也不把 CAP_AUDIT_READ 之类 Ascend 的东西照搬过来宣称"CUDA 隔离"。
//
// ── 前提：必须是 legacy 模式 ──────────────────────────────────────
// Toolkit 的模式默认可能是 auto，而
// https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/cdi-support.html
// 明确写了 auto 在有 NVML 的机器（以及 WSL）上会选 **JIT-CDI**。JIT-CDI 走的是
// nvidia-cdi-hook 与 CDI 清单，不认下面这套 prestart + NVIDIA_VISIBLE_DEVICES
// 协议 —— 那时本 handler 会明确拒绝（见 DetectUnsupported），并提示操作者把
// Toolkit 切成 legacy：
//
//	sudo nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy
//
// 本仓库**不执行**这条命令、也不改系统配置。
//
// ── 为什么不能只按 annotation 查租约 ───────────────────────────────
// `docker start` / `restart` 带不了 annotation，容器 config.json 里的
// sandbox_cgroup 可能是**上一个**（已经释放的）沙盒；真正的授权由 Worker 的
// start 借条（intent）在登记 hook 里选定。所以本 handler **不读 annotation
// 决定租约**，而是在 prestart 阶段用容器 ID 问 Worker：
//
//	GET /sandbox/status?container=<id>   → {"sandbox_name": ..., "sandbox": {devices: [...]}}
//
// 这个答案是登记 hook 刚刚写下的、已经过身份交叉验证的那一份，不是猜的。
// Worker 是授权的唯一事实源：本 handler 不写任何持久账本。
//
// ── 阶段与顺序 ────────────────────────────────────────────────────
// runc 1.3.3 在 create 里先跑 hooks.prestart、再跑 createRuntime
// （libcontainer/process_linux.go），所以"我们的登记 hook 用 createRuntime 就
// 一定比 NVIDIA 的 prestart 早"这个假设是**错的**。三个动作因此只能放在同一个
// phase 里排序：
//
//	prestart[0]  neu-box-hook                     （登记：选定有效租约、写 BPF 授权）
//	prestart[1]  本 handler 的 select              （读容器状态 → 查 Worker → 写 UUID 列表）
//	prestart[2]  nvidia-container-runtime-hook     （官方注入，fresh 读 spec）
//
// **同一 phase 是为了保证这三条 hook 的执行顺序**，不能反过来理解成"因为同
// phase 所以 spec 的改动对所有人生效"。官方 hook 之所以用的是更新后的选择，是
// 因为它**自己重新读一遍 spec 文件**；而 runc 在 prestart 之前就已经把 spec
// 解析进内存了，容器 init 进程实际拿到的环境变量仍是那份**旧值**。所以
// NVIDIA_VISIBLE_DEVICES 在这条链路上的作用只是"告诉官方注入器选哪些设备"，
// 不能当成"容器内进程看到的运行时授权"。这条边界写在 docs/gpu-nvidia.md。
//
// ── 明确不支持的范围 ──────────────────────────────────────────────
//   - CDI / JIT-CDI：用真实形式识别（NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=…、
//     CDI 相关 annotations、spec 里已注入 nvidia-cdi-hook），识别到就拒绝并提示
//     切成 legacy。
//   - MIG（NVIDIA_MIG_CONFIG_DEVICES / NVIDIA_MIG_MONITOR_DEVICES、或按 MIG
//     实例可见）：租约模型里一个 minor 对应一个整卡，MIG 切片不在本轮范围。
//   - IMEX 通道（NVIDIA_IMEX_CHANNELS）：未建模，拒绝。
//   - 驱动 ioctl 层的绕过：官方注入只是"给容器那些节点"，容器里能不能绕过我们
//     的 BPF 访问别的卡属于驱动与 BPF 的事，本 handler 不做任何承诺。
//
// ── 未在 GPU 实机上验证 ───────────────────────────────────────────
// 本轮用假 Worker + 假 procfs 验证协议与决策，**没有在真 GPU 机器上跑过**
// （本机是 Ascend）。部署到 GPU 机器前必须按 docs/gpu-nvidia.md 的步骤实机确认。
package nvidiaguard

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/neu-box/NeuBox/native/runtime/internal/config"
	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// 配置键。这些键只属于本 handler，通用 config 包不认识它们 ——
// 通过 config.Values 拿到同一套 dotenv 解析与优先级，不扩通用 Config。
const (
	EnvHookPath = "NEU_BOX_NVIDIA_HOOK"
	EnvProcRoot = "NEU_BOX_NVIDIA_PROC_ROOT"
	EnvDevRoot  = "NEU_BOX_NVIDIA_DEV_ROOT"
)

// annotationSandbox 是契约规定的 annotation 键（值 = 沙盒名）。
const annotationSandbox = ocispec.AnnotationKey

// SelectSubcommand 是 select 阶段的 argv[1]（也写进 hook 记录的 args）。
const SelectSubcommand = "select"

// 默认值：官方工具链/驱动的标准位置。
const (
	// DefaultHookPath 是 NVIDIA Container Toolkit 安装的 OCI prestart hook。
	DefaultHookPath = "/usr/bin/nvidia-container-runtime-hook"
	// DefaultProcRoot 是 NVIDIA 内核驱动的 procfs 目录。它的
	// gpus/<bus-id>/information 里同时有 Device Minor 与 GPU UUID（仓库里的
	// src/neu_box/resources/info/gpu_info.sh 就是这么用的），这就是我们建立
	// "minor → UUID" 映射的唯一权威来源。
	DefaultProcRoot = "/proc/driver/nvidia"
	// DefaultDevRoot 是设备节点目录。我们从这里读 /dev/nvidiaN 的真实 rdev
	// major，用来核对租约里的 major（不能拿 procfs 的 minor 猜厂商）。
	DefaultDevRoot = "/dev"
)

// 环境变量名（spec 里那些，不是我们的配置键）。
const (
	envVisibleDevices = "NVIDIA_VISIBLE_DEVICES"
	envMIGConfig      = "NVIDIA_MIG_CONFIG_DEVICES"
	envMIGMonitor     = "NVIDIA_MIG_MONITOR_DEVICES"
	envIMEXChannels   = "NVIDIA_IMEX_CHANNELS"

	// emptyVisibleDevices 是"没有 GPU"的显式取值。官方文档说 void / 空 / 未设置
	// 都不暴露 GPU 与驱动能力；我们写 void，因为"空值"容易被别的工具当成"没配"
	// 再补一个 all 回来。
	emptyVisibleDevices = "void"

	// cdiDevicePrefix 是 CDI 设备名的真实形式（nvidia.com/gpu=0 之类）。
	cdiDevicePrefix = "nvidia.com/gpu="

	// httpTimeout 是查 Worker 的超时：必须严格小于 handler 的超时预算，否则被
	// 外层杀掉时连原因都留不下。
	httpTimeout = 5 * time.Second
)

// Settings 是本 handler 自己的配置类型。
type Settings struct {
	HookPath string
	ProcRoot string
	DevRoot  string
	// Warnings 收集非致命问题（配置文件读不动之类），由 main 打到 stderr。
	Warnings []error
}

// LoadSettings 用通用 config 的 dotenv 读取（含环境变量覆盖文件）取本 handler 的键。
func LoadSettings(path string) Settings {
	settings := Settings{
		HookPath: DefaultHookPath,
		ProcRoot: DefaultProcRoot,
		DevRoot:  DefaultDevRoot,
	}
	values, warn := config.Values(path)
	if warn != nil {
		settings.Warnings = append(settings.Warnings, warn)
	}
	if value := strings.TrimSpace(values[EnvHookPath]); value != "" {
		settings.HookPath = value
	}
	if value := strings.TrimSpace(values[EnvProcRoot]); value != "" {
		settings.ProcRoot = value
	}
	if value := strings.TrimSpace(values[EnvDevRoot]); value != "" {
		settings.DevRoot = value
	}
	return settings
}

// ── 设备 minor → GPU UUID ────────────────────────────────────────

// GPU 是一张卡的权威标识。三个值都来自本机，不能只靠 procfs 的 minor：
//
//	Minor   /proc/driver/nvidia/gpus/*/information 的 "Device Minor"
//	UUID    同一份文件的 "GPU UUID"
//	Major   /dev/nvidia<Minor> 的实际 rdev major
//
// 为什么要 Major：租约里的设备是 "major:minor"。如果只按 minor 匹配，昇腾机器
// 上的 236:0（Ascend 卡）会被错配成 NVIDIA 的 /dev/nvidia0 —— 两个厂商的 minor
// 都从 0 开始，跨厂商同 minor 就成了"发错卡"。所以拿真实字符设备的 rdev 做
// 最后一道核对，major 不对就不认。
type GPU struct {
	// Major 是 /dev/nvidia<Minor> 的 rdev 主设备号（NVIDIA 机器上实测 195）。
	Major int
	// Minor 是 /dev/nvidia<Minor> 的次设备号。
	Minor int
	// UUID 是 GPU UUID（"GPU-..."）。
	UUID string
	// BusID 是驱动的目录名（PCI 地址），只用于日志。
	BusID string
}

// ReadGPUs 从 <procRoot>/gpus/*/information 与 <devRoot>/nvidia<minor> 读出
// 本机 GPU 的 (major, minor) → UUID 映射。
//
// procfs 提供 minor 与 UUID（仓库里的 src/neu_box/resources/info/gpu_info.sh 一直
// 在读同一个 "Device Minor"），/dev 提供真实 rdev major。任何"说不清"的情况都
// 返回 error，不猜：
//
//   - procfs 读不了（驱动没装 / 权限不对）；
//   - 一张卡缺 Device Minor 或 GPU UUID；
//   - 两个目录报同一个 minor，或同一个 UUID 出现两次；
//   - /dev/nvidia<minor> 不存在、不是字符设备、或 major 与别的卡不一致。
func ReadGPUs(procRoot, devRoot string) ([]GPU, error) {
	gpusDir := filepath.Join(procRoot, "gpus")
	entries, err := os.ReadDir(gpusDir)
	if err != nil {
		return nil, fmt.Errorf(
			"读 %s 失败（NVIDIA 驱动没装或 procfs 不可读）：%w", gpusDir, err)
	}
	var gpus []GPU
	byMinor := map[int]string{}
	byUUID := map[string]string{}
	major := -1
	for _, entry := range entries {
		infoPath := filepath.Join(gpusDir, entry.Name(), "information")
		raw, err := os.ReadFile(infoPath)
		if err != nil {
			return nil, fmt.Errorf("读 %s 失败：%w", infoPath, err)
		}
		minor, uuid, err := parseGPUInformation(string(raw))
		if err != nil {
			return nil, fmt.Errorf("%s：%w", infoPath, err)
		}
		if previous, exists := byMinor[minor]; exists {
			return nil, fmt.Errorf(
				"%s 报的 Device Minor %d 与 %s 重复（脏 procfs？拒绝猜测）",
				infoPath, minor, previous)
		}
		if previous, exists := byUUID[uuid]; exists {
			return nil, fmt.Errorf(
				"%s 报的 GPU UUID %s 与 %s 重复（脏 procfs？拒绝猜测）",
				infoPath, uuid, previous)
		}
		// 真实字符设备：major 以它为准，minor 也要对上（procfs 的 Device Minor 与
		// /dev/nvidiaN 的 rdev 必须是同一个设备，否则这条映射不可信）。
		deviceMajor, deviceMinor, err := deviceNumbersOf(devRoot, minor)
		if err != nil {
			return nil, fmt.Errorf("%s：%w", infoPath, err)
		}
		if deviceMinor != minor {
			return nil, fmt.Errorf(
				"%s 报的 Device Minor %d 与 /dev/nvidia%d 的实际次设备号 %d 不一致"+
					"（映射不可信，拒绝猜测）", infoPath, minor, minor, deviceMinor)
		}
		if major == -1 {
			major = deviceMajor
		} else if deviceMajor != major {
			return nil, fmt.Errorf(
				"%s 的 /dev/nvidia%d 主设备号是 %d，与其它卡的 %d 不同（拒绝猜测）",
				infoPath, minor, deviceMajor, major)
		}
		byMinor[minor] = infoPath
		byUUID[uuid] = infoPath
		gpus = append(gpus, GPU{
			Major: deviceMajor, Minor: minor, UUID: uuid, BusID: entry.Name(),
		})
	}
	sort.Slice(gpus, func(i, j int) bool { return gpus[i].Minor < gpus[j].Minor })
	return gpus, nil
}

// rdevNumbers 从 st_rdev 拆出 (major, minor)。
//
// Linux 的编码是 glibc 的 dev_t 布局：major = (dev >> 8) & 0xfff（最多 12 位），
// minor = (dev & 0xff) | ((dev >> 12) & 0xfff00)。用 syscall.Major/Minor 的话
// 在 32 位 arm 上会被截断，这里按 glibc 的算法手写一份。
func rdevNumbers(device uint64) (int, int) {
	major := int((device >> 8) & 0xfff)
	minor := int(device&0xff) | int((device>>12)&0xfff00)
	return major, minor
}

// DetectDevMajor 尽力探测 NVIDIA 字符设备的真实主设备号（探测不到返回 0）。
//
// 用途只有一个：在 prepare 阶段识别 device cgroup 里"放行 NVIDIA 设备"的规则
// （那些规则没有 path，只能按 major 认）。探测不到就不动 cgroup 规则 ——
// 猜着删会误伤别家的设备（Ascend 是 234/235）。
func DetectDevMajor(devRoot string) int {
	for _, name := range []string{"nvidiactl", "nvidia0"} {
		path := filepath.Join(devRoot, name)
		info, err := os.Stat(path)
		if err != nil || info.Mode()&os.ModeCharDevice == 0 {
			continue
		}
		if stat, ok := info.Sys().(*syscall.Stat_t); ok {
			major, _ := rdevNumbers(uint64(stat.Rdev))
			return major
		}
	}
	return 0
}

// deviceNumbersOf 取 /dev/nvidia<minor> 的真实 (major, minor)，并确认它是字符设备。
//
// 只有 (major, minor) 都对上 procfs 的设备才是同一台设备；这也是跨厂商同 minor
// 错配（昇腾 236:0 ↔ NVIDIA 195:0）唯一的硬拦路。
func deviceNumbersOf(devRoot string, minor int) (int, int, error) {
	path := filepath.Join(devRoot, fmt.Sprintf("nvidia%d", minor))
	info, err := os.Stat(path)
	if err != nil {
		return 0, 0, fmt.Errorf(
			"读不到 %s（设备节点缺失，无法核对它的 major/minor：%v），拒绝猜测", path, err)
	}
	if info.Mode()&os.ModeCharDevice == 0 {
		return 0, 0, fmt.Errorf("%s 不是字符设备，拒绝猜测", path)
	}
	device, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return 0, 0, fmt.Errorf("无法读取 %s 的设备号", path)
	}
	major, minorNumber := rdevNumbers(uint64(device.Rdev))
	return major, minorNumber, nil
}

// parseGPUInformation 从一份 information 文件里取 Device Minor 与 GPU UUID。
func parseGPUInformation(text string) (int, string, error) {
	minorText, uuid := "", ""
	for _, line := range strings.Split(text, "\n") {
		key, value, ok := strings.Cut(line, ":")
		if !ok {
			continue
		}
		switch strings.TrimSpace(key) {
		case "Device Minor":
			minorText = strings.TrimSpace(value)
		case "GPU UUID":
			uuid = strings.TrimSpace(value)
		}
	}
	if minorText == "" {
		return 0, "", errors.New("缺少 Device Minor（驱动 procfs 格式不认识，拒绝猜测）")
	}
	minor, err := strconv.Atoi(minorText)
	if err != nil || minor < 0 {
		return 0, "", fmt.Errorf("Device Minor %q 不是非负整数", minorText)
	}
	if uuid == "" {
		return 0, "", errors.New("缺少 GPU UUID（驱动 procfs 格式不认识，拒绝猜测）")
	}
	return minor, uuid, nil
}

// ── 租约 → GPU 集合 ──────────────────────────────────────────────

// leaseDevicesError 描述租约设备清单本身不合法。
//
// 契约：租约里的设备共享**同一个 major**（native sandbox 的 _device_major 也
// 要求这一点），空的 devices 才是"这台机器没有 GPU / 这个沙盒没租到 GPU"。
// 混合 major 或写坏的 minor 说明 Worker 侧的数据不对，这时**不能**挑一个 major
// 继续 —— 那样会把"我们没看懂"变成"少发几张卡"或"发错卡"。
func leaseDevicesError(devices []string, reason string) error {
	return fmt.Errorf("Worker 报的设备清单不合法（%s）：%v", reason, devices)
}

// SelectGPUs 把租约设备映射成 GPU 列表。
//
// 空 devices 才是 CPU-only 租约（返回 (nil, nil)）；非空时必须每一台都是
// "major:minor"、全部同一个 major、**且那个 major 与本机 /dev/nvidiaN 的真实
// 主设备号一致**，minor 还要能在 procfs 的 minor→UUID 映射里找到。任一条件不满足
// 都返回 error：宁可让容器起不来，也不能把昇腾的 236:0 当成 NVIDIA 的 0 号卡。
func SelectGPUs(devices []string, gpus []GPU) ([]GPU, error) {
	if len(devices) == 0 {
		return nil, nil
	}
	byMinor := make(map[int]GPU, len(gpus))
	for _, gpu := range gpus {
		byMinor[gpu.Minor] = gpu
	}

	major := -1
	seen := map[int]bool{}
	var selected []GPU
	for _, device := range devices {
		majorText, minorText, ok := strings.Cut(device, ":")
		if !ok {
			return nil, leaseDevicesError(devices, "不是 major:minor 形式："+device)
		}
		parsedMajor, err := strconv.Atoi(strings.TrimSpace(majorText))
		if err != nil || parsedMajor < 0 {
			return nil, leaseDevicesError(devices, "major 不是非负整数："+device)
		}
		minor, err := strconv.Atoi(strings.TrimSpace(minorText))
		if err != nil || minor < 0 {
			return nil, leaseDevicesError(devices, "minor 不是非负整数："+device)
		}
		if major == -1 {
			major = parsedMajor
		} else if parsedMajor != major {
			return nil, leaseDevicesError(devices,
				fmt.Sprintf("出现多个 major（%d 与 %d），Neu Box 的租约只有单一 major",
					major, parsedMajor))
		}
		if seen[minor] {
			continue
		}
		gpu, ok := byMinor[minor]
		if !ok {
			return nil, fmt.Errorf(
				"租约里的设备（%d:%d）在本机 NVIDIA procfs 里找不到对应的卡（已知 minor：%v），"+
					"拒绝猜测", major, minor, knownMinors(gpus))
		}
		if gpu.Major != major {
			return nil, fmt.Errorf(
				"租约里的设备（%d:%d）与 /dev/nvidia%d 的真实主设备号 %d 不一致："+
					"这不是同一台设备（跨厂商同 minor 会发错卡），拒绝启动",
				major, minor, minor, gpu.Major)
		}
		seen[minor] = true
		selected = append(selected, gpu)
	}
	sort.Slice(selected, func(i, j int) bool { return selected[i].Minor < selected[j].Minor })
	return selected, nil
}

func knownMinors(gpus []GPU) []int {
	minors := make([]int, 0, len(gpus))
	for _, gpu := range gpus {
		minors = append(minors, gpu.Minor)
	}
	sort.Ints(minors)
	return minors
}

// ── 官方 hook 路径解析 ───────────────────────────────────────────

// ResolveHook 决定用哪个 NVIDIA hook 路径：配置的优先，否则在常见位置找。
//
// 配置了但不可用**直接失败**（不能悄悄退回别的路径：那会让"配了个不存在的
// hook"变成"用了另一份工具链"）。
func ResolveHook(configured string) (string, error) {
	if path := strings.TrimSpace(configured); path != "" {
		if !filepath.IsAbs(path) {
			return "", fmt.Errorf("%s 必须是绝对路径，实际 %q", EnvHookPath, path)
		}
		if !executableFile(path) {
			return "", fmt.Errorf(
				"NVIDIA 官方 hook %q 不存在或不可执行（%s）；装 NVIDIA Container Toolkit 后重试",
				path, EnvHookPath)
		}
		return path, nil
	}
	candidates := []string{
		"/usr/bin/nvidia-container-runtime-hook",
		"/usr/local/bin/nvidia-container-runtime-hook",
		"/usr/sbin/nvidia-container-runtime-hook",
	}
	for _, candidate := range candidates {
		if executableFile(candidate) {
			return candidate, nil
		}
	}
	return "", fmt.Errorf(
		"找不到 NVIDIA 官方 prestart hook（找过 %s）。装 NVIDIA Container Toolkit "+
			"（legacy 模式）后重试，或用 %s 显式指定",
		strings.Join(candidates, ", "), EnvHookPath)
}

func executableFile(path string) bool {
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() {
		return false
	}
	return info.Mode().Perm()&0o111 != 0
}

// ── Worker 租约查询 ──────────────────────────────────────────────

// HTTPClient 是查 Worker 的客户端接口（测试里换成替身）。
type HTTPClient interface {
	Get(url string) (*http.Response, error)
}

// Lease 是 Worker 确认的容器授权。
type Lease struct {
	// Found 表示 Worker 认得这个容器（有已确认的登记），且沙盒是 ACTIVE。
	Found bool
	// Sandbox 是 Worker 回答的沙盒名。
	Sandbox string
	// Devices 是沙盒租约里的设备（"major:minor"）。
	Devices []string
	// Notes 记录这次查询里值得写进日志的东西。
	Notes []string
}

// statusResponse 是 /sandbox/status 的响应体。
//
// 字段用指针/切片区分"没给"和"给了空值"：一个声称有沙盒却缺 devices 或 state
// 的响应是**坏响应**，不能当成"CPU-only 租约"悄悄放过 —— 那正好是"把没看懂
// 变成少发卡"的那条路。
type statusResponse struct {
	SandboxName *string `json:"sandbox_name"`
	Sandbox     *struct {
		Devices *[]string `json:"devices"`
		State   *string   `json:"state"`
	} `json:"sandbox"`
}

// QueryLease 问 Worker 这个容器绑在哪个沙盒、租了哪些设备。
//
// 三种结果必须分开：
//
//	Found=false, err=nil   Worker 明确说"没有这个容器的登记"（sandbox_name 为
//	                       null/空）。这不是"CPU-only"，调用方按没授权处理。
//	err != nil             查询失败或**响应不完整/不合法**（连不上、超时、非 200、
//	                       坏 JSON、有沙盒却没有 devices/state、state 不是 ACTIVE
//	                       之外还缺字段）。这一类一律让容器起不来。
//	Found=true             有 ACTIVE 沙盒；Devices 是**显式给出的**数组
//	                       （空数组 = 明确的 CPU-only 租约）。
//
// 走 container 而不是 pid/annotation：这个端点的答案来自 Worker 的容器登记记录
// （由我们的登记 hook 写下的、身份交叉验证过的那一份），所以它能正确覆盖
// `docker start` 借条改绑的情况。**不查 Docker**：hook 跑在 Docker 的路径里。
func QueryLease(workerURL, containerID string, client HTTPClient) (Lease, error) {
	if client == nil {
		client = &http.Client{Timeout: httpTimeout}
	}
	endpoint := strings.TrimSuffix(workerURL, "/") + "/sandbox/status?container=" +
		url.QueryEscape(containerID)
	response, err := client.Get(endpoint)
	if err != nil {
		var netErr net.Error
		if errors.As(err, &netErr) && netErr.Timeout() {
			return Lease{}, fmt.Errorf("查询 %s 超时：拿不到容器的设备授权，容器不会启动", endpoint)
		}
		return Lease{}, fmt.Errorf("查询 %s 失败：%w", endpoint, err)
	}
	defer response.Body.Close()
	// 响应体必须有界：Worker 是自己人，但这条路径上是 runc 的 create。
	body, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		return Lease{}, fmt.Errorf("读 %s 的响应失败：%w", endpoint, err)
	}
	if response.StatusCode != http.StatusOK {
		return Lease{}, fmt.Errorf("GET %s 返回 %s：%s", endpoint, response.Status,
			snippet(body))
	}
	var payload statusResponse
	if err := json.Unmarshal(body, &payload); err != nil {
		return Lease{}, fmt.Errorf("解析 %s 的响应失败（%v）：%s", endpoint, err, snippet(body))
	}
	if payload.SandboxName == nil || strings.TrimSpace(*payload.SandboxName) == "" {
		// 未登记：这是明确答案，不是错误。flag 由调用方按"没有授权"处理。
		if payload.Sandbox != nil {
			return Lease{}, fmt.Errorf(
				"GET %s 的响应自相矛盾：sandbox_name 为空却给了 sandbox 对象：%s",
				endpoint, snippet(body))
		}
		return Lease{}, nil
	}
	name := *payload.SandboxName
	if payload.Sandbox == nil {
		return Lease{}, fmt.Errorf(
			"GET %s 的响应不完整：给了 sandbox_name=%q 却没有 sandbox 对象（%s）",
			endpoint, name, snippet(body))
	}
	if payload.Sandbox.Devices == nil {
		return Lease{}, fmt.Errorf(
			"GET %s 的响应不完整：沙盒 %s 没有 devices 字段（缺失或 null）。"+
				"空数组才表示 CPU-only 租约", endpoint, name)
	}
	if payload.Sandbox.State == nil {
		return Lease{}, fmt.Errorf(
			"GET %s 的响应不完整：沙盒 %s 没有 state 字段，无法确认授权仍然有效",
			endpoint, name)
	}
	state := strings.ToUpper(strings.TrimSpace(*payload.Sandbox.State))
	if state == "" {
		return Lease{}, fmt.Errorf(
			"GET %s 的响应不完整：沙盒 %s 的 state 是空串，无法确认授权仍然有效",
			endpoint, name)
	}
	lease := Lease{
		Sandbox: name,
		Devices: append([]string(nil), (*payload.Sandbox.Devices)...),
	}
	if state != "ACTIVE" {
		// 沙盒存在但已经不是 ACTIVE（DESTROYING 之类）：授权不再作数。
		lease.Notes = append(lease.Notes, fmt.Sprintf(
			"沙盒 %s 的状态是 %s，不是 ACTIVE：按没有 GPU 授权处理", name, state))
		return lease, nil
	}
	lease.Found = true
	return lease, nil
}

func snippet(raw []byte) string {
	text := strings.TrimSpace(string(raw))
	text = strings.ReplaceAll(text, "\n", " | ")
	if len(text) > 300 {
		return text[:300] + "…"
	}
	return text
}

// ── 不支持的模式识别 ─────────────────────────────────────────────

// Unsupported 描述一个"这个容器用了我没实现的模式"的判断结果。
type Unsupported struct {
	// Reason 给操作者看（会出现在 runc 的错误里）。
	Reason string
}

// DetectUnsupported 检查 spec 里那些本 handler 明确不支持的请求形式。
//
// 识别的是**真实形式**，不是我们自己发明的标记：
//
//	CDI     NVIDIA_VISIBLE_DEVICES 里出现 nvidia.com/gpu=...（CDI 设备名），
//	        或 spec 里已经注入了 nvidia-cdi-hook 系列 hook，或 annotations 里
//	        有 cdi.k8s.io/... 键；
//	MIG     NVIDIA_MIG_CONFIG_DEVICES / NVIDIA_MIG_MONITOR_DEVICES 非空，
//	        或可见设备写成 0:0 这种"GPU:MIG 实例"形式；
//	IMEX    NVIDIA_IMEX_CHANNELS 非空。
//
// 这些都是"未建模的请求"：宁可拒绝并说清楚，也不假装处理过。
func DetectUnsupported(spec *ocispec.Document) (Unsupported, bool) {
	env, err := SpecEnv(spec)
	if err != nil {
		return Unsupported{Reason: err.Error()}, true
	}
	if value := strings.TrimSpace(env[envVisibleDevices]); strings.Contains(value, cdiDevicePrefix) {
		return Unsupported{Reason: fmt.Sprintf(
			"%s=%q 是 CDI 设备名：本实现只支持 NVIDIA Container Toolkit 的 legacy 模式。"+
				"请把 Toolkit 切成 legacy 后重跑：\n"+
				"  sudo nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy\n"+
				"然后重启 Docker。CDI/JIT-CDI 本轮不支持。",
			envVisibleDevices, value)}, true
	}
	for _, key := range []string{envMIGConfig, envMIGMonitor} {
		if value := strings.TrimSpace(env[key]); value != "" {
			return Unsupported{Reason: fmt.Sprintf(
				"%s=%q：MIG 管理设备不在本轮支持范围（租约按整卡 minor 建模），拒绝启动",
				key, value)}, true
		}
	}
	if value := strings.TrimSpace(env[envIMEXChannels]); value != "" {
		return Unsupported{Reason: fmt.Sprintf(
			"%s=%q：IMEX 通道不在本轮支持范围，拒绝启动", envIMEXChannels, value)}, true
	}
	// 按 MIG 实例可见的形式有两种，都要认出来：
	//   0:0                索引:实例（MIG 实例用冒号）
	//   MIG-GPU-.../1/0    MIG 实例 UUID
	// 只查冒号会漏掉后者，于是把"要一个 1g.5gb 切片"的请求悄悄改成整卡 ——
	// 那是**放大**权限，比拒绝危险得多。
	if value := strings.TrimSpace(env[envVisibleDevices]); isMIGVisibility(value) {
		return Unsupported{Reason: fmt.Sprintf(
			"%s=%q 看起来是按 MIG 实例可见（本实现按整卡 minor 建模，没有 MIG 切片概念），"+
				"不在本轮支持范围，拒绝启动", envVisibleDevices, value)}, true
	}

	// spec 里已经注入 CDI hook / annotations 说明有人按 CDI 路径配过这个容器。
	if reason, found := detectCDIHooks(spec); found {
		return Unsupported{Reason: reason}, true
	}
	annotations, err := spec.Annotations()
	if err != nil {
		return Unsupported{Reason: err.Error()}, true
	}
	for key := range annotations {
		if strings.HasPrefix(key, "cdi.k8s.io/") {
			return Unsupported{Reason: fmt.Sprintf(
				"spec 里的 annotation %q 是 CDI 注入标记：本实现只支持 legacy 模式，"+
					"请把 NVIDIA Container Toolkit 切成 legacy 后重跑", key)}, true
		}
	}
	return Unsupported{}, false
}

// isMIGVisibility 判断 NVIDIA_VISIBLE_DEVICES 的取值是不是"按 MIG 实例"。
//
// 官方文档里 MIG 可见性的写法是 GPU:instance（如 0:0）或用 MIG 实例的 UUID
// （MIG-GPU-<uuid>/<gi>/<ci>）。这两种都不能被当成整卡列表。
func isMIGVisibility(value string) bool {
	if value == "" || value == "all" || value == "none" || value == emptyVisibleDevices {
		return false
	}
	for _, item := range strings.Split(value, ",") {
		item = strings.TrimSpace(item)
		if item == "" {
			continue
		}
		// MIG 实例 UUID：MIG-GPU-.../gi/ci（也见过 MIG-<uuid> 的形式）。
		if strings.HasPrefix(item, "MIG-") {
			return true
		}
		// 索引:实例。GPU UUID 里没有冒号，所以冒号就意味着 MIG 切片。
		if strings.Contains(item, ":") {
			return true
		}
	}
	return false
}

// detectCDIHooks 在 hooks 里找 nvidia-cdi-hook（CDI/JIT-CDI 的注入器）。
func detectCDIHooks(spec *ocispec.Document) (string, bool) {
	hooks, err := spec.Hooks()
	if err != nil {
		return err.Error(), true
	}
	for phase := range hooks {
		entries, err := spec.PhaseHooks(hooks, phase)
		if err != nil {
			return err.Error(), true
		}
		for _, entry := range entries {
			path := ocispec.HookPath(entry)
			if strings.Contains(filepath.Base(path), "nvidia-cdi-hook") {
				return fmt.Sprintf(
					"spec 的 hooks.%s 里已经有 %s（CDI/JIT-CDI 注入器）："+
						"本实现只支持 legacy 模式，请把 NVIDIA Container Toolkit 切成 legacy "+
						"（nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy）",
					phase, path), true
			}
		}
	}
	return "", false
}

// SpecEnv 取环境变量表。
//
// 同一条协议要处理两种文档：bundle 的 config.json（env 在 process.env 下面）和
// exec 的那份 **OCI Process** JSON（env 就在顶层）。所以先找 process 子对象，
// 没有就把这份文档本身当成 process —— Process JSON 里不会有 "process" 键，
// 不会有歧义。
//
// 返回值是 (name → value)。null / 缺字段都当空表（官方 hook 也是这个语义：
// 没有 NVIDIA_VISIBLE_DEVICES 等于 void）。
func SpecEnv(spec *ocispec.Document) (map[string]string, error) {
	process, ok, err := spec.Nested("process")
	if err != nil {
		return map[string]string{}, err
	}
	if !ok {
		process = spec.Fields
	}
	raw, ok := process["env"]
	if !ok {
		return map[string]string{}, nil
	}
	entries, err := ocispec.StringArray(raw)
	if err != nil {
		return nil, fmt.Errorf("process.env 不是字符串数组：%w", err)
	}
	env := map[string]string{}
	for _, entry := range entries {
		key, value, _ := strings.Cut(entry, "=")
		env[key] = value
	}
	return env, nil
}

// SetSpecEnv 把环境变量表写回 spec.process.env（保持原有顺序，未知项原样保留）。
func SetSpecEnv(spec *ocispec.Document, updates map[string]string) error {
	process, ok, err := spec.Nested("process")
	if err != nil {
		return err
	}
	nested := ok
	if !nested {
		// 顶层就是 Process 对象（runc exec 的那份）：没有 process 键也没有
		// cwd/args 之外的容器级字段，直接写顶层。
		process = spec.Fields
	}
	var entries []string
	if raw, exists := process["env"]; exists {
		entries, err = ocispec.StringArray(raw)
		if err != nil {
			return fmt.Errorf("process.env 不是字符串数组：%w", err)
		}
	}
	// 先按原顺序改已有键，把没出现过的排在后面。同一个键在 OCI env 里出现两次时
	// 后面的胜出（glibc getenv 语义），所以我们把所有同位键都改掉，避免一个旧值
	// 藏在后面又生效。
	remaining := make(map[string]string, len(updates))
	for key, value := range updates {
		remaining[key] = value
	}
	for index, entry := range entries {
		key, _, _ := strings.Cut(entry, "=")
		if value, ok := remaining[key]; ok {
			entries[index] = key + "=" + value
			delete(remaining, key)
		}
	}
	for _, key := range sortedKeys(remaining) {
		entries = append(entries, key+"="+remaining[key])
	}
	encoded, err := json.Marshal(entries)
	if err != nil {
		return fmt.Errorf("序列化 process.env：%w", err)
	}
	process["env"] = encoded
	if !nested {
		spec.Fields["env"] = encoded
		return nil
	}
	return spec.SetNested("process", process)
}

func sortedKeys(values map[string]string) []string {
	keys := make([]string, 0, len(values))
	for key := range values {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	return keys
}

// selfPath 返回本可执行文件的真实路径。
//
// prestart hook 必须用绝对路径写进 spec：runc 不保证 hook 的工作目录，而
// argv[0] 只有在 exec 时才会被解析。
func selfPath() (string, error) {
	path, err := os.Executable()
	if err != nil {
		return "", err
	}
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil {
		return path, nil
	}
	return resolved, nil
}

// processIdentity 是 prestart hook 从 stdin 拿到的 OCI state 里我们需要的字段。
type processIdentity struct {
	ID     string
	PID    int
	Bundle string
}

// parsePrestartState 解析 OCI state。
//
// prestart hook 的 stdin 是 runtime-spec 的 State：{ociVersion, id, pid, bundle,
// annotations...}。我们只要 id（查 Worker）和 bundle（排错用）。
func parsePrestartState(raw []byte) (processIdentity, error) {
	var state struct {
		ID     string `json:"id"`
		PID    int    `json:"pid"`
		Bundle string `json:"bundle"`
	}
	if err := json.Unmarshal(raw, &state); err != nil {
		return processIdentity{}, fmt.Errorf("解析容器状态：%w", err)
	}
	if strings.TrimSpace(state.ID) == "" {
		return processIdentity{}, errors.New("容器状态里没有 id")
	}
	return processIdentity{ID: state.ID, PID: state.PID, Bundle: state.Bundle}, nil
}

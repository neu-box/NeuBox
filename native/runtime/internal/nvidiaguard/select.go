package nvidiaguard

// 这一份是 NVIDIA handler 的决策本体：给定"哪个容器、什么阶段"，决定要不要动
// spec、动成什么样、以及做不到时怎么失败。
//
// 与 nvidiaguard.go 的分工：那边是"读本机事实"（procfs、/dev、官方 hook 路径、
// Worker 租约），这边是"按事实改写 OCI 上下文"。副作用（写文件、写 stdout 答复）
// 由 cmd/neu-nvidia-guard 负责，这里只返回结论，所以可以直接单测。

import (
	"encoding/json"
	"fmt"
	"path/filepath"
	"sort"
	"strings"

	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// Outcome 是 prepare/exec 处理的结果，由 handler 的 main 转成协议答复。
type Outcome struct {
	// Skipped 这个容器不需要处理（非 GPU 容器、未受管的普通容器…）。
	Skipped bool
	// Changed 确实改了 spec。
	Changed bool
	// Denied 拒绝启动（Reason 会进 runc 的错误信息）。
	Denied bool
	Reason string
	Notes  []string
}

// denyOutcome 是"我们看得出这个容器有问题，必须拒绝"的构造器。
func denyOutcome(format string, args ...any) Outcome {
	return Outcome{Denied: true, Reason: fmt.Sprintf(format, args...)}
}

// skipOutcome 是"这个容器与我无关"的构造器，总要带一句说明。
func skipOutcome(format string, args ...any) Outcome {
	return Outcome{Skipped: true, Notes: []string{fmt.Sprintf(format, args...)}}
}

// hookPhase 是我们把三条 prestart hook 排在一起的那个阶段。
//
// runc 先跑 prestart 再跑 createRuntime（libcontainer/process_linux.go），所以
// 只要官方 hook 在 prestart，我们的登记 hook 与选择 hook 也必须落在这里，
// 否则注入器会看到一份"还没被收敛过"的 spec。
const hookPhase = "prestart"

// registrationHookTimeout 与 general wrapper 注入的 hook timeout 保持一致。
const registrationHookTimeout = 10

// officialHookBasenames 是 NVIDIA 官方注入 hook 认得的名字。
//
// 老版本 toolkit 装的是 nvidia-container-runtime-hook；新版本把同一组件也叫
// nvidia-container-toolkit。两者都可能被站点/工具链自己写进 spec，认名字是为了
// "已经在就不重复注入"，而不是替换掉人家的记录。
var officialHookBasenames = map[string]bool{
	"nvidia-container-runtime-hook": true,
	"nvidia-container-toolkit":      true,
}

// Prepare 处理 runc create/run（prepare 阶段）。
//
// 它只整理 OCI 上下文，不做设备决定 —— 真正的租约只有到 prestart 里问过 Worker
// 才知道（`docker start` 会让 annotation 失效），所以选择留在 select 阶段做。
//
// 判断顺序很关键，每一步都是为了"不要让无关容器依赖 NVIDIA 工具链/Worker"：
//
//  1. 这个容器是不是 Neu Box 受管（有 sandbox_cgroup annotation）？
//  2. 它是不是真的在要 GPU（NVIDIA_VISIBLE_DEVICES 非 void/none、或 spec 里已经
//     有 NVIDIA 设备/挂载/官方 hook）？
//     - 都不是 → skip，一个字节都不动（普通 CPU 容器不受影响）；
//     - 要 GPU 但不受管 → deny（没有沙盒就没有租约，不能让它直接拿到物理卡）；
//  3. 才轮到"不支持的模式"（CDI/MIG/IMEX）与官方 hook 是否存在。
func Prepare(spec *ocispec.Document, settings Settings, hookPath, hookPhaseSetting string) Outcome {
	managed, err := isManaged(spec)
	if err != nil {
		return denyOutcome("%v", err)
	}
	nvidiaMajor := DetectDevMajor(settings.DevRoot)
	request, err := inspectGPURequest(spec, nvidiaMajor)
	if err != nil {
		return denyOutcome("%v", err)
	}

	switch {
	case !request.requested && !managed:
		return skipOutcome("普通容器（无 sandbox annotation、没有 NVIDIA 设备请求）：不注入 NVIDIA 链路")
	case !request.requested:
		return skipOutcome(
			"受管容器没有 NVIDIA 设备请求（%s=%q，spec 里也没有 NVIDIA 设备）：不做 NVIDIA 注入",
			envVisibleDevices, request.visible)
	case !managed:
		return denyOutcome(
			"容器请求了 NVIDIA 设备（%s=%q%s），但它没有 Neu Box 的 %s annotation："+
				"没有沙盒就没有设备租约，拒绝启动。需要在沙盒内用 `neubox docker start`，"+
				"或把 %s 显式设成 %s",
			envVisibleDevices, request.visible, request.detail, annotationSandbox,
			envVisibleDevices, emptyVisibleDevices)
	}

	if unsupported, found := DetectUnsupported(spec); found {
		return denyOutcome("%s", unsupported.Reason)
	}

	hooks, err := spec.Hooks()
	if err != nil {
		return denyOutcome("%v", err)
	}
	// 已存在的官方记录可能使用站点路径或 toolkit 别名；校验实际保留的路径。
	existingOfficial := findOfficialHookRecord(hooks)
	configuredHook := settings.HookPath
	if existingOfficial != nil {
		configuredHook = ocispec.HookPath(existingOfficial)
	}
	officialHookPath, err := ResolveHook(configuredHook)
	if err != nil {
		return denyOutcome("%v", err)
	}

	var notes []string
	self, err := selfPath()
	if err != nil {
		return denyOutcome("无法确定本 handler 自身的路径：%v", err)
	}
	if !ocispec.ValidPhase(hookPhaseSetting) {
		// wrapper 的配置写错了。我们可以把它挪到 prestart（我们要排三条），
		// 但要记下来 —— 静默改动运维配置不是好习惯。
		notes = append(notes, fmt.Sprintf(
			"NEU_BOX_HOOK_PHASE=%q 不是 OCI 阶段，改按 %s 排序", hookPhaseSetting, hookPhase))
	}

	// 先把"预先暴露整机 GPU"的东西清掉：docker --gpus / --device /dev/nvidiaN
	// 会往 linux.devices 与 device cgroup 规则里写东西，那会绕过下面按租约做的
	// 选择（容器不用等 Toolkit 注入就已经看得见卡）。清理只针对 NVIDIA 相关的
	// 条目，其它设备、其它规则与未知 JSON 字段原样保留。
	if stripped := stripGPUExposure(spec, nvidiaMajor); len(stripped) > 0 {
		notes = append(notes, "已清除预付的 GPU 暴露："+strings.Join(stripped, "、"))
	}

	// 摘掉我们自己的两条 hook（可能在任意阶段，可能重复），稍后按固定顺序放回
	// prestart 的最前面。dangling 的登记 hook 会被调两次，多跑一次就多一个能卡住
	// 容器的机会。
	registration, foundRegistration := findHookAnywhere(spec, hooks, hookPath)
	// 站点可能给官方 hook 配了自己的 args/env/timeout（例如 --config）。
	// 重排顺序只挪位置，记录本身原样保留 —— 所以要在删它之前先抓在手里。
	_, hadSelect := findHookAnywhere(spec, hooks, self)
	removeHookEverywhere(spec, hooks, hookPath)
	removeHookEverywhere(spec, hooks, self)
	removeOfficialHook(spec, hooks)

	prestart, err := spec.PhaseHooks(hooks, hookPhase)
	if err != nil {
		return denyOutcome("%v", err)
	}

	ordered := make([]json.RawMessage, 0, len(prestart)+3)
	// ① 登记 hook：已经在 spec 里就沿用原记录（保留 timeout/env）。
	if !foundRegistration {
		record, err := ocispec.HookRecord(hookPath, []string{"neu-box-hook"}, registrationHookTimeout)
		if err != nil {
			return denyOutcome("构造登记 hook 记录失败：%v", err)
		}
		registration = record
	}
	ordered = append(ordered, registration)
	// ② 本 handler 的 select：新记录（它自己的参数就是我们定的）。
	selectRecord, err := ocispec.HookRecord(
		self, []string{"neu-box-nvidia-guard", SelectSubcommand}, registrationHookTimeout)
	if err != nil {
		return denyOutcome("构造 select hook 记录失败：%v", err)
	}
	ordered = append(ordered, selectRecord)
	// ③ 官方 hook：已在 spec 里就原样沿用（含自定义 args/env/timeout），
	// 否则按 toolkit 自己的写法新建。
	if hadSelect {
		notes = append(notes, "已用新记录替换掉旧的 select hook")
	}
	if existingOfficial != nil {
		ordered = append(ordered, existingOfficial)
	} else {
		record, err := ocispec.HookRecord(
			officialHookPath, []string{"nvidia-container-runtime-hook", "prestart"},
			registrationHookTimeout)
		if err != nil {
			return denyOutcome("构造 NVIDIA hook 记录失败：%v", err)
		}
		ordered = append(ordered, record)
	}
	ordered = append(ordered, prestart...)

	encoded, err := json.Marshal(ordered)
	if err != nil {
		return denyOutcome("序列化 hooks.%s 失败：%v", hookPhase, err)
	}
	hooks[hookPhase] = encoded
	if err := spec.EncodeHooks(hooks); err != nil {
		return denyOutcome("%v", err)
	}

	notes = append(notes, fmt.Sprintf(
		"hooks.%s 顺序：登记 %s → 选择 select → 官方 %s",
		hookPhase, hookPath, officialHookPath))
	return Outcome{Changed: true, Notes: notes}
}

// Select 处理 prestart 里的 select 动作：读容器身份、问 Worker 要租约、把
// NVIDIA_VISIBLE_DEVICES 收敛成 GPU UUID 列表。
//
// 参数 state 是 runc 喂给 prestart hook 的 OCI state（stdin 内容）。我们用它里面
// 的容器 ID 查 Worker —— 这正是登记 hook 刚刚确认过的那份授权，所以 `docker
// start` 借条改绑之后也是对的。
//
// select 只出现在受管容器的 prestart 链里（见 Prepare），所以这里**不接受"没有
// 租约"**：Worker 查不到这个容器就说明授权没成立，让容器起不来才是对的。否则
// 一个已撤销授权/未授权的 GPU 请求会被悄悄改写成 CPU 容器，看起来"成功了"。
func Select(spec *ocispec.Document, settings Settings, state []byte, client HTTPClient,
	workerURL string) Outcome {
	var notes []string

	identity, err := parsePrestartState(state)
	if err != nil {
		return denyOutcome("无法确定容器身份：%v", err)
	}
	if unsupported, found := DetectUnsupported(spec); found {
		return denyOutcome("%s", unsupported.Reason)
	}

	lease, err := QueryLease(workerURL, identity.ID, client)
	if err != nil {
		// 查询失败 = 我们不知道这个容器能不能拿 GPU，一律不放行。
		return denyOutcome("%v", err)
	}
	notes = append(notes, lease.Notes...)
	if !lease.Found {
		return denyOutcome(
			"容器 %s 在 Worker 上没有有效的设备授权（沙盒不存在、已释放或正在销毁）："+
				"没有租约就不注入 GPU，也不能把它降级成 CPU 容器悄悄启动",
			identity.ID)
	}

	if len(lease.Devices) == 0 {
		// 明确的 CPU-only 租约（Worker 显式给了空数组）才是允许写 void 的唯一情形。
		if err := SetSpecEnv(spec, map[string]string{envVisibleDevices: emptyVisibleDevices}); err != nil {
			return denyOutcome("写入 %s 失败：%v", envVisibleDevices, err)
		}
		notes = append(notes, fmt.Sprintf(
			"沙盒 %s 的租约里没有 GPU（CPU-only）：%s=%s",
			lease.Sandbox, envVisibleDevices, emptyVisibleDevices))
		return Outcome{Changed: true, Notes: notes}
	}

	gpus, err := ReadGPUs(settings.ProcRoot, settings.DevRoot)
	if err != nil {
		return denyOutcome("无法把租约映射到 GPU（%v）；拒绝在映射不清的情况下注入设备", err)
	}
	selected, err := SelectGPUs(lease.Devices, gpus)
	if err != nil {
		return denyOutcome("%v", err)
	}
	if len(selected) == 0 {
		return denyOutcome(
			"沙盒 %s 的租约里有设备 %v，但没有一台能映射到本机 GPU；拒绝启动",
			lease.Sandbox, lease.Devices)
	}

	uuids := make([]string, 0, len(selected))
	for _, gpu := range selected {
		uuids = append(uuids, gpu.UUID)
	}
	sort.Strings(uuids)
	env, err := SpecEnv(spec)
	if err != nil {
		return denyOutcome("读容器环境变量失败：%v", err)
	}
	before := strings.TrimSpace(env[envVisibleDevices])
	if err := SetSpecEnv(spec, map[string]string{
		envVisibleDevices: strings.Join(uuids, ","),
	}); err != nil {
		return denyOutcome("写入 %s 失败：%v", envVisibleDevices, err)
	}
	notes = append(notes, fmt.Sprintf(
		"沙盒 %s 的租约映射到 GPU %s：%s %q → %q",
		lease.Sandbox, strings.Join(uuids, ","), envVisibleDevices,
		before, strings.Join(uuids, ",")))
	return Outcome{Changed: true, Notes: notes}
}

// Exec 处理 runc exec：**不重新注入设备**，只做明确的校验与记录。
//
// 为什么什么都不改：`docker exec` 起的是同一个 mount namespace 里的新进程，
// 设备节点与驱动库是 create 时注入好的；exec 自己去"重新注入"只会扩大权限
// （比如把 NVIDIA_VISIBLE_DEVICES 覆盖成 all）。
func Exec(process *ocispec.Document, settings Settings, hookPhaseSetting string) Outcome {
	if unsupported, found := DetectUnsupported(process); found {
		return denyOutcome("%s", unsupported.Reason)
	}
	env, err := SpecEnv(process)
	if err != nil {
		return denyOutcome("读 exec 进程环境变量失败：%v", err)
	}
	value := strings.TrimSpace(env[envVisibleDevices])
	if value == "" || value == emptyVisibleDevices {
		return Outcome{Notes: []string{
			"exec 进程没有请求额外设备：沿用容器 create 时注入的设备与挂载",
		}}
	}
	// exec 阶段改可见设备没有任何用处（设备是 create 时注入的），但把它当成
	// "想扩权"的信号记下来，别让运维以为改这一行就等于改了授权。
	return Outcome{Notes: []string{fmt.Sprintf(
		"exec 进程的 %s=%q 不参与设备注入（设备在 create 时注入），保持原样",
		envVisibleDevices, value)}}
}

// ── spec 检查与清理 ──────────────────────────────────────────────

// isManaged 判断这个容器是不是 Neu Box 受管的（有 sandbox_cgroup annotation）。
func isManaged(spec *ocispec.Document) (bool, error) {
	sandbox, err := spec.Sandbox()
	if err != nil {
		return false, err
	}
	return strings.TrimSpace(sandbox) != "", nil
}

// gpuRequest 描述"这个容器在不在要 GPU"。
type gpuRequest struct {
	// requested 为真表示要处理 NVIDIA。
	requested bool
	// visible 是 spec 里 NVIDIA_VISIBLE_DEVICES 的原值（没有就是空串）。
	visible string
	// detail 是给操作者看的补充说明（例如"linux.devices 里有 /dev/nvidia0"）。
	detail string
}

// inspectGPURequest 判断这个容器是不是真的在要 GPU。
//
// 只看 NVIDIA 自己定义的形式，不用"不认识就当 GPU"这种猜测：
//
//	NVIDIA_VISIBLE_DEVICES 有值且不是 void/none（none = 明确不要 GPU）
//	spec 里已经有 NVIDIA 设备节点 / 挂载 / device cgroup 规则
//	spec 里已经有官方 NVIDIA hook
//
// 这三条之外的情况一律"不要 GPU" —— 这样普通 CPU 容器不会被拖进 NVIDIA 链路，
// 也就不会因为这台机器没装 Toolkit、或 Worker 不可达而起不来。
func inspectGPURequest(spec *ocispec.Document, nvidiaMajor int) (gpuRequest, error) {
	env, err := SpecEnv(spec)
	if err != nil {
		return gpuRequest{}, err
	}
	request := gpuRequest{visible: strings.TrimSpace(env[envVisibleDevices])}
	switch request.visible {
	case "", emptyVisibleDevices, "none":
		// 明确不要 GPU（官方语义：void / 空 / 未设置都不注入设备与驱动能力）。
	default:
		request.requested = true
	}
	// CDI 通常会把 NVIDIA_VISIBLE_DEVICES 设成 void，不能只靠该变量识别。
	if _, found := detectCDIHooks(spec); found {
		request.requested = true
	}
	annotations, err := spec.Annotations()
	if err != nil {
		return gpuRequest{}, err
	}
	for key, value := range annotations {
		if strings.HasPrefix(key, "cdi.k8s.io/") && strings.Contains(value, cdiDevicePrefix) {
			request.requested = true
		}
	}
	for _, key := range []string{envMIGConfig, envMIGMonitor, envIMEXChannels} {
		if strings.TrimSpace(env[key]) != "" {
			request.requested = true
		}
	}

	if exposure := findGPUExposure(spec, nvidiaMajor); len(exposure) > 0 {
		request.requested = true
		request.detail = "（spec 里已经预付了 NVIDIA 设备：" + strings.Join(exposure, "、") + "）"
	}
	if hooks, err := spec.Hooks(); err == nil {
		if findOfficialHookRecord(hooks) != nil {
			request.requested = true
		}
	}
	return request, nil
}

// gpuDeviceName 判断一个 /dev 路径是不是 NVIDIA 的设备节点。
//
// 认的是驱动自己的节点名：nvidia0..N、nvidiactl、nvidia-modeset、nvidia-uvm、
// nvidia-uvm-tools、nvidia-caps/…。
func gpuDeviceName(path string) bool {
	base := filepath.Base(strings.TrimSuffix(path, "/"))
	switch base {
	case "nvidiactl", "nvidia-modeset", "nvidia-uvm", "nvidia-uvm-tools", "nvidia-caps":
		return true
	}
	number := strings.TrimPrefix(base, "nvidia")
	if strings.HasPrefix(base, "nvidia-cap") && filepath.Base(filepath.Dir(path)) == "nvidia-caps" {
		number = strings.TrimPrefix(base, "nvidia-cap")
	}
	if number == "" || number == base {
		return false
	}
	for _, digit := range number {
		if digit < '0' || digit > '9' {
			return false
		}
	}
	return true
}

// findGPUExposure 列出 spec 里"预付给容器"的 NVIDIA 设备/挂载。
func findGPUExposure(spec *ocispec.Document, nvidiaMajor int) []string {
	var found []string
	for _, path := range nvidiaDevicePaths(spec) {
		found = append(found, "linux.devices "+path)
	}
	for _, path := range nvidiaMountPaths(spec) {
		found = append(found, "mount "+path)
	}
	for _, rule := range nvidiaCgroupRules(spec, nvidiaMajor) {
		found = append(found, "linux.resources.devices "+rule)
	}
	return found
}

// stripGPUExposure 清掉预付的 NVIDIA 暴露，返回清掉了什么（用于日志）。
//
// 为什么必须清：`docker run --gpus all` / `--device /dev/nvidia0` / 站点自己的
// OCI 配置会把设备节点、bind mount、device cgroup 规则直接写进 spec。那样容器
// 在 Toolkit 注入之前就已经看得见卡，我们后面把 NVIDIA_VISIBLE_DEVICES 改成租约
// 也没用 —— 设备已经在那里了。只清 NVIDIA 相关条目，其它设备与未知字段保留。
func stripGPUExposure(spec *ocispec.Document, nvidiaMajor int) []string {
	var stripped []string

	if linux, ok, err := spec.Nested("linux"); err == nil && ok {
		changed := false
		if raw, exists := linux["devices"]; exists {
			entries, err := objectArray(raw)
			if err == nil {
				kept := make([]json.RawMessage, 0, len(entries))
				for _, entry := range entries {
					path := stringField(entry, "path")
					if path != "" && gpuDeviceName(path) {
						stripped = append(stripped, "linux.devices "+path)
						changed = true
						continue
					}
					kept = append(kept, entry)
				}
				if changed {
					if encoded, err := json.Marshal(kept); err == nil {
						linux["devices"] = encoded
					}
				}
			}
		}
		if raw, exists := linux["resources"]; exists {
			if resources, err := toObject(raw); err == nil {
				if rawDevices, exists := resources["devices"]; exists {
					if rules, err := objectArray(rawDevices); err == nil {
						kept := make([]json.RawMessage, 0, len(rules))
						removed := false
						for _, rule := range rules {
							if reason := nvidiaRuleReason(rule, nvidiaMajor); reason != "" {
								stripped = append(stripped, "linux.resources.devices "+reason)
								removed = true
								continue
							}
							kept = append(kept, rule)
						}
						if removed {
							if encoded, err := json.Marshal(kept); err == nil {
								resources["devices"] = encoded
							}
						}
					}
				}
				if encoded, err := json.Marshal(resources); err == nil {
					linux["resources"] = encoded
				}
			}
		}
		if changed || len(stripped) > 0 {
			if err := spec.SetNested("linux", linux); err != nil {
				return stripped
			}
		}
	}

	if raw, exists := spec.Fields["mounts"]; exists {
		if entries, err := objectArray(raw); err == nil {
			kept := make([]json.RawMessage, 0, len(entries))
			removed := false
			for _, entry := range entries {
				source := stringField(entry, "source")
				destination := stringField(entry, "destination")
				if gpuDeviceName(source) || gpuDeviceName(destination) {
					stripped = append(stripped, "mount "+
						firstNonEmpty(destination, source))
					removed = true
					continue
				}
				kept = append(kept, entry)
			}
			if removed {
				if encoded, err := json.Marshal(kept); err == nil {
					spec.Fields["mounts"] = encoded
				}
			}
		}
	}
	return stripped
}

// nvidiaDevicePaths 列出 linux.devices 里的 NVIDIA 节点路径。
func nvidiaDevicePaths(spec *ocispec.Document) []string {
	linux, ok, err := spec.Nested("linux")
	if err != nil || !ok {
		return nil
	}
	raw, exists := linux["devices"]
	if !exists {
		return nil
	}
	entries, err := objectArray(raw)
	if err != nil {
		return nil
	}
	var paths []string
	for _, entry := range entries {
		if path := stringField(entry, "path"); path != "" && gpuDeviceName(path) {
			paths = append(paths, path)
		}
	}
	return paths
}

// nvidiaMountPaths 列出 mounts 里的 NVIDIA 节点。
func nvidiaMountPaths(spec *ocispec.Document) []string {
	raw, exists := spec.Fields["mounts"]
	if !exists {
		return nil
	}
	entries, err := objectArray(raw)
	if err != nil {
		return nil
	}
	var paths []string
	for _, entry := range entries {
		source := stringField(entry, "source")
		destination := stringField(entry, "destination")
		if gpuDeviceName(source) || gpuDeviceName(destination) {
			paths = append(paths, firstNonEmpty(destination, source))
		}
	}
	return paths
}

// nvidiaCgroupRules 列出 device cgroup 里放行 NVIDIA 节点的规则。
func nvidiaCgroupRules(spec *ocispec.Document, nvidiaMajor int) []string {
	linux, ok, err := spec.Nested("linux")
	if err != nil || !ok {
		return nil
	}
	raw, exists := linux["resources"]
	if !exists {
		return nil
	}
	resources, err := toObject(raw)
	if err != nil {
		return nil
	}
	rawRules, exists := resources["devices"]
	if !exists {
		return nil
	}
	rules, err := objectArray(rawRules)
	if err != nil {
		return nil
	}
	var matched []string
	for _, rule := range rules {
		if reason := nvidiaRuleReason(rule, nvidiaMajor); reason != "" {
			matched = append(matched, reason)
		}
	}
	return matched
}

// nvidiaRuleReason 判断一条 device cgroup 规则是不是"放行 NVIDIA 设备"。
//
// 只认 allow 规则：runc 的默认 spec 是"全拒 + 少量放行"，我们删掉一条 allow 就
// 等于重新关上门；deny 规则删掉反而会放宽，所以不动。
//
// cgroup 规则没有 path，只能按 major 认：NVIDIA 的真实 major 由 /dev/nvidiactl
// 或 /dev/nvidia0 的 rdev 得到（nvidiaMajor）。探测不到（0）就一条都不动 ——
// 猜着删会误伤别家的设备（Ascend 是 234/235）。
func nvidiaRuleReason(rule json.RawMessage, nvidiaMajor int) string {
	if nvidiaMajor <= 0 {
		return ""
	}
	var parsed struct {
		Allow  bool   `json:"allow"`
		Type   string `json:"type"`
		Major  *int64 `json:"major"`
		Minor  *int64 `json:"minor"`
		Access string `json:"access"`
	}
	if json.Unmarshal(rule, &parsed) != nil {
		return ""
	}
	if !parsed.Allow || parsed.Type != "c" {
		return ""
	}
	if parsed.Major == nil {
		return ""
	}
	if *parsed.Major != int64(nvidiaMajor) {
		return ""
	}
	minor := "*"
	if parsed.Minor != nil {
		minor = fmt.Sprintf("%d", *parsed.Minor)
	}
	return fmt.Sprintf("allow c %d:%s %s（NVIDIA）", *parsed.Major, minor, parsed.Access)
}

// findHookRecord 在某个 phase 里找 path 匹配的 hook 记录。
func findHookRecord(spec *ocispec.Document, hooks map[string]json.RawMessage,
	phase, path string) json.RawMessage {
	if path == "" {
		return nil
	}
	entries, err := spec.PhaseHooks(hooks, phase)
	if err != nil {
		return nil
	}
	for _, entry := range entries {
		if ocispec.HookPath(entry) == path {
			return entry
		}
	}
	return nil
}

// hookLocation 是一条 hook 记录的位置。
type hookLocation struct {
	phase  string
	record json.RawMessage
}

// findHookAnywhere 在所有 phase 里找 path 匹配的第一条记录。
func findHookAnywhere(spec *ocispec.Document, hooks map[string]json.RawMessage,
	path string) (json.RawMessage, bool) {
	if path == "" {
		return nil, false
	}
	for _, phase := range ocispec.Phases {
		if record := findHookRecord(spec, hooks, phase, path); record != nil {
			return record, true
		}
	}
	return nil, false
}

// findOfficialHook 在所有 phase 里找官方 NVIDIA hook（按名字认，兼容别名）。
func findOfficialHook(spec *ocispec.Document, hooks map[string]json.RawMessage) hookLocation {
	for _, phase := range ocispec.Phases {
		entries, err := spec.PhaseHooks(hooks, phase)
		if err != nil {
			continue
		}
		for _, entry := range entries {
			if officialHookBasenames[filepath.Base(ocispec.HookPath(entry))] {
				return hookLocation{phase: phase, record: entry}
			}
		}
	}
	return hookLocation{}
}

// findOfficialHookRecord 找官方 hook 的原始记录（任意阶段）。
func findOfficialHookRecord(hooks map[string]json.RawMessage) json.RawMessage {
	for _, phase := range ocispec.Phases {
		raw, ok := hooks[phase]
		if !ok {
			continue
		}
		var entries []json.RawMessage
		if json.Unmarshal(raw, &entries) != nil {
			continue
		}
		for _, entry := range entries {
			if officialHookBasenames[filepath.Base(ocispec.HookPath(entry))] {
				return entry
			}
		}
	}
	return nil
}

// removeHookEverywhere 从所有 phase 里删掉 path 匹配的记录，空的 phase 也删掉。
func removeHookEverywhere(spec *ocispec.Document, hooks map[string]json.RawMessage, path string) {
	if path == "" {
		return
	}
	for phase := range hooks {
		entries, err := spec.PhaseHooks(hooks, phase)
		if err != nil {
			continue
		}
		kept, removed := ocispec.RemoveHook(entries, path)
		if !removed {
			continue
		}
		if len(kept) == 0 {
			delete(hooks, phase)
			continue
		}
		if encoded, err := json.Marshal(kept); err == nil {
			hooks[phase] = encoded
		}
	}
}

// removeOfficialHook 从所有 phase 里删掉官方 NVIDIA hook（保留记录由调用方持有）。
func removeOfficialHook(spec *ocispec.Document, hooks map[string]json.RawMessage) {
	for phase := range hooks {
		entries, err := spec.PhaseHooks(hooks, phase)
		if err != nil {
			continue
		}
		kept := make([]json.RawMessage, 0, len(entries))
		removed := false
		for _, entry := range entries {
			if officialHookBasenames[filepath.Base(ocispec.HookPath(entry))] {
				removed = true
				continue
			}
			kept = append(kept, entry)
		}
		if !removed {
			continue
		}
		if len(kept) == 0 {
			delete(hooks, phase)
			continue
		}
		if encoded, err := json.Marshal(kept); err == nil {
			hooks[phase] = encoded
		}
	}
}

// objectArray 把一段原始 JSON 解成"对象数组"，每个元素保留原始字节。
func objectArray(raw json.RawMessage) ([]json.RawMessage, error) {
	if len(raw) == 0 || string(raw) == "null" {
		return nil, nil
	}
	var entries []json.RawMessage
	if err := json.Unmarshal(raw, &entries); err != nil {
		return nil, err
	}
	return entries, nil
}

// toObject 把一段原始 JSON 解成字段表。
func toObject(raw json.RawMessage) (map[string]json.RawMessage, error) {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return nil, err
	}
	if fields == nil {
		return nil, fmt.Errorf("不是 JSON 对象")
	}
	return fields, nil
}

// stringField 读一个 JSON 对象里的字符串字段（解析失败返回空串）。
func stringField(raw json.RawMessage, key string) string {
	var fields map[string]json.RawMessage
	if json.Unmarshal(raw, &fields) != nil {
		return ""
	}
	var value string
	if json.Unmarshal(fields[key], &value) != nil {
		return ""
	}
	return value
}

func firstNonEmpty(values ...string) string {
	for _, value := range values {
		if strings.TrimSpace(value) != "" {
			return value
		}
	}
	return ""
}

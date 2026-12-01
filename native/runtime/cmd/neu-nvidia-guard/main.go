// neu-box-nvidia-guard：NVIDIA GPU 的驱动处理程序（driver handler）。
//
// 两种调用形式：
//
//	neu-box-nvidia-guard            作为 handler 被 neu-box-runtime 调用（协议在 stdin/stdout）
//	neu-box-nvidia-guard select     作为 prestart hook 被 runc 调用（OCI state 在 stdin）
//
// 前者（prepare/exec）只整理 OCI 上下文：把登记 hook 与本 handler 的 select
// hook 和 NVIDIA 官方 hook 按正确顺序排进 hooks.prestart，并且不在这里猜设备。
// 后者（select）在容器 namespace 建好、登记 hook 已经跑过之后问 Worker 要租约，
// 把 NVIDIA_VISIBLE_DEVICES 收敛成 GPU UUID 列表，官方 hook 紧接着 fresh 读
// spec 做真正的设备/驱动注入。为什么必须拆成两段，见 internal/nvidiaguard 的
// 包注释（`docker start` 的 annotation 不可信，只有 Worker 的登记结果是授权）。
//
// stdout 的用途是互斥的：handler 模式写协议答复，select 模式什么都不写（runc
// 会读 prestart hook 的 stdout，不能污染）。日志一律走 stderr。
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"

	"github.com/neu-box/NeuBox/native/runtime/internal/config"
	"github.com/neu-box/NeuBox/native/runtime/internal/driver"
	"github.com/neu-box/NeuBox/native/runtime/internal/nvidiaguard"
	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

func main() {
	if len(os.Args) > 1 && os.Args[1] == nvidiaguard.SelectSubcommand {
		os.Exit(runSelect(os.Stdin, os.Stderr))
	}
	os.Exit(runHandler(os.Stdin, os.Stdout, os.Stderr))
}

// runHandler 是 handler 模式：prepare / exec 两个阶段。
func runHandler(stdin io.Reader, stdout, stderr io.Writer) int {
	request, err := readRequest(stdin)
	if err != nil {
		logf(stderr, "无法读取请求：%v", err)
		return 1
	}
	settings := nvidiaguard.LoadSettings("")
	for _, warning := range settings.Warnings {
		logf(stderr, "%v", warning)
	}
	core, warn := config.Load("")
	if warn != nil {
		logf(stderr, "%v", warn)
	}

	var outcome nvidiaguard.Outcome
	switch request.Phase {
	case driver.PhasePrepare:
		if request.Bundle == "" {
			logf(stderr, "prepare 阶段缺少 bundle 路径")
			return 1
		}
		spec, err := ocispec.ReadDocument(bundleConfigPath(request.Bundle))
		if err != nil {
			// 读不了 spec 就没法判断这个容器要不要注入设备：拒绝，不猜。
			outcome = nvidiaguard.Outcome{Denied: true, Reason: err.Error()}
			break
		}
		hookPath, hookPhase := "", ""
		if request.Hook != nil {
			hookPath, hookPhase = request.Hook.Path, request.Hook.Phase
		}
		outcome = nvidiaguard.Prepare(spec, settings, hookPath, hookPhase)
		if !outcome.Denied && outcome.Changed {
			if err := spec.Save(); err != nil {
				outcome = nvidiaguard.Outcome{Denied: true, Reason: err.Error()}
			}
		}
	case driver.PhaseExec:
		// exec 继承 create 时注入的设备：这里只做明确校验与记录，不重新注入，
		// 也不扩权。
		if request.Process == "" {
			outcome = nvidiaguard.Outcome{Denied: true, Reason: "exec 阶段缺少 process 路径（runc exec 没有 --process）"}
			break
		}
		process, err := ocispec.ReadDocument(request.Process)
		if err != nil {
			outcome = nvidiaguard.Outcome{Denied: true, Reason: err.Error()}
			break
		}
		outcome = nvidiaguard.Exec(process, settings, core.HookPhase)
	default:
		logf(stderr, "不认识的阶段 %q（可选：prepare/exec）", request.Phase)
		return 1
	}

	for _, note := range outcome.Notes {
		logf(stderr, "%s", note)
	}
	return writeOutcome(stdout, stderr, outcome)
}

// runSelect 是 prestart hook 模式：把 NVIDIA_VISIBLE_DEVICES 收敛到 Worker 确认
// 的租约上。
//
// 这里的 stdin 是 OCI state（不是 handler 协议），stdout 必须留空。
func runSelect(stdin io.Reader, stderr io.Writer) int {
	state, err := io.ReadAll(io.LimitReader(stdin, 1<<20))
	if err != nil {
		logf(stderr, "读容器状态失败：%v", err)
		return 1
	}
	var parsed struct {
		Bundle string `json:"bundle"`
	}
	if err := json.Unmarshal(state, &parsed); err != nil {
		logf(stderr, "解析容器状态失败：%v", err)
		return 1
	}
	if parsed.Bundle == "" {
		logf(stderr, "容器状态里没有 bundle 路径")
		return 1
	}

	settings := nvidiaguard.LoadSettings("")
	for _, warning := range settings.Warnings {
		logf(stderr, "%v", warning)
	}
	core, warn := config.Load("")
	if warn != nil {
		logf(stderr, "%v", warn)
	}

	spec, err := ocispec.ReadDocument(bundleConfigPath(parsed.Bundle))
	if err != nil {
		logf(stderr, "读 %s 失败：%v", bundleConfigPath(parsed.Bundle), err)
		return 1
	}
	outcome := nvidiaguard.Select(spec, settings, state, nil, core.WorkerURL)
	for _, note := range outcome.Notes {
		logf(stderr, "%s", note)
	}
	if outcome.Denied {
		logf(stderr, "拒绝容器启动：%s", outcome.Reason)
		return 1
	}
	if outcome.Changed {
		if err := spec.Save(); err != nil {
			logf(stderr, "写 %s 失败：%v", bundleConfigPath(parsed.Bundle), err)
			return 1
		}
	}
	return 0
}

// writeOutcome 把决策写成协议答复。
func writeOutcome(stdout, stderr io.Writer, outcome nvidiaguard.Outcome) int {
	response := driver.Response{Version: driver.ProtocolVersion, Status: driver.StatusOK}
	switch {
	case outcome.Denied:
		response.Status = driver.StatusDeny
		response.Reason = outcome.Reason
	case outcome.Skipped:
		response.Status = driver.StatusSkip
	default:
		response.Changed = outcome.Changed
	}
	if len(outcome.Notes) > 0 {
		response.Notes = outcome.Notes
	}
	if err := json.NewEncoder(stdout).Encode(response); err != nil {
		logf(stderr, "写答复失败：%v", err)
		return 1
	}
	return 0
}

// readRequest 从 stdin 读协议请求。
func readRequest(stdin io.Reader) (driver.Request, error) {
	var request driver.Request
	decoder := json.NewDecoder(io.LimitReader(stdin, 1<<20))
	if err := decoder.Decode(&request); err != nil {
		return request, err
	}
	if request.Version != driver.ProtocolVersion {
		return request, fmt.Errorf(
			"协议版本 %d 与本 handler 的 %d 不一致", request.Version, driver.ProtocolVersion)
	}
	return request, nil
}

// bundleConfigPath 拼 <bundle>/config.json。
func bundleConfigPath(bundle string) string {
	return bundle + string(os.PathSeparator) + ocispec.ConfigFileName
}

// logf 写 stderr。stdout 是协议/运行时的通道，任何日志都不能进那里。
func logf(w io.Writer, format string, args ...any) {
	fmt.Fprintf(w, "neu-box-nvidia-guard: "+format+"\n", args...)
}

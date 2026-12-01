// Package driver 定义 neu-box-runtime 与「外部驱动处理程序」（driver handler）
// 之间的小协议，并实现调用它们的那一半。
//
// ── 为什么要有这一层 ──────────────────────────────────────────────
// wrapper 只该负责三件与厂商无关的事：看 runc 的 argv、必要时改写 OCI 上下文
// （config.json 或 exec 的 Process JSON）、注入我们自己那条登记 hook，然后 exec
// 真 runc。各厂商驱动需要的不一样（Ascend 要剪能力位、NVIDIA 要按租约注入设备
// 与官方 prestart hook），把这些知识焊进 runtime 包里的后果是每加一个厂商就要
// 动一遍 runtime 主路径，且适配新驱动没有清晰的边界。
//
// 所以厂商知识全部下沉到独立可执行文件（handler），runtime 只按配置调用它们：
//
//	NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard   绝对路径
//	NEU_BOX_DRIVER_HANDLER=none                                       显式不启用
//	（未配置 → 默认打包的 Ascend helper，兼容既有部署）
//
// ── 协议 ──────────────────────────────────────────────────────────
// 一次请求 = 一次 handler 进程调用，请求体从 stdin 读一个 JSON 对象：
//
//		{"version":1,"phase":"prepare","bundle":"/run/.../bundle",
//		 "subcommand":"create","hook":{"path":"...","phase":"createRuntime"}}
//		{"version":1,"phase":"exec","process":"/run/.../process.json",
//		 "subcommand":"exec","hook":{"path":"...","phase":"createRuntime"}}
//
//	  - phase "prepare"：runc create/run。bundle 是 --bundle 目录，handler 自己
//	    读写 <bundle>/config.json。字段是**目录**而不是文件，因为 handler 要改的
//	    是整份 OCI spec（process、hooks、linux、annotations 都要看）。
//	  - phase "exec"：runc exec。process 是 containerd 交给 `--process <file>` 的
//	    那份 **OCI Process** JSON（docker exec 的能力位在这里，不在 bundle 里）。
//
// handler 的答复写在它自己 stdout 上（日志一律走 stderr，stderr 由我们转写到
// 自己的 stderr，现场才查得到）：
//
//	{"version":1,"status":"ok","changed":true,"notes":["…"]}
//	{"version":1,"status":"skip","notes":["…"]}
//	{"version":1,"status":"deny","reason":"给操作者看的一句话"}
//
// status 不认识 / 没有答复 / 退非 0 / 超时 / 输出超过上限 / 不是合法 JSON，一律
// 按**失败**处理并拒绝本次 runc 调用。
//
// **handler 会被所有 create/run/exec 调用**，包括完全没有 Neu Box annotation 的
// 容器：哪些容器需要处理是 handler 自己的判断（Ascend 的能力位守卫就不看
// annotation，它管的是"别让驱动把容器判成 admin"；NVIDIA handler 对非 GPU 容器
// 直接答 skip），runtime 不做这个筛选 —— 少调一次就等于少一层保护。
//
// ── 不通过 shell ──────────────────────────────────────────────────
// handler 用 exec.Command 直接拉起（绝对路径、无 sh -c、无参数拼接），请求体
// 在 stdin 里，避免任何一层 shell 解析或 argv 注入。绝对路径与可执行性在
// **每次调用**上都重新校验（配置可能被换成别的东西），不是在启动时看一眼就算。
package driver

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"time"
)

// ProtocolVersion 是请求/答复的协议版本。协议不兼容时加一版，不认识就拒绝 ——
// 静默把新版 handler 当旧版用，比直接失败危险得多。
const ProtocolVersion = 1

// 给 handler 的阶段名。
const (
	// PhasePrepare 对应 runc 的 create / run：handler 拿到 bundle 目录。
	PhasePrepare = "prepare"
	// PhaseExec 对应 runc 的 exec：handler 拿到 Process JSON 的路径。
	PhaseExec = "exec"
)

// 答复里的 status 取值。
const (
	// StatusOK：handler 做了决定（可能改了文件，也可能判断不需要动）。
	StatusOK = "ok"
	// StatusSkip：handler 明确表示"这个容器与我无关"，wrapper 继续。
	StatusSkip = "skip"
	// StatusDeny：handler 认为这个容器不能这样起。wrapper 拒绝本次 create/exec。
	StatusDeny = "deny"
)

// DefaultTimeout 是单次 handler 调用的超时。
//
// 它必须小于 Docker/containerd 给 runtime 的整体预算（runc create 是同步调用，
// containerd 的默认超时是 2 分钟级），又要留够 handler 自己查 Worker、读
// procfs、调 vendor CLI 的时间。10s 与登记 hook 的预算同量级：超时的语义是
// "我们答不出这个容器能不能安全起"，那就必须失败，而不是无限等下去。
const DefaultTimeout = 10 * time.Second

const (
	// maxResponseBytes 是答复的上限。stdout 是协议通道，不是日志：一个写错成
	// "把调试信息打到 stdout"的 handler 不能把 runc 的 create 拖死。超限按失败
	// 处理（content 不再增长，进程被立刻杀掉）。
	maxResponseBytes = 64 << 10

	// waitDelay 是杀掉进程组之后等管道关闭的宽限期。
	//
	// 光杀主进程不够：handler 派生的子进程会继承 stdout 管道，主进程死了管道
	// 还开着，os/exec 的 Wait 会一直等读到 EOF。WaitDelay 到点就把管道强制
	// 关掉，超时才有界。
	waitDelay = 2 * time.Second
)

// Spec 是一次 handler 调用的输入（"这个容器要起了，你看一眼"）。
type Spec struct {
	// Subcommand 是 runc 的子命令（create / run / exec）。它决定协议阶段：
	// exec 走 PhaseExec（拿 Process JSON），create/run 走 PhasePrepare（拿
	// bundle）。**不能按"Process 字段非空"来判断** —— `runc exec` 少了
	// --process 时字段是空的，那时该让 handler 报"缺 Process"，而不是把它当成
	// 一次 prepare 请求（那样 handler 只会报"缺 bundle"，把现场指向错误的方向）。
	Subcommand string
	// Bundle 是 OCI bundle 目录（prepare 阶段使用）。
	Bundle string
	// Process 是 OCI Process JSON 的路径（exec 阶段使用）。
	Process string
	// Hook 是 wrapper 自己那条登记 hook 的可执行路径。
	Hook string
	// HookPhase 是 wrapper 给登记 hook 选的 phase。handler 允许把它挪到别的
	// 阶段（NVIDIA 需要 prestart 与官方 hook 同阶段排序），但只能挪到 OCI 认识
	// 的阶段，且必须保证仍然在容器 ENTRYPOINT 之前。
	HookPhase string
}

// Request 是写到 handler stdin 的 JSON 对象。
type Request struct {
	Version    int    `json:"version"`
	Phase      string `json:"phase"`
	Subcommand string `json:"subcommand,omitempty"`
	Bundle     string `json:"bundle,omitempty"`
	Process    string `json:"process,omitempty"`
	Hook       *Hook  `json:"hook,omitempty"`
}

// Hook 描述 wrapper 自己那条登记 hook。
type Hook struct {
	Path  string `json:"path"`
	Phase string `json:"phase"`
}

// Response 是 handler 写在 stdout 上的 JSON 对象。
type Response struct {
	Version int      `json:"version"`
	Status  string   `json:"status"`
	Changed bool     `json:"changed,omitempty"`
	Notes   []string `json:"notes,omitempty"`
	Reason  string   `json:"reason,omitempty"`
}

// PhaseFor 按 runc 的子命令选协议阶段。
//
// exec 是唯一一条"进程 spec 不在 bundle 里"的路径；其它能走到这里的子命令
// （create/run）都是 bundle 路径。空子命令按 prepare 处理（老测试与本机直连
// runc 的调用形状），但那种情况下 bundle 一定给得出来。
func PhaseFor(subcommand string) string {
	if subcommand == "exec" {
		return PhaseExec
	}
	return PhasePrepare
}

// Disabled 是 NEU_BOX_DRIVER_HANDLER 的显式"不启用"取值。
const Disabled = "none"

// Decision 是调用方（cmd/neu-runtime）需要知道的结果。error 非空就要拒绝本次
// 调用；Decision 只在 error 为 nil 时有意义。
type Decision struct {
	// Skipped 表示 handler 明确说这个容器与它无关。
	Skipped bool
	// Changed 表示 handler 说它改了文件（仅用于日志）。
	Changed bool
}

// Executor 调一个 handler 可执行文件。它是个结构体而不是全局函数，是为了让
// 测试能塞进临时目录里的假 handler，也为了把超时显式写在调用点上。
type Executor struct {
	// Path 是 handler 的绝对路径；空串表示未配置（由调用方解析成默认值）。
	Path string
	// Timeout 是单次调用超时；0 表示 DefaultTimeout。
	Timeout time.Duration
	// Stderr 是 handler 自己的 stderr 要去的地方（wrapper 的 stderr）。
	// nil 表示丢弃 —— 只在测试里用。
	Stderr io.Writer
}

// Enabled 判断配置值是否表示"启用某个 handler"。
func Enabled(path string) bool {
	path = strings.TrimSpace(path)
	return path != "" && path != Disabled
}

// ValidatePath 校验 handler 路径：必须是绝对路径、必须存在、必须是可执行普通
// 文件。**相对路径直接拒绝**：runc 是被 dockerd 拉起来的，工作目录不可预期，
// 相对路径迟早会解析到别的东西上。
func ValidatePath(path string) error {
	path = strings.TrimSpace(path)
	if !filepath.IsAbs(path) {
		return fmt.Errorf("驱动处理程序必须是绝对路径：%q（或用 %q 显式停用）", path, Disabled)
	}
	info, err := os.Stat(path)
	if err != nil {
		return fmt.Errorf("驱动处理程序 %q 不可用：%w", path, err)
	}
	if !info.Mode().IsRegular() {
		return fmt.Errorf("驱动处理程序 %q 不是普通文件", path)
	}
	if info.Mode().Perm()&0o111 == 0 {
		return fmt.Errorf("驱动处理程序 %q 没有可执行位", path)
	}
	return nil
}

// Call 调一次 handler 并解析答复。
//
// 返回的 error 已经带上了足够现场排错的信息（handler 路径、阶段、退出码、
// 超时、答复原文），调用方直接打 stderr 并拒绝本次 runc 调用即可。
func (e Executor) Call(spec Spec) (Decision, error) {
	if !Enabled(e.Path) {
		return Decision{}, fmt.Errorf("没有配置驱动处理程序")
	}
	// 每次调用都校验：配置/文件可能在两次调用之间被换掉，启动时检查一次不算。
	if err := ValidatePath(e.Path); err != nil {
		return Decision{}, err
	}

	phase := PhaseFor(spec.Subcommand)
	request := Request{
		Version:    ProtocolVersion,
		Phase:      phase,
		Subcommand: spec.Subcommand,
		Hook:       &Hook{Path: spec.Hook, Phase: spec.HookPhase},
	}
	if phase == PhaseExec {
		request.Process = spec.Process
	} else {
		request.Bundle = spec.Bundle
	}

	payload, err := json.Marshal(request)
	if err != nil {
		return Decision{}, fmt.Errorf("序列化 %s 阶段的请求：%w", phase, err)
	}

	timeout := e.Timeout
	if timeout <= 0 {
		timeout = DefaultTimeout
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()

	output := &boundedBuffer{limit: maxResponseBytes, cancel: cancel}

	// 绝对路径 + 直接 exec：不经过 shell，请求体只出现在 stdin。
	command := exec.CommandContext(ctx, e.Path)
	command.Stdin = bytes.NewReader(append(payload, '\n'))
	command.Stderr = e.Stderr
	command.Stdout = output
	// 独立进程组：handler 派生的子进程要跟着一起死。只杀主进程的话，继承了
	// stdout 管道的孙子进程能让 Wait 永远等不到 EOF。
	command.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	command.Cancel = func() error {
		if command.Process == nil {
			return os.ErrProcessDone
		}
		return syscall.Kill(-command.Process.Pid, syscall.SIGKILL)
	}
	command.WaitDelay = waitDelay

	runErr := command.Run()
	if ctx.Err() == context.DeadlineExceeded {
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 在 %s 阶段超时（%s）：容器不会启动",
			e.Path, phase, timeout)
	}
	if output.overflowed() {
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 在 %s 阶段的 stdout 超过 %d 字节：stdout 是协议通道，"+
				"日志应写 stderr", e.Path, phase, maxResponseBytes)
	}
	if runErr != nil {
		// 我们自己在超限时杀掉了它，错误信息用上面那条，不要夹一个 "signal: killed"。
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 在 %s 阶段失败：%w%s",
			e.Path, phase, runErr, stderrHint(e.Stderr))
	}

	response, err := ParseResponse(output.bytes())
	if err != nil {
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 在 %s 阶段的答复无法使用：%w", e.Path, phase, err)
	}
	switch response.Status {
	case StatusOK:
		return Decision{Changed: response.Changed}, nil
	case StatusSkip:
		return Decision{Skipped: true}, nil
	case StatusDeny:
		reason := strings.TrimSpace(response.Reason)
		if reason == "" {
			reason = "驱动处理程序没有给出原因"
		}
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 拒绝了这个容器的 %s：%s", e.Path, phase, reason)
	default:
		return Decision{}, fmt.Errorf(
			"驱动处理程序 %s 在 %s 阶段返回了不认识的 status %q（可选：ok/skip/deny）",
			e.Path, phase, response.Status)
	}
}

// boundedBuffer 是 stdout 的有界收集器：超过 limit 之后不再保存，并立刻取消
// 整个调用（杀掉进程组），让"话多的 handler"变成一次**有界的失败**。
type boundedBuffer struct {
	buffer  bytes.Buffer
	limit   int
	cancel  context.CancelFunc
	overrun bool
}

func (b *boundedBuffer) Write(p []byte) (int, error) {
	if b.overrun {
		return len(p), nil
	}
	remaining := b.limit - b.buffer.Len()
	if len(p) > remaining {
		if remaining > 0 {
			b.buffer.Write(p[:remaining])
		}
		b.overrun = true
		if b.cancel != nil {
			b.cancel()
		}
		// 吞掉多余的字节而不是报错：让 handler 自己退，比让它死在 EPIPE 上
		// 更容易留下有用的 stderr。调用方看到的是上面那条明确的超限错误。
		return len(p), nil
	}
	return b.buffer.Write(p)
}

func (b *boundedBuffer) bytes() []byte { return b.buffer.Bytes() }

func (b *boundedBuffer) overflowed() bool { return b.overrun }

// ParseResponse 解析 handler 写在 stdout 上的答复。
//
// 允许前后有空白；其它一切（空、多个 JSON 对象、版本不匹配、缺 status）都是
// 错误：这条线上"看不懂"必须等于"不许起"，不能猜。
func ParseResponse(raw []byte) (Response, error) {
	var response Response
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 {
		return response, errors.New("stdout 是空的（协议要求一个 JSON 对象）")
	}
	decoder := json.NewDecoder(bytes.NewReader(trimmed))
	if err := decoder.Decode(&response); err != nil {
		return response, fmt.Errorf("不是合法 JSON（%v）：%s", err, truncate(trimmed))
	}
	// 第二个值必须是 EOF：两个拼在一起的 JSON 对象说明 stdout 被当成了日志
	// 通道，按"看不懂"处理。
	var extra json.RawMessage
	if err := decoder.Decode(&extra); err != io.EOF {
		return response, fmt.Errorf("stdout 里有多余内容：%s", truncate(trimmed))
	}
	if response.Version != ProtocolVersion {
		return response, fmt.Errorf(
			"协议版本 %d 与本 runtime 的 %d 不一致", response.Version, ProtocolVersion)
	}
	return response, nil
}

// stderrHint 在失败时把 handler 自己写过的 stderr 尾巴带回来。
//
// handler 的 stderr 同时已经直接转写给了 wrapper 的 stderr（command.Stderr 指向
// 那里），这里多带一句是为了让"为什么失败"出现在同一条错误里 —— 现场经常只看
// journalctl 里 runc 转述的那一行。stderr 只在测试里是 buffer，生产路径下是
// os.Stderr，这里自然什么都不带。
func stderrHint(writer io.Writer) string {
	buffer, ok := writer.(*bytes.Buffer)
	if !ok || buffer.Len() == 0 {
		return ""
	}
	return "（handler stderr：" + truncate(buffer.Bytes()) + "）"
}

// truncate 把过长的内容截成一行日志长度。
func truncate(raw []byte) string {
	text := strings.TrimSpace(string(raw))
	text = strings.ReplaceAll(text, "\n", " | ")
	const limit = 400
	if len(text) > limit {
		return text[:limit] + "…"
	}
	return text
}

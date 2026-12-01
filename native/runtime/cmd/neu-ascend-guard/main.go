// neu-box-ascend-guard：Ascend（昇腾）驱动的能力位守卫，作为外部驱动处理程序
// （driver handler）被 neu-box-runtime 调用。
//
// 它原来内嵌在 neu-box-runtime 里（cmd/neu-runtime/capguard.go），行为和测试
// 都是原样迁过来的：剪 CAP_AUDIT_READ 让 --privileged / --cap-add=ALL 的容器
// 掉出昇腾驱动的 admin 判定，create/run 与 docker exec 两条路径都管。
// 具体理由见 internal/ascendguard 的包注释。
//
// 协议：stdin 读一个 JSON 请求，stdout 写一个 JSON 答复，日志一律走 stderr。
// 见 internal/driver。
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"

	"github.com/neu-box/NeuBox/native/runtime/internal/ascendguard"
	"github.com/neu-box/NeuBox/native/runtime/internal/config"
	"github.com/neu-box/NeuBox/native/runtime/internal/driver"
)

func main() {
	os.Exit(run(os.Stdin, os.Stdout, os.Stderr))
}

// run 是 main 的全部逻辑，返回进程退出码。
//
// 退出码的语义（与协议一致）：0 = 答复已写进 stdout（ok/skip/deny 都算），
// 非 0 = 我们自己没跑起来（读不到请求、配置读不了…），wrapper 一律拒绝启动。
func run(stdin io.Reader, stdout, stderr io.Writer) int {
	request, err := readRequest(stdin)
	if err != nil {
		logf(stderr, "无法读取请求：%v", err)
		return 1
	}
	cfg, warn := config.Load("")
	if warn != nil {
		logf(stderr, "%v", warn)
	}

	// 能力位守卫的模式沿用既有键 NEU_BOX_CAP_GUARD（drop/deny/off）。config.Load
	// 已经把认不出来的值退回 drop 并给了警告，这里不再重复判断。
	mode := cfg.CapGuard

	var outcome ascendguard.Outcome
	switch request.Phase {
	case driver.PhasePrepare:
		if request.Bundle == "" {
			logf(stderr, "prepare 阶段缺少 bundle 路径")
			return 1
		}
		outcome = ascendguard.Prepare(request.Bundle, mode)
	case driver.PhaseExec:
		outcome = ascendguard.Exec(request.Process, mode)
	default:
		logf(stderr, "不认识的阶段 %q（可选：prepare/exec）", request.Phase)
		return 1
	}

	for _, note := range outcome.Notes {
		logf(stderr, "%s", note)
	}
	response := driver.Response{Version: driver.ProtocolVersion, Status: driver.StatusOK}
	switch {
	case outcome.Denied:
		response.Status = driver.StatusDeny
		response.Reason = outcome.Reason
	case outcome.Skipped:
		response.Status = driver.StatusSkip
	default:
		response.Status = driver.StatusOK
		response.Changed = outcome.Changed
	}
	if len(outcome.Notes) > 0 {
		response.Notes = outcome.Notes
	}
	if err := writeResponse(stdout, response); err != nil {
		logf(stderr, "写答复失败：%v", err)
		return 1
	}
	return 0
}

// readRequest 从 stdin 读协议请求。空输入、坏 JSON、版本不对都返回 error。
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

// writeResponse 把答复写到 stdout（协议通道，不夹任何其它输出）。
func writeResponse(stdout io.Writer, response driver.Response) error {
	encoder := json.NewEncoder(stdout)
	return encoder.Encode(response)
}

// logf 写 stderr。stdout 是协议通道，任何日志都不能进那里。
func logf(w io.Writer, format string, args ...any) {
	fmt.Fprintf(w, "neu-box-ascend-guard: "+format+"\n", args...)
}

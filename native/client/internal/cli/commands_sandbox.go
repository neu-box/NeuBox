package cli

import (
	"fmt"
	"net/http"
	"strconv"

	"github.com/neu-box/NeuBox/native/client/internal/api"
)

// sandboxRecord 是 Worker 返回的沙盒资源快照。runSandboxList 与
// `neubox docker status` 共用。
type sandboxRecord struct {
	Name    string   `json:"name"`
	Owner   string   `json:"owner"`
	CPU     int      `json:"cpu"`
	Mem     string   `json:"mem"`
	Devices []string `json:"devices"`
	State   string   `json:"state"`
}

type sandboxListResponse struct {
	Sandboxes      []sandboxRecord `json:"sandboxes"`
	CurrentSandbox *string         `json:"current_sandbox"`
}

// runSandboxList 是 `neubox list --sandboxes` 的只读诊断路径。
//
// 交互终端入口已经移除，但历史 acquire 会话和命令任务沙盒仍需可观察、可
// 收尾；这里只读取 Worker 的快照，不创建任何沙盒。
func (a *app) runSandboxList(args []string) int {
	if len(args) != 0 {
		return a.usageError("用法: neubox list --sandboxes")
	}
	status, raw, err := a.worker.Request(http.MethodGet, "/sandbox/list", nil, nil)
	if err != nil {
		return a.requestError(err)
	}
	if err := api.ResponseError(status, raw); err != nil {
		return a.workerFailure(status, raw)
	}
	var response sandboxListResponse
	if err := api.DecodeJSON(raw, &response); err != nil {
		return a.internalError("invalid_worker_response", err)
	}
	if a.jsonOutput {
		_ = printJSON(a.out, raw)
		return 0
	}
	printFields(a.out, outputField{"count", strconv.Itoa(len(response.Sandboxes))})
	if len(response.Sandboxes) == 0 {
		return 0
	}
	for _, sandbox := range response.Sandboxes {
		fmt.Fprintln(a.out)
		printFields(a.out,
			outputField{"sandbox", sandbox.Name},
			outputField{"state", sandbox.State},
			outputField{"owner", sandbox.Owner},
			outputField{"devices", formatDevices(sandbox.Devices)},
			outputField{"cpu", formatCPU(sandbox.CPU)},
			outputField{"memory", formatMemory(sandbox.Mem)},
		)
	}
	return 0
}

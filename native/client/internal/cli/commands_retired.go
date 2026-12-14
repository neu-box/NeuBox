package cli

import "fmt"

// runRetiredTerminalCommand 处理已移除的交互终端命令。
//
// 它只输出稳定错误和迁移建议：不读本机 /proc、不解析 PID、不请求 Worker、
// 不启动子进程。旧脚本必须在本地失败，而不是留下一个还能申请资源的入口。
func (a *app) runRetiredTerminalCommand(command string) int {
	advice := "neubox submit --wait --device-num N -- <command>"
	switch command {
	case "status", "st":
		advice = "neubox tasks 查看任务，neubox submit 提交新任务；本机节点用 neubox node status"
	case "release", "r":
		advice = "已有历史沙盒由 Worker 收尾；新的持卡工作请用 neubox submit"
	}
	a.printError(
		"interactive_terminal_removed",
		fmt.Sprintf("交互终端命令 neubox %s 已移除，不再为终端或任意 PID 创建/加入沙盒；请改用：%s", command, advice),
	)
	if !a.jsonOutput {
		printFields(a.errOut, outputField{"hint", advice})
	}
	return 2
}

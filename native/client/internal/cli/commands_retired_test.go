package cli

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
)

// 已移除的交互终端命令必须在本地失败：不请求 Worker、不读 /proc、不动 PID、
// 不启动子进程。旧脚本拿到的应是稳定错误和 submit 迁移建议。
func TestRetiredTerminalCommandsStayLocal(t *testing.T) {
	var requests int32
	server := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, _ *http.Request) {
		atomic.AddInt32(&requests, 1)
		writeJSON(t, writer, http.StatusOK, map[string]any{})
	}))
	defer server.Close()

	cases := [][]string{
		{"acquire"}, {"a", "--device-num", "2"},
		{"shell"}, {"shell", "--device-num", "2"},
		{"join"}, {"j", "sbx_yuxd_1.slice"},
		{"release"}, {"r", "sbx_yuxd_1.slice"},
		{"status"}, {"st"},
	}
	for _, args := range cases {
		application, out, errOut := testApplication(server.URL)
		application.getPID = func() int { t.Fatal("removed command must not read its PID"); return 0 }
		application.getPPID = func() int { t.Fatal("removed command must not read the shell PID"); return 0 }
		application.readFile = func(string) ([]byte, error) {
			t.Fatal("removed command must not read /proc")
			return nil, nil
		}
		application.lookPath = func(string) (string, error) {
			t.Fatal("removed command must not resolve executables")
			return "", nil
		}
		application.runFn = func(string, []string, []string) (int, error) {
			t.Fatal("removed command must not spawn a child")
			return 0, nil
		}
		application.startFn = func(string, []string, []string) (StartedCommand, error) {
			t.Fatal("removed command must not start a child")
			return nil, nil
		}
		application.execFn = func(string, []string, []string) error {
			t.Fatal("removed command must not exec")
			return nil
		}

		if code := application.run(args); code != 2 {
			t.Fatalf("%v: exit=%d stderr=%s", args, code, errOut.String())
		}
		if out.Len() != 0 {
			t.Fatalf("%v: unexpected stdout: %s", args, out.String())
		}
		message := errOut.String()
		if !strings.Contains(message, "interactive_terminal_removed") &&
			!strings.Contains(message, "已移除") {
			t.Fatalf("%v: missing removal error: %s", args, message)
		}
		if !strings.Contains(message, "submit") {
			t.Fatalf("%v: missing submit guidance: %s", args, message)
		}
	}
	if got := atomic.LoadInt32(&requests); got != 0 {
		t.Fatalf("removed commands sent %d Worker requests", got)
	}
}

func TestRetiredTerminalCommandJSONError(t *testing.T) {
	application, _, errOut := testApplication("http://127.0.0.1:1")
	code := application.run([]string{"--json", "status"})
	if code != 2 {
		t.Fatalf("exit=%d", code)
	}
	for _, expected := range []string{
		`"code": "interactive_terminal_removed"`,
		`"error":`,
		`neubox tasks`,
	} {
		if !strings.Contains(errOut.String(), expected) {
			t.Fatalf("JSON error missing %q: %s", expected, errOut.String())
		}
	}
}

func TestHelpDoesNotAdvertiseRetiredTerminalCommands(t *testing.T) {
	application, out, _ := testApplication("http://127.0.0.1:1")
	if code := application.run([]string{"help"}); code != 0 {
		t.Fatalf("help exit=%d", code)
	}
	for _, retired := range []string{
		"neubox shell", "neubox acquire", "neubox join",
		"neubox release", "neubox status",
	} {
		if strings.Contains(out.String(), retired) {
			t.Fatalf("help still advertises %q:\n%s", retired, out.String())
		}
	}
	for _, expected := range []string{
		"面向终端的 shell / acquire / join / status / release 入口已移除",
		"neubox submit --wait --device-num 2 -- python train.py",
		"neubox docker restart train-1",
		"neubox node status",
		"未保存结果/检查点可能丢失",
		"不保证启动顺序",
		"不等于 --priority 1",
	} {
		if !strings.Contains(out.String(), expected) {
			t.Fatalf("help missing %q:\n%s", expected, out.String())
		}
	}
	out.Reset()
	if code := application.run([]string{"help", "verbose"}); code != 0 {
		t.Fatalf("verbose help exit=%d", code)
	}
	for _, expected := range []string{
		"硬截止",
		"主动保存检查点",
		"NEU_BOX_COMMAND_TIMEOUT 上限",
		"900 秒",
		"空闲回收",
		"不抢占已运行任务",
	} {
		if !strings.Contains(out.String(), expected) {
			t.Fatalf("verbose help missing %q:\n%s", expected, out.String())
		}
	}
}

// deployment_support.missing_neubox_commands 检查的是 `neubox help verbose`
// 里的能力标记；保留的 cancel 和 Docker 命令不能被误判为缺失。
func TestVerboseHelpAdvertisesRetainedCapabilities(t *testing.T) {
	application, out, errOut := testApplication("http://127.0.0.1:1")
	if code := application.run([]string{"help", "verbose"}); code != 0 {
		t.Fatalf("verbose help exit=%d stderr=%s", code, errOut.String())
	}
	for _, expected := range []string{
		"neubox submit",
		"neubox cancel <id> [--kind task|acquire]",
		"docker run",
		"docker status",
		"docker restart",
		"docker start",
	} {
		if !strings.Contains(out.String(), expected) {
			t.Fatalf("verbose help missing retained capability marker %q:\n%s",
				expected, out.String())
		}
	}
	for _, retired := range []string{
		"neubox acquire", "neubox shell", "neubox join",
		"neubox release", "neubox status",
	} {
		if strings.Contains(out.String(), retired) {
			t.Fatalf("verbose help still advertises removed command %q:\n%s",
				retired, out.String())
		}
	}
}

package driver

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// writeHandler 造一个假的 handler 脚本，返回它的路径。
func writeHandler(t *testing.T, body string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "handler")
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"+body), 0o755); err != nil {
		t.Fatalf("写假 handler：%v", err)
	}
	return path
}

func executor(path string) Executor {
	return Executor{Path: path, Timeout: 5 * time.Second, Stderr: io.Discard}
}

func TestCallAcceptsOKAndSkipAndDeny(t *testing.T) {
	cases := []struct {
		name     string
		reply    string
		wantSkip bool
		wantErr  string
	}{
		{"ok changed", `{"version":1,"status":"ok","changed":true}`, false, ""},
		{"ok unchanged", `{"version":1,"status":"ok"}`, false, ""},
		{"skip", `{"version":1,"status":"skip"}`, true, ""},
		{"deny", `{"version":1,"status":"deny","reason":"不行"}`, false, "不行"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			path := writeHandler(t, "cat >/dev/null\nprintf '%s' '"+tc.reply+"'\n")
			decision, err := executor(path).Call(Spec{Subcommand: "create", Bundle: "/b"})
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("err = %v，想要包含 %q", err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("不该报错：%v", err)
			}
			if decision.Skipped != tc.wantSkip {
				t.Fatalf("Skipped = %v，想要 %v", decision.Skipped, tc.wantSkip)
			}
		})
	}
}

// 答复里看不到的内容一律按失败：这条线上"看不懂"必须等于"不许起"。
func TestUnusableRepliesFail(t *testing.T) {
	cases := []struct{ name, body string }{
		{"空 stdout", "cat >/dev/null\n"},
		{"不是 JSON", "cat >/dev/null\necho hello\n"},
		{"缺 status", `cat >/dev/null; printf '{"version":1}'` + "\n"},
		{"协议版本不对", `cat >/dev/null; printf '{"version":2,"status":"ok"}'` + "\n"},
		{"不认识的 status", `cat >/dev/null; printf '{"version":1,"status":"maybe"}'` + "\n"},
		{"两个 JSON 对象", `cat >/dev/null; printf '{"version":1,"status":"ok"}{"version":1,"status":"ok"}'` + "\n"},
		{"deny 没给原因", `cat >/dev/null; printf '{"version":1,"status":"deny"}'` + "\n"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			path := writeHandler(t, tc.body)
			if _, err := executor(path).Call(Spec{Subcommand: "create", Bundle: "/b"}); err == nil {
				t.Fatal("必须报错，不能当成放行")
			}
		})
	}
}

func TestNonZeroExitFails(t *testing.T) {
	path := writeHandler(t, "cat >/dev/null\necho 'handler 自己坏了' >&2\nexit 3\n")
	var stderr bytes.Buffer
	called := Executor{Path: path, Timeout: 5 * time.Second, Stderr: &stderr}
	_, err := called.Call(Spec{Subcommand: "create", Bundle: "/b"})
	if err == nil {
		t.Fatal("handler 退非 0 必须报错")
	}
	if !strings.Contains(err.Error(), "handler 自己坏了") {
		t.Fatalf("错误里该带上 handler 的 stderr：%v", err)
	}
}

// 路径在**每次调用**上校验：配置可能在两次调用之间被换掉/删掉。
func TestCallValidatesPathOnEveryCall(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "handler")
	if err := os.WriteFile(path, []byte("#!/bin/sh\ncat >/dev/null\nprintf '{\"version\":1,\"status\":\"ok\"}'\n"), 0o755); err != nil {
		t.Fatalf("写 handler：%v", err)
	}
	if _, err := executor(path).Call(Spec{Subcommand: "create"}); err != nil {
		t.Fatalf("正常 handler 不该失败：%v", err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatalf("删 handler：%v", err)
	}
	if _, err := executor(path).Call(Spec{Subcommand: "create"}); err == nil {
		t.Fatal("handler 被删掉之后必须失败，不能静默跳过")
	}
}

func TestValidatePathRejectsRelativeAndNonExecutable(t *testing.T) {
	if err := ValidatePath("handler"); err == nil {
		t.Fatal("相对路径必须被拒绝（dockerd 拉起的进程工作目录不可预期）")
	}
	notExecutable := filepath.Join(t.TempDir(), "noexec")
	if err := os.WriteFile(notExecutable, []byte("#!/bin/sh\n"), 0o644); err != nil {
		t.Fatalf("写文件：%v", err)
	}
	if err := ValidatePath(notExecutable); err == nil {
		t.Fatal("没有可执行位的文件必须被拒绝")
	}
	if err := ValidatePath(t.TempDir()); err == nil {
		t.Fatal("目录必须被拒绝")
	}
}

func TestRequestShape(t *testing.T) {
	path := writeHandler(t, "cat > \"$1\"\nprintf '{\"version\":1,\"status\":\"ok\"}'\n")
	out := filepath.Join(t.TempDir(), "request.json")
	// 用一个包装脚本把 stdin 落盘，再回 ok。
	wrapper := writeHandler(t, "cat > "+out+"\nprintf '{\"version\":1,\"status\":\"ok\"}'\n")
	_ = path
	if _, err := executor(wrapper).Call(Spec{
		Subcommand: "create", Bundle: "/run/bundle", Hook: "/usr/libexec/neu-box/neu-box-hook",
		HookPhase: "createRuntime",
	}); err != nil {
		t.Fatalf("Call：%v", err)
	}
	raw, err := os.ReadFile(out)
	if err != nil {
		t.Fatalf("读请求体：%v", err)
	}
	var request Request
	if err := json.Unmarshal(raw, &request); err != nil {
		t.Fatalf("请求体不是 JSON：%v\n%s", err, raw)
	}
	if request.Version != ProtocolVersion || request.Phase != PhasePrepare {
		t.Fatalf("请求头不对：%+v", request)
	}
	if request.Bundle != "/run/bundle" || request.Process != "" {
		t.Fatalf("prepare 阶段该给 bundle、不该给 process：%+v", request)
	}
	if request.Hook == nil || request.Hook.Path == "" || request.Hook.Phase != "createRuntime" {
		t.Fatalf("hook 信息没带上：%+v", request.Hook)
	}
}

// `runc exec` 少了 --process 时，协议必须是 exec 阶段（进程 spec 路径为空），
// 不能退化成 prepare —— 那会让 handler 报"缺 bundle"，把现场指向错误的方向。
func TestExecWithoutProcessFileStillUsesExecPhase(t *testing.T) {
	out := filepath.Join(t.TempDir(), "request.json")
	path := writeHandler(t, "cat > "+out+"\nprintf '{\"version\":1,\"status\":\"deny\",\"reason\":\"缺 process\"}'\n")
	_, err := executor(path).Call(Spec{Subcommand: "exec", Bundle: "/should-not-appear"})
	if err == nil || !strings.Contains(err.Error(), "缺 process") {
		t.Fatalf("该把 handler 的拒绝原样传上来：%v", err)
	}
	raw, err := os.ReadFile(out)
	if err != nil {
		t.Fatalf("读请求体：%v", err)
	}
	var request Request
	if err := json.Unmarshal(raw, &request); err != nil {
		t.Fatalf("请求体不是 JSON：%v", err)
	}
	if request.Phase != PhaseExec {
		t.Fatalf("phase = %q，runc exec 必须是 %q", request.Phase, PhaseExec)
	}
	if request.Process != "" || request.Bundle != "" {
		t.Fatalf("exec 缺 --process 时两个路径都该为空：%+v", request)
	}
}

func TestPhaseForSubcommand(t *testing.T) {
	if got := PhaseFor("exec"); got != PhaseExec {
		t.Fatalf("exec → %q", got)
	}
	for _, sub := range []string{"create", "run", ""} {
		if got := PhaseFor(sub); got != PhasePrepare {
			t.Fatalf("%q → %q，想要 %q", sub, got, PhasePrepare)
		}
	}
}

// 超时必须有界：handler 自己派生的子进程会继承 stdout 管道，只杀主进程的话
// Wait 会等不到 EOF。
func TestTimeoutIsBoundedEvenWithGrandchildren(t *testing.T) {
	path := writeHandler(t, "cat >/dev/null\nsleep 30 &\nwait\n")
	called := Executor{Path: path, Timeout: 300 * time.Millisecond, Stderr: io.Discard}
	start := time.Now()
	_, err := called.Call(Spec{Subcommand: "create", Bundle: "/b"})
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("超时必须报错")
	}
	if !strings.Contains(err.Error(), "超时") {
		t.Fatalf("错误里该说明是超时：%v", err)
	}
	// 300ms 超时 + 2s WaitDelay 的宽限，留足余量但不该接近 30s。
	if elapsed > 6*time.Second {
		t.Fatalf("超时没有界：%v", elapsed)
	}
}

// stdout 是协议通道，不是日志通道：一个话多的 handler 不能把 runc 拖死。
func TestHugeStdoutIsRejectedAndBounded(t *testing.T) {
	path := writeHandler(t, "cat >/dev/null\nyes 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n")
	called := Executor{Path: path, Timeout: 10 * time.Second, Stderr: io.Discard}
	start := time.Now()
	_, err := called.Call(Spec{Subcommand: "create", Bundle: "/b"})
	elapsed := time.Since(start)
	if err == nil || !strings.Contains(err.Error(), "stdout") {
		t.Fatalf("超限必须报错并点名 stdout：%v", err)
	}
	if elapsed > 8*time.Second {
		t.Fatalf("超限之后该立刻结束，实际用了 %v", elapsed)
	}
}

func TestNotEnabledFailsLoudly(t *testing.T) {
	for _, path := range []string{"", "none"} {
		if _, err := (Executor{Path: path}).Call(Spec{Subcommand: "create"}); err == nil {
			t.Fatalf("%q 不该被当成可调用的 handler", path)
		}
	}
}

func TestParseResponseTruncatesLongGarbage(t *testing.T) {
	long := strings.Repeat("x", 5000)
	_, err := ParseResponse([]byte(long))
	if err == nil {
		t.Fatal("必须报错")
	}
	if len(err.Error()) > 1000 {
		t.Fatalf("错误信息该被截断，实际长度 %d", len(err.Error()))
	}
}

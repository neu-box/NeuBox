package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/neu-box/NeuBox/native/runtime/internal/ascendguard"
	"github.com/neu-box/NeuBox/native/runtime/internal/driver"
	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// fullCaps 是 0..40 全部能力名（等价 --privileged / --cap-add=ALL）。
func fullCaps() []string {
	return []string{
		"CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_DAC_READ_SEARCH", "CAP_FOWNER",
		"CAP_FSETID", "CAP_KILL", "CAP_SETGID", "CAP_SETUID", "CAP_SETPCAP",
		"CAP_LINUX_IMMUTABLE", "CAP_NET_BIND_SERVICE", "CAP_NET_BROADCAST",
		"CAP_NET_ADMIN", "CAP_NET_RAW", "CAP_IPC_LOCK", "CAP_IPC_OWNER",
		"CAP_SYS_MODULE", "CAP_SYS_RAWIO", "CAP_SYS_CHROOT", "CAP_SYS_PTRACE",
		"CAP_SYS_PACCT", "CAP_SYS_ADMIN", "CAP_SYS_BOOT", "CAP_SYS_NICE",
		"CAP_SYS_RESOURCE", "CAP_SYS_TIME", "CAP_SYS_TTY_CONFIG", "CAP_MKNOD",
		"CAP_LEASE", "CAP_AUDIT_WRITE", "CAP_AUDIT_CONTROL", "CAP_SETFCAP",
		"CAP_MAC_OVERRIDE", "CAP_MAC_ADMIN", "CAP_SYSLOG", "CAP_WAKE_ALARM",
		"CAP_BLOCK_SUSPEND", "CAP_AUDIT_READ", "CAP_PERFMON", "CAP_BPF",
		"CAP_CHECKPOINT_RESTORE",
	}
}

func writeBundle(t *testing.T, body string) string {
	t.Helper()
	bundle := t.TempDir()
	if err := os.WriteFile(filepath.Join(bundle, ocispec.ConfigFileName), []byte(body), 0o644); err != nil {
		t.Fatalf("写 config.json：%v", err)
	}
	return bundle
}

func requestJSON(t *testing.T, request driver.Request) string {
	t.Helper()
	encoded, err := json.Marshal(request)
	if err != nil {
		t.Fatalf("序列化请求：%v", err)
	}
	return string(encoded)
}

func prepareRequest(t *testing.T, bundle string) string {
	t.Helper()
	return requestJSON(t, driver.Request{
		Version: driver.ProtocolVersion, Phase: driver.PhasePrepare,
		Subcommand: "create", Bundle: bundle,
		Hook: &driver.Hook{Path: "/usr/libexec/neu-box/neu-box-hook", Phase: "createRuntime"},
	})
}

// runPrepare 跑一次 prepare，返回协议答复。
func runPrepare(t *testing.T, request string) driver.Response {
	t.Helper()
	var stdout, stderr strings.Builder
	code := run(strings.NewReader(request), &stdout, &stderr)
	if code != 0 {
		t.Fatalf("handler 退出码 %d，stderr：%s", code, stderr.String())
	}
	var response driver.Response
	if err := json.Unmarshal([]byte(stdout.String()), &response); err != nil {
		t.Fatalf("stdout 不是协议答复：%v\n%s", err, stdout.String())
	}
	return response
}

func privilegedBundle(t *testing.T) string {
	t.Helper()
	caps := fullCaps()
	body := map[string]any{
		"process": map[string]any{
			"cwd": "/root", "args": []string{"sh"}, "env": []string{"PATH=/usr/bin"},
			"capabilities": map[string]any{
				"bounding": caps, "effective": caps, "permitted": caps, "ambient": caps,
			},
		},
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化：%v", err)
	}
	return writeBundle(t, string(encoded))
}

// 完整协议：全套能力位 → 剪掉 CAP_AUDIT_READ，答复 ok + changed。
func TestPrepareTrimsPrivilegedContainerOverProtocol(t *testing.T) {
	bundle := privilegedBundle(t)
	response := runPrepare(t, prepareRequest(t, bundle))
	if response.Status != driver.StatusOK {
		t.Fatalf("status = %q，想要 %q（reason: %s）", response.Status, driver.StatusOK, response.Reason)
	}
	if !response.Changed {
		t.Fatal("changed 必须是 true")
	}

	raw, err := os.ReadFile(filepath.Join(bundle, ocispec.ConfigFileName))
	if err != nil {
		t.Fatalf("读 config.json：%v", err)
	}
	if strings.Contains(string(raw), ascendguard.DropCapability) {
		t.Fatalf("config.json 里还留着 %s", ascendguard.DropCapability)
	}
}

// 普通容器（Docker 默认能力集）→ skip，文件不动。
func TestPrepareSkipsOrdinaryContainer(t *testing.T) {
	bundle := writeBundle(t, `{"process":{"cwd":"/","args":["true"],
		"capabilities":{"bounding":["CAP_CHOWN"],"effective":["CAP_CHOWN"],
		"permitted":["CAP_CHOWN"],"ambient":[]}}}`)
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	before, _ := os.ReadFile(path)

	response := runPrepare(t, prepareRequest(t, bundle))
	if response.Status != driver.StatusSkip {
		t.Fatalf("status = %q，想要 skip", response.Status)
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("不该改文件")
	}
}

// deny 模式：拒绝而且在协议里带上原因，文件不动。
//
// 这里直接用进程环境变量（环境变量优先于文件）：走的是 handler 自己的
// Settings 读取路径，不是通用 config 包。
func TestPrepareDenyModeReportsReason(t *testing.T) {
	t.Setenv(ascendguard.EnvCapGuard, "deny")
	bundle := privilegedBundle(t)
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	before, _ := os.ReadFile(path)

	response := runPrepare(t, prepareRequest(t, bundle))
	if response.Status != driver.StatusDeny {
		t.Fatalf("status = %q，想要 deny", response.Status)
	}
	if !strings.Contains(response.Reason, ascendguard.DropCapability) {
		t.Fatalf("原因里该给出办法（剪掉 %s）：%s", ascendguard.DropCapability, response.Reason)
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("拒绝时不该改文件")
	}
}

// off 模式：跳过，文件不动。
func TestPrepareOffModeSkips(t *testing.T) {
	t.Setenv(ascendguard.EnvCapGuard, "off")
	bundle := privilegedBundle(t)
	response := runPrepare(t, prepareRequest(t, bundle))
	if response.Status != driver.StatusSkip {
		t.Fatalf("status = %q，想要 skip", response.Status)
	}
}

// 非法模式值：不阻断协议，按 drop 处理并往 stderr 留一条警告。
//
// 这条回归锁的是"校验跟着 handler 走"：通用 config 已经不认识这个键，
// 要是 handler 也不校验，写错的值就会被当成默认值而没人发现。
func TestInvalidModeWarnsAndStillDrops(t *testing.T) {
	t.Setenv(ascendguard.EnvCapGuard, "paranoid")
	bundle := privilegedBundle(t)

	var stdout, stderr strings.Builder
	code := run(strings.NewReader(prepareRequest(t, bundle)), &stdout, &stderr)
	if code != 0 {
		t.Fatalf("非法模式值不该让 handler 退非 0：%d（stderr：%s）", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), ascendguard.EnvCapGuard) {
		t.Fatalf("stderr 里该点名键名：%s", stderr.String())
	}
	if !strings.Contains(stderr.String(), "paranoid") {
		t.Fatalf("stderr 里该带上原值：%s", stderr.String())
	}
	var response driver.Response
	if err := json.Unmarshal([]byte(stdout.String()), &response); err != nil {
		t.Fatalf("stdout 不是协议答复：%v", err)
	}
	if response.Status != driver.StatusOK || !response.Changed {
		t.Fatalf("回退 drop 后应当真的剪位：%+v", response)
	}
}

// exec 路径：能力位在 --process 的 Process JSON 里，同样要剪。
func TestExecTrimsProcessJSON(t *testing.T) {
	caps := fullCaps()
	body := map[string]any{
		"cwd": "/root", "args": []string{"python"},
		"capabilities": map[string]any{
			"bounding": caps, "effective": caps, "permitted": caps, "ambient": caps,
		},
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化：%v", err)
	}
	path := filepath.Join(t.TempDir(), "process.json")
	if err := os.WriteFile(path, encoded, 0o644); err != nil {
		t.Fatalf("写 process.json：%v", err)
	}

	request := requestJSON(t, driver.Request{
		Version: driver.ProtocolVersion, Phase: driver.PhaseExec,
		Subcommand: "exec", Process: path,
	})
	response := runPrepare(t, request)
	if response.Status != driver.StatusOK || !response.Changed {
		t.Fatalf("exec 应当剪位：%+v", response)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 process.json：%v", err)
	}
	if strings.Contains(string(raw), ascendguard.DropCapability) {
		t.Fatalf("process.json 里还留着 %s", ascendguard.DropCapability)
	}
	// 其余字段必须保留（真机上丢过 cwd，runc 直接报错）。
	for _, keep := range []string{`"cwd"`, `"args"`, `/root`} {
		if !strings.Contains(string(raw), keep) {
			t.Fatalf("process.json 丢了 %s：%s", keep, raw)
		}
	}
}

// 坏请求（版本不对、坏 JSON、缺 bundle）一律退非 0，不能静默成功。
func TestBadRequestsExitNonZero(t *testing.T) {
	cases := map[string]string{
		"空输入":              "",
		"不是 JSON":          "hello",
		"版本不对":             `{"version":9,"phase":"prepare","bundle":"/b"}`,
		"prepare 缺 bundle": `{"version":1,"phase":"prepare"}`,
		"不认识的阶段":           `{"version":1,"phase":"frobnicate","bundle":"/b"}`,
	}
	for name, request := range cases {
		t.Run(name, func(t *testing.T) {
			var stdout, stderr strings.Builder
			if code := run(strings.NewReader(request), &stdout, &stderr); code == 0 {
				t.Fatalf("必须退非 0（stderr：%s）", stderr.String())
			}
			if stdout.Len() != 0 {
				t.Fatalf("失败时不该往 stdout 写东西：%s", stdout.String())
			}
			if stderr.Len() == 0 {
				t.Fatal("失败时该往 stderr 说明原因")
			}
		})
	}
}

// stdout 只放协议答复：日志不能混进去。
func TestStdoutIsProtocolOnly(t *testing.T) {
	bundle := privilegedBundle(t)
	var stdout, stderr strings.Builder
	if code := run(strings.NewReader(prepareRequest(t, bundle)), &stdout, &stderr); code != 0 {
		t.Fatalf("退出码 %d", code)
	}
	var response driver.Response
	if err := json.Unmarshal([]byte(stdout.String()), &response); err != nil {
		t.Fatalf("stdout 被日志污染了：%v\n%q", err, stdout.String())
	}
	if !strings.Contains(stderr.String(), "neu-box-ascend-guard") {
		t.Fatalf("日志该带前缀走 stderr：%q", stderr.String())
	}
}

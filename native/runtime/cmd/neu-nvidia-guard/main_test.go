package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"syscall"
	"testing"

	"github.com/neu-box/NeuBox/native/runtime/internal/driver"
	"github.com/neu-box/NeuBox/native/runtime/internal/nvidiaguard"
	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// ── 夹具 ────────────────────────────────────────────────────────

// fakeGPU 造一套"本机有 GPU"的假事实：假 procfs、假 /dev（符号链接到现成的
// 字符设备，不需要 CAP_MKNOD）和一个假的官方 hook。
//
// 返回的 cards 按 SUBSYS 顺序给出每张卡真实的 (major, minor)，租约要用它拼 ——
// 用虚构的 195 就等于绕开 production 的真实 rdev 校验。
func fakeGPU(t *testing.T) (settings nvidiaguard.Settings, cards []struct{ Major, Minor int }) {
	t.Helper()
	procRoot := t.TempDir()
	devRoot := t.TempDir()
	sources := []string{"/dev/null", "/dev/zero", "/dev/full"}
	for index, uuid := range []string{"GPU-aaa", "GPU-bbb", "GPU-ccc"} {
		source := sources[index%len(sources)]
		status, err := os.Stat(source)
		if err != nil {
			t.Skipf("这台机器上没有 %s，跳过", source)
		}
		stat, ok := status.Sys().(*syscall.Stat_t)
		if !ok {
			t.Fatalf("%s 没有设备号", source)
		}
		major, minor := rdev(uint64(stat.Rdev))
		dir := filepath.Join(procRoot, "gpus", fmt.Sprintf("0000:%02x:00.0", index))
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatalf("建 procfs 目录：%v", err)
		}
		info := fmt.Sprintf("Model: Fake GPU\nGPU UUID: %s\nDevice Minor: %d\n", uuid, minor)
		if err := os.WriteFile(filepath.Join(dir, "information"), []byte(info), 0o644); err != nil {
			t.Fatalf("写 information：%v", err)
		}
		if err := os.Symlink(source, filepath.Join(devRoot, fmt.Sprintf("nvidia%d", minor))); err != nil {
			t.Fatalf("链接设备：%v", err)
		}
		cards = append(cards, struct{ Major, Minor int }{major, minor})
	}
	hook := filepath.Join(t.TempDir(), "nvidia-container-runtime-hook")
	if err := os.WriteFile(hook, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("写假 hook：%v", err)
	}
	settings = nvidiaguard.Settings{HookPath: hook, ProcRoot: procRoot, DevRoot: devRoot}
	return settings, cards
}

// rdev 从 st_rdev 拆出 (major, minor)，与 internal/nvidiaguard 的算法一致。
func rdev(device uint64) (int, int) {
	return int((device >> 8) & 0xfff), int(device&0xff) | int((device>>12)&0xfff00)
}

// writeBundle 造 <bundle>/config.json。
func writeBundle(t *testing.T, body map[string]any) (string, string) {
	t.Helper()
	bundle := t.TempDir()
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化：%v", err)
	}
	if err := os.WriteFile(path, encoded, 0o644); err != nil {
		t.Fatalf("写 config.json：%v", err)
	}
	return bundle, path
}

func managedGPU(bundle string) map[string]any {
	return map[string]any{
		"ociVersion": "1.0.2",
		"process": map[string]any{
			"cwd": "/", "args": []string{"python", "train.py"},
			"env": []string{"PATH=/usr/bin", "NVIDIA_VISIBLE_DEVICES=all"},
		},
		"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
	}
}

func hookRequest(bundle string) string {
	request := driver.Request{
		Version: driver.ProtocolVersion, Phase: driver.PhasePrepare,
		Subcommand: "create", Bundle: bundle,
		Hook: &driver.Hook{Path: "/usr/libexec/neu-box/neu-box-hook", Phase: "createRuntime"},
	}
	encoded, err := json.Marshal(request)
	if err != nil {
		panic(err)
	}
	return string(encoded)
}

func runPrepareOnce(t *testing.T, request string) (driver.Response, string) {
	t.Helper()
	var stdout, stderr strings.Builder
	code := runHandler(strings.NewReader(request), &stdout, &stderr)
	if code != 0 {
		t.Fatalf("handler 退出码 %d，stderr：%s", code, stderr.String())
	}
	var response driver.Response
	if err := json.Unmarshal([]byte(stdout.String()), &response); err != nil {
		t.Fatalf("stdout 不是协议答复：%v\n%s", err, stdout.String())
	}
	return response, stderr.String()
}

// ── prepare：协议与 hook 链 ──────────────────────────────────────

func TestPrepareInstallsThreeHookChain(t *testing.T) {
	settings, _ := fakeGPU(t)
	applySettings(t, settings)

	bundle, path := writeBundle(t, managedGPU(""))
	response, _ := runPrepareOnce(t, hookRequest(bundle))
	if response.Status != driver.StatusOK {
		t.Fatalf("status = %q（%s）", response.Status, response.Reason)
	}

	prestart := prestartHooks(t, path)
	if len(prestart) != 3 {
		t.Fatalf("prestart 该有三条 hook：%v", prestart)
	}
	if prestart[0]["path"] != "/usr/libexec/neu-box/neu-box-hook" {
		t.Fatalf("第一条是登记 hook：%v", prestart[0])
	}
	if self, _ := os.Executable(); prestart[1]["path"] != self {
		t.Fatalf("第二条是 select hook（%s）：%v", self, prestart[1])
	}
	if prestart[2]["path"] != settings.HookPath {
		t.Fatalf("第三条是官方 hook：%v", prestart[2])
	}
	for _, record := range prestart {
		if record["timeout"] != float64(10) {
			t.Fatalf("hook timeout 该是 10：%v", record)
		}
	}
}

// applySettings 把一套假事实（procfs / dev / 官方 hook）塞进环境变量。
//
// 走环境变量而不是改结构体：这样连 LoadSettings 的读取路径也一起被测到。
func applySettings(t *testing.T, settings nvidiaguard.Settings) {
	t.Helper()
	t.Setenv("NEU_BOX_NVIDIA_HOOK", settings.HookPath)
	t.Setenv("NEU_BOX_NVIDIA_PROC_ROOT", settings.ProcRoot)
	t.Setenv("NEU_BOX_NVIDIA_DEV_ROOT", settings.DevRoot)
}

// 完整成功链（不 skip）：prepare 排好三条 hook → select 通过假 Worker 拿到按
// 真实 rdev 拼出来的租约 → 写入 GPU UUID → 官方 hook 紧随其后。
func TestFullChainPrepareThenSelect(t *testing.T) {
	settings, cards := fakeGPU(t)
	applySettings(t, settings)

	bundle, path := writeBundle(t, managedGPU(""))
	if response, stderr := runPrepareOnce(t, hookRequest(bundle)); response.Status != driver.StatusOK {
		t.Fatalf("prepare 失败：%+v\n%s", response, stderr)
	}

	// select 阶段：用同一份 spec，租约是真实 rdev 拼的。
	document, err := ocispec.ReadDocument(path)
	if err != nil {
		t.Fatalf("读 spec：%v", err)
	}
	lease := fmt.Sprintf("%d:%d", cards[2].Major, cards[2].Minor)
	client := fakeWorker(t, `{"sandbox_name":"sbx_root_1.slice","sandbox":`+
		`{"name":"sbx_root_1.slice","state":"ACTIVE","devices":["`+lease+`"]}}`)
	outcome := nvidiaguard.Select(document, settings,
		[]byte(`{"id":"container-1","bundle":"`+bundle+`"}`), client, "http://worker")
	if outcome.Denied {
		t.Fatalf("select 失败：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}

	env := specEnvOf(t, path)
	if env["NVIDIA_VISIBLE_DEVICES"] != "GPU-ccc" {
		t.Fatalf("NVIDIA_VISIBLE_DEVICES = %q，想要租约那台的 UUID", env["NVIDIA_VISIBLE_DEVICES"])
	}
	prestart := prestartHooks(t, path)
	if len(prestart) != 3 || prestart[2]["path"] != settings.HookPath {
		t.Fatalf("官方 hook 必须仍然排在最后（select 之后）：%v", prestart)
	}
}

// 没有有效租约：select 必须拒绝（不能把未授权 GPU 请求变成 CPU 容器）。
func TestSelectDeniesWithoutLeaseOverProtocol(t *testing.T) {
	settings, _ := fakeGPU(t)
	applySettings(t, settings)
	t.Setenv("NEU_BOX_WORKER_URL", "http://127.0.0.1:1")

	bundle, path := writeBundle(t, managedGPU(""))
	if response, _ := runPrepareOnce(t, hookRequest(bundle)); response.Status != driver.StatusOK {
		t.Fatalf("prepare 失败：%+v", response)
	}
	before, _ := os.ReadFile(path)

	// prestart hook 模式：Worker 说没有这个容器。
	state := `{"id":"container-1","bundle":"` + bundle + `"}`
	var stderr strings.Builder
	if code := runSelect(strings.NewReader(state), &stderr); code == 0 {
		t.Fatal("没有有效租约必须退非 0")
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("拒绝时不该改 spec")
	}
	if !strings.Contains(stderr.String(), "neu-box-nvidia-guard") {
		t.Fatalf("stderr 该有原因：%s", stderr.String())
	}
}

// select 模式绝不能往 stdout 写东西（runc 会读 prestart hook 的 stdout）。
func TestSelectNeverWritesStdout(t *testing.T) {
	settings, _ := fakeGPU(t)
	applySettings(t, settings)
	t.Setenv("NEU_BOX_WORKER_URL", "http://127.0.0.1:1")

	bundle, _ := writeBundle(t, managedGPU(""))
	state := `{"id":"container-1","bundle":"` + bundle + `"}`

	// runSelect 的签名里没有 stdout：它只能往 stderr 写。这里验证失败路径的
	// 输出确实都在 stderr 上。
	var stderr strings.Builder
	if code := runSelect(strings.NewReader(state), &stderr); code == 0 {
		t.Fatal("查不到 Worker 必须失败")
	}
	if stderr.Len() == 0 {
		t.Fatal("失败必须留下原因")
	}
}

// 普通容器（没有 annotation、没有 GPU 请求）不注入任何 NVIDIA hook。
func TestPlainContainerUntouchedOverProtocol(t *testing.T) {
	bundle, path := writeBundle(t, map[string]any{
		"process": map[string]any{"cwd": "/", "args": []string{"sleep", "1"}},
	})
	before, _ := os.ReadFile(path)
	response, _ := runPrepareOnce(t, hookRequest(bundle))
	if response.Status != driver.StatusSkip {
		t.Fatalf("status = %q，想要 skip", response.Status)
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("普通容器一个字节都不该动")
	}
}

// exec：不重新注入设备，只做校验与记录；缺 --process 要明确拒绝。
func TestExecContract(t *testing.T) {
	t.Run("带 NVIDIA_VISIBLE_DEVICES 的 exec 只记录不改", func(t *testing.T) {
		process := map[string]any{
			"cwd": "/", "args": []string{"nvidia-smi"},
			"env": []string{"NVIDIA_VISIBLE_DEVICES=all"},
		}
		dir := t.TempDir()
		path := filepath.Join(dir, "process.json")
		encoded, err := json.Marshal(process)
		if err != nil {
			t.Fatalf("序列化：%v", err)
		}
		if err := os.WriteFile(path, encoded, 0o644); err != nil {
			t.Fatalf("写 process.json：%v", err)
		}
		before, _ := os.ReadFile(path)

		request, err := json.Marshal(driver.Request{
			Version: driver.ProtocolVersion, Phase: driver.PhaseExec,
			Subcommand: "exec", Process: path,
		})
		if err != nil {
			t.Fatalf("序列化请求：%v", err)
		}
		response, stderr := runPrepareOnce(t, string(request))
		if response.Status != driver.StatusOK {
			t.Fatalf("status = %q（%s）", response.Status, response.Reason)
		}
		if response.Changed {
			t.Fatal("exec 不该改文件")
		}
		after, _ := os.ReadFile(path)
		if string(before) != string(after) {
			t.Fatal("exec 阶段不该改 process.json")
		}
		if !strings.Contains(stderr, "create 时注入") {
			t.Fatalf("该留下明确记录：%s", stderr)
		}
	})

	t.Run("缺 --process 明确拒绝", func(t *testing.T) {
		request, err := json.Marshal(driver.Request{
			Version: driver.ProtocolVersion, Phase: driver.PhaseExec, Subcommand: "exec",
		})
		if err != nil {
			t.Fatalf("序列化请求：%v", err)
		}
		response, _ := runPrepareOnce(t, string(request))
		if response.Status != driver.StatusDeny {
			t.Fatalf("status = %q，想要 deny", response.Status)
		}
		if !strings.Contains(response.Reason, "--process") {
			t.Fatalf("原因该点明缺 --process：%s", response.Reason)
		}
	})

	t.Run("exec 里的 CDI 请求拒绝", func(t *testing.T) {
		dir := t.TempDir()
		path := filepath.Join(dir, "process.json")
		body := `{"cwd":"/","args":["true"],"env":["NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"]}`
		if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
			t.Fatalf("写 process.json：%v", err)
		}
		request, err := json.Marshal(driver.Request{
			Version: driver.ProtocolVersion, Phase: driver.PhaseExec,
			Subcommand: "exec", Process: path,
		})
		if err != nil {
			t.Fatalf("序列化请求：%v", err)
		}
		response, _ := runPrepareOnce(t, string(request))
		if response.Status != driver.StatusDeny {
			t.Fatalf("CDI 请求必须拒绝：%+v", response)
		}
	})
}

// ── 小工具 ─────────────────────────────────────────────────────

type fakeClient func(*http.Request) (*http.Response, error)

func (c fakeClient) Get(url string) (*http.Response, error) {
	request, err := http.NewRequest(http.MethodGet, url, nil)
	if err != nil {
		return nil, err
	}
	return c(request)
}

func fakeWorker(t *testing.T, body string) nvidiaguard.HTTPClient {
	t.Helper()
	return fakeClient(func(*http.Request) (*http.Response, error) {
		return &http.Response{
			StatusCode: http.StatusOK,
			Status:     "200 OK",
			Body:       io.NopCloser(strings.NewReader(body)),
			Header:     http.Header{"Content-Type": []string{"application/json"}},
		}, nil
	})
}

func prestartHooks(t *testing.T, path string) []map[string]any {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 spec：%v", err)
	}
	var parsed struct {
		Hooks map[string][]map[string]any `json:"hooks"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		t.Fatalf("解析 spec：%v", err)
	}
	records := parsed.Hooks["prestart"]
	sort.SliceStable(records, func(i, j int) bool { return false })
	return records
}

func specEnvOf(t *testing.T, path string) map[string]string {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 spec：%v", err)
	}
	var parsed struct {
		Process struct {
			Env []string `json:"env"`
		} `json:"process"`
	}
	if err := json.Unmarshal(raw, &parsed); err != nil {
		t.Fatalf("解析 spec：%v", err)
	}
	env := map[string]string{}
	for _, entry := range parsed.Process.Env {
		key, value, _ := strings.Cut(entry, "=")
		env[key] = value
	}
	return env
}

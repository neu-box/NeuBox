package nvidiaguard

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

	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// ── 构造夹具 ────────────────────────────────────────────────────

// fakeProc 造一个假 /proc/driver/nvidia/gpus 与假 /dev。
//
// 真机上 /proc/.../information 同时有 Device Minor 与 GPU UUID（仓库里的
// gpu_info.sh 就这么读），而且那份 Device Minor 必须与 /dev/nvidiaN 的 rdev
// 一致 —— 生产代码会同时核对 major 与 minor。
//
// 设备节点用**符号链接**指向现成的字符设备（/dev/null 是 1:3、/dev/zero 是
// 1:5、/dev/full 是 1:7 …），不需要 CAP_MKNOD：否则普通用户机器上最重要的
// "正向链路"用例会被 t.Skip 掉，等于没验。os.Stat 跟着链接走，拿到的是目标
// 字符设备真实的 rdev，所以 production 里的 stat / major / minor 校验全程都在
// 真的跑。
//
// uuids 的**下标**只用来决定"第几张卡"，设备号一律取自真实 rdev；返回值 cards
// 按同一顺序给出每张卡的 (major, minor)，测试要用它拼租约（不能用虚构的 195，
// 那样等于绕开真实校验）。
func fakeProc(t *testing.T, uuids map[int]string) (procRoot, devRoot string, cards []deviceNumbers) {
	t.Helper()
	procRoot = t.TempDir()
	devRoot = t.TempDir()

	indexes := make([]int, 0, len(uuids))
	for index := range uuids {
		indexes = append(indexes, index)
	}
	sort.Ints(indexes)
	cards = make([]deviceNumbers, 0, len(indexes))
	for _, index := range indexes {
		source := realCharDevice(t, index)
		status, err := os.Stat(source)
		if err != nil {
			t.Fatalf("stat %s：%v", source, err)
		}
		stat, ok := status.Sys().(*syscall.Stat_t)
		if !ok {
			t.Fatalf("%s 没有设备号", source)
		}
		major, minor := rdevNumbers(uint64(stat.Rdev))
		dir := filepath.Join(procRoot, "gpus", fmt.Sprintf("0000:%02x:00.0", index))
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatalf("建 gpus 目录：%v", err)
		}
		info := fmt.Sprintf("Model: Fake GPU\nGPU UUID: %s\nDevice Minor: %d\n",
			uuids[index], minor)
		if err := os.WriteFile(filepath.Join(dir, "information"), []byte(info), 0o644); err != nil {
			t.Fatalf("写 information：%v", err)
		}
		link := filepath.Join(devRoot, fmt.Sprintf("nvidia%d", minor))
		if err := os.Symlink(source, link); err != nil {
			t.Fatalf("链接 %s：%v", link, err)
		}
		cards = append(cards, deviceNumbers{major: major, minor: minor})
	}
	return procRoot, devRoot, cards
}

// deviceNumbers 是一台真实字符设备的 (major, minor)。
type deviceNumbers struct{ major, minor int }

// realCharDevice 给第 index 张卡挑一个现成的字符设备。
//
// /dev/null 是 1:3、/dev/zero 是 1:5 … 足够区分"同一个 major、不同 minor"，
// 而且任何机器上都有。
func realCharDevice(t *testing.T, index int) string {
	t.Helper()
	candidates := []string{"/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom"}
	path := candidates[index%len(candidates)]
	if _, err := os.Stat(path); err != nil {
		t.Skipf("这台机器上连 %s 都没有，跳过设备映射用例", path)
	}
	return path
}

// leaseFor 按真实 rdev 拼租约（与 production 的 "major:minor" 一致）。
func leaseFor(cards []deviceNumbers, indexes ...int) []string {
	lease := make([]string, 0, len(indexes))
	for _, index := range indexes {
		card := cards[index]
		lease = append(lease, fmt.Sprintf("%d:%d", card.major, card.minor))
	}
	return lease
}

// fakeHook 造一个可执行的假官方 hook，返回路径。
func fakeHook(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "nvidia-container-runtime-hook")
	if err := os.WriteFile(path, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("写假 hook：%v", err)
	}
	return path
}

// writeSpec 造一个 <bundle>/config.json，返回解析好的文档。
func writeSpec(t *testing.T, body map[string]any) (*ocispec.Document, string) {
	t.Helper()
	bundle := t.TempDir()
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化 spec：%v", err)
	}
	if err := os.WriteFile(path, encoded, 0o644); err != nil {
		t.Fatalf("写 spec：%v", err)
	}
	document, err := ocispec.ReadDocument(path)
	if err != nil {
		t.Fatalf("读 spec：%v", err)
	}
	return document, path
}

// managedSpec 是一个受管容器（带 sandbox annotation），env 里有 NVIDIA_VISIBLE_DEVICES。
func managedSpec(t *testing.T, visible string) (*ocispec.Document, string) {
	t.Helper()
	env := []string{"PATH=/usr/bin"}
	if visible != "" {
		env = append(env, "NVIDIA_VISIBLE_DEVICES="+visible)
	}
	return writeSpec(t, map[string]any{
		"ociVersion":  "1.0.2",
		"process":     map[string]any{"cwd": "/", "args": []string{"python", "train.py"}, "env": env},
		"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
		"linux":       map[string]any{"namespaces": []any{map[string]any{"type": "mount"}}},
	})
}

func settingsFor(t *testing.T, procRoot, devRoot string) Settings {
	t.Helper()
	return Settings{
		HookPath: fakeHook(t),
		ProcRoot: procRoot,
		DevRoot:  devRoot,
	}
}

// ── Prepare：只碰真正相关的容器 ──────────────────────────────────

func TestPlainCPUContainerIsSkipped(t *testing.T) {
	// 没有 annotation、没有 NVIDIA 请求：一个字节都不该动（也不该去找 Toolkit，
	// 否则一台没装 NVIDIA 工具链的机器上普通容器就起不来了）。
	document, path := writeSpec(t, map[string]any{
		"process": map[string]any{"cwd": "/", "args": []string{"sleep", "1"}},
	})
	before, _ := os.ReadFile(path)

	outcome := Prepare(document, Settings{HookPath: "/nonexistent/hook"}, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("普通 CPU 容器该跳过：%+v", outcome)
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("不该改文件")
	}
}

func TestManagedContainerWithoutGPURequestIsSkipped(t *testing.T) {
	// 受管但是没有 GPU 请求（没有 NVIDIA_VISIBLE_DEVICES，spec 里也没有 NVIDIA 设备）。
	document, _ := managedSpec(t, "")
	outcome := Prepare(document, Settings{HookPath: "/nonexistent/hook"}, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if !outcome.Skipped || outcome.Denied || outcome.Changed {
		t.Fatalf("受管但没有 GPU 请求：该跳过（不注入 NVIDIA 链路）：%+v", outcome)
	}
}

func TestGPURequestWithoutAnnotationIsDenied(t *testing.T) {
	// 普通 docker --gpus 不在沙盒里：没有租约，不能让它直接拿到物理卡。
	document, _ := writeSpec(t, map[string]any{
		"process": map[string]any{
			"cwd": "/", "args": []string{"nvidia-smi"},
			"env": []string{"NVIDIA_VISIBLE_DEVICES=all"},
		},
	})
	outcome := Prepare(document, Settings{HookPath: "/nonexistent/hook"}, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if !outcome.Denied {
		t.Fatalf("无 annotation 的 GPU 请求必须拒绝：%+v", outcome)
	}
	if !strings.Contains(outcome.Reason, "sandbox_cgroup") {
		t.Fatalf("拒绝理由该点明缺 annotation：%s", outcome.Reason)
	}
}

func TestGPUDevicesInSpecCountAsRequest(t *testing.T) {
	// 没有 NVIDIA_VISIBLE_DEVICES，但 spec 里预付了 /dev/nvidia0 —— 同样算要 GPU。
	document, _ := writeSpec(t, map[string]any{
		"process": map[string]any{"cwd": "/", "args": []string{"nvidia-smi"}},
		"linux": map[string]any{"devices": []any{
			map[string]any{"path": "/dev/nvidia0", "type": "c", "major": 195, "minor": 0},
		}},
	})
	outcome := Prepare(document, Settings{HookPath: "/nonexistent/hook"}, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if !outcome.Denied {
		t.Fatalf("spec 里预付了 GPU 设备、又没有 annotation：必须拒绝：%+v", outcome)
	}
}

func TestMissingToolkitFailsManagedGPUContainer(t *testing.T) {
	document, _ := managedSpec(t, "all")
	outcome := Prepare(document, Settings{HookPath: "/nonexistent/nvidia-hook"},
		"/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if !outcome.Denied {
		t.Fatalf("受管 GPU 容器但找不到官方 hook：必须拒绝（不能假成功）：%+v", outcome)
	}
	if !strings.Contains(outcome.Reason, "NVIDIA Container Toolkit") {
		t.Fatalf("拒绝理由该说明缺什么：%s", outcome.Reason)
	}
}

// ── Prepare：hook 顺序与保留 ────────────────────────────────────

func TestPrepareOrdersThreePrestartHooksAndKeepsSiteRecord(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	official := settings.HookPath

	// 站点自己配过官方 hook（自定义 args/env/timeout）：重排顺序必须原样保留它。
	siteRecord := map[string]any{
		"path":    official,
		"args":    []string{"nvidia-container-runtime-hook", "prestart", "--config", "/etc/nv.toml"},
		"env":     []string{"SITE=1"},
		"timeout": 42,
	}
	document, path := writeSpec(t, map[string]any{
		"process": map[string]any{
			"cwd": "/", "args": []string{"python"}, "env": []string{"NVIDIA_VISIBLE_DEVICES=all"},
		},
		"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
		"hooks": map[string]any{
			"prestart": []any{siteRecord},
			"poststop": []any{map[string]any{"path": "/usr/local/bin/cleanup"}},
		},
	})

	const registration = "/usr/libexec/neu-box/neu-box-hook"
	outcome := Prepare(document, settings, registration, "createRuntime")
	if outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}

	parsed := readJSON(t, path)
	prestart := hookList(t, parsed, "prestart")
	if len(prestart) < 3 {
		t.Fatalf("prestart 至少三条：%v", prestart)
	}
	if prestart[0]["path"] != registration {
		t.Fatalf("第一条必须是登记 hook：%v", prestart[0])
	}
	// 测试进程自己的路径就是 handler 的路径（selfPath 用的是 os.Executable），
	// 所以这里比对它，而不是硬编码装机路径。
	self, err := selfPath()
	if err != nil {
		t.Fatalf("selfPath：%v", err)
	}
	if prestart[1]["path"] != self {
		t.Fatalf("第二条必须是 select hook（%s）：%v", self, prestart[1])
	}
	if args := prestart[1]["args"].([]any); len(args) != 2 || args[1] != SelectSubcommand {
		t.Fatalf("select hook 的 args 不对：%v", args)
	}
	if prestart[2]["path"] != official {
		t.Fatalf("第三条必须是官方 hook：%v", prestart[2])
	}
	// 站点那条记录（args/env/timeout）必须逐字保留。
	if got := fmt.Sprint(prestart[2]["timeout"]); got != "42" {
		t.Fatalf("站点 timeout 被改了：%v", prestart[2])
	}
	args := prestart[2]["args"].([]any)
	if len(args) != 4 || args[3] != "/etc/nv.toml" {
		t.Fatalf("站点 args 被改了：%v", args)
	}
	env := prestart[2]["env"].([]any)
	if len(env) != 1 || env[0] != "SITE=1" {
		t.Fatalf("站点 env 被改了：%v", env)
	}
	// 别人的 hook 不能动。
	if got := hookList(t, parsed, "poststop"); len(got) != 1 || got[0]["path"] != "/usr/local/bin/cleanup" {
		t.Fatalf("poststop 被动过：%v", got)
	}
}

func TestPrepareRecognizesToolkitAliasHook(t *testing.T) {
	// 新版 toolkit 把同一组件叫 nvidia-container-toolkit：不能重复注入。
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	// 机器仅安装别名路径时，不应再要求默认 hook 同时存在。
	settings.HookPath = filepath.Join(t.TempDir(), "missing-default-hook")
	alias := filepath.Join(t.TempDir(), "nvidia-container-toolkit")
	if err := os.WriteFile(alias, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("写 alias hook：%v", err)
	}
	document, path := writeSpec(t, map[string]any{
		"process": map[string]any{
			"cwd": "/", "args": []string{"python"}, "env": []string{"NVIDIA_VISIBLE_DEVICES=1"},
		},
		"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
		"hooks": map[string]any{"prestart": []any{map[string]any{
			"path": alias, "args": []string{"nvidia-container-toolkit", "prestart"},
		}}},
	})
	outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}
	prestart := hookList(t, readJSON(t, path), "prestart")
	official := 0
	for _, record := range prestart {
		if fmt.Sprint(record["path"]) == alias {
			official++
		}
	}
	if official != 1 {
		t.Fatalf("官方 hook 只该有一条（alias 被认出来了）：%v", prestart)
	}
	if err := os.Remove(alias); err != nil {
		t.Fatal(err)
	}
	// 已存在的记录本身也必须可执行，不能因配置了另一条可用路径就跳过校验。
	settings.HookPath = fakeHook(t)
	if outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime"); !outcome.Denied {
		t.Fatal("missing existing hook must be rejected")
	}
}

func TestPrepareIsIdempotent(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := managedSpec(t, "all")
	const registration = "/usr/libexec/neu-box/neu-box-hook"
	for i := 0; i < 3; i++ {
		if outcome := Prepare(document, settings, registration, "createRuntime"); outcome.Denied {
			t.Fatalf("第 %d 次：%s", i+1, outcome.Reason)
		}
		if err := document.Save(); err != nil {
			t.Fatalf("保存：%v", err)
		}
		document, _ = ocispec.ReadDocument(path)
	}
	prestart := hookList(t, readJSON(t, path), "prestart")
	if len(prestart) != 3 {
		t.Fatalf("重复执行不该重复注入，实际 %d 条：%v", len(prestart), prestart)
	}
}

// ── Prepare：清掉预付的 GPU 暴露 ─────────────────────────────────

func TestPrepareStripsPreExposedGPUDevices(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa", 1: "GPU-bbb"})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := writeSpec(t, map[string]any{
		"process": map[string]any{
			"cwd": "/", "args": []string{"python"}, "env": []string{"NVIDIA_VISIBLE_DEVICES=all"},
		},
		"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
		"linux": map[string]any{
			"devices": []any{
				map[string]any{"path": "/dev/nvidia0", "type": "c", "major": 195, "minor": 0},
				map[string]any{"path": "/dev/nvidiactl", "type": "c", "major": 195, "minor": 255},
				map[string]any{"path": "/dev/davinci0", "type": "c", "major": 234, "minor": 0},
			},
			"resources": map[string]any{"devices": []any{
				map[string]any{"allow": true, "type": "c", "major": 195, "access": "rw"},
				map[string]any{"allow": true, "type": "c", "major": 234, "access": "rw"},
			}},
		},
		"mounts": []any{
			map[string]any{"source": "/dev/nvidia1", "destination": "/dev/nvidia1", "type": "bind"},
			map[string]any{"source": "/data", "destination": "/data", "type": "bind"},
		},
	})
	outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
	if outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}
	// docker --gpus 会把所有卡预先塞给容器：清完之后不该再有 NVIDIA 设备。
	parsed := readJSON(t, path)
	for _, path := range nvidiaDevicePathsFromJSON(t, parsed) {
		if gpuDeviceName(path) {
			t.Fatalf("预付的 NVIDIA 设备没清掉：%v", parsed["linux"])
		}
	}
	// 别的厂商设备、别的挂载、别的 cgroup 规则必须留着。
	jsonText := string(mustReadFile(t, path))
	for _, keep := range []string{"/dev/davinci0", "234", "/data"} {
		if !strings.Contains(jsonText, keep) {
			t.Fatalf("清理误伤了自己不该动的东西（%s 不见了）：%s", keep, jsonText)
		}
	}
	for _, gone := range []string{"/dev/nvidia0", "/dev/nvidiactl", "/dev/nvidia1"} {
		if strings.Contains(jsonText, gone) {
			t.Fatalf("预付的 NVIDIA 设备还在（%s）：%s", gone, jsonText)
		}
	}
}

// ── Prepare：不支持的模式 ───────────────────────────────────────

func TestPrepareRejectsCDIAndMIGAndIMEX(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	cases := map[string][]string{
		"CDI 设备名":     {"NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"},
		"MIG 索引:实例":   {"NVIDIA_VISIBLE_DEVICES=0:0"},
		"MIG 实例 UUID": {"NVIDIA_VISIBLE_DEVICES=MIG-GPU-11111111-2222-3333-4444-555555555555/1/0"},
		"MIG 管理设备":    {"NVIDIA_VISIBLE_DEVICES=all", "NVIDIA_MIG_CONFIG_DEVICES=all"},
		"IMEX 通道":     {"NVIDIA_VISIBLE_DEVICES=all", "NVIDIA_IMEX_CHANNELS=0,1"},
		"MIG 管理无可见变量": {"NVIDIA_MIG_CONFIG_DEVICES=all"},
		"IMEX 无可见变量":  {"NVIDIA_IMEX_CHANNELS=0"},
	}
	for name, env := range cases {
		t.Run(name, func(t *testing.T) {
			document, _ := writeSpec(t, map[string]any{
				"process":     map[string]any{"cwd": "/", "args": []string{"python"}, "env": env},
				"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
			})
			outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime")
			if !outcome.Denied {
				t.Fatalf("必须拒绝（%s），不能静默改成整卡：%+v", name, outcome)
			}
		})
	}
}

func TestPrepareRejectsCDIHookAndAnnotation(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	t.Run("nvidia-cdi-hook 已在 spec 里", func(t *testing.T) {
		document, _ := writeSpec(t, map[string]any{
			"process": map[string]any{
				"cwd": "/", "args": []string{"python"}, "env": []string{"NVIDIA_VISIBLE_DEVICES=void"},
			},
			"annotations": map[string]any{"sandbox_cgroup": "sbx_root_1.slice"},
			"hooks": map[string]any{"createContainer": []any{map[string]any{
				"path": "/usr/bin/nvidia-cdi-hook", "args": []string{"nvidia-cdi-hook", "createContainer"},
			}}},
		})
		if outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime"); !outcome.Denied {
			t.Fatalf("CDI hook 在 spec 里必须拒绝：%+v", outcome)
		}
	})
	t.Run("cdi.k8s.io annotation", func(t *testing.T) {
		document, _ := writeSpec(t, map[string]any{
			"process": map[string]any{
				"cwd": "/", "args": []string{"python"}, "env": []string{},
			},
			"annotations": map[string]any{
				"sandbox_cgroup": "sbx_root_1.slice",
				"cdi.k8s.io/gpu": "nvidia.com/gpu=0",
			},
		})
		if outcome := Prepare(document, settings, "/usr/libexec/neu-box/neu-box-hook", "createRuntime"); !outcome.Denied {
			t.Fatalf("CDI annotation 必须拒绝：%+v", outcome)
		}
	})
}

func TestGPUDeviceNamesDoNotMatchProjectOrDriverDirectories(t *testing.T) {
	for _, path := range []string{"/dev/nvidia0", "/dev/nvidia12", "/dev/nvidiactl", "/dev/nvidia-caps/nvidia-cap1"} {
		if !gpuDeviceName(path) {
			t.Fatalf("device path not recognized: %s", path)
		}
	}
	for _, path := range []string{"/data/nvidia-training", "/usr/lib/nvidia", "/home/user/nvidia_results", "/opt/libnvidia.so"} {
		if gpuDeviceName(path) {
			t.Fatalf("unrelated path recognized as GPU device: %s", path)
		}
	}
}

// ── Select：租约 → UUID ─────────────────────────────────────────

// TestSelectWritesLeaseUUIDs 是完整正向链路，且**不跳过**：
//
//	fake procfs（Device Minor + GPU UUID）→ 符号链接到真实字符设备（stat 得到
//	真实 rdev major/minor）→ Worker 租约里用真实 rdev → SelectGPUs 核对
//	major+minor → 写进 NVIDIA_VISIBLE_DEVICES 的 GPU UUID 列表。
//
// 没有任何一步依赖 CAP_MKNOD 或真 GPU。
func TestSelectWritesLeaseUUIDs(t *testing.T) {
	procRoot, devRoot, cards := fakeProc(t, map[int]string{
		0: "GPU-aaa", 1: "GPU-bbb", 2: "GPU-ccc",
	})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := managedSpec(t, "all")

	// 租约故意打乱顺序，并夹一个重复的 minor。
	lease := leaseFor(cards, 2, 0, 0)
	client := statusClient(t, `{"sandbox_name":"sbx_root_1.slice",
		"sandbox":{"name":"sbx_root_1.slice","state":"ACTIVE","devices":["`+
		strings.Join(lease, `","`)+`"]}}`)
	outcome := Select(document, settings, []byte(`{"id":"abc123","bundle":"/b"}`), client, "http://worker")
	if outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if !outcome.Changed {
		t.Fatal("选了卡就必须改 spec")
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}
	env := specEnv(t, path)
	if got := env["NVIDIA_VISIBLE_DEVICES"]; got != "GPU-aaa,GPU-ccc" {
		t.Fatalf("NVIDIA_VISIBLE_DEVICES = %q，想要租约里那两台的 UUID（按 minor 升序、去重）", got)
	}
}

// ReadGPUs 必须同时核对 rdev 的 major 与 minor，不只是 major。
func TestReadGPUsChecksBothMajorAndMinor(t *testing.T) {
	procRoot, devRoot, cards := fakeProc(t, map[int]string{0: "GPU-aaa"})
	gpus, err := ReadGPUs(procRoot, devRoot)
	if err != nil {
		t.Fatalf("ReadGPUs：%v", err)
	}
	if len(gpus) != 1 {
		t.Fatalf("该读出 1 张卡：%v", gpus)
	}
	want := cards[0]
	if gpus[0].Major != want.major || gpus[0].Minor != want.minor || gpus[0].UUID != "GPU-aaa" {
		t.Fatalf("映射 = %+v，想要 major=%d minor=%d uuid=GPU-aaa", gpus[0], want.major, want.minor)
	}

	// procfs 说 minor 7，而 /dev/nvidia7 指向的是别的次设备号 → 必须失败。
	badProc := t.TempDir()
	dir := filepath.Join(badProc, "gpus", "0000:00:00.0")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatalf("建目录：%v", err)
	}
	info := fmt.Sprintf("GPU UUID: GPU-aaa\nDevice Minor: %d\n", want.minor+100)
	if err := os.WriteFile(filepath.Join(dir, "information"), []byte(info), 0o644); err != nil {
		t.Fatalf("写 information：%v", err)
	}
	if err := os.Symlink(filepath.Join(devRoot, "nvidia0"),
		filepath.Join(devRoot, fmt.Sprintf("nvidia%d", want.minor+100))); err != nil {
		t.Fatalf("建链接：%v", err)
	}
	if _, err := ReadGPUs(badProc, devRoot); err == nil {
		t.Fatal("procfs 的 Device Minor 与设备实际次设备号不一致时必须报错")
	}
}

func TestSelectUsesWorkerAnswerNotAnnotation(t *testing.T) {
	// docker start 借条改绑：annotation 指向旧沙盒，真正授权在新沙盒。
	procRoot, devRoot, cards := fakeProc(t, map[int]string{0: "GPU-aaa", 1: "GPU-bbb"})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := managedSpec(t, "all") // annotation 是 sbx_root_1.slice
	lease := leaseFor(cards, 1)
	client := statusClient(t, `{"sandbox_name":"sbx_root_9.slice",
		"sandbox":{"name":"sbx_root_9.slice","state":"ACTIVE","devices":["`+
		strings.Join(lease, `","`)+`"]}}`)

	if outcome := Select(document, settings, []byte(`{"id":"abc123"}`), client, "http://worker"); outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}
	if got := specEnv(t, path)["NVIDIA_VISIBLE_DEVICES"]; got != "GPU-bbb" {
		t.Fatalf("该按 Worker 的租约（新沙盒）选卡，实际 %q", got)
	}
}

func TestSelectRejectsWhenWorkerHasNoRegistration(t *testing.T) {
	// 未授权 / 授权已撤销：不能写成 void 当成 CPU 容器"成功"启动。
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := managedSpec(t, "all")
	before := string(mustReadFile(t, path))
	client := statusClient(t, `{"sandbox_name":null,"sandbox":null}`)

	outcome := Select(document, settings, []byte(`{"id":"abc123"}`), client, "http://worker")
	if !outcome.Denied {
		t.Fatalf("没有有效租约必须拒绝：%+v", outcome)
	}
	after := string(mustReadFile(t, path))
	if before != after {
		t.Fatal("拒绝时不该改 spec")
	}
}

func TestSelectAllowsVoidOnlyForExplicitCPUOnlyLease(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	document, path := managedSpec(t, "all")
	client := statusClient(t, `{"sandbox_name":"sbx_root_1.slice",
		"sandbox":{"name":"sbx_root_1.slice","state":"ACTIVE","devices":[]}}`)

	outcome := Select(document, settings, []byte(`{"id":"abc123"}`), client, "http://worker")
	if outcome.Denied {
		t.Fatalf("显式空数组是 CPU-only 租约，不该拒绝：%s", outcome.Reason)
	}
	if err := document.Save(); err != nil {
		t.Fatalf("保存：%v", err)
	}
	if got := specEnv(t, path)["NVIDIA_VISIBLE_DEVICES"]; got != emptyVisibleDevices {
		t.Fatalf("CPU-only 租约该写 %s，实际 %q", emptyVisibleDevices, got)
	}
}

func TestSelectRejectsIncompleteOrInactiveLease(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	cases := map[string]string{
		"缺 devices":    `{"sandbox_name":"sbx_a","sandbox":{"state":"ACTIVE"}}`,
		"devices=null": `{"sandbox_name":"sbx_a","sandbox":{"state":"ACTIVE","devices":null}}`,
		"缺 state":      `{"sandbox_name":"sbx_a","sandbox":{"devices":["195:0"]}}`,
		"缺沙盒对象":        `{"sandbox_name":"sbx_a"}`,
		"非 ACTIVE":     `{"sandbox_name":"sbx_a","sandbox":{"state":"DESTROYING","devices":["195:0"]}}`,
	}
	for name, body := range cases {
		t.Run(name, func(t *testing.T) {
			document, _ := managedSpec(t, "all")
			outcome := Select(document, settings, []byte(`{"id":"abc123"}`),
				statusClient(t, body), "http://worker")
			if !outcome.Denied {
				t.Fatalf("不完整/失效的租约必须拒绝：%+v", outcome)
			}
		})
	}
}

func TestSelectRejectsCrossVendorMajor(t *testing.T) {
	// 昇腾租约 236:0 的 minor 恰好与 /dev/nvidia0 相同：不能错配。
	procRoot, devRoot, cards := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	document, _ := managedSpec(t, "all")
	// 同 minor、不同 major：只有真实 rdev 校验能拦住。
	foreign := fmt.Sprintf("%d:%d", cards[0].major+7, cards[0].minor)
	client := statusClient(t, `{"sandbox_name":"sbx_a",
		"sandbox":{"state":"ACTIVE","devices":["`+foreign+`"]}}`)
	outcome := Select(document, settings, []byte(`{"id":"abc123"}`), client, "http://worker")
	if !outcome.Denied {
		t.Fatalf("跨厂商同 minor 必须拒绝：%+v", outcome)
	}
	if !strings.Contains(outcome.Reason, "主设备号") {
		t.Fatalf("理由该说明 major 不一致：%s", outcome.Reason)
	}
}

func TestSelectRejectsMixedMajorAndUnknownMinor(t *testing.T) {
	procRoot, devRoot, cards := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	real := fmt.Sprintf("%d:%d", cards[0].major, cards[0].minor)
	for name, bad := range map[string]string{
		"混合 major":       real + ",236:0",
		"未知 minor":       fmt.Sprintf("%d:7", cards[0].major),
		"写坏 major":       "abc:0",
		"写坏 minor":       fmt.Sprintf("%d:x", cards[0].major),
		"不是 major:minor": "nvidia0",
	} {
		t.Run(name, func(t *testing.T) {
			document, _ := managedSpec(t, "all")
			body := fmt.Sprintf(`{"sandbox_name":"sbx_a","sandbox":{"state":"ACTIVE","devices":["%s"]}}`,
				strings.ReplaceAll(bad, ",", `","`))
			outcome := Select(document, settings, []byte(`{"id":"abc123"}`),
				statusClient(t, body), "http://worker")
			if !outcome.Denied {
				t.Fatalf("非法设备清单必须拒绝：%+v", outcome)
			}
		})
	}
}

func TestSelectFailsWhenWorkerUnreachable(t *testing.T) {
	procRoot, devRoot, _ := fakeProc(t, map[int]string{0: "GPU-aaa"})
	settings := settingsFor(t, procRoot, devRoot)
	document, _ := managedSpec(t, "all")
	outcome := Select(document, settings, []byte(`{"id":"abc123"}`),
		failingClient{err: io.ErrUnexpectedEOF}, "http://worker")
	if !outcome.Denied {
		t.Fatalf("查不到 Worker 必须拒绝（不能假成功）：%+v", outcome)
	}
}

func TestSelectFailsWhenProcfsIsMissingOrAmbiguous(t *testing.T) {
	document, _ := managedSpec(t, "all")
	t.Run("没有 procfs", func(t *testing.T) {
		settings := settingsFor(t, filepath.Join(t.TempDir(), "absent"), t.TempDir())
		client := statusClient(t, `{"sandbox_name":"sbx_a",
			"sandbox":{"state":"ACTIVE","devices":["195:0"]}}`)
		if outcome := Select(document, settings, []byte(`{"id":"abc123"}`), client, "http://w"); !outcome.Denied {
			t.Fatalf("读不到 procfs 必须拒绝：%+v", outcome)
		}
	})
	t.Run("重复 minor", func(t *testing.T) {
		procRoot := t.TempDir()
		devRoot := filepath.Join(t.TempDir(), "absent-dev")
		for _, index := range []int{0, 1} {
			dir := filepath.Join(procRoot, "gpus", fmt.Sprintf("%02d", index))
			if err := os.MkdirAll(dir, 0o755); err != nil {
				t.Fatalf("建目录：%v", err)
			}
			info := "GPU UUID: GPU-aaa\nDevice Minor: 0\n"
			if err := os.WriteFile(filepath.Join(dir, "information"), []byte(info), 0o644); err != nil {
				t.Fatalf("写 information：%v", err)
			}
		}
		client := statusClient(t, `{"sandbox_name":"sbx_a",
			"sandbox":{"state":"ACTIVE","devices":["195:0"]}}`)
		if outcome := Select(document, Settings{HookPath: fakeHook(t), ProcRoot: procRoot, DevRoot: devRoot},
			[]byte(`{"id":"abc123"}`), client, "http://w"); !outcome.Denied {
			t.Fatalf("重复 minor 必须拒绝：%+v", outcome)
		}
	})
}

// ── Exec ───────────────────────────────────────────────────────

func TestExecNeverWidensVisibility(t *testing.T) {
	process, path := writeSpec(t, map[string]any{
		"cwd": "/", "args": []string{"nvidia-smi"},
		"env": []string{"NVIDIA_VISIBLE_DEVICES=all"},
	})
	before := string(mustReadFile(t, path))
	outcome := Exec(process, Settings{}, "createRuntime")
	if outcome.Denied {
		t.Fatalf("exec 不该被拒：%s", outcome.Reason)
	}
	if outcome.Changed {
		t.Fatal("exec 不该改 spec（设备是 create 时注入的）")
	}
	if len(outcome.Notes) == 0 {
		t.Fatal("exec 必须留下一条明确记录，不能静默")
	}
	if after := string(mustReadFile(t, path)); before != after {
		t.Fatal("exec 阶段不该改文件")
	}
}

func TestExecRejectsUnsupportedRequest(t *testing.T) {
	process, _ := writeSpec(t, map[string]any{
		"cwd": "/", "args": []string{"nvidia-smi"},
		"env": []string{"NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"},
	})
	if outcome := Exec(process, Settings{}, "createRuntime"); !outcome.Denied {
		t.Fatalf("exec 里的 CDI 请求也要拒绝：%+v", outcome)
	}
}

// ── 小工具 ─────────────────────────────────────────────────────

// statusClient 返回一个假 Worker 客户端，固定回一段 JSON。
func statusClient(t *testing.T, body string) HTTPClient {
	t.Helper()
	return roundTripClient(func(*http.Request) (*http.Response, error) {
		return jsonResponse(body), nil
	})
}

type roundTripClient func(*http.Request) (*http.Response, error)

func (c roundTripClient) Get(url string) (*http.Response, error) {
	request, err := http.NewRequest(http.MethodGet, url, nil)
	if err != nil {
		return nil, err
	}
	return c(request)
}

func jsonResponse(body string) *http.Response {
	return &http.Response{
		StatusCode: http.StatusOK,
		Status:     "200 OK",
		Body:       io.NopCloser(strings.NewReader(body)),
		Header:     http.Header{"Content-Type": []string{"application/json"}},
	}
}

type failingClient struct{ err error }

func (c failingClient) Get(string) (*http.Response, error) { return nil, c.err }

func readJSON(t *testing.T, path string) map[string]any {
	t.Helper()
	var parsed map[string]any
	if err := json.Unmarshal(mustReadFile(t, path), &parsed); err != nil {
		t.Fatalf("解析 %s：%v", path, err)
	}
	return parsed
}

func hookList(t *testing.T, parsed map[string]any, phase string) []map[string]any {
	t.Helper()
	hooks, ok := parsed["hooks"].(map[string]any)
	if !ok {
		return nil
	}
	entries, ok := hooks[phase].([]any)
	if !ok {
		return nil
	}
	var records []map[string]any
	for _, entry := range entries {
		record, ok := entry.(map[string]any)
		if !ok {
			t.Fatalf("hooks.%s 的元素不是对象：%v", phase, entry)
		}
		records = append(records, record)
	}
	return records
}

func specEnv(t *testing.T, path string) map[string]string {
	t.Helper()
	parsed := readJSON(t, path)
	process, ok := parsed["process"].(map[string]any)
	if !ok {
		t.Fatalf("没有 process：%v", parsed)
	}
	env := map[string]string{}
	entries, _ := process["env"].([]any)
	for _, entry := range entries {
		text, _ := entry.(string)
		key, value, _ := strings.Cut(text, "=")
		env[key] = value
	}
	return env
}

func mustReadFile(t *testing.T, path string) []byte {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 %s：%v", path, err)
	}
	return raw
}

func nvidiaDevicePathsFromJSON(t *testing.T, parsed map[string]any) []string {
	t.Helper()
	linux, ok := parsed["linux"].(map[string]any)
	if !ok {
		return nil
	}
	devices, ok := linux["devices"].([]any)
	if !ok {
		return nil
	}
	var paths []string
	for _, entry := range devices {
		record, ok := entry.(map[string]any)
		if !ok {
			continue
		}
		if path, ok := record["path"].(string); ok {
			paths = append(paths, path)
		}
	}
	return paths
}

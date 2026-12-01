package ascendguard

import (
	"encoding/json"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/neu-box/NeuBox/native/runtime/internal/ocispec"
)

// fullCapabilityNames 是 0..40 全部能力名（等价 --cap-add=ALL / --privileged）。
func fullCapabilityNames() []string {
	names := make([]string, 0, len(capBits))
	for name := range capBits {
		names = append(names, name)
	}
	return names
}

func defaultDockerCapabilityNames() []string {
	return []string{
		"CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_FOWNER", "CAP_FSETID", "CAP_KILL",
		"CAP_SETGID", "CAP_SETUID", "CAP_SETPCAP", "CAP_NET_BIND_SERVICE",
		"CAP_NET_RAW", "CAP_SYS_CHROOT", "CAP_MKNOD", "CAP_AUDIT_WRITE",
		"CAP_SETFCAP",
	}
}

// writeBundle 造一个 <bundle>/config.json，返回 bundle 目录。
func writeBundle(t *testing.T, content string) string {
	t.Helper()
	bundle := t.TempDir()
	if err := os.WriteFile(filepath.Join(bundle, ocispec.ConfigFileName), []byte(content), 0o644); err != nil {
		t.Fatalf("写 config.json 失败：%v", err)
	}
	return bundle
}

// bundleWithCaps 造一个带 capabilities 的 bundle（process 里还带 cwd/args/env 这些
// 同级字段 —— 剪能力位时**必须一个字节都不动它们**，真机上丢过 cwd，runc 直接报
// "Cwd property must not be empty"）。
func bundleWithCaps(t *testing.T, caps []string, extra string) string {
	t.Helper()
	body := map[string]any{
		"process": map[string]any{
			"cwd":      "/root/repos",
			"args":     []string{"sh", "-c", "sleep 3600"},
			"env":      []string{"PATH=/usr/bin", "HOME=/root"},
			"terminal": true,
			"user":     map[string]any{"uid": 0, "gid": 0},
			"capabilities": map[string]any{
				"bounding":  caps,
				"effective": caps,
				"permitted": caps,
				"ambient":   []string{},
			},
		},
	}
	if extra != "" {
		var extraFields map[string]any
		if err := json.Unmarshal([]byte(extra), &extraFields); err != nil {
			t.Fatalf("extra 不是合法 JSON：%v", err)
		}
		for key, value := range extraFields {
			body[key] = value
		}
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化 bundle：%v", err)
	}
	return writeBundle(t, string(encoded))
}

// 剪位之后 process 的其余字段必须逐字保留。
func TestPreparePreservesOtherProcessFields(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	if !outcome.Changed {
		t.Fatal("全套能力位应当被剪掉一位")
	}

	raw, err := os.ReadFile(filepath.Join(bundle, ocispec.ConfigFileName))
	if err != nil {
		t.Fatalf("读 config.json：%v", err)
	}
	var spec struct {
		Process map[string]json.RawMessage `json:"process"`
	}
	if err := json.Unmarshal(raw, &spec); err != nil {
		t.Fatalf("解析 config.json：%v", err)
	}
	// 比语义不比字节：写回时顶层用了 MarshalIndent，nested RawMessage 的缩进会变。
	want := map[string]any{
		"cwd":      "/root/repos",
		"args":     []any{"sh", "-c", "sleep 3600"},
		"env":      []any{"PATH=/usr/bin", "HOME=/root"},
		"terminal": true,
		"user":     map[string]any{"uid": float64(0), "gid": float64(0)},
	}
	for field, expected := range want {
		got, ok := spec.Process[field]
		if !ok {
			t.Fatalf("剪位把 process.%s 弄丢了（runc 会报 Cwd property must not be empty 那类错）", field)
		}
		var decoded any
		if err := json.Unmarshal(got, &decoded); err != nil {
			t.Fatalf("process.%s 解析失败：%v", field, err)
		}
		if !reflect.DeepEqual(decoded, expected) {
			t.Fatalf("process.%s 被改动：got=%v want=%v", field, decoded, expected)
		}
	}
	// 未知的顶层字段也不能丢：我们的 spec 结构只懂一部分 OCI，别的字段（含
	// 将来新增的）必须原样带过去。
	var top map[string]json.RawMessage
	if err := json.Unmarshal(raw, &top); err != nil {
		t.Fatalf("解析顶层：%v", err)
	}
	if _, ok := top["process"]; !ok {
		t.Fatal("顶层 process 丢了")
	}
}

func readCapabilities(t *testing.T, bundle string) ociCapabilities {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join(bundle, ocispec.ConfigFileName))
	if err != nil {
		t.Fatalf("读 config.json：%v", err)
	}
	var spec struct {
		Process struct {
			Capabilities *ociCapabilities `json:"capabilities"`
		} `json:"process"`
	}
	if err := json.Unmarshal(raw, &spec); err != nil {
		t.Fatalf("解析 config.json：%v", err)
	}
	if spec.Process.Capabilities == nil {
		t.Fatalf("config.json 里 capabilities 没了")
	}
	return *spec.Process.Capabilities
}

// 掩码必须和驱动那份逐位一致：bits 0..37。
func TestPrivilegedMaskMatchesDriverExpression(t *testing.T) {
	if privilegedMask != 0x3FFFFFFFFF {
		t.Fatalf("privilegedMask = %#x，期望 0x3FFFFFFFFF（驱动 CAP_AUDIT_READ+1 那个表达式）", privilegedMask)
	}
	if !coversPrivilegedMask(capabilitiesFromNames(fullCapabilityNames())) {
		t.Fatal("全部能力位应当覆盖掩码")
	}
	if coversPrivilegedMask(capabilitiesFromNames(defaultDockerCapabilityNames())) {
		t.Fatal("Docker 默认能力集不该覆盖掩码（否则会误伤正常容器）")
	}
	// 少一位就不覆盖 —— 这正是我们剪位能生效的原因。
	without := capabilitiesFromNames(fullCapabilityNames()) &^ (uint64(1) << capAuditReadBit)
	if coversPrivilegedMask(without) {
		t.Fatal("剪掉 CAP_AUDIT_READ 之后不该再覆盖掩码")
	}
}

func TestDropModeRemovesAuditReadFromAllFourSets(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), `{"annotations":{"sandbox_cgroup":"sbx_root_1.slice"}}`)

	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied || !outcome.Changed {
		t.Fatalf("应当剪位：%+v", outcome)
	}

	caps := readCapabilities(t, bundle)
	for field, list := range map[string][]string{
		"bounding": caps.Bounding, "effective": caps.Effective,
		"permitted": caps.Permitted, "ambient": caps.Ambient,
	} {
		for _, name := range list {
			if strings.EqualFold(name, DropCapability) {
				t.Fatalf("%s 里还留着 %s", field, DropCapability)
			}
		}
	}
	reachable := capabilitiesFromNames(caps.Permitted) & capabilitiesFromNames(caps.Bounding)
	if coversPrivilegedMask(reachable) {
		t.Fatal("剪位之后仍然覆盖掩码，等于没剪")
	}
}

func TestDefaultDockerCapabilitiesAreLeftAlone(t *testing.T) {
	bundle := bundleWithCaps(t, defaultDockerCapabilityNames(), `{"annotations":{"sandbox_cgroup":"sbx_root_1.slice"}}`)
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 config.json：%v", err)
	}

	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("默认能力集该跳过：%+v", outcome)
	}
	after, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读回 config.json：%v", err)
	}
	if string(before) != string(after) {
		t.Fatal("不该改文件内容")
	}
}

func TestUserNamespaceIsSkipped(t *testing.T) {
	// 有 user namespace → cred->user_ns != init_user_ns → 驱动恒判非 admin。
	bundle := bundleWithCaps(t, fullCapabilityNames(),
		`{"linux":{"namespaces":[{"type":"user"},{"type":"mount"}]}}`)

	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("带 user namespace 的容器该跳过：%+v", outcome)
	}
}

func TestDenyModeRefusesWithoutTouchingTheFile(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 config.json：%v", err)
	}

	outcome := Prepare(bundle, ModeDeny)
	if !outcome.Denied {
		t.Fatal("deny 模式下全套能力位必须被拒绝")
	}
	if outcome.Changed {
		t.Fatal("拒绝时不该改文件")
	}
	if !strings.Contains(outcome.Reason, DropCapability) {
		t.Fatalf("报错里应当给出办法（剪掉 %s）：%s", DropCapability, outcome.Reason)
	}
	after, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读回 config.json：%v", err)
	}
	if string(before) != string(after) {
		t.Fatal("拒绝时不该改文件内容")
	}
}

func TestOffModeDoesNothing(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	before, _ := os.ReadFile(path)

	outcome := Prepare(bundle, ModeOff)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("off 模式应当完全不动：%+v", outcome)
	}
	after, _ := os.ReadFile(path)
	if string(before) != string(after) {
		t.Fatal("off 模式不该改文件")
	}
}

func TestUnreadableBundleIsSkipped(t *testing.T) {
	// 这台机器上所有容器都从 wrapper 走，看不懂的输入不能挡住它。
	missing := t.TempDir()
	outcome := Prepare(missing, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("读不到 config.json 应当跳过：%+v", outcome)
	}

	// 坏 JSON 同理，但要留一条日志说明为什么没检查。
	bundle := writeBundle(t, `{"process": {`)
	outcome = Prepare(bundle, ModeDrop)
	if outcome.Denied || !outcome.Skipped || len(outcome.Notes) == 0 {
		t.Fatalf("坏 JSON 应当跳过并留说明：%+v", outcome)
	}
}

func TestNullProcessIsSkippedNotPanicked(t *testing.T) {
	// `"process": null` 曾经会让"字段表"变成 nil map：往里写就 panic，而这条
	// 路径上是 runc 的 create。看不懂就跳过，且不能崩。
	bundle := writeBundle(t, `{"process": null}`)
	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("process: null 应当跳过：%+v", outcome)
	}
}

func TestExplicitNullCapabilitiesIsSkippedNotPanicked(t *testing.T) {
	bundle := writeBundle(t, `{"process":{"capabilities":null,"cwd":"/"}}`)
	outcome := Prepare(bundle, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("capabilities: null 应当跳过：%+v", outcome)
	}
}

// ── docker exec 那条路：能力位在 --process <file> 里 ──────────────────

func writeProcessFile(t *testing.T, caps []string) string {
	t.Helper()
	body := map[string]any{
		"cwd":      "/root/repos",
		"args":     []string{"python", "train.py"},
		"env":      []string{"PATH=/usr/bin"},
		"terminal": false,
		"capabilities": map[string]any{
			"bounding": caps, "effective": caps, "permitted": caps,
			"ambient": []string{},
		},
	}
	encoded, err := json.Marshal(body)
	if err != nil {
		t.Fatalf("序列化 process：%v", err)
	}
	path := filepath.Join(t.TempDir(), "process.json")
	if err := os.WriteFile(path, encoded, 0o644); err != nil {
		t.Fatalf("写 process.json：%v", err)
	}
	return path
}

func TestExecStripsFullCapabilitiesAndPreservesFields(t *testing.T) {
	path := writeProcessFile(t, fullCapabilityNames())

	outcome := Exec(path, ModeDrop)
	if outcome.Denied || !outcome.Changed {
		t.Fatalf("exec 的全套能力位应当被剪掉一位（否则 docker exec 起的进程仍是 admin）：%+v", outcome)
	}

	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读回 process.json：%v", err)
	}
	if strings.Contains(string(raw), DropCapability) {
		t.Fatalf("process.json 里还留着 %s", DropCapability)
	}
	var process map[string]json.RawMessage
	if err := json.Unmarshal(raw, &process); err != nil {
		t.Fatalf("解析 process.json：%v", err)
	}
	for field, expected := range map[string]any{
		"cwd":  "/root/repos",
		"args": []any{"python", "train.py"},
		"env":  []any{"PATH=/usr/bin"},
	} {
		var decoded any
		if err := json.Unmarshal(process[field], &decoded); err != nil {
			t.Fatalf("解析 %s：%v", field, err)
		}
		if !reflect.DeepEqual(decoded, expected) {
			t.Fatalf("%s 被改动：got=%v want=%v", field, decoded, expected)
		}
	}
}

func TestExecLeavesNarrowProcessAlone(t *testing.T) {
	path := writeProcessFile(t, defaultDockerCapabilityNames())
	before, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读 process.json：%v", err)
	}
	outcome := Exec(path, ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("默认能力集该跳过：%+v", outcome)
	}
	after, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读回 process.json：%v", err)
	}
	if string(before) != string(after) {
		t.Fatal("不该改文件内容")
	}
}

func TestExecDenyModeRefuses(t *testing.T) {
	path := writeProcessFile(t, fullCapabilityNames())
	outcome := Exec(path, ModeDeny)
	if !outcome.Denied {
		t.Fatalf("deny 模式下 exec 的全套能力位也必须被拒绝：%+v", outcome)
	}
}

func TestExecWithoutProcessPathIsSkipped(t *testing.T) {
	outcome := Exec("", ModeDrop)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("没有 process 文件时该跳过：%+v", outcome)
	}
	if len(outcome.Notes) == 0 {
		t.Fatal("该留一条说明（静默跳过等于静默放行）")
	}
}

// 没有 annotation 的容器同样要过这一关：它的危险不来自 annotation。
func TestUnannotatedContainerIsStillGuarded(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	if outcome := Prepare(bundle, ModeDrop); !outcome.Changed {
		t.Fatalf("没有 annotation 的容器也应当被剪位：%+v", outcome)
	}
	caps := readCapabilities(t, bundle)
	for _, name := range caps.Bounding {
		if strings.EqualFold(name, DropCapability) {
			t.Fatal("没有 annotation 的容器也应当被剪位")
		}
	}
}

func TestUnknownModeFallsBackToDrop(t *testing.T) {
	// 配置写错时选更安全那一侧（与迁移前 wrapper 的行为一致）。
	if got := normalizeMode("bogus"); got != ModeDrop {
		t.Fatalf("认不出来的模式该退回 drop，实际 %q", got)
	}
}

func TestPermissionBitsArePreserved(t *testing.T) {
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	path := filepath.Join(bundle, ocispec.ConfigFileName)
	if err := os.Chmod(path, 0o600); err != nil {
		t.Fatalf("chmod：%v", err)
	}
	if outcome := Prepare(bundle, ModeDrop); outcome.Denied {
		t.Fatalf("不该被拒：%s", outcome.Reason)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat：%v", err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("config.json 权限被改了：%v", info.Mode().Perm())
	}
}

package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// cleanEnv 清掉这台机器上可能存在的同名环境变量，免得测试结果跟着机器变。
func cleanEnv(t *testing.T) {
	t.Helper()
	// 这台机器可能已经安装过 Ascend profile 的包模板；测试必须隔离它，
	// 否则 Load 的出厂默认值会随装机状态变化。生产回落逻辑不变：
	// 内置常量 < PackagedDefaultsPath < /etc/neu-box/runtime.env < 环境变量。
	originalPackaged := PackagedDefaultsPath
	PackagedDefaultsPath = filepath.Join(t.TempDir(), "absent-runtime.env")
	t.Cleanup(func() { PackagedDefaultsPath = originalPackaged })
	for _, key := range []string{
		EnvWorkerURL, EnvHookPath, EnvHookPhase, EnvRealRunc, EnvConfigPath,
		EnvDriverHandler, EnvDriverTimeout,
	} {
		t.Setenv(key, "")
	}
}

func writeEnvFile(t *testing.T, content string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "runtime.env")
	if err := os.WriteFile(path, []byte(content), 0o640); err != nil {
		t.Fatalf("写配置文件：%v", err)
	}
	return path
}

func TestDefaults(t *testing.T) {
	got := Default()
	want := Config{
		WorkerURL: "http://127.0.0.1:59075",
		HookPath:  "/usr/libexec/neu-box/neu-box-hook",
		HookPhase: "createRuntime",
		RealRunc:  "/usr/local/bin/runc",

		DriverHandler: DefaultDriverHandler,
		DriverTimeout: DefaultDriverTimeout,
	}
	if got != want {
		t.Fatalf("默认值 = %+v，想要 %+v", got, want)
	}
	// 默认值改过一次（prestart → createRuntime）。写死在这里是为了让它改不动：
	// 换 phase 之前得先有真机验证，不能顺手改。
	if DefaultHookPhase != "createRuntime" {
		t.Fatalf("默认 phase = %q：createRuntime 是直连 runc 验过才当默认值的，别乱改", DefaultHookPhase)
	}
	// 通用 Config 不认识厂咠专属的键（例如 Ascend 的 NEU_BOX_CAP_GUARD）：
	// 那些键由各自的 handler 通过 Values 自己读，见 internal/ascendguard。
	// 编译进二进制的 DefaultDriverHandler 只是最后一层兜底：出厂默认值来自
	// 包内选中的 profile 模板（PackagedDefaultsPath），缺省 profile 是 NVIDIA。
	if DefaultDriverHandler != "/usr/libexec/neu-box/neu-box-nvidia-guard" {
		t.Fatalf("内置兜底 = %q，缺省 profile 该是 NVIDIA GPU guard", DefaultDriverHandler)
	}
	if PackagedDefaultsPath != "/usr/share/neu-box/runtime.env.example" {
		t.Fatalf("包内默认模板路径 = %q", PackagedDefaultsPath)
	}
}

func TestLoadReadsFile(t *testing.T) {
	cleanEnv(t)
	path := writeEnvFile(t, `
# Neu Box Runtime configuration
NEU_BOX_WORKER_URL=http://10.0.0.1:1234
NEU_BOX_HOOK=/opt/neu-box/neu-box-hook
NEU_BOX_HOOK_PHASE=createRuntime
NEU_BOX_REAL_RUNC=/opt/runc
`)
	cfg, warn := Load(path)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.WorkerURL != "http://10.0.0.1:1234" || cfg.HookPath != "/opt/neu-box/neu-box-hook" ||
		cfg.HookPhase != "createRuntime" || cfg.RealRunc != "/opt/runc" {
		t.Fatalf("配置文件没生效：%+v", cfg)
	}
}

func TestEnvOverridesFile(t *testing.T) {
	cleanEnv(t)
	path := writeEnvFile(t, "NEU_BOX_WORKER_URL=http://from-file:1\nNEU_BOX_HOOK_PHASE=createRuntime\n")
	// 顺序和 Worker 的 load_dotenv(override=False) 一致：环境变量赢。
	t.Setenv(EnvWorkerURL, "http://from-env:2")

	cfg, warn := Load(path)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.WorkerURL != "http://from-env:2" {
		t.Fatalf("环境变量该覆盖文件：%q", cfg.WorkerURL)
	}
	if cfg.HookPhase != "createRuntime" {
		t.Fatalf("没被环境变量覆盖的键该保留文件里的值：%q", cfg.HookPhase)
	}
}

func TestLoadMissingFileUsesDefaultsAndWarns(t *testing.T) {
	cleanEnv(t)
	path := filepath.Join(t.TempDir(), "nope.env")
	cfg, warn := Load(path)
	if warn == nil {
		t.Fatal("文件不存在必须给个警告（调用方要打 stderr）")
	}
	if !strings.Contains(warn.Error(), path) {
		t.Fatalf("警告里该带上路径：%v", warn)
	}
	if cfg != Default() {
		t.Fatalf("该退回默认值：%+v", cfg)
	}
	// 警告不是错误：真值仍然能用。
	if cfg.RealRunc == "" {
		t.Fatal("配置不可用")
	}
}

func TestLoadEmptyFileIsFine(t *testing.T) {
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, ""))
	if warn != nil {
		t.Fatalf("空文件是合法的：%v", warn)
	}
	if cfg != Default() {
		t.Fatalf("空文件该出默认值：%+v", cfg)
	}
}

func TestLoadSyntax(t *testing.T) {
	cleanEnv(t)
	path := writeEnvFile(t, `
# 注释
   # 缩进的注释

export NEU_BOX_WORKER_URL=http://exported:1
NEU_BOX_HOOK=" /usr/local/bin/hook "   # 引号后面是注释
NEU_BOX_REAL_RUNC='/opt/runc'
坏行没有等号
`)
	cfg, warn := Load(path)
	if warn == nil {
		t.Fatal("认不出来的行该有警告")
	}
	if !strings.Contains(warn.Error(), "坏行没有等号") {
		t.Fatalf("警告里该带上那一行：%v", warn)
	}
	// 坏行不影响别的键。
	if cfg.WorkerURL != "http://exported:1" {
		t.Fatalf("export 前缀该被接受：%q", cfg.WorkerURL)
	}
	if cfg.HookPath != " /usr/local/bin/hook " {
		t.Fatalf("成对引号该被去掉（引号里的空格保留）：%q", cfg.HookPath)
	}
	if cfg.RealRunc != "/opt/runc" {
		t.Fatalf("单引号该被去掉：%q", cfg.RealRunc)
	}
}

func TestLoadEmptyValueDoesNotOverride(t *testing.T) {
	cleanEnv(t)
	cfg, _ := Load(writeEnvFile(t, "NEU_BOX_HOOK_PHASE=\nNEU_BOX_REAL_RUNC=/opt/runc\n"))
	if cfg.HookPhase != DefaultHookPhase {
		t.Fatalf("空值不该把默认值抹掉：%q", cfg.HookPhase)
	}
	if cfg.RealRunc != "/opt/runc" {
		t.Fatalf("同一文件里的其它键该生效：%q", cfg.RealRunc)
	}
}

func TestLoadUsesNEU_BOX_CONFIG(t *testing.T) {
	cleanEnv(t)
	path := writeEnvFile(t, "NEU_BOX_WORKER_URL=http://configured-worker:1\n")
	t.Setenv(EnvConfigPath, path)

	cfg, warn := Load("")
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.WorkerURL != "http://configured-worker:1" {
		t.Fatalf("NEU_BOX_CONFIG 指向的文件没被读：%+v", cfg)
	}
}

func TestLoadBrokenNEU_BOX_CONFIGWarnsWithoutFallback(t *testing.T) {
	cleanEnv(t)
	missing := filepath.Join(t.TempDir(), "absent.env")
	t.Setenv(EnvConfigPath, missing)

	cfg, warn := Load("")
	if warn == nil {
		t.Fatal("显式指到一个不存在的文件必须给警告")
	}
	if !strings.Contains(warn.Error(), EnvConfigPath) {
		t.Fatalf("警告里该点名 NEU_BOX_CONFIG：%v", warn)
	}
	// 不偷偷退回 /etc/neu-box/runtime.env：显式指定就该显式失败。
	if cfg != Default() {
		t.Fatalf("该用默认值：%+v", cfg)
	}
}

func TestLoadExplicitPathWinsOverEnv(t *testing.T) {
	cleanEnv(t)
	t.Setenv(EnvConfigPath, writeEnvFile(t, "NEU_BOX_WORKER_URL=http://from-env-config:1\n"))
	explicit := writeEnvFile(t, "NEU_BOX_WORKER_URL=http://explicit:1\n")

	cfg, warn := Load(explicit)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.WorkerURL != "http://explicit:1" {
		t.Fatalf("显式路径参数该赢：%q", cfg.WorkerURL)
	}
}

// ── 驱动处理程序解耦后的配置 ──────────────────────────────────────

// 包内 profile 模板是出厂默认值的来源：Ascend 包缺 handler 键时不能被二进制的
// NVIDIA 兜底抢走。
func TestPackagedAscendTemplateSuppliesTheDefaultHandler(t *testing.T) {
	cleanEnv(t)
	packaged := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard\n")
	user := writeEnvFile(t, "NEU_BOX_CONFIG_VERSION=1\n")

	cfg, warn := load(user, packaged)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.DriverHandler != "/usr/libexec/neu-box/neu-box-ascend-guard" {
		t.Fatalf("Ascend profile 缺键该得到 Ascend handler，实际 %q", cfg.DriverHandler)
	}
}

func TestPackagedNvidiaTemplateSuppliesTheDefaultHandler(t *testing.T) {
	cleanEnv(t)
	packaged := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-nvidia-guard\n")
	user := writeEnvFile(t, "NEU_BOX_CONFIG_VERSION=1\n")

	cfg, warn := load(user, packaged)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.DriverHandler != "/usr/libexec/neu-box/neu-box-nvidia-guard" {
		t.Fatalf("NVIDIA profile 缺键该得到 NVIDIA handler，实际 %q", cfg.DriverHandler)
	}
}

// 用户文件与进程环境都必须压过包内模板。
func TestUserFileAndEnvironmentBeatThePackagedTemplate(t *testing.T) {
	cleanEnv(t)
	packaged := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard\n")
	user := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=none\n")

	cfg, warn := load(user, packaged)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.DriverHandler != "none" {
		t.Fatalf("runtime.env 的显式 none 必须保留，实际 %q", cfg.DriverHandler)
	}

	user = writeEnvFile(t, "NEU_BOX_CONFIG_VERSION=1\n")
	t.Setenv(EnvDriverHandler, "/opt/site/custom-guard")
	cfg, warn = load(user, packaged)
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.DriverHandler != "/opt/site/custom-guard" {
		t.Fatalf("环境变量必须压过模板，实际 %q", cfg.DriverHandler)
	}
}

// 模板缺失时退回内置兜底（缺省 profile = NVIDIA），且不因此报警。
func TestMissingPackagedTemplateFallsBackToTheBuiltInDefault(t *testing.T) {
	cleanEnv(t)
	cfg, warn := load(
		writeEnvFile(t, "NEU_BOX_CONFIG_VERSION=1\n"),
		filepath.Join(t.TempDir(), "absent-runtime.env"),
	)
	if warn != nil {
		t.Fatalf("模板不存在不该报警：%v", warn)
	}
	if cfg.DriverHandler != DefaultDriverHandler {
		t.Fatalf("该退回内置默认值 %q，实际 %q", DefaultDriverHandler, cfg.DriverHandler)
	}
}

// 非法值退回的"默认值"也要跟随 profile 模板，而不是硬编码的 NVIDIA。
func TestInvalidHandlerFallsBackToThePackagedProfileDefault(t *testing.T) {
	cleanEnv(t)
	packaged := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard\n")
	user := writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=relative/guard\n")

	cfg, warn := load(user, packaged)
	if warn == nil {
		t.Fatal("相对路径必须有警告")
	}
	if cfg.DriverHandler != "/usr/libexec/neu-box/neu-box-ascend-guard" {
		t.Fatalf("非法值该退回 profile 模板的 handler，实际 %q", cfg.DriverHandler)
	}
}

func TestConfigWithoutDriverKeyFallsBackToNvidiaGuard(t *testing.T) {
	// 升级现场：runtime.env 没有 NEU_BOX_DRIVER_HANDLER。默认目标现在是 NVIDIA
	// handler —— 旧 Ascend 节点必须显式写 Ascend handler，不能再靠"缺键自动选
	// Ascend"。残留的 NEU_BOX_CAP_GUARD 由 Ascend handler 自己读，通用层不管。
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, `
NEU_BOX_CONFIG_VERSION=1
NEU_BOX_WORKER_URL=http://127.0.0.1:59075
NEU_BOX_HOOK=/usr/libexec/neu-box/neu-box-hook
NEU_BOX_HOOK_PHASE=createRuntime
NEU_BOX_REAL_RUNC=/usr/local/bin/runc
NEU_BOX_CAP_GUARD=drop
`))
	if warn != nil {
		t.Fatalf("旧配置不该有警告：%v", warn)
	}
	if cfg.DriverHandler != DefaultDriverHandler {
		t.Fatalf("缺键配置该回落默认 handler，实际 %q", cfg.DriverHandler)
	}
	if cfg.DriverHandler != "/usr/libexec/neu-box/neu-box-nvidia-guard" {
		t.Fatalf("缺键配置该回落到 NVIDIA handler，实际 %q", cfg.DriverHandler)
	}
}

func TestExplicitAscendHandlerIsPreserved(t *testing.T) {
	// 显式配置的 Ascend handler 原样有效：默认值变了不等于把昇腾节点改掉。
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, `
NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard
NEU_BOX_CAP_GUARD=deny
`))
	if warn != nil {
		t.Fatalf("显式 Ascend 配置不该有警告：%v", warn)
	}
	if cfg.DriverHandler != "/usr/libexec/neu-box/neu-box-ascend-guard" {
		t.Fatalf("显式 Ascend handler 必须保留，实际 %q", cfg.DriverHandler)
	}
}

func TestEmptyDriverHandlerFallsBackToNvidiaGuard(t *testing.T) {
	// 显式空值等于"没配"：同样回落 NVIDIA handler，不是关掉保护。
	cleanEnv(t)
	t.Setenv(EnvDriverHandler, "")
	cfg, warn := Load(writeEnvFile(t, "NEU_BOX_CONFIG_VERSION=1\n"))
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if cfg.DriverHandler != DefaultDriverHandler {
		t.Fatalf("空值该回落默认 handler，实际 %q", cfg.DriverHandler)
	}
}

// 旧配置里的 Ascend 键不再影响通用配置：wrapper/hook 读不读它都不该被拦下。
// 该键由 Ascend handler 自己读（见 internal/ascendguard 的 Settings 测试）。
func TestVendorKeyInRuntimeEnvIsIgnoredByGenericConfig(t *testing.T) {
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, "NEU_BOX_CAP_GUARD=not-a-mode\n"))
	if warn != nil {
		t.Fatalf("通用配置不认识厂商专属键，不该报错：%v", warn)
	}
	if cfg != Default() {
		t.Fatalf("该出默认值：%+v", cfg)
	}
}

func TestDriverHandlerNoneDisablesExplicitly(t *testing.T) {
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=none\n"))
	if warn != nil {
		t.Fatalf("显式 none 是合法配置：%v", warn)
	}
	if cfg.DriverHandler != "none" {
		t.Fatalf("none 该原样保留：%q", cfg.DriverHandler)
	}
}

func TestRelativeDriverHandlerIsRejectedWithWarning(t *testing.T) {
	cleanEnv(t)
	// 相对路径在 dockerd 拉起的进程里解析不可预期，不能当成合法配置。
	cfg, warn := Load(writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=helpers/guard\n"))
	if warn == nil {
		t.Fatal("相对路径必须有警告")
	}
	if cfg.DriverHandler != DefaultDriverHandler {
		t.Fatalf("非法值该退回默认 handler，实际 %q", cfg.DriverHandler)
	}
}

func TestDriverTimeoutParsing(t *testing.T) {
	cleanEnv(t)
	for _, tc := range []struct {
		value   string
		want    int
		wantErr bool
	}{
		{"", 10, false},
		{"5", 5, false},
		{"300", 300, false},
		{"0", 10, true},
		{"-1", 10, true},
		{"301", 10, true},
		{"10s", 10, true},
	} {
		cfg := Default()
		cfg.DriverTimeout = tc.value
		got, err := cfg.DriverTimeoutDuration()
		if (err != nil) != tc.wantErr {
			t.Fatalf("%q：err = %v，想要 wantErr = %v", tc.value, err, tc.wantErr)
		}
		if int(got.Seconds()) != tc.want {
			t.Fatalf("%q：超时 = %v，想要 %d 秒", tc.value, got, tc.want)
		}
	}
}

func TestInvalidDriverTimeoutWarnsAndFallsBack(t *testing.T) {
	cleanEnv(t)
	cfg, warn := Load(writeEnvFile(t, "NEU_BOX_DRIVER_TIMEOUT=later\n"))
	if warn == nil {
		t.Fatal("写错的超时该有警告（否则会静默用默认值）")
	}
	if cfg.DriverTimeout != DefaultDriverTimeout {
		t.Fatalf("该退回默认超时：%q", cfg.DriverTimeout)
	}
}

// Values 是给厂商 handler 用的通用读取入口：同一套 dotenv 解析、同样的
// "环境变量覆盖文件"优先级，但不扩通用 Config 结构。
func TestValuesExposesVendorKeysWithDotenvRules(t *testing.T) {
	for _, key := range []string{"NEU_BOX_VENDOR_KEY", "NEU_BOX_OTHER_KEY"} {
		t.Setenv(key, "")
		os.Unsetenv(key)
	}
	t.Setenv("NEU_BOX_OTHER_KEY", "from-env")
	values, warn := Values(writeEnvFile(t, `
NEU_BOX_VENDOR_KEY="/opt/vendor/hook"   # 带引号和注释
NEU_BOX_OTHER_KEY=from-file
`))
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if values["NEU_BOX_VENDOR_KEY"] != "/opt/vendor/hook" {
		t.Fatalf("厂商键该按 dotenv 规则解析：%q", values["NEU_BOX_VENDOR_KEY"])
	}
	if values["NEU_BOX_OTHER_KEY"] != "from-env" {
		t.Fatalf("环境变量该覆盖文件：%q", values["NEU_BOX_OTHER_KEY"])
	}
}

func TestValuesMissingFileIsAWarning(t *testing.T) {
	values, warn := Values(filepath.Join(t.TempDir(), "absent.env"))
	if warn == nil {
		t.Fatal("文件不存在必须给警告")
	}
	if values == nil {
		t.Fatal("返回的表不能是 nil（调用方会直接取值）")
	}
}

// FileValues 只给文件层：环境变量里有、但为空串的键不得覆盖文件值。
//
// 这是旧 config.Load 的合并规则（`if v := values[key]; v != ""`）。Ascend
// handler 靠这个入口自己合并环境变量，所以这一层的行为必须稳定 ——
// Values 会把空串也覆盖进来（NVIDIA handler 依赖那个语义）。
func TestFileValuesIgnoresEnvironmentEntirely(t *testing.T) {
	cleanEnv(t)
	t.Setenv("NEU_BOX_VENDOR_KEY", "from-env")
	values, warn := FileValues(writeEnvFile(t, "NEU_BOX_VENDOR_KEY=from-file\n"))
	if warn != nil {
		t.Fatalf("不该有警告：%v", warn)
	}
	if values["NEU_BOX_VENDOR_KEY"] != "from-file" {
		t.Fatalf("FileValues 不该被环境变量影响：%q", values["NEU_BOX_VENDOR_KEY"])
	}

	// 对照：Values 把环境变量合并进来（含空串覆盖）。
	t.Setenv("NEU_BOX_VENDOR_KEY", "")
	merged, _ := Values(writeEnvFile(t, "NEU_BOX_VENDOR_KEY=from-file\n"))
	if merged["NEU_BOX_VENDOR_KEY"] != "" {
		t.Fatalf("Values 的既有语义是把空串也覆盖进来：%q", merged["NEU_BOX_VENDOR_KEY"])
	}
}

func TestFileValuesMissingFileIsAWarning(t *testing.T) {
	values, warn := FileValues(filepath.Join(t.TempDir(), "absent.env"))
	if warn == nil {
		t.Fatal("文件不存在必须给警告")
	}
	if values == nil {
		t.Fatal("返回的表不能是 nil（调用方会直接取值）")
	}
}

func TestEnvironmentStillWinsForDriverHandler(t *testing.T) {
	cleanEnv(t)
	t.Setenv(EnvDriverHandler, "none")
	cfg, _ := Load(writeEnvFile(t, "NEU_BOX_DRIVER_HANDLER=/opt/from-file\n"))
	if cfg.DriverHandler != "none" {
		t.Fatalf("环境变量该覆盖文件：%q", cfg.DriverHandler)
	}
}

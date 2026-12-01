package ascendguard

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// writeRuntimeEnv 造一个 runtime.env。
func writeRuntimeEnv(t *testing.T, content string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "runtime.env")
	if err := os.WriteFile(path, []byte(content), 0o640); err != nil {
		t.Fatalf("写配置文件：%v", err)
	}
	return path
}

// cleanGuardEnv 清掉本机可能存在的同名环境变量，免得测试跟着机器变。
func cleanGuardEnv(t *testing.T) {
	t.Helper()
	t.Setenv(EnvCapGuard, "")
	os.Unsetenv(EnvCapGuard)
	t.Setenv("NEU_BOX_CONFIG", "")
	os.Unsetenv("NEU_BOX_CONFIG")
}

// 没配就是 drop：升级上来的机器 / 新装的机器都必须保持保护开启。
func TestLoadSettingsDefaultsToDrop(t *testing.T) {
	cleanGuardEnv(t)
	settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_WORKER_URL=http://127.0.0.1:59075\n"))
	if settings.Mode != ModeDrop {
		t.Fatalf("默认模式 = %q，必须是 drop", settings.Mode)
	}
	if len(settings.Warnings) != 0 {
		t.Fatalf("空/无键配置不该有警告：%v", settings.Warnings)
	}
}

func TestLoadSettingsEmptyValueFallsBackToDrop(t *testing.T) {
	cleanGuardEnv(t)
	settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=\n"))
	if settings.Mode != ModeDrop || len(settings.Warnings) != 0 {
		t.Fatalf("空值该直接取默认且不告警：%+v", settings)
	}
}

// 三个合法值原样生效（大小写与空白不规范也认），并且真的改变 Prepare 的行为。
func TestLoadSettingsAcceptedModesDriveTheGuard(t *testing.T) {
	for _, tc := range []struct {
		value string
		want  string
	}{
		{"drop", ModeDrop},
		{"deny", ModeDeny},
		{"off", ModeOff},
		{"  DENY  ", ModeDeny},
	} {
		cleanGuardEnv(t)
		settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD="+tc.value+"\n"))
		if settings.Mode != tc.want {
			t.Fatalf("%q：模式 = %q，想要 %q", tc.value, settings.Mode, tc.want)
		}
		if len(settings.Warnings) != 0 {
			t.Fatalf("%q：合法值不该有警告：%v", tc.value, settings.Warnings)
		}
	}

	// 行为验证：设定读出来之后，deny 真的拒、off 真的不动、drop 真的剪。
	cleanGuardEnv(t)
	bundle := bundleWithCaps(t, fullCapabilityNames(), "")
	settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=deny\n"))
	outcome := Prepare(bundle, settings.Mode)
	if !outcome.Denied {
		t.Fatalf("deny 模式该拒绝：%+v", outcome)
	}

	cleanGuardEnv(t)
	settings = LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=off\n"))
	outcome = Prepare(bundle, settings.Mode)
	if outcome.Denied || outcome.Changed || !outcome.Skipped {
		t.Fatalf("off 模式该完全不动：%+v", outcome)
	}

	cleanGuardEnv(t)
	settings = LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=drop\n"))
	outcome = Prepare(bundle, settings.Mode)
	if outcome.Denied || !outcome.Changed {
		t.Fatalf("drop 模式该剪掉一位：%+v", outcome)
	}
}

// 认不出来的值：警告 + 回退 drop（与迁移前 config.Load 的落点一致）。
func TestLoadSettingsInvalidValueWarnsAndFallsBackToDrop(t *testing.T) {
	cleanGuardEnv(t)
	settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=paranoid\n"))
	if settings.Mode != ModeDrop {
		t.Fatalf("非法值该退回 drop，实际 %q", settings.Mode)
	}
	if len(settings.Warnings) == 0 {
		t.Fatal("非法值必须有警告（否则会被当成默认值而没人知道配错了）")
	}
	if !strings.Contains(settings.Warnings[0].Error(), EnvCapGuard) {
		t.Fatalf("警告里该点名键名：%v", settings.Warnings[0])
	}
	if !strings.Contains(settings.Warnings[0].Error(), "paranoid") {
		t.Fatalf("警告里该带上原值：%v", settings.Warnings[0])
	}
}

// 环境变量优先于文件 —— 与 wrapper 的合并规则是同一套。
func TestLoadSettingsEnvironmentWinsOverFile(t *testing.T) {
	cleanGuardEnv(t)
	path := writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=deny\n")
	t.Setenv(EnvCapGuard, "off")
	if settings := LoadSettings(path); settings.Mode != ModeOff {
		t.Fatalf("环境变量该覆盖文件：%q", settings.Mode)
	}
}

// 回归：**环境变量存在但为空串时不覆盖文件值**。
//
// 迁移前这个键走 config.Load 里 `if v := values[key]; v != ""` 那条合并规则，
// 所以“文件 deny/off + 环境空串”仍然用文件值。config.Values 会把空串也覆盖
// 进来（NVIDIA 依赖那个语义，不能改），所以本 handler 自己按原规则合并 ——
// 这个用例就是锁那条边界的。
func TestLoadSettingsEmptyEnvironmentDoesNotOverrideFile(t *testing.T) {
	for _, tc := range []struct {
		file string
		want string
	}{
		{"deny", ModeDeny},
		{"off", ModeOff},
		{"drop", ModeDrop},
	} {
		cleanGuardEnv(t)
		path := writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD="+tc.file+"\n")
		t.Setenv(EnvCapGuard, "") // 环境里存在、值为空
		settings := LoadSettings(path)
		if settings.Mode != tc.want {
			t.Fatalf("文件 %q + 环境空串：模式 = %q，想要 %q（空串不得覆盖文件值）",
				tc.file, settings.Mode, tc.want)
		}
		if len(settings.Warnings) != 0 {
			t.Fatalf("文件 %q + 环境空串：不该有警告：%v", tc.file, settings.Warnings)
		}
	}
}

// 反过来：环境里有值、文件没有 → 环境值生效。
func TestLoadSettingsEnvironmentAloneIsUsed(t *testing.T) {
	cleanGuardEnv(t)
	path := writeRuntimeEnv(t, "NEU_BOX_WORKER_URL=http://127.0.0.1:59075\n")
	t.Setenv(EnvCapGuard, "") // 先确保是空串
	t.Setenv(EnvCapGuard, "deny")
	if settings := LoadSettings(path); settings.Mode != ModeDeny {
		t.Fatalf("环境变量里的值该生效：%q", settings.Mode)
	}
}

// 回归：**只含空白**的值。
//
// 两层的行为必须与迁移前一致，而它们本来就不一样：
//
//	文件里 `NEU_BOX_CAP_GUARD=   ` —— readEnvFile 的 parseValue 会 trim 成空串，
//	                                       所以它是“没配”：drop，无警告。
//	环境变量 `NEU_BOX_CAP_GUARD=   `     —— 原始值非空（旧 apply 只看 `!= ""`），
//	                                       算已配置，规整成空串后判定非法
//	                                       → 警告 + 回退 drop。
func TestLoadSettingsWhitespaceOnlyFileValueIsUnset(t *testing.T) {
	cleanGuardEnv(t)
	settings := LoadSettings(writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=   \n"))
	if settings.Mode != ModeDrop {
		t.Fatalf("文件里的空白值该按未配置处理：%q", settings.Mode)
	}
	if len(settings.Warnings) != 0 {
		t.Fatalf("dotenv 解析先 trim，所以文件空白值不该告警：%v", settings.Warnings)
	}
}

// 环境变量层：原始非空但仅空白 → 告警 + 回退 drop（旧 apply 的落点）。
func TestLoadSettingsWhitespaceEnvironmentWarnsAndFallsBack(t *testing.T) {
	cleanGuardEnv(t)
	path := writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=deny\n")
	t.Setenv(EnvCapGuard, "   ")
	settings := LoadSettings(path)
	if settings.Mode != ModeDrop {
		t.Fatalf("空白环境值该回退 drop，实际 %q", settings.Mode)
	}
	if len(settings.Warnings) == 0 {
		t.Fatal("空白环境值必须有警告")
	}
	if !strings.Contains(settings.Warnings[0].Error(), EnvCapGuard) {
		t.Fatalf("警告里该点名键名：%v", settings.Warnings[0])
	}
}

// NEU_BOX_CONFIG 指到别处时读那一份（与 wrapper 同一条解析路径）。
func TestLoadSettingsHonorsNEU_BOX_CONFIG(t *testing.T) {
	cleanGuardEnv(t)
	path := writeRuntimeEnv(t, "NEU_BOX_CAP_GUARD=deny\n")
	t.Setenv("NEU_BOX_CONFIG", path)
	if settings := LoadSettings(""); settings.Mode != ModeDeny {
		t.Fatalf("NEU_BOX_CONFIG 指向的文件没被读：%q", settings.Mode)
	}
}

// 配置文件不存在：警告，但模式仍是 drop —— 不能因为读不到文件就关掉保护。
func TestLoadSettingsMissingFileStillDrops(t *testing.T) {
	cleanGuardEnv(t)
	settings := LoadSettings(filepath.Join(t.TempDir(), "absent.env"))
	if settings.Mode != ModeDrop {
		t.Fatalf("读不到配置时该继续用 drop，实际 %q", settings.Mode)
	}
	if len(settings.Warnings) == 0 {
		t.Fatal("文件不存在必须给警告")
	}
}

// ValidMode 与 parseMode 同源：三个值认，其它不认。
func TestValidMode(t *testing.T) {
	for _, mode := range []string{"drop", "deny", "off", "OFF"} {
		if !ValidMode(mode) {
			t.Fatalf("%q 该被判为合法", mode)
		}
	}
	for _, mode := range []string{"paranoid", "drops", "0"} {
		if ValidMode(mode) {
			t.Fatalf("%q 不该被判为合法", mode)
		}
	}
}

package ascendguard

// 这一份是本 handler 自己的配置读取：能力位守卫的模式键 NEU_BOX_CAP_GUARD 属于
// Ascend 知识，因此解析、默认值与校验都留在这里，不放进通用的 internal/config。
//
// 读取仍然走通用配置层，但用的是**文件层**入口（config.FileValues）：
// 迁移前这个键走的是 config.Load 里那条"非空才覆盖"的合并规则，而
// config.Values 会把"环境里存在但为空"的键也覆盖进来（NVIDIA handler 依赖那个
// 语义，不能改）。为了不改通用层语义、也不给它加厂商键的特例，这里自己按原规则
// 合并环境变量：
//
//	默认值            → drop
//	文件值非空        → 覆盖
//	环境变量非空      → 覆盖文件值（环境变量优先）
//	文件值或环境值空串 → 不覆盖（"没配就是没配"）
//
// 有一点必须保留：**只含空白的值不算"空"**。旧 config.Load 会把 "   " 当作
// 一个已配置的值收下，规整成空串后再判定为非法 → 告警 + 回退 drop。
//
// 校验落点也与迁移前一致：只看合并后的最终值，认不出来就警告 + 回退 drop。
// 回退 drop 意味着保护仍然开着（只是按默认模式跑），不是失效。
//
// 选 NVIDIA handler 的机器上这个键没人读，写错也不会拦住 setup 或容器创建。

import (
	"fmt"
	"os"
	"strings"

	"github.com/neu-box/NeuBox/native/runtime/internal/config"
)

// EnvCapGuard 是能力位守卫的模式键。
//
// 它原本住在 internal/config：那是"每个厂商都要动一遍通用配置"的那条路。
// 现在只有本 handler 读它，键名保持不变以兼容现有 runtime.env。
const EnvCapGuard = "NEU_BOX_CAP_GUARD"

// DefaultMode 是没配置时的模式。
//
// 必须是 drop：容器请求全套能力位时 Ascend 驱动会把它判成 admin，隔离会失效
// （见包注释）。
const DefaultMode = ModeDrop

// Settings 是本 handler 自己的配置。
type Settings struct {
	// Mode 是 drop / deny / off（已规整）。
	Mode string
	// Warnings 收集非致命问题（配置文件读不动、键值认不出来），由入口打到
	// stderr，不改变退出码。
	Warnings []error
}

// LoadSettings 读本 handler 的配置。
//
// path 为空表示按惯例解析（NEU_BOX_CONFIG，其次 /etc/neu-box/runtime.env）；
// 非空时只读那个文件（测试用）。
func LoadSettings(path string) Settings {
	settings := Settings{Mode: DefaultMode}

	fileValues, warn := config.FileValues(path)
	if warn != nil {
		settings.Warnings = append(settings.Warnings, warn)
	}
	// 合并规则见文件头：非空才覆盖。这里必须自己看 os.Getenv 而不是用
	// config.Values —— 后者会把空串也覆盖进来。
	raw := fileValues[EnvCapGuard]
	if env := os.Getenv(EnvCapGuard); env != "" {
		raw = env
	}

	mode, ok := parseMode(raw)
	settings.Mode = mode
	if !ok {
		// 报归一化后的值（与旧 config.Load 的警告一致：它那时已经把值
		// lower/trim 过了）。
		settings.Warnings = append(settings.Warnings, fmt.Errorf(
			"%s=%q 不是 %s/%s/%s，用默认值 %s",
			EnvCapGuard, normalize(raw), ModeDrop, ModeDeny, ModeOff, DefaultMode))
	}
	return settings
}

// normalize 把配置值规整成小写去空白的形式。
func normalize(raw string) string {
	return strings.ToLower(strings.TrimSpace(raw))
}

// parseMode 把配置值规整成三种模式之一。
//
// 返回 ok=false 表示"这个值我们认不出来"，调用方记警告并回退 drop ——
// 与迁移前 config.Load 的行为一致（那时候它会把值退回 drop 并给一条警告）。
//
// 空串（键不存在 / 配成空）不是错：那是默认值。但**只含空白**的原始值算错：
// 旧 config.Load 的 apply 只判断 `!= ""`，"   " 会被当成已配置的值收下，规整后
// 才判定非法。这条差别保留着，否则一个写坏的 "NEU_BOX_CAP_GUARD= " 会静默变成
// 默认值而不是发警告。
func parseMode(raw string) (string, bool) {
	switch normalize(raw) {
	case "":
		return DefaultMode, raw == ""
	case ModeDrop:
		return ModeDrop, true
	case ModeDeny:
		return ModeDeny, true
	case ModeOff:
		return ModeOff, true
	}
	return DefaultMode, false
}

// ValidMode 判断模式值是否认识（空值算认识，等价于默认值）。
func ValidMode(mode string) bool {
	_, ok := parseMode(mode)
	return ok
}

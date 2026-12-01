// Package ocispec 是驱动 handler 共用的 OCI 读写小工具。
//
// 两个 handler（Ascend guard、NVIDIA guard）都要做同一类事：读 <bundle>/config.json
// 或 exec 的 Process JSON、只改其中一块、把**其余字段原字节保留**地写回去、并往
// hooks 里塞我们自己的记录。做过一次"把整个 process 反序列化进自己的结构体再写回"
// 的改法，结果 cwd/args 全丢，runc 直接报 "Cwd property must not be empty" ——
// 所以这里的规矩是：顶层用 map[string]json.RawMessage，改哪块解析哪块，别的字节
// 一个都不碰。
package ocispec

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// AnnotationKey 是契约规定的 annotation 键，值是沙盒名。
//
// 它同时出现在 neu-box-hook、neu-box-runtime 和每个 handler 里：这个键是跨仓库
// 契约（docs/container-registration.md），不是某个程序的实现细节。三处都用同一个
// 字符串常量，改的时候一起改。
const AnnotationKey = "sandbox_cgroup"

// ConfigFileName 是 OCI bundle 里的配置文件名（runtime-spec 规定）。
const ConfigFileName = "config.json"

// Hook 是 OCI hook 记录（runtime-spec 的 Hook 对象）。
type Hook struct {
	Path    string   `json:"path"`
	Args    []string `json:"args,omitempty"`
	Env     []string `json:"env,omitempty"`
	Timeout int      `json:"timeout,omitempty"`
}

// Phases 是 OCI 规范里 hooks 对象仅有的六个键。
//
// 写错 phase 的后果是 hook 永远不被调用：runc 按结构体解析 config.json，未知的
// hook 键静默丢掉 —— 容器起得来、设备全被拒，现场极难查。所以宁可在这一层就拒绝。
var Phases = []string{
	"prestart",
	"createRuntime",
	"createContainer",
	"startContainer",
	"poststart",
	"poststop",
}

// ValidPhase 判断 phase 名字是不是 OCI 认识的六个之一。
func ValidPhase(phase string) bool {
	for _, known := range Phases {
		if phase == known {
			return true
		}
	}
	return false
}

// Document 是一份按顶层键切开的 OCI 文档（config.json 或 Process JSON）。
//
// Fields 里的值是原始字节：解析→修改→写回的过程中，没被显式改写的字段保持
// 编码前的样子。
type Document struct {
	Path   string
	Fields map[string]json.RawMessage
}

// ReadDocument 读并切开一份 JSON 文档。文件读不了、不是合法 JSON、顶层不是
// 对象（`null`、`[]`、数字…）都返回 error。
//
// 顶层 `null` 特别要拒绝：json.Unmarshal 对 `null` 会**成功**并给一个 nil map，
// 之后往上写字段就是 panic —— 而这条路径上是 runc 的 create，panic 会把整个
// 容器创建变成一个看不出原因的核心转储。
func ReadDocument(path string) (*Document, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("读 %s：%w", path, err)
	}
	return ParseDocument(path, raw)
}

// ParseDocument 解析内存里的一份文档，规则同 ReadDocument。
func ParseDocument(path string, raw []byte) (*Document, error) {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return nil, fmt.Errorf("解析 %s：%w", path, err)
	}
	if fields == nil {
		return nil, fmt.Errorf("%s 的顶层不是 JSON 对象（是 null 或空内容）", path)
	}
	return &Document{Path: path, Fields: fields}, nil
}

// nullOrEmpty 判断一段原始 JSON 是不是 null。
//
// encoding/json 把 `null` 解进 map/slice 时会给 nil 且不报错，写回去又变成
// `null`。对"这里必须是个对象"的位置，那等于静默丢字段。
func nullOrEmpty(raw json.RawMessage) bool {
	return len(raw) == 0 || string(bytes.TrimSpace(raw)) == "null"
}

// Annotations 取顶层 annotations（字符串映射）。没有这个键返回空 map；
// 显式写成 null 也当空 —— 两种情况下容器都不带 annotation，语义一致。
func (d *Document) Annotations() (map[string]string, error) {
	annotations := map[string]string{}
	raw, ok := d.Fields["annotations"]
	if !ok || nullOrEmpty(raw) {
		return annotations, nil
	}
	if err := json.Unmarshal(raw, &annotations); err != nil {
		return nil, fmt.Errorf("解析 %s 的 annotations：%w", d.Path, err)
	}
	if annotations == nil {
		return nil, fmt.Errorf("%s 的 annotations 不是 JSON 对象", d.Path)
	}
	return annotations, nil
}

// Sandbox 取 annotations.sandbox_cgroup；没有就返回空串（不是错误）。
func (d *Document) Sandbox() (string, error) {
	annotations, err := d.Annotations()
	if err != nil {
		return "", err
	}
	return annotations[AnnotationKey], nil
}

// Nested 取一个嵌套对象并切成字段表（例如 config.json 的 process）。
//
// 显式写成 `null` 的对象位置**返回 error**，不当成"没有这个字段"：调用方会
// 以为可以把字段建出来，结果把一份写着 null 的 spec 改成真对象（或者反过来
// 静默丢掉决定）。这是 runc 马上要解析的 spec，"看不懂"必须等于"不许起"。
func (d *Document) Nested(key string) (map[string]json.RawMessage, bool, error) {
	raw, ok := d.Fields[key]
	if !ok {
		return nil, false, nil
	}
	if nullOrEmpty(raw) {
		return nil, true, fmt.Errorf("%s 的 %s 是 null，期望一个 JSON 对象", d.Path, key)
	}
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil {
		return nil, true, fmt.Errorf("解析 %s 的 %s：%w", d.Path, key, err)
	}
	if fields == nil {
		return nil, true, fmt.Errorf("%s 的 %s 不是 JSON 对象", d.Path, key)
	}
	return fields, true, nil
}

// SetNested 把改好的字段表放回顶层键。
func (d *Document) SetNested(key string, fields map[string]json.RawMessage) error {
	encoded, err := json.Marshal(fields)
	if err != nil {
		return fmt.Errorf("序列化 %s 的 %s：%w", d.Path, key, err)
	}
	d.Fields[key] = encoded
	return nil
}

// Hooks 取 hooks 对象（逐 phase 保留原始字节）。
//
// 没有这个键返回空 map（后面要往里写）；显式 null 报错 —— 见 Nested 的理由：
// runc 对 `"hooks": null` 和"没有 hooks"的处理不一样，我们不去猜。
func (d *Document) Hooks() (map[string]json.RawMessage, error) {
	hooks := map[string]json.RawMessage{}
	raw, ok := d.Fields["hooks"]
	if !ok {
		return hooks, nil
	}
	if nullOrEmpty(raw) {
		return nil, fmt.Errorf("%s 的 hooks 是 null，期望一个 JSON 对象", d.Path)
	}
	if err := json.Unmarshal(raw, &hooks); err != nil {
		return nil, fmt.Errorf("解析 %s 的 hooks：%w", d.Path, err)
	}
	if hooks == nil {
		return nil, fmt.Errorf("%s 的 hooks 不是 JSON 对象", d.Path)
	}
	return hooks, nil
}

// PhaseHooks 取某个 phase 下的 hook 数组（每个元素保留原始字节）。
//
// 显式 null 报错：一个写着 `"prestart": null` 的 spec 我们判断不了里面有没有
// 别人的 hook，覆盖它可能删掉谁的东西。
func (d *Document) PhaseHooks(hooks map[string]json.RawMessage, phase string) ([]json.RawMessage, error) {
	raw, ok := hooks[phase]
	if !ok {
		return nil, nil
	}
	if nullOrEmpty(raw) {
		return nil, fmt.Errorf("%s 的 hooks.%s 是 null，期望一个数组", d.Path, phase)
	}
	var entries []json.RawMessage
	if err := json.Unmarshal(raw, &entries); err != nil {
		return nil, fmt.Errorf("解析 %s 的 hooks.%s：%w", d.Path, phase, err)
	}
	return entries, nil
}

// HookPath 读一条 hook 记录里的 path（解析失败返回空串）。
func HookPath(record json.RawMessage) string {
	var parsed struct {
		Path string `json:"path"`
	}
	if json.Unmarshal(record, &parsed) != nil {
		return ""
	}
	return parsed.Path
}

// EncodeHooks 把改好的 hooks 结构写回顶层。
func (d *Document) EncodeHooks(hooks map[string]json.RawMessage) error {
	encoded, err := json.Marshal(hooks)
	if err != nil {
		return fmt.Errorf("序列化 %s 的 hooks：%w", d.Path, err)
	}
	d.Fields["hooks"] = encoded
	return nil
}

// HookRecord 造一条 hook 记录的原始字节。
func HookRecord(path string, args []string, timeout int) (json.RawMessage, error) {
	if len(args) == 0 {
		args = []string{filepath.Base(path)}
	}
	encoded, err := json.Marshal(Hook{Path: path, Args: args, Timeout: timeout})
	if err != nil {
		return nil, fmt.Errorf("序列化 hook 记录：%w", err)
	}
	return encoded, nil
}

// RemoveHook 从 phase 里删掉 path 匹配的 hook，返回新数组和是否删了东西。
func RemoveHook(entries []json.RawMessage, path string) ([]json.RawMessage, bool) {
	kept := make([]json.RawMessage, 0, len(entries))
	removed := false
	for _, entry := range entries {
		if HookPath(entry) == path {
			removed = true
			continue
		}
		kept = append(kept, entry)
	}
	return kept, removed
}

// Save 把文档写回原路径（原子的：先写同目录临时文件再 rename）。
//
// runc 紧接着就要读这个文件，半截的 JSON 会让它报一个和真实原因八竿子打不着的
// 语法错。权限沿用原文件的。
func (d *Document) Save() error {
	out, err := json.MarshalIndent(d.Fields, "", "  ")
	if err != nil {
		return fmt.Errorf("序列化 %s：%w", d.Path, err)
	}
	return WriteAtomic(d.Path, append(out, '\n'))
}

// WriteAtomic 原子地把 data 写到 path，权限沿用原文件（默认 0644）。
func WriteAtomic(path string, data []byte) error {
	perm := os.FileMode(0o644)
	if info, err := os.Stat(path); err == nil {
		perm = info.Mode().Perm()
	}
	temp, err := os.CreateTemp(filepath.Dir(path), "."+filepath.Base(path)+".neu-box-*")
	if err != nil {
		return err
	}
	tempName := temp.Name()
	defer os.Remove(tempName) // rename 成功后这里什么也不做

	if _, err := temp.Write(data); err != nil {
		temp.Close()
		return err
	}
	if err := temp.Chmod(perm); err != nil {
		temp.Close()
		return err
	}
	if err := temp.Close(); err != nil {
		return err
	}
	return os.Rename(tempName, path)
}

// StringArray 把一段原始 JSON 解成字符串数组。
//
// 显式 null 返回空数组（OCI 里 `"env": null` 等价于没有 env）；不是数组则报错。
func StringArray(raw json.RawMessage) ([]string, error) {
	if nullOrEmpty(raw) {
		return nil, nil
	}
	var values []string
	if err := json.Unmarshal(raw, &values); err != nil {
		return nil, err
	}
	return values, nil
}

// TrimEntries 去掉空字符串并去掉首尾空白，保持顺序。
func TrimEntries(values []string) []string {
	trimmed := make([]string, 0, len(values))
	for _, value := range values {
		value = strings.TrimSpace(value)
		if value != "" {
			trimmed = append(trimmed, value)
		}
	}
	return trimmed
}

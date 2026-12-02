package cli

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"

	"github.com/neu-box/NeuBox/native/client/internal/api"
)

// 本机节点维护（`neubox node ...`）。
//
// 维护实现仍在 Worker 侧（Python 的 setup/pause/db/sandbox/test），随 neuboxd
// 的 onedir 一起发布；这里只做转发。两者的约定是一个隐藏的维护模式：
//
//	neuboxd [--config CFG] __node_maintenance__ <action> [args...]
//
// 它是一次独立短进程，不启动后台服务、不产生远程管理员接口；daemon 作为
// systemd 服务时仍然只跑 `serve`。
//
// 关键约束：这些动作只作用于本机，**绝不**读取 NEU_BOX_URL 去访问别的节点。
// 本机健康检查只连 loopback 上 worker.env 配置的端口。
const (
	installedNodeDaemon   = "/usr/libexec/neu-box/neuboxd/neuboxd"
	installedWorkerConfig = "/etc/neu-box/worker.env"
	maintenanceToken      = "__node_maintenance__"
	nodeService           = "neuboxd.service"
	// 升级兼容：旧 RPM 把管理入口装在私有路径下。新包不再包含它，所以只在
	// 迁移窗口里用于"暂停旧 Worker"，之后一律走新的维护模式。
	legacyControlBin    = "/usr/libexec/neu-box/bin/neuboxctl"
	legacyControlBundle = "/usr/libexec/neu-box/neuboxctl/neuboxctl"

	// 旧版 /opt 部署的固定入口与单元。它们不是"未安装"，不能被 node update
	// 当成新节点而跳过暂停；必须明确拒绝并指向一次性迁移。
	legacyOptRoot     = "/opt/neu-box/current"
	legacyNodeService = "neu-box-worker.service"

	// 软件包名。对外是 neubox；历史 RPM 包名叫 neuboxd，只能识别、不能自动
	// 改名升级（旧包的 %preun 会在最终卸载时因 Docker 仍引用 neu-box-runtime
	// 而拒绝，从而中止改名事务），见 docs/deployment.md。
	nodePackageName       = "neubox"
	legacyNodePackageName = "neuboxd"

	// dpkg-query 的输出字段。Debian 的 Version 已经包含 upstream-revision，
	// 不再拆 RELEASE（避免把版本绑定成手工号）。
	nodeDEBQueryFormat = "${Package}\n${Version}\n${Architecture}"
	// dpkg-query also returns 0 for a package that only has config-files or is
	// half-installed.  The installed-state check must see ${Status} and accept
	// only a fully configured install.
	nodeDEBInstalledQueryFormat = "${Package}\n${Version}\n${Architecture}\n${Status}"
)

var nodeActions = []string{
	"status", "setup", "pause", "resume", "db", "sandbox", "test", "update",
}

// nodeConfig 是安装布局的可注入副本：测试用它指向临时目录，生产用默认值。
type nodeConfig struct {
	daemon        string
	workerConfig  string
	legacyControl []string
	legacyRoot    string
	legacyUnit    string
}

func (nodes nodeConfig) legacyRootPath() string {
	if nodes.legacyRoot != "" {
		return nodes.legacyRoot
	}
	return legacyOptRoot
}

func (nodes nodeConfig) legacyUnitName() string {
	if nodes.legacyUnit != "" {
		return nodes.legacyUnit
	}
	return legacyNodeService
}

func (a *app) nodeConfigOrDefault() nodeConfig {
	nodes := nodeConfig{
		daemon:        installedNodeDaemon,
		workerConfig:  installedWorkerConfig,
		legacyControl: []string{legacyControlBin, legacyControlBundle},
		legacyRoot:    legacyOptRoot,
		legacyUnit:    legacyNodeService,
	}
	if a.node != nil {
		nodes = *a.node
	}
	// 优先级：显式 --config > NEU_BOX_CONFIG > 安装默认。
	// NEU_BOX_CONFIG 指本机文件路径，与 NEU_BOX_URL 无关；维护子进程本来就
	// 认它，客户端这里先解析好再显式传给子进程，避免被默认值覆盖。
	if env := strings.TrimSpace(a.lookupEnv("NEU_BOX_CONFIG")); env != "" {
		nodes.workerConfig = env
	}
	return nodes
}

// lookupEnv 允许测试替换环境来源。
func (a *app) lookupEnv(name string) string {
	if a.getenv != nil {
		return a.getenv(name)
	}
	return os.Getenv(name)
}

func (a *app) runNode(args []string) int {
	if len(args) == 0 {
		a.printNodeHelp()
		return 0
	}
	// 全局选项可以出现在动作之前（`neubox node --config X setup`），所以先
	// 拆分出全局选项，再按第一个位置参数分派。缺值/未知选项在这里就报错，
	// 不做任何动作。
	nodes := a.nodeConfigOrDefault()
	invocation, err := parseNodeArguments(args, nodes.workerConfig)
	if err != nil {
		return a.usageError(err.Error())
	}
	if invocation.json {
		a.jsonOutput = true
	}
	if len(invocation.args) == 0 {
		a.printNodeHelp()
		return 0
	}
	return a.dispatchNode(invocation)
}

func (a *app) dispatchNode(invocation nodeInvocation) int {
	args := invocation.args
	switch args[0] {
	case "help", "-h", "--help":
		a.printNodeHelp()
		return 0
	case "status":
		return a.runNodeStatus(invocation.config, args[1:])
	case "update":
		return a.runNodeUpdate(invocation.config, args[1:])
	case "setup", "pause", "resume", "db", "sandbox", "test":
		return a.runNodeMaintenance(invocation.config, args[0], args[1:])
	default:
		return a.usageError("用法: neubox node <" + strings.Join(nodeActions, "|") + ">")
	}
}

// ── 全局选项解析 ────────────────────────────────────────────────

// nodeInvocation 是一次 `neubox node` 调用里解析出的全局选项与剩余参数。
type nodeInvocation struct {
	config string
	args   []string
	json   bool
}

// parseNodeArguments 统一解析 --config 与 --json，位置不限。
//
// 缺值必须报用法错误并**不执行任何动作**：之前尾部缺值会被静默吃掉。
func parseNodeArguments(args []string, fallbackConfig string) (nodeInvocation, error) {
	invocation := nodeInvocation{config: fallbackConfig}
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "--config":
			if index+1 >= len(args) {
				return invocation, errors.New("--config 缺少参数")
			}
			value := args[index+1]
			// 空值或紧跟另一个选项都算缺值：不能把它当成文件路径，也不能
			// 悄悄回落到默认配置。
			if strings.TrimSpace(value) == "" || strings.HasPrefix(value, "-") {
				return invocation, errors.New("--config 缺少参数")
			}
			index++
			invocation.config = value
		case strings.HasPrefix(argument, "--config="):
			value := strings.TrimPrefix(argument, "--config=")
			if strings.TrimSpace(value) == "" || strings.HasPrefix(value, "-") {
				return invocation, errors.New("--config 缺少参数")
			}
			invocation.config = value
		case argument == "--json":
			invocation.json = true
		case strings.HasPrefix(argument, "--config") || strings.HasPrefix(argument, "--json"):
			return invocation, fmt.Errorf("未知选项: %s", argument)
		default:
			invocation.args = append(invocation.args, argument)
		}
	}
	return invocation, nil
}

// ── node status ─────────────────────────────────────────────────

func (a *app) runNodeStatus(config string, args []string) int {
	if len(args) == 1 && (args[0] == "-h" || args[0] == "--help") {
		a.printNodeHelp()
		return 0
	}
	if len(args) != 0 {
		return a.usageError("用法: neubox node status [--config PATH]")
	}
	nodes := a.nodeConfigOrDefault()
	nodes.workerConfig = config

	installed := a.installedNodePackage(nodes)
	maintenance, maintenanceDetail := a.nodeMaintenanceState(nodes)
	installedPort := a.localWorkerPort(nodes.workerConfig)
	health := a.localWorkerHealth(installedPort)

	if a.jsonOutput {
		_ = printJSONValue(a.out, map[string]any{
			"mode":               "local",
			"daemon":             fileState(nodes.daemon),
			"worker_config":      fileState(nodes.workerConfig),
			"service":            a.nodeServiceState(),
			"maintenance":        maintenance,
			"maintenance_detail": maintenanceDetail,
			"installed":          installed,
			"local_worker_port":  installedPort,
			"health":             health,
		})
		return 0
	}
	printFields(a.out,
		outputField{"mode", "local（只管理本机）"},
		outputField{"daemon", fileState(nodes.daemon)},
		outputField{"worker-config", fileState(nodes.workerConfig)},
		outputField{"service", a.nodeServiceState()},
		outputField{"maintenance", maintenance},
		outputField{"installed", installed},
		outputField{"local-worker-port", strconv.Itoa(installedPort)},
		outputField{"health", health},
	)
	return 0
}

var portSetting = regexp.MustCompile(`(?m)^\s*NEU_BOX_PORT\s*=\s*["']?([0-9]+)["']?\s*(?:#.*)?$`)

// localWorkerPort 从本机 worker.env 读端口；缺失或非法时用 Worker 默认值。
// 这里只读文件，不解析 NEU_BOX_URL —— 节点健康检查永远指向本机。
func (a *app) localWorkerPort(configPath string) int {
	if a.readFile != nil {
		if raw, err := a.readFile(configPath); err == nil {
			for _, match := range portSetting.FindAllStringSubmatch(string(raw), -1) {
				port, err := strconv.Atoi(match[1])
				if err == nil && port > 0 && port <= 65535 {
					return port
				}
			}
		}
	}
	return defaultWorkerPort
}

const defaultWorkerPort = 59075

// localWorkerHealth 用独立的 loopback 客户端查询本机 Worker。
func (a *app) localWorkerHealth(port int) string {
	client := a.localWorkerClient(port)
	status, raw, err := client.Request("GET", "/healthz", nil, nil)
	if err != nil {
		return "unreachable（" + err.Error() + "）"
	}
	summary := "HTTP " + strconv.Itoa(status)
	var payload map[string]any
	if err := api.DecodeJSON(raw, &payload); err != nil {
		return summary
	}
	for _, marker := range []string{"role", "api_version", "schema_version", "version"} {
		if value, ok := payload[marker]; ok {
			summary += ", " + marker + " " + fmt.Sprint(value)
		}
	}
	return summary
}

func (a *app) localWorkerClient(port int) *api.Client {
	if a.nodeWorkerClient != nil {
		return a.nodeWorkerClient
	}
	return api.NewClient(fmt.Sprintf("http://127.0.0.1:%d", port))
}

// ── 维护动作转发 ────────────────────────────────────────────────

// runNodeMaintenance 把维护动作转发给本机 daemon 的隐藏维护模式。
func (a *app) runNodeMaintenance(config string, action string, args []string) int {
	if a.jsonOutput {
		// 维护动作的输出来自子进程（人类可读）；这里没有实现机器可读协议，
		// 明确拒绝而不是产出伪 JSON。
		return a.usageError(
			"node " + action + " 暂不支持 --json；用 neubox node status --json 查看本机状态",
		)
	}
	nodes := a.nodeConfigOrDefault()
	nodes.workerConfig = config
	if problem := a.requireNodeComponentForAction(nodes.daemon, action); problem != "" {
		a.printError("node_component_missing", problem)
		return 1
	}
	argv := buildMaintenanceCommand(nodes, action, args)
	return a.runNodeMaintenanceCommand(argv, action)
}

// buildMaintenanceCommand 组装维护调用；--config 已由 parseNodeArguments 提到
// 维护模式之前，动作自己的参数原样跟在动作后。
func buildMaintenanceCommand(nodes nodeConfig, action string, args []string) []string {
	argv := []string{nodes.daemon}
	if nodes.workerConfig != "" {
		argv = append(argv, "--config", nodes.workerConfig)
	}
	argv = append(argv, maintenanceToken, action)
	return append(argv, args...)
}

// runNodeMaintenanceCommand 执行维护子进程，原样保留参数、环境、TTY、退出码。
func (a *app) runNodeMaintenanceCommand(argv []string, action string) int {
	code, err := a.runFn(argv[0], argv, a.nodeChildEnvironment(action))
	if err != nil {
		a.printError("node_command_failed", err.Error())
		return 1
	}
	return code
}

func (a *app) nodeChildEnvironment(action string) []string {
	environment := []string{}
	if a.environ != nil {
		environment = a.environ()
	}
	extra := []string{
		"NEU_BOX_NODE_ACTION=" + action,
		"NEU_BOX_USER=" + a.config.username,
	}
	return append(environment, extra...)
}

// writeActions 是需要 root 的动作：客户端不自动提权，只给出明确提示。
var writeActions = map[string]bool{
	"setup": true, "pause": true, "resume": true, "db": true,
	"sandbox": true, "test": true,
}

func (a *app) isRoot() bool {
	return a.geteuid != nil && a.geteuid() == 0
}

// requireNodeComponentForAction 检查本机组件与权限；不做任何提权。
func (a *app) requireNodeComponentForAction(daemon string, action string) string {
	if problem := requireNodeComponent(daemon); problem != "" {
		return problem
	}
	if writeActions[action] && !a.isRoot() {
		return fmt.Sprintf(
			"neubox node %s 需要 root：请用 sudo neubox node %s 运行（客户端不会自动提权）",
			action, action,
		)
	}
	return ""
}

func requireNodeComponent(path string) string {
	info, err := os.Stat(path)
	if err != nil {
		return fmt.Sprintf(
			"本机没有安装节点组件：找不到 %s。请先用 dpkg/apt 或 dnf 安装与当前架构匹配的 neubox 包",
			path,
		)
	}
	if info.IsDir() || info.Mode()&0o111 == 0 {
		return fmt.Sprintf("节点组件不可执行：%s", path)
	}
	return ""
}

func fileState(path string) string {
	info, err := os.Stat(path)
	if err != nil {
		return path + "（缺失）"
	}
	if info.IsDir() {
		return path + "（目录）"
	}
	return path
}

func (a *app) nodeServiceState() string {
	systemctl, err := a.lookPath("systemctl")
	if err != nil {
		return "unknown（缺少 systemctl）"
	}
	raw, err := a.outputFn(systemctl, "is-active", nodeService)
	state := strings.TrimSpace(string(raw))
	if state == "" {
		return "unknown"
	}
	return state
}

// nodeMaintenanceState 用**捕获输出的**只读探测判断本机 daemon 是否支持内嵌
// 维护模式。不能用会写 stdout 的执行路径，否则 node status --json 会被污染。
func (a *app) nodeMaintenanceState(nodes nodeConfig) (string, string) {
	if requireNodeComponent(nodes.daemon) != "" {
		return "unavailable", "未安装 neubox"
	}
	probe := a.probeFn
	if probe == nil {
		probe = a.outputFn
	}
	raw, err := probe(
		nodes.daemon, maintenanceToken, "self-check", "--json",
	)
	if err == nil {
		var payload map[string]any
		if api.DecodeJSON(raw, &payload) == nil &&
			payload["maintenance_mode"] == "embedded" {
			return "embedded", "neubox node"
		}
	}
	if legacy := firstExecutable(nodes.legacyControl); legacy != "" {
		return "legacy", legacy
	}
	return "unsupported", "请升级 neuboxd"
}

func firstExecutable(candidates []string) string {
	for _, candidate := range candidates {
		info, err := os.Stat(candidate)
		if err == nil && !info.IsDir() && info.Mode()&0o111 != 0 {
			return candidate
		}
	}
	return ""
}

// ── 包查询（RPM / Debian） ─────────────────────────────────────

// nodePackage 是一个已安装或待安装的 neubox 包标识。RPM 把版本拆成
// VERSION/RELEASE；Debian 的 Version 已经是 upstream-revision，release 为空。
type nodePackage struct {
	name    string
	version string
	release string
	arch    string
	kind    packageKind
}

type packageKind int

const (
	packageRPM packageKind = iota
	packageDEB
)

func (kind packageKind) label() string {
	if kind == packageDEB {
		return "DEB"
	}
	return "RPM"
}

func (pkg nodePackage) nvr() string {
	if pkg.kind == packageDEB {
		return pkg.name + "-" + pkg.version
	}
	return pkg.name + "-" + pkg.version + "-" + pkg.release
}

func (pkg nodePackage) String() string {
	rendered := pkg.nvr()
	if pkg.arch != "" {
		rendered += "." + pkg.arch
	}
	return rendered
}

func packageKindForPath(path string) (packageKind, bool) {
	switch strings.ToLower(filepath.Ext(path)) {
	case ".rpm":
		return packageRPM, true
	case ".deb":
		return packageDEB, true
	default:
		return packageRPM, false
	}
}

const nodeRPMQueryFormat = "%{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH}"

func (a *app) nodeRPM() (string, error) {
	rpm, err := a.lookPath("rpm")
	if err != nil {
		return "", errors.New("本机缺少 rpm 命令，无法校验安装结果")
	}
	return rpm, nil
}

func (a *app) nodeDPKGQuery() (string, error) {
	dpkg, err := a.lookPath("dpkg-query")
	if err != nil {
		return "", errors.New("本机缺少 dpkg-query 命令，无法校验 DEB 安装结果")
	}
	return dpkg, nil
}

func (a *app) nodeDPKGDeb() (string, error) {
	dpkg, err := a.lookPath("dpkg-deb")
	if err != nil {
		return "", errors.New("本机缺少 dpkg-deb 命令，无法读取 DEB 安装包")
	}
	return dpkg, nil
}

func (a *app) nodeAPTGet() (string, error) {
	apt, err := a.lookPath("apt-get")
	if err != nil {
		return "", errors.New("本机缺少 apt-get 命令，无法安装 DEB")
	}
	return apt, nil
}

func (a *app) packageQuery(rpm string, args ...string) (nodePackage, error) {
	raw, err := a.outputFn(rpm, args...)
	if err != nil {
		return nodePackage{}, err
	}
	fields := strings.Split(strings.TrimSpace(string(raw)), "\t")
	if len(fields) < 4 {
		return nodePackage{}, fmt.Errorf("无法解析 rpm 输出: %q", strings.TrimSpace(string(raw)))
	}
	return nodePackage{
		name:    fields[0],
		version: fields[1],
		release: fields[2],
		arch:    fields[3],
		kind:    packageRPM,
	}, nil
}

func (a *app) packageDebQuery(dpkg string, args ...string) (nodePackage, error) {
	raw, err := a.outputFn(dpkg, args...)
	if err != nil {
		return nodePackage{}, err
	}
	fields := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(fields) < 3 {
		return nodePackage{}, fmt.Errorf("无法解析 dpkg 输出: %q", strings.TrimSpace(string(raw)))
	}
	return nodePackage{
		name:    strings.TrimSpace(fields[0]),
		version: strings.TrimSpace(fields[1]),
		arch:    strings.TrimSpace(fields[2]),
		kind:    packageDEB,
	}, nil
}

func (a *app) packageDebInstalledQuery(dpkg string, args ...string) (nodePackage, error) {
	raw, err := a.outputFn(dpkg, args...)
	if err != nil {
		return nodePackage{}, err
	}
	fields := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(fields) < 4 {
		return nodePackage{}, fmt.Errorf("无法解析 dpkg-query 输出: %q", strings.TrimSpace(string(raw)))
	}
	status := strings.TrimSpace(fields[3])
	if status != "install ok installed" {
		return nodePackage{}, fmt.Errorf("包未完成配置（%s）", status)
	}
	return nodePackage{
		name:    strings.TrimSpace(fields[0]),
		version: strings.TrimSpace(fields[1]),
		arch:    strings.TrimSpace(fields[2]),
		kind:    packageDEB,
	}, nil
}

// installedNodePackage 读已安装的 neubox；未安装时返回明确的文字而不是空串。
// 在本机同时有 rpm 与 dpkg 的过渡环境里，两边的记录都显示出来，避免把另一种
// 包格式的安装误报成"未安装"。
func (a *app) installedNodePackage(nodes nodeConfig) string {
	entries := make([]string, 0, 2)
	rpm, rpmErr := a.nodeRPM()
	if rpmErr == nil {
		if pkg, err := a.packageQuery(
			rpm, "-q", "--queryformat", nodeRPMQueryFormat, nodePackageName,
		); err == nil {
			entries = append(entries, pkg.String())
		} else if legacy, ok := a.installedLegacyNode(rpm); ok {
			// 新包名查不到不代表节点组件没装：改名之前装的是 neuboxd。把它
			// 显示出来并提示需要按部署手册做一次性迁移，别在状态页里说
			// "未安装"。
			entries = append(entries, fmt.Sprintf(
				"%s（旧包名，需按 docs/deployment.md 一次性迁移到 %s）",
				legacy.String(), nodePackageName,
			))
		}
	}
	dpkg, dpkgErr := a.nodeDPKGQuery()
	if dpkgErr == nil {
		if pkg, ok := a.installedDebNode(dpkg); ok {
			entries = append(entries, pkg.String())
		}
	}
	if len(entries) > 0 {
		return strings.Join(entries, "；")
	}
	if present, detail := a.legacyOptDeployment(nodes); present {
		return "旧 /opt 部署（" + detail + "；需一次性迁移，不能用 node update 直接覆盖）"
	}
	if rpmErr != nil && dpkgErr != nil {
		return "unknown（缺少 rpm/dpkg-query 命令）"
	}
	return "未安装"
}

func (a *app) installedNode(rpm string) (nodePackage, bool) {
	pkg, err := a.packageQuery(rpm, "-q", "--queryformat", nodeRPMQueryFormat, nodePackageName)
	if err != nil {
		return nodePackage{}, false
	}
	return pkg, true
}

func (a *app) installedDebNode(dpkg string) (nodePackage, bool) {
	pkg, err := a.packageDebInstalledQuery(
		dpkg, "-W", "-f="+nodeDEBInstalledQueryFormat, nodePackageName,
	)
	if err != nil {
		return nodePackage{}, false
	}
	return pkg, true
}

// installedLegacyNode 读历史包名 neuboxd 的安装记录。
//
// 改名之后 `rpm -q neubox` 在旧节点上会回答"未安装"，那不代表节点组件没装：
// 旧 neuboxd 还在。把它单独查出来，`node update` 才能在停服前明确告诉运维
// 必须先做一次性人工迁移，而不是把旧包当成"没装过"再往上装。
func (a *app) installedLegacyNode(rpm string) (nodePackage, bool) {
	pkg, err := a.packageQuery(
		rpm, "-q", "--queryformat", nodeRPMQueryFormat, legacyNodePackageName,
	)
	if err != nil {
		return nodePackage{}, false
	}
	return pkg, true
}

func (a *app) packageFile(rpm string, path string) (nodePackage, error) {
	pkg, err := a.packageQuery(rpm, "-qp", "--queryformat", nodeRPMQueryFormat, path)
	if err != nil {
		return nodePackage{}, fmt.Errorf("无法读取安装包信息（不是有效的 RPM？）: %w", err)
	}
	return pkg, nil
}

func (a *app) packageDebFile(dpkg string, path string) (nodePackage, error) {
	// dpkg-deb -f with multiple fields prints "Package: ..." labels.  Use
	// --showformat so the parser sees one bare value per line, matching the
	// same contract as the migration script and dpkg-query.
	pkg, err := a.packageDebQuery(
		dpkg, "--show", "--showformat="+nodeDEBQueryFormat, path,
	)
	if err != nil {
		return nodePackage{}, fmt.Errorf("无法读取安装包信息（不是有效的 DEB？）: %w", err)
	}
	return pkg, nil
}

func (a *app) systemdUnitActive(unit string) bool {
	systemctl, err := a.lookPath("systemctl")
	if err != nil {
		return false
	}
	raw, err := a.outputFn(systemctl, "is-active", unit)
	if err != nil {
		return false
	}
	switch strings.TrimSpace(string(raw)) {
	case "active", "activating", "reloading":
		return true
	default:
		return false
	}
}

func (a *app) systemdUnitEnabled(unit string) bool {
	systemctl, err := a.lookPath("systemctl")
	if err != nil {
		return false
	}
	raw, err := a.outputFn(systemctl, "is-enabled", unit)
	if err != nil {
		return false
	}
	return strings.TrimSpace(string(raw)) == "enabled"
}

// legacyOptDeployment 识别旧版 /opt 发布目录或旧 neu-box-worker.service。
// 旧部署没有 dpkg/rpm 包记录，若只按包数据库判断就会被误当成"新装"而跳过
// pause；这里把存在性、运行态和启用态都当成迁移信号。
func (a *app) legacyOptDeployment(nodes nodeConfig) (bool, string) {
	root := nodes.legacyRootPath()
	_, rootErr := os.Lstat(root)
	rootPresent := rootErr == nil
	unit := nodes.legacyUnitName()
	active := a.systemdUnitActive(unit)
	enabled := a.systemdUnitEnabled(unit)
	if !rootPresent && !active && !enabled {
		return false, ""
	}
	states := make([]string, 0, 3)
	if rootPresent {
		states = append(states, "存在 "+root)
	}
	if active {
		states = append(states, unit+" 正在运行")
	}
	if enabled {
		states = append(states, unit+" 仍被启用")
	}
	return true, strings.Join(states, "，")
}

// ── node update ────────────────────────────────────────────────

type nodeUpdateOptions struct {
	packagePath string
	timeout     int
	skipPause   bool
	help        bool
}

func parseNodeUpdateOptions(args []string) (nodeUpdateOptions, error) {
	options := nodeUpdateOptions{timeout: 60}
	positionals := make([]string, 0, 1)
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "-h" || argument == "--help":
			options.help = true
		case argument == "--skip-pause":
			options.skipPause = true
		case argument == "--timeout":
			if index+1 >= len(args) {
				return options, errors.New("--timeout 缺少参数")
			}
			index++
			value, err := positiveInteger("--timeout", args[index])
			if err != nil {
				return options, err
			}
			options.timeout = value
		case strings.HasPrefix(argument, "--timeout="):
			value, err := positiveInteger("--timeout", strings.TrimPrefix(argument, "--timeout="))
			if err != nil {
				return options, err
			}
			options.timeout = value
		case strings.HasPrefix(argument, "-"):
			return options, fmt.Errorf("未知选项: %s", argument)
		default:
			positionals = append(positionals, argument)
		}
	}
	if options.help {
		return options, nil
	}
	if len(positionals) != 1 {
		return options, errors.New("用法: neubox node update [--timeout N] [--skip-pause] <package.rpm|package.deb>")
	}
	options.packagePath = positionals[0]
	return options, nil
}

// runNodeUpdate 编排一次日常更新：暂停旧 Worker → 安装或重装本地包 →
// 用新程序的维护模式 setup 并做健康检查。
//
// 升级期间会替换 PyInstaller onedir 目录，所以暂停用的 Python 子进程必须先
// 退出：这里所有步骤都是同步的前台子进程，安装动作在 pause 之后才开始。
func (a *app) runNodeUpdate(config string, args []string) int {
	if a.jsonOutput {
		return a.usageError(
			"node update 暂不支持 --json；执行过程是面向人的装机输出",
		)
	}
	nodes := a.nodeConfigOrDefault()
	nodes.workerConfig = config

	options, err := parseNodeUpdateOptions(args)
	if err != nil {
		return a.usageError(err.Error())
	}
	if options.help {
		a.printNodeHelp()
		return 0
	}
	if !a.isRoot() {
		a.printError("permission_required",
			"neubox node update 需要 root：请用 sudo neubox node update <package.rpm|package.deb>")
		return 1
	}

	// 先做完全不改状态的预检：包、架构、包管理器、已安装状态、旧部署与节点
	// 组件。缺少任何一项都在停服之前失败，避免白白停掉 Worker。
	path, err := filepath.Abs(options.packagePath)
	if err != nil {
		return a.usageError("安装包路径无效: " + options.packagePath)
	}
	info, err := os.Stat(path)
	if err != nil || info.IsDir() {
		a.printError("package_missing", "找不到安装包: "+path)
		return 1
	}
	kind, ok := packageKindForPath(path)
	if !ok {
		a.printError("package_invalid", "安装包必须是 .rpm 或 .deb 文件: "+path)
		return 1
	}

	var (
		rpmTool   string
		dnf       string
		dpkgDeb   string
		dpkgQuery string
		aptGet    string
		target    nodePackage
		current   nodePackage
		installed bool
	)
	switch kind {
	case packageRPM:
		dnf, err = a.lookPath("dnf")
		if err != nil {
			a.printError("package_manager_missing", "本机缺少 dnf，无法安装 RPM（尚未停服）")
			return 1
		}
		rpmTool, err = a.nodeRPM()
		if err != nil {
			a.printError("node_component_missing", err.Error()+"（尚未停服）")
			return 1
		}
		target, err = a.packageFile(rpmTool, path)
	case packageDEB:
		dpkgDeb, err = a.nodeDPKGDeb()
		if err != nil {
			a.printError("package_manager_missing", err.Error()+"（尚未停服）")
			return 1
		}
		dpkgQuery, err = a.nodeDPKGQuery()
		if err != nil {
			a.printError("package_manager_missing", err.Error()+"（尚未停服）")
			return 1
		}
		aptGet, err = a.nodeAPTGet()
		if err != nil {
			a.printError("package_manager_missing", err.Error()+"（尚未停服）")
			return 1
		}
		target, err = a.packageDebFile(dpkgDeb, path)
	}
	if err != nil {
		a.printError("package_invalid", err.Error())
		return 1
	}
	if target.name != nodePackageName {
		a.printError("package_invalid", fmt.Sprintf(
			"安装包是 %s，不是 %s；neubox 只安装节点组件包",
			target.name, nodePackageName,
		))
		return 1
	}
	if expected := packageArchitecture(kind); expected != "" && target.arch != "" && target.arch != expected {
		a.printError("package_arch_mismatch", fmt.Sprintf(
			"安装包架构 %s 与本机 %s 不一致", target.arch, expected,
		))
		return 1
	}

	// 包数据库查询必须发生在 pause 之前。对新 DEB 来说 dpkg-query 查不到
	// 只能说明"这个格式没装过"；下面还会用旧 /opt 部署和活服务判定，避免把
	// 旧节点误当成新装而跳过暂停。
	if kind == packageRPM {
		current, installed = a.installedNode(rpmTool)
	} else {
		current, installed = a.installedDebNode(dpkgQuery)
	}

	// 已安装的是历史 RPM 包名 neuboxd 时，**不**替用户做改名升级：旧包的
	// %preun 在最终卸载（改名事务也走这条）下会因为 /etc/docker/daemon.json
	// 仍引用 neu-box-runtime 而拒绝，从而中止整个事务；绕过它只能改 Docker
	// 配置或 --noscripts，两者都不该由一条更新命令偷偷做。停服之前就拒绝，
	// 并指向一次性人工迁移步骤。
	if kind == packageRPM {
		if legacy, legacyInstalled := a.installedLegacyNode(rpmTool); legacyInstalled && !installed {
			a.printError("legacy_package_migration_required", fmt.Sprintf(
				"本机安装的是旧包名 %s（%s），不能直接用 %s 做改名升级：旧包的 %%preun "+
					"在卸载时会拒绝（Docker 仍引用 neu-box-runtime）。请先按 "+
					"docs/deployment.md「从 neuboxd 包名迁移」做一次性人工迁移。"+
					"（尚未停服）",
				legacyNodePackageName, legacy.String(), target.name,
			))
			return 1
		}
	}

	// /opt 旧部署没有 RPM/DEB 包记录。只要它仍有运行/启用单元，或者本机
	// 还没有新包，就不能把这次更新当成"新装"直接安装；必须在停服前明确拒绝。
	if present, detail := a.legacyOptDeployment(nodes); present {
		legacyActive := a.systemdUnitActive(nodes.legacyUnitName())
		legacyEnabled := a.systemdUnitEnabled(nodes.legacyUnitName())
		if !installed || legacyActive || legacyEnabled {
			a.printError("legacy_opt_migration_required", fmt.Sprintf(
				"检测到旧 /opt 部署（%s）。旧部署不能直接用 node update 覆盖："+
					"它没有 %s 包记录，且旧 Worker 可能仍在运行。请先在维护窗口按 "+
					"docs/deployment.md 做一次性迁移（备份配置/数据库、停用旧 unit、"+
					"旧 sandbox.sh cleanup、安装新包、恢复配置后 setup）。（尚未停服）",
				detail, kind.label(),
			))
			return 1
		}
	}

	if problem := requireNodeComponent(nodes.daemon); problem != "" {
		a.printError("node_component_missing", problem+"（尚未停服）")
		return 1
	}

	maintenance, _ := a.nodeMaintenanceState(nodes)
	action := "install"
	if installed && current.name == target.name && current.nvr() == target.nvr() {
		// 同一个包再次安装时，包管理器会当成"无需操作"直接成功返回；只有
		// reinstall 才真的替换文件。
		action = "reinstall"
	}

	printFields(a.out,
		outputField{"package", target.String()},
		outputField{"format", kind.label()},
		outputField{"installed", installedNodeDescription(current, installed)},
		outputField{"action", action},
	)

	// 活服务但包数据库说"未安装"时也必须 pause：这时真正在跑的是旧式手工
	// 安装或测试环境，不能只凭包状态跳过停服。
	live := installed || a.systemdUnitActive(nodeService)
	if live && !options.skipPause {
		if code := a.pauseNodeForUpdate(nodes, maintenance); code != 0 {
			a.printError("node_pause_failed", "暂停旧 Worker 失败，已中止更新")
			return code
		}
	} else if !live {
		printFields(a.out, outputField{"pause", "跳过：本机没有运行中的 " + nodeService})
	} else {
		printFields(a.out, outputField{"pause", "已按 --skip-pause 跳过"})
	}

	if kind == packageRPM {
		if code := a.installNodePackage(dnf, action, path); code != 0 {
			return code
		}
		if code := a.verifyNodePackage(rpmTool, target); code != 0 {
			return code
		}
	} else {
		if code := a.installNodePackageDeb(aptGet, action, path); code != 0 {
			return code
		}
		if code := a.verifyNodePackageDeb(dpkgQuery, target); code != 0 {
			return code
		}
	}

	if problem := requireNodeComponent(nodes.daemon); problem != "" {
		a.printError("node_component_missing", "安装后仍无法使用节点组件："+problem)
		return 1
	}
	setupArgs := []string{"--timeout", strconv.Itoa(options.timeout)}
	argv := buildMaintenanceCommand(nodes, "setup", setupArgs)
	code, err := a.runFn(argv[0], argv, a.nodeChildEnvironment("setup"))
	if err != nil {
		a.printError("node_command_failed", err.Error())
		return 1
	}
	if code != 0 {
		if code == 2 {
			// setup 以 2 表示"已经装好但还没就绪"：Docker 配置需要重启
			// 才能生效，Worker 仍保持暂停。不能当成升级成功报 0。
			a.printError("node_setup_incomplete",
				"新版 setup 已完成迁移和启动，但 Docker 配置需要重启 Docker 才生效，"+
					"Worker 保持暂停；重启 Docker 后执行 neubox node resume")
			return 2
		}
		a.printError("node_setup_failed", fmt.Sprintf(
			"新版 setup 未成功（退出码 %d），Worker 保持暂停；修复后执行 neubox node setup", code,
		))
		return code
	}
	printFields(a.out, outputField{"updated", target.String()})
	return 0
}

func installedNodeDescription(pkg nodePackage, installed bool) string {
	if !installed {
		return "未安装"
	}
	return pkg.String()
}

// pauseNodeForUpdate 先看只读能力探测的结果，只在旧版确实不支持内嵌维护时
// 才用旧私有 neuboxctl。真正的 pause 失败（超时、取消、权限）直接保留退出码，
// 不做 fallback —— 重试只会让一次失败变成两次失败。
func (a *app) pauseNodeForUpdate(nodes nodeConfig, maintenance string) int {
	if maintenance != "legacy" {
		argv := buildMaintenanceCommand(nodes, "pause", nil)
		return a.runNodeMaintenanceCommand(argv, "pause")
	}
	legacy := firstExecutable(nodes.legacyControl)
	if legacy == "" {
		a.printError("node_pause_failed",
			"本机 daemon 不支持内嵌维护模式，也找不到旧版 neuboxctl；"+
				"请先手工停掉 Worker 再重试，或用 --skip-pause")
		return 1
	}
	printFields(a.out, outputField{"pause", "使用旧版兼容入口 " + legacy})
	argv := []string{legacy, "--config", nodes.workerConfig, "pause"}
	return a.runNodeMaintenanceCommand(argv, "pause")
}

func (a *app) installNodePackage(dnf string, action string, path string) int {
	argv := []string{dnf, action, "-y", path}
	printFields(a.out, outputField{"install", "dnf " + action + " " + path})
	code, err := a.runFn(argv[0], argv, a.nodeChildEnvironment("update"))
	if err != nil {
		a.printError("package_install_failed", err.Error())
		return 1
	}
	if code != 0 {
		a.printError("package_install_failed", fmt.Sprintf(
			"dnf %s 退出码 %d；未能确认升级结果", action, code,
		))
		return code
	}
	return 0
}

// verifyNodePackage 用 rpm 数据库确认装上的正是用户指定的包：包管理器可能
// 因为依赖问题"成功返回却什么都没做"，这里以查询结果为准。
func (a *app) verifyNodePackage(rpm string, target nodePackage) int {
	current, installed := a.installedNode(rpm)
	if !installed {
		a.printError("package_verify_failed", "安装后查不到已安装的 "+nodePackageName)
		return 1
	}
	if current.nvr() != target.nvr() || (target.arch != "" && current.arch != target.arch) {
		a.printError("package_verify_failed", fmt.Sprintf(
			"安装后仍是 %s，期望 %s", current.String(), target.String(),
		))
		return 1
	}
	printFields(a.out, outputField{"verified", current.String()})
	return 0
}

func (a *app) installNodePackageDeb(apt string, action string, path string) int {
	argv := []string{apt, "install", "-y"}
	if action == "reinstall" {
		argv = append(argv, "--reinstall")
	}
	// A local .deb may be older than the installed version; the operator chose
	// this exact file, so do not make them retype a version number. apt-get
	// still resolves dependencies through the normal package databases.
	// Keep the site's worker.env on an upgrade: never let a noninteractive
	// dpkg conffile prompt replace it with the package default.
	argv = append(argv,
		"-o", "Dpkg::Options::=--force-confdef",
		"-o", "Dpkg::Options::=--force-confold",
		"--allow-downgrades", path,
	)
	label := "apt-get " + action + " " + path
	printFields(a.out, outputField{"install", label})
	code, err := a.runFn(argv[0], argv, a.nodeChildEnvironment("update"))
	if err != nil {
		a.printError("package_install_failed", err.Error())
		return 1
	}
	if code != 0 {
		a.printError("package_install_failed", fmt.Sprintf(
			"apt-get %s 退出码 %d；未能确认升级结果", action, code,
		))
		return code
	}
	return 0
}

func (a *app) verifyNodePackageDeb(dpkg string, target nodePackage) int {
	current, installed := a.installedDebNode(dpkg)
	if !installed {
		a.printError("package_verify_failed", "安装后查不到已安装的 "+nodePackageName)
		return 1
	}
	if current.nvr() != target.nvr() || (target.arch != "" && current.arch != target.arch) {
		a.printError("package_verify_failed", fmt.Sprintf(
			"安装后仍是 %s，期望 %s", current.String(), target.String(),
		))
		return 1
	}
	printFields(a.out, outputField{"verified", current.String()})
	return 0
}

func packageArchitecture(kind packageKind) string {
	if kind == packageDEB {
		return debArchitecture()
	}
	return rpmArchitecture()
}

func debArchitecture() string {
	switch runtime.GOARCH {
	case "amd64":
		return "amd64"
	case "arm64":
		return "arm64"
	default:
		return ""
	}
}

func rpmArchitecture() string {
	switch runtime.GOARCH {
	case "amd64":
		return "x86_64"
	case "arm64":
		return "aarch64"
	default:
		return ""
	}
}

use std::collections::BTreeMap;

use serde_json::json;

use crate::api;
use crate::dockerargs::{clean_path, path_extension};

use super::App;
use super::options::{non_negative_integer, positive_integer};
use super::output::{OutputField, go_quote, go_sprint_value};

const INSTALLED_NODE_DAEMON: &str = "/usr/libexec/neu-box/neuboxd/neuboxd";
const INSTALLED_WORKER_CONFIG: &str = "/etc/neu-box/worker.env";
const MAINTENANCE_TOKEN: &str = "__node_maintenance__";
const NODE_SERVICE: &str = "neuboxd.service";
const LEGACY_CONTROL_BIN: &str = "/usr/libexec/neu-box/bin/neuboxctl";
const LEGACY_CONTROL_BUNDLE: &str = "/usr/libexec/neu-box/neuboxctl/neuboxctl";
const LEGACY_OPT_ROOT: &str = "/opt/neu-box/current";
const LEGACY_NODE_SERVICE: &str = "neu-box-worker.service";
const NODE_PACKAGE_NAME: &str = "neubox";
const LEGACY_NODE_PACKAGE_NAME: &str = "neuboxd";
const NODE_DEB_QUERY_FORMAT: &str = "${Package}\n${Version}\n${Architecture}";
const NODE_DEB_INSTALLED_QUERY_FORMAT: &str = "${Package}\n${Version}\n${Architecture}\n${Status}";
const NODE_RPM_QUERY_FORMAT: &str = "%{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH}";
const DEFAULT_WORKER_PORT: i64 = 59075;
const NODE_ACTIONS: [&str; 8] = [
    "status", "setup", "pause", "resume", "db", "sandbox", "test", "update",
];

#[derive(Clone, Default)]
pub(crate) struct NodeConfig {
    pub daemon: String,
    pub worker_config: String,
    pub legacy_control: Vec<String>,
    pub legacy_root: String,
    pub legacy_unit: String,
}

impl NodeConfig {
    fn legacy_root_path(&self) -> String {
        if !self.legacy_root.is_empty() {
            self.legacy_root.clone()
        } else {
            LEGACY_OPT_ROOT.to_string()
        }
    }

    fn legacy_unit_name(&self) -> String {
        if !self.legacy_unit.is_empty() {
            self.legacy_unit.clone()
        } else {
            LEGACY_NODE_SERVICE.to_string()
        }
    }
}

#[derive(Clone)]
struct NodeInvocation {
    config: String,
    args: Vec<String>,
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum PackageKind {
    #[default]
    Rpm,
    Deb,
}

impl PackageKind {
    fn label(self) -> &'static str {
        if self == PackageKind::Deb {
            "DEB"
        } else {
            "RPM"
        }
    }
}

#[derive(Clone, Default)]
struct NodePackage {
    name: String,
    version: String,
    release: String,
    arch: String,
    kind: PackageKind,
}

impl NodePackage {
    fn nvr(&self) -> String {
        if self.kind == PackageKind::Deb {
            format!("{}-{}", self.name, self.version)
        } else {
            format!("{}-{}-{}", self.name, self.version, self.release)
        }
    }

    fn display(&self) -> String {
        let mut rendered = self.nvr();
        if !self.arch.is_empty() {
            rendered.push('.');
            rendered.push_str(&self.arch);
        }
        rendered
    }
}

struct NodeUpdateOptions {
    package_path: String,
    timeout: i64,
    skip_pause: bool,
    help: bool,
}

impl<'a> App<'a> {
    fn node_config_or_default(&mut self) -> NodeConfig {
        let mut nodes = NodeConfig {
            daemon: INSTALLED_NODE_DAEMON.to_string(),
            worker_config: INSTALLED_WORKER_CONFIG.to_string(),
            legacy_control: vec![
                LEGACY_CONTROL_BIN.to_string(),
                LEGACY_CONTROL_BUNDLE.to_string(),
            ],
            legacy_root: LEGACY_OPT_ROOT.to_string(),
            legacy_unit: LEGACY_NODE_SERVICE.to_string(),
        };
        if let Some(config) = &self.node {
            nodes = config.clone();
        }
        let env = self.lookup_env("NEU_BOX_CONFIG").trim().to_string();
        if !env.is_empty() {
            nodes.worker_config = env;
        }
        nodes
    }

    pub(crate) fn run_node(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            self.print_node_help();
            return 0;
        }
        let nodes = self.node_config_or_default();
        let invocation = match parse_node_arguments(args, &nodes.worker_config) {
            Ok(invocation) => invocation,
            Err(error) => return self.usage_error(&error),
        };
        if invocation.json {
            self.json_output = true;
        }
        if invocation.args.is_empty() {
            self.print_node_help();
            return 0;
        }
        self.dispatch_node(invocation)
    }

    fn dispatch_node(&mut self, invocation: NodeInvocation) -> i32 {
        let args = invocation.args;
        match args[0].as_str() {
            "help" | "-h" | "--help" => {
                self.print_node_help();
                0
            }
            "status" => self.run_node_status(&invocation.config, &args[1..]),
            "update" => self.run_node_update(&invocation.config, &args[1..]),
            "setup" | "pause" | "resume" | "db" | "sandbox" | "test" => {
                let action = args[0].clone();
                self.run_node_maintenance(&invocation.config, &action, &args[1..])
            }
            _ => self.usage_error(&format!("用法: neubox node <{}>", NODE_ACTIONS.join("|"))),
        }
    }

    fn run_node_status(&mut self, config: &str, args: &[String]) -> i32 {
        if args.len() == 1 && (args[0] == "-h" || args[0] == "--help") {
            self.print_node_help();
            return 0;
        }
        if !args.is_empty() {
            return self.usage_error("用法: neubox node status [--config PATH]");
        }
        let mut nodes = self.node_config_or_default();
        nodes.worker_config = config.to_string();
        let installed = self.installed_node_package(&nodes);
        let (maintenance, maintenance_detail) = self.node_maintenance_state(&nodes);
        let port = self.local_worker_port(&nodes.worker_config);
        let health = self.local_worker_health(port);
        let daemon_state = file_state(&nodes.daemon);
        let config_state = file_state(&nodes.worker_config);
        let service = self.node_service_state();
        if self.json_output {
            let value = json!({
                "mode": "local",
                "daemon": daemon_state,
                "worker_config": config_state,
                "service": service,
                "maintenance": maintenance,
                "maintenance_detail": maintenance_detail,
                "installed": installed,
                "local_worker_port": port,
                "health": health,
            });
            let _ = self.print_json_value(&value);
            return 0;
        }
        self.print_fields(&[
            OutputField::new("mode", "local（只管理本机）"),
            OutputField::new("daemon", &daemon_state),
            OutputField::new("worker-config", &config_state),
            OutputField::new("service", &service),
            OutputField::new("maintenance", &maintenance),
            OutputField::new("installed", &installed),
            OutputField::new("local-worker-port", &port.to_string()),
            OutputField::new("health", &health),
        ]);
        0
    }

    fn local_worker_port(&mut self, config_path: &str) -> i64 {
        if let Ok(raw) = (self.read_file)(config_path) {
            let text = String::from_utf8_lossy(&raw);
            let pattern =
                regex::Regex::new(r#"(?m)^\s*NEU_BOX_PORT\s*=\s*["']?([0-9]+)["']?\s*(?:#.*)?$"#)
                    .expect("valid port regex");
            for capture in pattern.captures_iter(&text) {
                if let Some(raw_port) = capture.get(1)
                    && let Ok(port) = raw_port.as_str().parse::<i64>()
                    && (1..=65535).contains(&port)
                {
                    return port;
                }
            }
        }
        DEFAULT_WORKER_PORT
    }

    fn local_worker_health(&mut self, port: i64) -> String {
        let request = if let Some(client) = &self.node_worker_client {
            client.request("GET", "/healthz", None, None)
        } else {
            let client = api::Client::new(&format!("http://127.0.0.1:{}", port));
            client.request("GET", "/healthz", None, None)
        };
        let (status, raw) = match request {
            Ok(result) => result,
            Err(error) => return format!("unreachable（{}）", error),
        };
        let mut summary = format!("HTTP {}", status);
        let payload: BTreeMap<String, serde_json::Value> = match api::decode_json(&raw) {
            Ok(payload) => payload,
            Err(_) => return summary,
        };
        for marker in ["role", "api_version", "schema_version", "version"] {
            if let Some(value) = payload.get(marker) {
                summary.push_str(&format!(", {} {}", marker, go_sprint_value(value)));
            }
        }
        summary
    }

    fn run_node_maintenance(&mut self, config: &str, action: &str, args: &[String]) -> i32 {
        if self.json_output {
            return self.usage_error(&format!(
                "node {} 暂不支持 --json；用 neubox node status --json 查看本机状态",
                action
            ));
        }
        let mut nodes = self.node_config_or_default();
        nodes.worker_config = config.to_string();
        let problem = require_node_component_for_action(self, &nodes.daemon, action);
        if !problem.is_empty() {
            self.print_error("node_component_missing", &problem);
            return 1;
        }
        let argv = build_maintenance_command(&nodes, action, args);
        self.run_node_maintenance_command(&argv, action)
    }

    fn run_node_maintenance_command(&mut self, argv: &[String], action: &str) -> i32 {
        let environment = self.node_child_environment(action);
        match (self.run_fn)(&argv[0], argv, &environment) {
            Ok(code) => code,
            Err(error) => {
                self.print_error("node_command_failed", &error);
                1
            }
        }
    }

    fn node_child_environment(&mut self, action: &str) -> Vec<String> {
        let mut environment = Vec::new();
        if let Some(environ) = self.environ.as_mut() {
            environment = environ();
        }
        environment.push(format!("NEU_BOX_NODE_ACTION={}", action));
        environment.push(format!("NEU_BOX_USER={}", self.config.username));
        environment
    }

    fn is_root(&mut self) -> bool {
        (self.get_euid)() == 0
    }

    fn node_service_state(&mut self) -> String {
        let systemctl = match (self.look_path)("systemctl") {
            Ok(path) => path,
            Err(_) => return "unknown（缺少 systemctl）".to_string(),
        };
        let args = vec!["is-active".to_string(), NODE_SERVICE.to_string()];
        let state = match (self.output_fn)(&systemctl, &args) {
            Ok(raw) => String::from_utf8_lossy(&raw).trim().to_string(),
            Err(_) => String::new(),
        };
        if state.is_empty() {
            "unknown".to_string()
        } else {
            state
        }
    }

    fn node_maintenance_state(&mut self, nodes: &NodeConfig) -> (String, String) {
        if !require_node_component(&nodes.daemon).is_empty() {
            return ("unavailable".to_string(), "未安装 neubox".to_string());
        }
        let args = vec![
            MAINTENANCE_TOKEN.to_string(),
            "self-check".to_string(),
            "--json".to_string(),
        ];
        let probe_result = if let Some(probe) = self.probe_fn.as_mut() {
            (probe)(&nodes.daemon, &args)
        } else {
            (self.output_fn)(&nodes.daemon, &args)
        };
        if let Ok(raw) = probe_result
            && let Ok(serde_json::Value::Object(payload)) =
                serde_json::from_slice::<serde_json::Value>(&raw)
            && payload.get("maintenance_mode")
                == Some(&serde_json::Value::String("embedded".to_string()))
        {
            return ("embedded".to_string(), "neubox node".to_string());
        }
        if let Some(legacy) = first_executable(&nodes.legacy_control) {
            return ("legacy".to_string(), legacy);
        }
        ("unsupported".to_string(), "请升级 neuboxd".to_string())
    }

    fn installed_node_package(&mut self, nodes: &NodeConfig) -> String {
        let mut entries = Vec::new();
        let rpm_result = self.node_rpm();
        if let Ok(rpm) = &rpm_result {
            if let Ok(package) = self.package_query(
                rpm,
                &[
                    "-q".to_string(),
                    "--queryformat".to_string(),
                    NODE_RPM_QUERY_FORMAT.to_string(),
                    NODE_PACKAGE_NAME.to_string(),
                ],
            ) {
                entries.push(package.display());
            } else if let Some(legacy) = self.installed_legacy_node(rpm) {
                entries.push(format!(
                    "{}（旧包名，需按 docs/deployment.md 一次性迁移到 {}）",
                    legacy.display(),
                    NODE_PACKAGE_NAME
                ));
            }
        }
        let dpkg_result = self.node_dpkg_query();
        if let Ok(dpkg) = &dpkg_result
            && let Some(package) = self.installed_deb_node(dpkg)
        {
            entries.push(package.display());
        }
        if !entries.is_empty() {
            return entries.join("；");
        }
        let (present, detail) = self.legacy_opt_deployment(nodes);
        if present {
            return format!(
                "旧 /opt 部署（{}；需一次性迁移，不能用 node update 直接覆盖）",
                detail
            );
        }
        if rpm_result.is_err() && dpkg_result.is_err() {
            return "unknown（缺少 rpm/dpkg-query 命令）".to_string();
        }
        "未安装".to_string()
    }

    fn node_rpm(&mut self) -> Result<String, String> {
        match (self.look_path)("rpm") {
            Ok(path) => Ok(path),
            Err(_) => Err("本机缺少 rpm 命令，无法校验安装结果".to_string()),
        }
    }

    fn node_dpkg_query(&mut self) -> Result<String, String> {
        match (self.look_path)("dpkg-query") {
            Ok(path) => Ok(path),
            Err(_) => Err("本机缺少 dpkg-query 命令，无法校验 DEB 安装结果".to_string()),
        }
    }

    fn node_dpkg_deb(&mut self) -> Result<String, String> {
        match (self.look_path)("dpkg-deb") {
            Ok(path) => Ok(path),
            Err(_) => Err("本机缺少 dpkg-deb 命令，无法读取 DEB 安装包".to_string()),
        }
    }

    fn node_apt_get(&mut self) -> Result<String, String> {
        match (self.look_path)("apt-get") {
            Ok(path) => Ok(path),
            Err(_) => Err("本机缺少 apt-get 命令，无法安装 DEB".to_string()),
        }
    }

    fn package_query(&mut self, tool: &str, args: &[String]) -> Result<NodePackage, String> {
        let raw = (self.output_fn)(tool, args)?;
        let trimmed = String::from_utf8_lossy(&raw).trim().to_string();
        let fields: Vec<&str> = trimmed.split('\t').collect();
        if fields.len() < 4 {
            return Err(format!("无法解析 rpm 输出: {}", go_quote(&trimmed)));
        }
        Ok(NodePackage {
            name: fields[0].to_string(),
            version: fields[1].to_string(),
            release: fields[2].to_string(),
            arch: fields[3].to_string(),
            kind: PackageKind::Rpm,
        })
    }

    fn package_deb_query(&mut self, tool: &str, args: &[String]) -> Result<NodePackage, String> {
        let raw = (self.output_fn)(tool, args)?;
        let trimmed = String::from_utf8_lossy(&raw).trim().to_string();
        let fields: Vec<&str> = trimmed.split('\n').collect();
        if fields.len() < 3 {
            return Err(format!("无法解析 dpkg 输出: {}", go_quote(&trimmed)));
        }
        Ok(NodePackage {
            name: fields[0].trim().to_string(),
            version: fields[1].trim().to_string(),
            arch: fields[2].trim().to_string(),
            release: String::new(),
            kind: PackageKind::Deb,
        })
    }

    fn package_deb_installed_query(
        &mut self,
        tool: &str,
        args: &[String],
    ) -> Result<NodePackage, String> {
        let raw = (self.output_fn)(tool, args)?;
        let trimmed = String::from_utf8_lossy(&raw).trim().to_string();
        let fields: Vec<&str> = trimmed.split('\n').collect();
        if fields.len() < 4 {
            return Err(format!("无法解析 dpkg-query 输出: {}", go_quote(&trimmed)));
        }
        let status = fields[3].trim();
        if status != "install ok installed" {
            return Err(format!("包未完成配置（{}）", status));
        }
        Ok(NodePackage {
            name: fields[0].trim().to_string(),
            version: fields[1].trim().to_string(),
            arch: fields[2].trim().to_string(),
            release: String::new(),
            kind: PackageKind::Deb,
        })
    }

    fn installed_node(&mut self, rpm: &str) -> Option<NodePackage> {
        self.package_query(
            rpm,
            &[
                "-q".to_string(),
                "--queryformat".to_string(),
                NODE_RPM_QUERY_FORMAT.to_string(),
                NODE_PACKAGE_NAME.to_string(),
            ],
        )
        .ok()
    }

    fn installed_deb_node(&mut self, dpkg: &str) -> Option<NodePackage> {
        self.package_deb_installed_query(
            dpkg,
            &[
                "-W".to_string(),
                format!("-f={}", NODE_DEB_INSTALLED_QUERY_FORMAT),
                NODE_PACKAGE_NAME.to_string(),
            ],
        )
        .ok()
    }

    fn installed_legacy_node(&mut self, rpm: &str) -> Option<NodePackage> {
        self.package_query(
            rpm,
            &[
                "-q".to_string(),
                "--queryformat".to_string(),
                NODE_RPM_QUERY_FORMAT.to_string(),
                LEGACY_NODE_PACKAGE_NAME.to_string(),
            ],
        )
        .ok()
    }

    fn package_file(&mut self, rpm: &str, path: &str) -> Result<NodePackage, String> {
        self.package_query(
            rpm,
            &[
                "-qp".to_string(),
                "--queryformat".to_string(),
                NODE_RPM_QUERY_FORMAT.to_string(),
                path.to_string(),
            ],
        )
        .map_err(|error| format!("无法读取安装包信息（不是有效的 RPM？）: {}", error))
    }

    fn package_deb_file(&mut self, dpkg: &str, path: &str) -> Result<NodePackage, String> {
        self.package_deb_query(
            dpkg,
            &[
                "--show".to_string(),
                format!("--showformat={}", NODE_DEB_QUERY_FORMAT),
                path.to_string(),
            ],
        )
        .map_err(|error| format!("无法读取安装包信息（不是有效的 DEB？）: {}", error))
    }

    fn systemd_unit_active(&mut self, unit: &str) -> bool {
        let systemctl = match (self.look_path)("systemctl") {
            Ok(path) => path,
            Err(_) => return false,
        };
        let args = vec!["is-active".to_string(), unit.to_string()];
        match (self.output_fn)(&systemctl, &args) {
            Ok(raw) => matches!(
                String::from_utf8_lossy(&raw).trim(),
                "active" | "activating" | "reloading"
            ),
            Err(_) => false,
        }
    }

    fn systemd_unit_enabled(&mut self, unit: &str) -> bool {
        let systemctl = match (self.look_path)("systemctl") {
            Ok(path) => path,
            Err(_) => return false,
        };
        let args = vec!["is-enabled".to_string(), unit.to_string()];
        match (self.output_fn)(&systemctl, &args) {
            Ok(raw) => String::from_utf8_lossy(&raw).trim() == "enabled",
            Err(_) => false,
        }
    }

    fn legacy_opt_deployment(&mut self, nodes: &NodeConfig) -> (bool, String) {
        let root = nodes.legacy_root_path();
        let root_present = std::fs::symlink_metadata(&root).is_ok();
        let unit = nodes.legacy_unit_name();
        let active = self.systemd_unit_active(&unit);
        let enabled = self.systemd_unit_enabled(&unit);
        if !root_present && !active && !enabled {
            return (false, String::new());
        }
        let mut states = Vec::new();
        if root_present {
            states.push(format!("存在 {}", root));
        }
        if active {
            states.push(format!("{} 正在运行", unit));
        }
        if enabled {
            states.push(format!("{} 仍被启用", unit));
        }
        (true, states.join("，"))
    }

    fn run_node_update(&mut self, config: &str, args: &[String]) -> i32 {
        if self.json_output {
            return self.usage_error("node update 暂不支持 --json；执行过程是面向人的装机输出");
        }
        let mut nodes = self.node_config_or_default();
        nodes.worker_config = config.to_string();
        let options = match parse_node_update_options(args) {
            Ok(options) => options,
            Err(error) => return self.usage_error(&error),
        };
        if options.help {
            self.print_node_help();
            return 0;
        }
        if !self.is_root() {
            self.print_error(
                "permission_required",
                "neubox node update 需要 root：请用 sudo neubox node update <package.rpm|package.deb>",
            );
            return 1;
        }
        let path = match absolute_path(&options.package_path) {
            Ok(path) => path,
            Err(_) => {
                return self.usage_error(&format!("安装包路径无效: {}", options.package_path));
            }
        };
        let info = std::fs::metadata(&path);
        if info.is_err() || info.as_ref().map(|item| item.is_dir()).unwrap_or(false) {
            self.print_error("package_missing", &format!("找不到安装包: {}", path));
            return 1;
        }
        let kind = match package_kind_for_path(&path) {
            Some(kind) => kind,
            None => {
                self.print_error(
                    "package_invalid",
                    &format!("安装包必须是 .rpm 或 .deb 文件: {}", path),
                );
                return 1;
            }
        };

        let mut rpm_tool = String::new();
        let mut dnf = String::new();
        let mut dpkg_query = String::new();
        let mut apt_get = String::new();
        let target_result: Result<NodePackage, String>;
        match kind {
            PackageKind::Rpm => {
                dnf = match (self.look_path)("dnf") {
                    Ok(path) => path,
                    Err(_) => {
                        self.print_error(
                            "package_manager_missing",
                            "本机缺少 dnf，无法安装 RPM（尚未停服）",
                        );
                        return 1;
                    }
                };
                rpm_tool = match self.node_rpm() {
                    Ok(path) => path,
                    Err(error) => {
                        self.print_error(
                            "node_component_missing",
                            &format!("{}（尚未停服）", error),
                        );
                        return 1;
                    }
                };
                target_result = self.package_file(&rpm_tool, &path);
            }
            PackageKind::Deb => {
                let dpkg_deb = match self.node_dpkg_deb() {
                    Ok(path) => path,
                    Err(error) => {
                        self.print_error(
                            "package_manager_missing",
                            &format!("{}（尚未停服）", error),
                        );
                        return 1;
                    }
                };
                dpkg_query = match self.node_dpkg_query() {
                    Ok(path) => path,
                    Err(error) => {
                        self.print_error(
                            "package_manager_missing",
                            &format!("{}（尚未停服）", error),
                        );
                        return 1;
                    }
                };
                apt_get = match self.node_apt_get() {
                    Ok(path) => path,
                    Err(error) => {
                        self.print_error(
                            "package_manager_missing",
                            &format!("{}（尚未停服）", error),
                        );
                        return 1;
                    }
                };
                target_result = self.package_deb_file(&dpkg_deb, &path);
            }
        }
        let target = match target_result {
            Ok(target) => target,
            Err(error) => {
                self.print_error("package_invalid", &error);
                return 1;
            }
        };
        if target.name != NODE_PACKAGE_NAME {
            self.print_error(
                "package_invalid",
                &format!(
                    "安装包是 {}，不是 {}；neubox 只安装节点组件包",
                    target.name, NODE_PACKAGE_NAME
                ),
            );
            return 1;
        }
        let expected = package_architecture(kind);
        if !expected.is_empty() && !target.arch.is_empty() && target.arch != expected {
            self.print_error(
                "package_arch_mismatch",
                &format!("安装包架构 {} 与本机 {} 不一致", target.arch, expected),
            );
            return 1;
        }

        let current: Option<NodePackage>;

        let installed: bool = match kind {
            PackageKind::Rpm => {
                current = self.installed_node(&rpm_tool);
                current.is_some()
            }
            PackageKind::Deb => {
                current = self.installed_deb_node(&dpkg_query);
                current.is_some()
            }
        };

        if kind == PackageKind::Rpm
            && let Some(legacy) = self.installed_legacy_node(&rpm_tool)
            && !installed
        {
            self.print_error(
                        "legacy_package_migration_required",
                        &format!(
                            "本机安装的是旧包名 {}（{}），不能直接用 {} 做改名升级：旧包的 %preun 在卸载时会拒绝（Docker 仍引用 neu-box-runtime）。请先按 docs/deployment.md「从 neuboxd 包名迁移」做一次性人工迁移。（尚未停服）",
                            LEGACY_NODE_PACKAGE_NAME,
                            legacy.display(),
                            target.name
                        ),
                    );
            return 1;
        }

        let (present, detail) = self.legacy_opt_deployment(&nodes);
        if present {
            let legacy_active = self.systemd_unit_active(&nodes.legacy_unit_name());
            let legacy_enabled = self.systemd_unit_enabled(&nodes.legacy_unit_name());
            if !installed || legacy_active || legacy_enabled {
                self.print_error(
                    "legacy_opt_migration_required",
                    &format!(
                        "检测到旧 /opt 部署（{}）。旧部署不能直接用 node update 覆盖：它没有 {} 包记录，且旧 Worker 可能仍在运行。请先在维护窗口按 docs/deployment.md 做一次性迁移（备份配置/数据库、停用旧 unit、旧 sandbox.sh cleanup、安装新包、恢复配置后 setup）。（尚未停服）",
                        detail,
                        kind.label()
                    ),
                );
                return 1;
            }
        }

        if let Some(problem) = require_component_problem(&nodes.daemon) {
            self.print_error(
                "node_component_missing",
                &format!("{}（尚未停服）", problem),
            );
            return 1;
        }

        let (maintenance, _) = self.node_maintenance_state(&nodes);
        let action = if installed
            && current
                .as_ref()
                .map(|item| item.name == target.name && item.nvr() == target.nvr())
                .unwrap_or(false)
        {
            "reinstall"
        } else {
            "install"
        };
        let installed_description = if installed {
            current
                .as_ref()
                .map(NodePackage::display)
                .unwrap_or_default()
        } else {
            "未安装".to_string()
        };
        self.print_fields(&[
            OutputField::new("package", &target.display()),
            OutputField::new("format", kind.label()),
            OutputField::new("installed", &installed_description),
            OutputField::new("action", action),
        ]);

        let live = installed || self.systemd_unit_active(NODE_SERVICE);
        if live && !options.skip_pause {
            let code = self.pause_node_for_update(&nodes, &maintenance);
            if code != 0 {
                self.print_error("node_pause_failed", "暂停旧 Worker 失败，已中止更新");
                return code;
            }
        } else if !live {
            self.print_fields(&[OutputField::new(
                "pause",
                &format!("跳过：本机没有运行中的 {}", NODE_SERVICE),
            )]);
        } else {
            self.print_fields(&[OutputField::new("pause", "已按 --skip-pause 跳过")]);
        }

        match kind {
            PackageKind::Rpm => {
                let code = self.install_node_package(&dnf, action, &path);
                if code != 0 {
                    return code;
                }
                let code = self.verify_node_package(&rpm_tool, &target);
                if code != 0 {
                    return code;
                }
            }
            PackageKind::Deb => {
                let code = self.install_node_package_deb(&apt_get, action, &path);
                if code != 0 {
                    return code;
                }
                let code = self.verify_node_package_deb(&dpkg_query, &target);
                if code != 0 {
                    return code;
                }
            }
        }

        if let Some(problem) = require_component_problem(&nodes.daemon) {
            self.print_error(
                "node_component_missing",
                &format!("安装后仍无法使用节点组件：{}", problem),
            );
            return 1;
        }
        let setup_args = vec!["--timeout".to_string(), options.timeout.to_string()];
        let argv = build_maintenance_command(&nodes, "setup", &setup_args);
        let environment = self.node_child_environment("setup");
        let code = match (self.run_fn)(&argv[0], &argv, &environment) {
            Ok(code) => code,
            Err(error) => {
                self.print_error("node_command_failed", &error);
                return 1;
            }
        };
        if code != 0 {
            if code == 2 {
                self.print_error(
                    "node_setup_incomplete",
                    "新版 setup 已完成迁移和启动，但 Docker 配置需要重启 Docker 才生效，Worker 保持暂停；重启 Docker 后执行 neubox node resume",
                );
                return 2;
            }
            self.print_error(
                "node_setup_failed",
                &format!(
                    "新版 setup 未成功（退出码 {}），Worker 保持暂停；修复后执行 neubox node setup",
                    code
                ),
            );
            return code;
        }
        self.print_fields(&[OutputField::new("updated", &target.display())]);
        0
    }

    fn pause_node_for_update(&mut self, nodes: &NodeConfig, maintenance: &str) -> i32 {
        if maintenance != "legacy" {
            let argv = build_maintenance_command(nodes, "pause", &[]);
            return self.run_node_maintenance_command(&argv, "pause");
        }
        let legacy = first_executable(&nodes.legacy_control);
        let legacy = match legacy {
            Some(path) => path,
            None => {
                self.print_error(
                    "node_pause_failed",
                    "本机 daemon 不支持内嵌维护模式，也找不到旧版 neuboxctl；请先手工停掉 Worker 再重试，或用 --skip-pause",
                );
                return 1;
            }
        };
        self.print_fields(&[OutputField::new(
            "pause",
            &format!("使用旧版兼容入口 {}", legacy),
        )]);
        let argv = vec![
            legacy,
            "--config".to_string(),
            nodes.worker_config.clone(),
            "pause".to_string(),
        ];
        self.run_node_maintenance_command(&argv, "pause")
    }

    fn install_node_package(&mut self, dnf: &str, action: &str, path: &str) -> i32 {
        let argv = vec![
            dnf.to_string(),
            action.to_string(),
            "-y".to_string(),
            path.to_string(),
        ];
        self.print_fields(&[OutputField::new(
            "install",
            &format!("dnf {} {}", action, path),
        )]);
        let environment = self.node_child_environment("update");
        let code = match (self.run_fn)(&argv[0], &argv, &environment) {
            Ok(code) => code,
            Err(error) => {
                self.print_error("package_install_failed", &error);
                return 1;
            }
        };
        if code != 0 {
            self.print_error(
                "package_install_failed",
                &format!("dnf {} 退出码 {}；未能确认升级结果", action, code),
            );
            return code;
        }
        0
    }

    fn verify_node_package(&mut self, rpm: &str, target: &NodePackage) -> i32 {
        let current = self.installed_node(rpm);
        let current = match current {
            Some(current) => current,
            None => {
                self.print_error(
                    "package_verify_failed",
                    &format!("安装后查不到已安装的 {}", NODE_PACKAGE_NAME),
                );
                return 1;
            }
        };
        if current.nvr() != target.nvr() || (!target.arch.is_empty() && current.arch != target.arch)
        {
            self.print_error(
                "package_verify_failed",
                &format!(
                    "安装后仍是 {}，期望 {}",
                    current.display(),
                    target.display()
                ),
            );
            return 1;
        }
        self.print_fields(&[OutputField::new("verified", &current.display())]);
        0
    }

    fn install_node_package_deb(&mut self, apt: &str, action: &str, path: &str) -> i32 {
        let mut argv = vec![apt.to_string(), "install".to_string(), "-y".to_string()];
        if action == "reinstall" {
            argv.push("--reinstall".to_string());
        }
        argv.extend([
            "-o".to_string(),
            "Dpkg::Options::=--force-confdef".to_string(),
            "-o".to_string(),
            "Dpkg::Options::=--force-confold".to_string(),
            "--allow-downgrades".to_string(),
            path.to_string(),
        ]);
        let label = format!("apt-get {} {}", action, path);
        self.print_fields(&[OutputField::new("install", &label)]);
        let environment = self.node_child_environment("update");
        let code = match (self.run_fn)(&argv[0], &argv, &environment) {
            Ok(code) => code,
            Err(error) => {
                self.print_error("package_install_failed", &error);
                return 1;
            }
        };
        if code != 0 {
            self.print_error(
                "package_install_failed",
                &format!("apt-get {} 退出码 {}；未能确认升级结果", action, code),
            );
            return code;
        }
        0
    }

    fn verify_node_package_deb(&mut self, dpkg: &str, target: &NodePackage) -> i32 {
        let current = self.installed_deb_node(dpkg);
        let current = match current {
            Some(current) => current,
            None => {
                self.print_error(
                    "package_verify_failed",
                    &format!("安装后查不到已安装的 {}", NODE_PACKAGE_NAME),
                );
                return 1;
            }
        };
        if current.nvr() != target.nvr() || (!target.arch.is_empty() && current.arch != target.arch)
        {
            self.print_error(
                "package_verify_failed",
                &format!(
                    "安装后仍是 {}，期望 {}",
                    current.display(),
                    target.display()
                ),
            );
            return 1;
        }
        self.print_fields(&[OutputField::new("verified", &current.display())]);
        0
    }
}

fn parse_node_arguments(args: &[String], fallback_config: &str) -> Result<NodeInvocation, String> {
    let mut invocation = NodeInvocation {
        config: fallback_config.to_string(),
        args: Vec::new(),
        json: false,
    };
    let mut index = 0usize;
    while index < args.len() {
        let argument = args[index].clone();
        if argument == "--config" {
            if index + 1 >= args.len() {
                return Err("--config 缺少参数".to_string());
            }
            let value = args[index + 1].clone();
            if value.trim().is_empty() || value.starts_with('-') {
                return Err("--config 缺少参数".to_string());
            }
            index += 1;
            invocation.config = value;
        } else if let Some(value) = argument.strip_prefix("--config=") {
            if value.trim().is_empty() || value.starts_with('-') {
                return Err("--config 缺少参数".to_string());
            }
            invocation.config = value.to_string();
        } else if argument == "--json" {
            invocation.json = true;
        } else if argument.starts_with("--config") || argument.starts_with("--json") {
            return Err(format!("未知选项: {}", argument));
        } else {
            invocation.args.push(argument);
        }
        index += 1;
    }
    Ok(invocation)
}

fn build_maintenance_command(nodes: &NodeConfig, action: &str, args: &[String]) -> Vec<String> {
    let mut argv = vec![nodes.daemon.clone()];
    if !nodes.worker_config.is_empty() {
        argv.push("--config".to_string());
        argv.push(nodes.worker_config.clone());
    }
    argv.push(MAINTENANCE_TOKEN.to_string());
    argv.push(action.to_string());
    argv.extend(args.iter().cloned());
    argv
}

fn require_component_problem(path: &str) -> Option<String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return Some(format!(
                "本机没有安装节点组件：找不到 {}。请先用 dpkg/apt 或 dnf 安装与当前架构匹配的 neubox 包",
                path
            ));
        }
    };
    use std::os::unix::fs::PermissionsExt;
    if metadata.is_dir() || metadata.permissions().mode() & 0o111 == 0 {
        return Some(format!("节点组件不可执行：{}", path));
    }
    None
}

fn require_node_component(path: &str) -> String {
    require_component_problem(path).unwrap_or_default()
}

fn require_node_component_for_action(app: &mut App, daemon: &str, action: &str) -> String {
    if let Some(problem) = require_component_problem(daemon) {
        return problem;
    }
    let write_actions = ["setup", "pause", "resume", "db", "sandbox", "test"];
    if write_actions.contains(&action) && !app.is_root() {
        return format!(
            "neubox node {} 需要 root：请用 sudo neubox node {} 运行（客户端不会自动提权）",
            action, action
        );
    }
    String::new()
}

fn file_state(path: &str) -> String {
    match std::fs::metadata(path) {
        Err(_) => format!("{}（缺失）", path),
        Ok(metadata) if metadata.is_dir() => format!("{}（目录）", path),
        Ok(_) => path.to_string(),
    }
}

fn first_executable(candidates: &[String]) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    for candidate in candidates {
        if let Ok(metadata) = std::fs::metadata(candidate)
            && !metadata.is_dir()
            && metadata.permissions().mode() & 0o111 != 0
        {
            return Some(candidate.clone());
        }
    }
    None
}

fn package_kind_for_path(path: &str) -> Option<PackageKind> {
    let extension = path_extension(path)?.to_lowercase();
    match extension.as_str() {
        ".rpm" => Some(PackageKind::Rpm),
        ".deb" => Some(PackageKind::Deb),
        _ => None,
    }
}

fn package_architecture(kind: PackageKind) -> String {
    if kind == PackageKind::Deb {
        match std::env::consts::ARCH {
            "x86_64" => "amd64".to_string(),
            "aarch64" => "arm64".to_string(),
            _ => String::new(),
        }
    } else {
        match std::env::consts::ARCH {
            "x86_64" => "x86_64".to_string(),
            "aarch64" => "aarch64".to_string(),
            _ => String::new(),
        }
    }
}

fn parse_node_update_options(args: &[String]) -> Result<NodeUpdateOptions, String> {
    let mut options = NodeUpdateOptions {
        package_path: String::new(),
        timeout: 60,
        skip_pause: false,
        help: false,
    };
    let mut positionals = Vec::new();
    let mut index = 0usize;
    while index < args.len() {
        let argument = args[index].clone();
        if argument == "-h" || argument == "--help" {
            options.help = true;
        } else if argument == "--skip-pause" {
            options.skip_pause = true;
        } else if argument == "--timeout" {
            if index + 1 >= args.len() {
                return Err("--timeout 缺少参数".to_string());
            }
            index += 1;
            options.timeout = positive_integer("--timeout", &args[index])?;
        } else if let Some(value) = argument.strip_prefix("--timeout=") {
            options.timeout = positive_integer("--timeout", value)?;
        } else if argument.starts_with('-') {
            return Err(format!("未知选项: {}", argument));
        } else {
            positionals.push(argument);
        }
        index += 1;
    }
    if options.help {
        return Ok(options);
    }
    if positionals.len() != 1 {
        return Err(
            "用法: neubox node update [--timeout N] [--skip-pause] <package.rpm|package.deb>"
                .to_string(),
        );
    }
    options.package_path = positionals.remove(0);
    Ok(options)
}

fn absolute_path(path: &str) -> Result<String, String> {
    if path.starts_with('/') {
        return Ok(clean_path(path));
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    Ok(clean_path(&format!("{}/{}", cwd.to_string_lossy(), path)))
}

#[allow(dead_code)]
fn _keep_non_negative() -> Result<i64, String> {
    non_negative_integer("x", "0")
}

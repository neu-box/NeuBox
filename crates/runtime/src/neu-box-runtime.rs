use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use serde_json::{Map, Value};

use neubox_runtime::config::{self, Config};
use neubox_runtime::driver;
use neubox_runtime::ocispec;
use neubox_runtime::output::OutputSink;

const ANNOTATION_KEY: &str = "sandbox_cgroup";
const HOOK_TIMEOUT_SECONDS: i64 = 10;
const CONFIG_FILE_NAME: &str = "config.json";

const HOOK_PHASES: [&str; 6] = [
    "prestart",
    "createRuntime",
    "createContainer",
    "startContainer",
    "poststart",
    "poststop",
];

const INJECTABLE_SUBCOMMANDS: [&str; 2] = ["create", "run"];

const RUNC_COMMANDS: [&str; 17] = [
    "checkpoint",
    "create",
    "delete",
    "events",
    "exec",
    "features",
    "kill",
    "list",
    "pause",
    "ps",
    "restore",
    "resume",
    "run",
    "spec",
    "start",
    "state",
    "update",
];

fn logf(sink: &OutputSink, message: &str) {
    let mut writer = sink.clone();
    let _ = writeln!(writer, "neu-box-runtime: {}", message);
}

fn parse_top_object(path: &str, raw: &[u8], prefix: &str) -> Result<Map<String, Value>, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("{} {}：{}", prefix, path, error))?;
    match value {
        Value::Null => Ok(Map::new()),
        Value::Object(fields) => Ok(fields),
        _ => Err(format!("{} {}：顶层不是 JSON 对象", prefix, path)),
    }
}

fn parse_annotations(path: &str, raw: &Value) -> Result<BTreeMap<String, String>, String> {
    let mut annotations = BTreeMap::new();
    if matches!(raw, Value::Null) {
        return Ok(annotations);
    }
    let Value::Object(fields) = raw else {
        return Err(format!(
            "{} 的 annotations 不是字符串映射（不是对象）",
            path
        ));
    };
    for (key, value) in fields {
        match value {
            Value::String(text) => {
                annotations.insert(key.clone(), text.clone());
            }
            Value::Null => {
                annotations.insert(key.clone(), String::new());
            }
            _ => {
                return Err(format!(
                    "{} 的 annotations 不是字符串映射（值类型不对）",
                    path
                ));
            }
        }
    }
    Ok(annotations)
}

fn scan_bundle(config_path: &str) -> Result<String, String> {
    let raw =
        fs::read(config_path).map_err(|error| format!("读 {} 失败（{}）", config_path, error))?;
    let top = parse_top_object(config_path, &raw, "")
        .map_err(|_| format!("{} 不是合法 JSON", config_path))?;
    let Some(raw_annotations) = top.get("annotations") else {
        return Ok(String::new());
    };
    let annotations = parse_annotations(config_path, raw_annotations)
        .map_err(|_| format!("{} 的 annotations 不是字符串映射", config_path))?;
    Ok(annotations.get(ANNOTATION_KEY).cloned().unwrap_or_default())
}

fn entry_record_path(record: &Value) -> Option<String> {
    match record {
        Value::Null => Some(String::new()),
        Value::Object(fields) => match fields.get("path") {
            None | Some(Value::Null) => Some(String::new()),
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => None,
        },
        _ => None,
    }
}

fn inject_hook(config_path: &str, phase: &str, hook_path: &str) -> Result<bool, String> {
    let raw = fs::read(config_path).map_err(|error| format!("读 {}：{}", config_path, error))?;
    let mut top = parse_top_object(config_path, &raw, "解析")?;
    let annotations = match top.get("annotations") {
        Some(raw_annotations) => parse_annotations(config_path, raw_annotations)
            .map_err(|error| format!("解析 {} 的 annotations：{}", config_path, error))?,
        None => BTreeMap::new(),
    };
    if annotations
        .get(ANNOTATION_KEY)
        .cloned()
        .unwrap_or_default()
        .is_empty()
    {
        return Ok(false);
    }
    let mut hooks = match top.get("hooks") {
        None => Map::new(),
        Some(Value::Null) => {
            return Err(format!(
                "解析 {} 的 hooks：hooks 是 null，期望一个 JSON 对象",
                config_path
            ));
        }
        Some(Value::Object(fields)) => fields.clone(),
        Some(_) => {
            return Err(format!("解析 {} 的 hooks：不是 JSON 对象", config_path));
        }
    };
    let mut phase_hooks: Vec<Value> = match hooks.get(phase) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => entries.clone(),
        Some(_) => {
            return Err(format!("解析 {} 的 hooks.{}：不是数组", config_path, phase));
        }
    };
    for item in &phase_hooks {
        if entry_record_path(item).as_deref() == Some(hook_path) {
            return Ok(false);
        }
    }
    let record = ocispec::hook_record(
        hook_path,
        &[ocispec::base_name(hook_path)],
        HOOK_TIMEOUT_SECONDS,
    )
    .map_err(|error| format!("序列化 hook 记录：{}", error))?;
    phase_hooks.push(record);
    hooks.insert(phase.to_string(), Value::Array(phase_hooks));
    top.insert("hooks".to_string(), Value::Object(hooks));
    let mut out = serde_json::to_string_pretty(&Value::Object(top))
        .map_err(|error| format!("序列化 {}：{}", config_path, error))?;
    out.push('\n');
    ocispec::write_atomic(config_path, out.as_bytes())
        .map_err(|error| format!("写 {}：{}", config_path, error))?;
    Ok(true)
}

fn hook_phases_of(config_path: &str, hook_path: &str) -> Result<Vec<String>, String> {
    let raw = fs::read(config_path).map_err(|error| format!("读 {}：{}", config_path, error))?;
    let top = parse_top_object(config_path, &raw, "解析")?;
    let Some(raw_hooks) = top.get("hooks") else {
        return Ok(Vec::new());
    };
    let hooks = match raw_hooks {
        Value::Null => Map::new(),
        Value::Object(fields) => fields.clone(),
        _ => {
            return Err(format!("解析 {} 的 hooks：不是 JSON 对象", config_path));
        }
    };
    let mut found = Vec::new();
    for phase in HOOK_PHASES {
        let Some(raw_phase) = hooks.get(phase) else {
            continue;
        };
        let entries = match raw_phase {
            Value::Null => Vec::new(),
            Value::Array(entries) => entries.clone(),
            _ => {
                return Err(format!("解析 {} 的 hooks.{}：不是数组", config_path, phase));
            }
        };
        for entry in entries {
            if entry_record_path(&entry).as_deref() == Some(hook_path) {
                found.push(phase.to_string());
                break;
            }
        }
    }
    Ok(found)
}

fn verify_registration_hook(
    config_path: &str,
    hook_path: &str,
    stderr: &OutputSink,
) -> Result<(), String> {
    let phases = hook_phases_of(config_path, hook_path)?;
    if phases.is_empty() {
        return Err(format!(
            "登记 hook {} 不在 {} 的任何 OCI hook 阶段里（驱动处理程序把它弄丢了），拒绝启动",
            hook_path, config_path
        ));
    }
    if phases.len() > 1 {
        return Err(format!(
            "登记 hook {} 出现在多个阶段 {}，拒绝启动以免登记两次",
            hook_path,
            neubox_runtime::go_slice(&phases)
        ));
    }
    let phase = &phases[0];
    if phase != "prestart" && phase != "createRuntime" && phase != "createContainer" {
        return Err(format!(
            "登记 hook {} 落在 {} 阶段：它必须在容器 ENTRYPOINT 之前跑（prestart/createRuntime/createContainer），拒绝启动",
            hook_path, phase
        ));
    }
    logf(
        stderr,
        &format!("登记 hook {} 落在 {} 阶段", hook_path, phase),
    );
    Ok(())
}

fn subcommand(args: &[String]) -> String {
    for arg in args {
        if RUNC_COMMANDS.contains(&arg.as_str()) {
            return arg.clone();
        }
    }
    String::new()
}

fn bundle_flag(args: &[String]) -> Option<String> {
    for (index, arg) in args.iter().enumerate() {
        if arg == "--bundle" || arg == "-b" {
            if index + 1 < args.len() {
                return Some(args[index + 1].clone());
            }
            return None;
        }
        if let Some(value) = arg.strip_prefix("--bundle=") {
            return Some(value.to_string());
        }
    }
    None
}

fn exec_process_file(args: &[String]) -> String {
    for (index, arg) in args.iter().enumerate() {
        if arg == "--process" {
            if index + 1 < args.len() {
                return args[index + 1].clone();
            }
            return String::new();
        }
        if let Some(value) = arg.strip_prefix("--process=") {
            return value.to_string();
        }
    }
    String::new()
}

fn call_handler(
    cfg: &Config,
    spec: &driver::Spec,
    stderr: &OutputSink,
) -> Result<driver::Decision, String> {
    if !driver::enabled(&cfg.driver_handler) {
        return Ok(driver::Decision {
            skipped: true,
            changed: false,
        });
    }
    let timeout = cfg.driver_timeout_duration()?;
    let executor = driver::Executor {
        path: cfg.driver_handler.clone(),
        timeout,
        stderr: Some(stderr.clone()),
    };
    executor.call(spec)
}

fn prepare(args: &[String], cfg: &Config, stderr: &OutputSink) -> Result<Vec<String>, String> {
    let sub = subcommand(args);
    if sub == "exec" {
        let process_path = exec_process_file(args);
        if process_path.is_empty() {
            logf(stderr, "容器进程缺少 --process 参数，无法检查执行权限");
        }
        let decision = call_handler(
            cfg,
            &driver::Spec {
                subcommand: sub,
                process: process_path,
                bundle: String::new(),
                hook: cfg.hook_path.clone(),
                hook_phase: cfg.hook_phase.clone(),
            },
            stderr,
        )?;
        if decision.changed {
            logf(stderr, "驱动处理程序调整了容器进程的 OCI 上下文");
        }
        return Ok(args.to_vec());
    }
    if !INJECTABLE_SUBCOMMANDS.contains(&sub.as_str()) {
        return Ok(args.to_vec());
    }
    let Some(bundle) = bundle_flag(args).filter(|value| !value.is_empty()) else {
        logf(
            stderr,
            &format!("{} 缺少 --bundle 参数，无法检查容器设备授权", sub),
        );
        return Ok(args.to_vec());
    };
    let config_path = Path::new(&bundle)
        .join(CONFIG_FILE_NAME)
        .to_string_lossy()
        .into_owned();
    let mut annotation = String::new();
    let mut scan_failed = false;
    match scan_bundle(&config_path) {
        Ok(value) => annotation = value,
        Err(error) => {
            scan_failed = true;
            logf(stderr, &format!("无法检查容器配置：{}", error));
        }
    }
    if !scan_failed && !annotation.is_empty() {
        if !HOOK_PHASES.contains(&cfg.hook_phase.as_str()) {
            return Err(format!(
                "NEU_BOX_HOOK_PHASE={:?} 不是 OCI 的 hook 阶段（可选：prestart/createRuntime/createContainer/startContainer/poststart/poststop）",
                cfg.hook_phase
            ));
        }
        inject_hook(&config_path, &cfg.hook_phase, &cfg.hook_path)?;
    }
    let decision = call_handler(
        cfg,
        &driver::Spec {
            subcommand: sub,
            bundle,
            process: String::new(),
            hook: cfg.hook_path.clone(),
            hook_phase: cfg.hook_phase.clone(),
        },
        stderr,
    )?;
    if decision.changed {
        logf(stderr, "驱动处理程序调整了容器的 OCI 上下文");
    }
    if !annotation.is_empty() && !scan_failed {
        verify_registration_hook(&config_path, &cfg.hook_path, stderr)?;
    }
    Ok(args.to_vec())
}

#[allow(dead_code)]
fn exec_argv(binary: &str, args: &[String]) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(binary.to_string());
    argv.extend(args.iter().cloned());
    argv
}

fn guard_self_exec(binary: &str) -> Result<(), String> {
    let Ok(self_path) = std::env::current_exe() else {
        return Ok(());
    };
    let Ok(self_info) = fs::metadata(&self_path) else {
        return Ok(());
    };
    let Ok(binary_info) = fs::metadata(binary) else {
        return Ok(());
    };
    if self_info.dev() == binary_info.dev() && self_info.ino() == binary_info.ino() {
        return Err(format!(
            "NEU_BOX_REAL_RUNC={} 不能指向 Neu Box 运行时自身",
            binary
        ));
    }
    Ok(())
}

fn look_path(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("exec: no command".to_string());
    }
    if path.contains('/') {
        let info = fs::metadata(path).map_err(|error| error.to_string())?;
        if info.is_dir() {
            return Err(format!("{}: is a directory", path));
        }
        if info.permissions().mode() & 0o111 == 0 {
            return Err(format!("{}: permission denied", path));
        }
        return Ok(path.to_string());
    }
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(path);
        if let Ok(info) = fs::metadata(&candidate)
            && info.is_file()
            && info.permissions().mode() & 0o111 != 0
        {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }
    Err(format!(
        "exec: {:?}: executable file not found in $PATH",
        path
    ))
}

fn run(args: &[String], cfg: &Config, stderr: &OutputSink) -> i32 {
    let argv = match prepare(args, cfg, stderr) {
        Ok(argv) => argv,
        Err(error) => {
            logf(stderr, &format!("容器运行时启动失败：{}", error));
            return 1;
        }
    };
    let binary = match look_path(&cfg.real_runc) {
        Ok(binary) => binary,
        Err(error) => {
            logf(
                stderr,
                &format!("无法执行配置的 runc {:?}：{}", cfg.real_runc, error),
            );
            return 1;
        }
    };
    if let Err(error) = guard_self_exec(&binary) {
        logf(stderr, &format!("容器运行时启动失败：{}", error));
        return 1;
    };
    let mut command = Command::new(&binary);
    let error = command.args(&argv).exec();
    logf(stderr, &format!("无法执行容器运行时 {}：{}", binary, error));
    1
}

fn main() {
    let stderr = OutputSink::stderr();
    let (cfg, warning) = config::load("");
    if let Some(warning) = warning {
        logf(&stderr, &warning);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(&args, &cfg, &stderr);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use neubox_runtime::config::Config;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use tempfile::TempDir;

    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    fn write_script(dir: &TempDir, name: &str, body: &str) -> String {
        let path = dir.path().join(name);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(format!("#!/bin/sh\n{}\n", body).as_bytes())
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        drop(file);
        path.to_string_lossy().into_owned()
    }

    fn skip_handler(dir: &TempDir) -> String {
        write_script(
            dir,
            "handler",
            "cat >/dev/null\nprintf '{\"version\":1,\"status\":\"skip\"}'",
        )
    }

    fn test_config(dir: &TempDir) -> Config {
        Config {
            real_runc: "/bin/true".to_string(),
            driver_handler: skip_handler(dir),
            driver_timeout: "5".to_string(),
            ..Default::default()
        }
    }

    fn write_bundle(content: &str) -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("config.json"), content).unwrap();
        let bundle = dir.path().to_string_lossy().into_owned();
        (dir, bundle)
    }

    fn hook_paths(group: &Value, phase: &str) -> Vec<String> {
        group["hooks"][phase]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .map(|entry| entry["path"].as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn read_json(dir: &TempDir) -> Value {
        serde_json::from_slice(&fs::read(dir.path().join("config.json")).unwrap()).unwrap()
    }

    #[test]
    fn subcommand_and_bundle_flag_parsing() {
        let args: Vec<String> = [
            "--root",
            "/run/docker/runtime-runc/moby",
            "--log",
            "/run/log.json",
            "--log-format",
            "json",
            "create",
            "--bundle",
            "/run/bundle",
            "abc",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(subcommand(&args), "create");
        assert_eq!(
            subcommand(&["exec", "create", "/bin/sh"].map(String::from)),
            "exec"
        );
        assert_eq!(subcommand(&["frobnicate".to_string()]), "");
        let b =
            |items: &[&str]| bundle_flag(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            b(&["create", "--bundle", "/tmp/b"]),
            Some("/tmp/b".to_string())
        );
        assert_eq!(
            b(&["create", "--bundle=/tmp/b"]),
            Some("/tmp/b".to_string())
        );
        assert_eq!(b(&["create", "--bundle="]), Some(String::new()));
        assert_eq!(b(&["run", "-b", "/tmp/b"]), Some("/tmp/b".to_string()));
        assert_eq!(b(&["create"]), None);
        assert_eq!(b(&["create", "--bundle"]), None);
        assert_eq!(
            exec_process_file(&[
                "exec".to_string(),
                "--process".to_string(),
                "/p".to_string()
            ]),
            "/p"
        );
        assert_eq!(
            exec_process_file(&["exec".to_string(), "--process=/p".to_string()]),
            "/p"
        );
        assert_eq!(
            exec_process_file(&["exec".to_string(), "--process".to_string()]),
            ""
        );
    }

    #[test]
    fn scan_and_inject_edge_cases() {
        let (dir, bundle) = write_bundle(r#"{"annotations":{"sandbox_cgroup":"sbx_a"}}"#);
        let config = Path::new(&bundle)
            .join("config.json")
            .to_string_lossy()
            .into_owned();
        assert_eq!(scan_bundle(&config).unwrap(), "sbx_a");
        assert!(scan_bundle(&Path::new(&bundle).join("absent").to_string_lossy()).is_err());
        let (_dir_null, bundle_null) = write_bundle(r#"{"annotations":null}"#);
        assert_eq!(
            scan_bundle(
                &Path::new(&bundle_null)
                    .join("config.json")
                    .to_string_lossy()
            )
            .unwrap(),
            ""
        );
        let (_dir_bad, bad_bundle) = write_bundle("{");
        assert!(
            scan_bundle(&Path::new(&bad_bundle).join("config.json").to_string_lossy()).is_err()
        );
        let (_dir_arr, arr_bundle) = write_bundle(r#"{"annotations":["x"]}"#);
        assert!(
            scan_bundle(&Path::new(&arr_bundle).join("config.json").to_string_lossy()).is_err()
        );

        assert!(
            inject_hook(
                &config,
                "createRuntime",
                "/usr/libexec/neu-box/neu-box-hook"
            )
            .unwrap()
        );
        let parsed = read_json(&dir);
        assert_eq!(
            hook_paths(&parsed, "createRuntime"),
            vec!["/usr/libexec/neu-box/neu-box-hook"]
        );
        assert!(
            !inject_hook(
                &config,
                "createRuntime",
                "/usr/libexec/neu-box/neu-box-hook"
            )
            .unwrap()
        );
    }

    #[test]
    fn prepare_forwards_bad_inputs_and_injects_annotated() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let cfg = test_config(&tmp);
        let stderr = OutputSink::buffer();
        let args: Vec<String> = ["state", "abc"].iter().map(|s| s.to_string()).collect();
        assert_eq!(prepare(&args, &cfg, &stderr).unwrap(), args);
        assert!(stderr.text().is_empty());

        let missing_bundle = vec!["create".to_string(), "abc".to_string()];
        assert_eq!(
            prepare(&missing_bundle, &cfg, &stderr).unwrap(),
            missing_bundle
        );
        assert!(!stderr.text().is_empty());

        for sub in ["create", "run"] {
            for phase in ["prestart", "createRuntime"] {
                let (dir, bundle) = write_bundle(
                    r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["/bin/sleep","30"]},"ociVersion":"1.0.2"}"#,
                );
                let mut cfg = cfg.clone();
                cfg.hook_phase = phase.to_string();
                let args = vec![
                    sub.to_string(),
                    "--bundle".to_string(),
                    bundle.clone(),
                    "abc".to_string(),
                ];
                assert_eq!(prepare(&args, &cfg, &OutputSink::discard()).unwrap(), args);
                let parsed = read_json(&dir);
                assert_eq!(hook_paths(&parsed, phase), vec![cfg.hook_path.clone()]);
                assert_eq!(parsed["process"]["args"][0], "/bin/sleep");
                assert_eq!(parsed["ociVersion"], "1.0.2");
            }
        }
    }

    #[test]
    fn prepare_invalid_phase_other_hooks_and_mode_preserved() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(&tmp);
        cfg.hook_phase = "not-a-phase".to_string();
        let (_invalid_dir, bundle) = write_bundle(r#"{"annotations":{"sandbox_cgroup":"sbx_a"}}"#);
        let args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            bundle,
            "abc".to_string(),
        ];
        assert!(prepare(&args, &cfg, &OutputSink::discard()).is_err());

        let (dir, bundle) = write_bundle(
            r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"hooks":{"prestart":[{"path":"/usr/local/bin/ascend-docker-hook","args":["ascend"],"timeout":30}],"poststop":[{"path":"/usr/local/bin/cleanup-hook"}]}}"#,
        );
        let mut cfg = test_config(&tmp);
        cfg.hook_phase = "prestart".to_string();
        let args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            bundle.clone(),
            "abc".to_string(),
        ];
        prepare(&args, &cfg, &OutputSink::discard()).unwrap();
        let parsed = read_json(&dir);
        assert_eq!(
            hook_paths(&parsed, "prestart"),
            vec!["/usr/local/bin/ascend-docker-hook", cfg.hook_path.as_str()]
        );
        assert_eq!(parsed["hooks"]["prestart"][0]["timeout"], 30);
        assert_eq!(
            hook_paths(&parsed, "poststop"),
            vec!["/usr/local/bin/cleanup-hook"]
        );

        let path = dir.path().join("config.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        prepare(&args, &cfg, &OutputSink::discard()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn handler_failures_block_and_none_explicitly_disables() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let (_dir, bundle) = write_bundle(r#"{"process":{"args":["true"]}}"#);
        let mut cfg = test_config(&tmp);
        let args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            bundle.clone(),
            "abc".to_string(),
        ];

        cfg.driver_handler = tmp.path().join("missing").to_string_lossy().into_owned();
        assert!(prepare(&args, &cfg, &OutputSink::discard()).is_err());
        cfg.driver_handler = "helpers/guard".to_string();
        assert!(prepare(&args, &cfg, &OutputSink::discard()).is_err());
        cfg.driver_handler = write_script(&tmp, "fail", "cat >/dev/null\necho broke >&2\nexit 4");
        assert!(prepare(&args, &cfg, &OutputSink::discard()).is_err());
        cfg.driver_handler = write_script(
            &tmp,
            "deny",
            "cat >/dev/null\nprintf '{\"version\":1,\"status\":\"deny\",\"reason\":\"no way\"}'",
        );
        let err = prepare(&args, &cfg, &OutputSink::discard()).unwrap_err();
        assert!(err.contains("no way"), "{err}");

        cfg.driver_handler = "none".to_string();
        assert_eq!(prepare(&args, &cfg, &OutputSink::discard()).unwrap(), args);
    }

    #[test]
    fn exec_path_receives_exec_phase_and_hook_loss_or_late_hook_is_rejected() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let tmp = TempDir::new().unwrap();
        let (bundle_dir, _bundle) = write_bundle(
            r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["true"]}}"#,
        );
        let out = tmp.path().join("request.json");
        let handler = write_script(
            &tmp,
            "tee-handler",
            &format!(
                "tee {} >/dev/null\nprintf '{{\"version\":1,\"status\":\"skip\"}}'",
                out.to_string_lossy()
            ),
        );
        let mut cfg = test_config(&tmp);
        cfg.driver_handler = handler;
        let process = tmp.path().join("process.json");
        fs::write(&process, r#"{"cwd":"/","args":["true"]}"#).unwrap();
        let exec_args = vec![
            "exec".to_string(),
            "--process".to_string(),
            process.to_string_lossy().into_owned(),
            "cid".to_string(),
            "true".to_string(),
        ];
        prepare(&exec_args, &cfg, &OutputSink::discard()).unwrap();
        let request: driver::Request = serde_json::from_slice(&fs::read(&out).unwrap()).unwrap();
        assert_eq!(request.phase, driver::PHASE_EXEC);
        assert_eq!(request.process, process.to_string_lossy());

        let (drop_dir, drop_bundle) = write_bundle(
            r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["true"]}}"#,
        );
        let drop_handler = write_script(
            &tmp,
            "drop-hook",
            &format!(
                "cat >/dev/null\nprintf '%s' '{}' > {}/config.json\nprintf '{{\"version\":1,\"status\":\"ok\",\"changed\":true}}'",
                r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["true"]}}"#,
                drop_bundle
            ),
        );
        let mut cfg = test_config(&tmp);
        cfg.driver_handler = drop_handler;
        let drop_args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            drop_bundle.clone(),
            "abc".to_string(),
        ];
        assert!(prepare(&drop_args, &cfg, &OutputSink::discard()).is_err());
        let _ = &drop_dir;
        let _ = &bundle_dir;

        let (late_dir, late_bundle) = write_bundle(
            r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["true"]}}"#,
        );
        let mut cfg = test_config(&tmp);
        let hook_path = cfg.hook_path.clone();
        let late_handler = write_script(
            &tmp,
            "late-hook",
            &format!(
                "cat >/dev/null\ncat > {}/config.json <<'JSON'\n{{\"annotations\":{{\"sandbox_cgroup\":\"sbx_a\"}},\"process\":{{\"args\":[\"true\"]}},\"hooks\":{{\"poststop\":[{{\"path\":\"{}\"}}]}}}}\nJSON\nprintf '{{\"version\":1,\"status\":\"ok\",\"changed\":true}}'",
                late_bundle, hook_path
            ),
        );
        cfg.driver_handler = late_handler;
        let late_args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            late_bundle.clone(),
            "abc".to_string(),
        ];
        assert!(prepare(&late_args, &cfg, &OutputSink::discard()).is_err());
        let _ = &late_dir;

        let (pre_dir, pre_bundle) = write_bundle(
            r#"{"annotations":{"sandbox_cgroup":"sbx_a"},"process":{"args":["true"]}}"#,
        );
        let mut cfg = test_config(&tmp);
        let hook_path = cfg.hook_path.clone();
        let prestart_handler = write_script(
            &tmp,
            "prestart-hook",
            &format!(
                "cat >/dev/null\ncat > {}/config.json <<'JSON'\n{{\"annotations\":{{\"sandbox_cgroup\":\"sbx_a\"}},\"process\":{{\"args\":[\"true\"]}},\"hooks\":{{\"prestart\":[{{\"path\":\"{}\",\"args\":[\"neu-box-hook\"],\"timeout\":10}}]}}}}\nJSON\nprintf '{{\"version\":1,\"status\":\"ok\",\"changed\":true}}'",
                pre_bundle, hook_path
            ),
        );
        cfg.driver_handler = prestart_handler;
        let pre_args = vec![
            "create".to_string(),
            "--bundle".to_string(),
            pre_bundle.clone(),
            "abc".to_string(),
        ];
        prepare(&pre_args, &cfg, &OutputSink::discard()).unwrap();
        let _ = &pre_dir;
    }

    #[test]
    fn guard_self_exec_argv_and_run_error_path() {
        let self_path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(guard_self_exec(&self_path).is_err());
        let dir = TempDir::new().unwrap();
        let other = dir.path().join("other");
        fs::write(&other, b"x").unwrap();
        assert!(guard_self_exec(&other.to_string_lossy()).is_ok());
        assert!(guard_self_exec(&dir.path().join("missing").to_string_lossy()).is_ok());
        assert_eq!(
            exec_argv(
                "/usr/local/bin/runc",
                &["create".to_string(), "a".to_string()]
            ),
            vec!["/usr/local/bin/runc", "create", "a"]
        );

        let tmp = TempDir::new().unwrap();
        let mut cfg = test_config(&tmp);
        cfg.real_runc = tmp
            .path()
            .join("no-such-runc")
            .to_string_lossy()
            .into_owned();
        let stderr = OutputSink::buffer();
        let code = run(&["state".to_string(), "abc".to_string()], &cfg, &stderr);
        assert_eq!(code, 1);
        assert!(stderr.text().contains("无法执行配置的 runc"));
    }
}

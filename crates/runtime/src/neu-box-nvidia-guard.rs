use std::io::{Read, Write};

use serde::Deserialize;
use serde_json::Value;

use neubox_runtime::config::{self, EnvProvider, SystemEnv};
use neubox_runtime::driver;
use neubox_runtime::http::HttpClient;
use neubox_runtime::nvidiaguard;
use neubox_runtime::ocispec;
use neubox_runtime::output::OutputSink;

fn logf(sink: &OutputSink, message: &str) {
    let mut writer = sink.clone();
    let _ = writeln!(writer, "neu-box-nvidia-guard: {}", message);
}

fn read_request(stdin: &mut dyn Read) -> Result<driver::Request, String> {
    let mut limited = stdin.take(1 << 20);
    let mut buffer = Vec::new();
    limited
        .read_to_end(&mut buffer)
        .map_err(|error| error.to_string())?;
    let mut deserializer = serde_json::Deserializer::from_slice(&buffer);
    let request =
        driver::Request::deserialize(&mut deserializer).map_err(|error| error.to_string())?;
    if request.version != driver::PROTOCOL_VERSION {
        return Err(format!(
            "协议版本 {} 与本 handler 的 {} 不一致",
            request.version,
            driver::PROTOCOL_VERSION
        ));
    }
    Ok(request)
}

fn bundle_config_path(bundle: &str) -> String {
    format!("{}/{}", bundle, ocispec::CONFIG_FILE_NAME)
}

fn write_outcome(
    outcome: &nvidiaguard::Outcome,
    stdout: &mut dyn Write,
    stderr: &OutputSink,
) -> i32 {
    let mut response = driver::Response {
        version: driver::PROTOCOL_VERSION,
        status: driver::STATUS_OK.to_string(),
        changed: false,
        notes: Vec::new(),
        reason: String::new(),
    };
    if outcome.denied {
        response.status = driver::STATUS_DENY.to_string();
        response.reason = outcome.reason.clone();
    } else if outcome.skipped {
        response.status = driver::STATUS_SKIP.to_string();
    } else {
        response.changed = outcome.changed;
    }
    if !outcome.notes.is_empty() {
        response.notes = outcome.notes.clone();
    }
    let encoded = match serde_json::to_vec(&response) {
        Ok(encoded) => encoded,
        Err(error) => {
            logf(stderr, &format!("写答复失败：{}", error));
            return 1;
        }
    };
    if let Err(error) = stdout
        .write_all(&encoded)
        .and_then(|_| stdout.write_all(b"\n"))
    {
        logf(stderr, &format!("写答复失败：{}", error));
        return 1;
    }
    0
}

pub fn run_handler_with_env(
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &OutputSink,
    env: &dyn EnvProvider,
) -> i32 {
    let request = match read_request(stdin) {
        Ok(request) => request,
        Err(error) => {
            logf(stderr, &format!("无法读取请求：{}", error));
            return 1;
        }
    };
    let settings = nvidiaguard::load_settings_with_env("", env);
    for warning in &settings.warnings {
        logf(stderr, warning);
    }
    let (core, warning) = config::load_with_env("", config::PACKAGED_DEFAULTS_PATH, env);
    if let Some(warning) = warning {
        logf(stderr, &warning);
    }

    let outcome = match request.phase.as_str() {
        driver::PHASE_PREPARE => {
            if request.bundle.is_empty() {
                logf(stderr, "prepare 阶段缺少 bundle 路径");
                return 1;
            }
            let spec_path = bundle_config_path(&request.bundle);
            match ocispec::read_document(&spec_path) {
                Err(error) => nvidiaguard::Outcome {
                    denied: true,
                    reason: error,
                    ..Default::default()
                },
                Ok(mut spec) => {
                    let (hook_path, hook_phase) = match &request.hook {
                        Some(hook) => (hook.path.clone(), hook.phase.clone()),
                        None => (String::new(), String::new()),
                    };
                    let mut outcome =
                        nvidiaguard::prepare(&mut spec, &settings, &hook_path, &hook_phase);
                    if !outcome.denied
                        && outcome.changed
                        && let Err(error) = spec.save()
                    {
                        outcome = nvidiaguard::Outcome {
                            denied: true,
                            reason: error,
                            ..Default::default()
                        };
                    }
                    outcome
                }
            }
        }
        driver::PHASE_EXEC => {
            if request.process.is_empty() {
                nvidiaguard::Outcome {
                    denied: true,
                    reason: "exec 阶段缺少 process 路径（runc exec 没有 --process）".to_string(),
                    ..Default::default()
                }
            } else {
                match ocispec::read_document(&request.process) {
                    Err(error) => nvidiaguard::Outcome {
                        denied: true,
                        reason: error,
                        ..Default::default()
                    },
                    Ok(process) => nvidiaguard::execute(&process, &settings, &core.hook_phase),
                }
            }
        }
        other => {
            logf(
                stderr,
                &format!("不认识的阶段 {:?}（可选：prepare/exec）", other),
            );
            return 1;
        }
    };

    for note in &outcome.notes {
        logf(stderr, note);
    }
    write_outcome(&outcome, stdout, stderr)
}

fn parse_select_bundle(state: &[u8]) -> Result<String, String> {
    let value: Value = serde_json::from_slice(state).map_err(|error| error.to_string())?;
    let object = match value {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map,
        _ => return Err("顶层不是 JSON 对象".to_string()),
    };
    match object.get("bundle") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(bundle)) => Ok(bundle.clone()),
        Some(_) => Err("bundle 类型不对".to_string()),
    }
}

pub fn run_select_with_env_and_client(
    stdin: &mut dyn Read,
    stderr: &OutputSink,
    env: &dyn EnvProvider,
    client: Option<&dyn HttpClient>,
) -> i32 {
    let mut limited = std::io::Read::take(stdin, 1 << 20);
    let mut state = Vec::new();
    if let Err(error) = limited.read_to_end(&mut state) {
        logf(stderr, &format!("读容器状态失败：{}", error));
        return 1;
    }
    let bundle = match parse_select_bundle(&state) {
        Ok(bundle) => bundle,
        Err(error) => {
            logf(stderr, &format!("解析容器状态失败：{}", error));
            return 1;
        }
    };
    if bundle.is_empty() {
        logf(stderr, "容器状态里没有 bundle 路径");
        return 1;
    }

    let settings = nvidiaguard::load_settings_with_env("", env);
    for warning in &settings.warnings {
        logf(stderr, warning);
    }
    let (core, warning) = config::load_with_env("", config::PACKAGED_DEFAULTS_PATH, env);
    if let Some(warning) = warning {
        logf(stderr, &warning);
    }

    let config_path = bundle_config_path(&bundle);
    let mut spec = match ocispec::read_document(&config_path) {
        Ok(spec) => spec,
        Err(error) => {
            logf(stderr, &format!("读 {} 失败：{}", config_path, error));
            return 1;
        }
    };
    let outcome = nvidiaguard::select(&mut spec, &settings, &state, client, &core.worker_url);
    for note in &outcome.notes {
        logf(stderr, note);
    }
    if outcome.denied {
        logf(stderr, &format!("拒绝容器启动：{}", outcome.reason));
        return 1;
    }
    if outcome.changed
        && let Err(error) = spec.save()
    {
        logf(stderr, &format!("写 {} 失败：{}", config_path, error));
        return 1;
    }
    0
}

fn main() {
    let stderr = OutputSink::stderr();
    let args: Vec<String> = std::env::args().collect();
    let code = if args.len() > 1 && args[1] == nvidiaguard::SELECT_SUBCOMMAND {
        let mut stdin = std::io::stdin().lock();
        run_select_with_env_and_client(&mut stdin, &stderr, &SystemEnv, None)
    } else {
        let mut stdin = std::io::stdin().lock();
        let mut stdout = std::io::stdout().lock();
        run_handler_with_env(&mut stdin, &mut stdout, &stderr, &SystemEnv)
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use neubox_runtime::http::{HttpError, HttpResponse};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    struct MapEnv(HashMap<String, String>);

    impl MapEnv {
        fn new(pairs: &[(&str, &str)]) -> Self {
            let mut map = HashMap::new();
            for (key, value) in pairs {
                map.insert((*key).to_string(), (*value).to_string());
            }
            Self(map)
        }
    }

    impl EnvProvider for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn all(&self) -> Vec<(String, String)> {
            self.0
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        }
    }

    struct MockClient {
        status: u16,
        body: Vec<u8>,
        error: Option<HttpError>,
    }

    impl HttpClient for MockClient {
        fn get(&self, _url: &str) -> Result<HttpResponse, HttpError> {
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(HttpResponse {
                status_code: self.status,
                status: "200 OK".to_string(),
                body: Box::new(Cursor::new(self.body.clone())),
            })
        }
    }

    fn env_for(dir: &TempDir, file_content: &str, extra: &[(&str, &str)]) -> MapEnv {
        let path = dir.path().join("runtime.env");
        std::fs::write(&path, file_content).unwrap();
        let path = path.to_string_lossy().into_owned();
        let mut pairs = vec![("NEU_BOX_CONFIG", path.as_str())];
        pairs.extend_from_slice(extra);
        MapEnv::new(&pairs)
    }

    fn fake_hook(dir: &TempDir) -> String {
        let path = dir.path().join("nvidia-container-runtime-hook");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn write_bundle(body: &Value) -> (TempDir, String, String) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(body).unwrap()).unwrap();
        let bundle = dir.path().to_string_lossy().into_owned();
        let path_text = path.to_string_lossy().into_owned();
        (dir, bundle, path_text)
    }

    fn managed_body() -> Value {
        serde_json::json!({
            "ociVersion": "1.0.2",
            "process": {
                "cwd": "/",
                "args": ["python", "train.py"],
                "env": ["PATH=/usr/bin", "NVIDIA_VISIBLE_DEVICES=all"]
            },
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice"}
        })
    }

    fn protocol_request(phase: &str, bundle: &str, process: &str) -> String {
        let request = driver::Request {
            version: driver::PROTOCOL_VERSION,
            phase: phase.to_string(),
            subcommand: "create".to_string(),
            bundle: bundle.to_string(),
            process: process.to_string(),
            hook: Some(driver::Hook {
                path: "/usr/libexec/neu-box/neu-box-hook".to_string(),
                phase: "createRuntime".to_string(),
            }),
        };
        serde_json::to_string(&request).unwrap()
    }

    fn run_handler_call(request: &str, env: &dyn EnvProvider) -> (i32, String, String) {
        let mut stdin = Cursor::new(request.as_bytes().to_vec());
        let mut stdout = Vec::new();
        let stderr = OutputSink::buffer();
        let code = run_handler_with_env(&mut stdin, &mut stdout, &stderr, env);
        (code, String::from_utf8(stdout).unwrap(), stderr.text())
    }

    #[test]
    fn prepare_plain_managed_chain_and_missing_toolkit() {
        let env_dir = TempDir::new().unwrap();
        let env = env_for(&env_dir, "", &[]);
        let (dir, bundle, _path) = write_bundle(&Value::Object(Default::default()));
        let before = std::fs::read(dir.path().join("config.json")).unwrap();
        let response = run_handler_call(&protocol_request("prepare", &bundle, ""), &env);
        assert_eq!(response.0, 0, "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_SKIP);
        assert_eq!(
            std::fs::read(dir.path().join("config.json")).unwrap(),
            before
        );

        let hook_dir = TempDir::new().unwrap();
        let hook = fake_hook(&hook_dir);
        let env = env_for(&env_dir, "", &[("NEU_BOX_NVIDIA_HOOK", hook.as_str())]);
        let (dir, bundle, path) = write_bundle(&managed_body());
        let response = run_handler_call(&protocol_request("prepare", &bundle, ""), &env);
        assert_eq!(response.0, 0, "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_OK, "{}", parsed.reason);
        let spec: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap())
                .unwrap();
        let prestart = spec["hooks"]["prestart"].as_array().unwrap();
        assert_eq!(prestart.len(), 3);
        assert_eq!(prestart[0]["path"], "/usr/libexec/neu-box/neu-box-hook");
        let self_path = std::env::current_exe().unwrap();
        let self_path = std::fs::canonicalize(&self_path).unwrap_or(self_path);
        assert_eq!(prestart[1]["path"], self_path.to_string_lossy().as_ref());
        assert_eq!(prestart[2]["path"], hook);
        assert_eq!(
            prestart[2]["args"],
            serde_json::json!(["nvidia-container-runtime-hook", "prestart"])
        );
        assert_eq!(prestart[0]["timeout"], 10);
        assert_eq!(spec["process"]["cwd"], "/");
        let _ = path;

        let deny_env = env_for(
            &env_dir,
            "",
            &[("NEU_BOX_NVIDIA_HOOK", "/nonexistent/hook")],
        );
        let (dir, bundle, _) = write_bundle(&managed_body());
        let response = run_handler_call(&protocol_request("prepare", &bundle, ""), &deny_env);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_DENY);
        assert!(
            parsed.reason.contains("NVIDIA Container Toolkit"),
            "{}",
            parsed.reason
        );
        let _ = dir;
    }

    #[test]
    fn exec_contract_and_bad_requests() {
        let env_dir = TempDir::new().unwrap();
        let env = env_for(&env_dir, "", &[]);
        let process_dir = TempDir::new().unwrap();
        let process = process_dir.path().join("process.json");
        std::fs::write(
            &process,
            br#"{"cwd":"/","args":["nvidia-smi"],"env":["NVIDIA_VISIBLE_DEVICES=all"]}"#,
        )
        .unwrap();
        let before = std::fs::read(&process).unwrap();
        let response = run_handler_call(
            &protocol_request("exec", "", &process.to_string_lossy()),
            &env,
        );
        assert_eq!(response.0, 0, "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_OK);
        assert!(!parsed.changed);
        assert!(response.2.contains("create 时注入"), "{}", response.2);
        assert_eq!(std::fs::read(&process).unwrap(), before);

        let response = run_handler_call(&protocol_request("exec", "", ""), &env);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_DENY);
        assert!(parsed.reason.contains("--process"));

        std::fs::write(
            &process,
            br#"{"cwd":"/","args":["true"],"env":["NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"]}"#,
        )
        .unwrap();
        let response = run_handler_call(
            &protocol_request("exec", "", &process.to_string_lossy()),
            &env,
        );
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_DENY);

        for request in [
            "",
            "not json",
            r#"{"version":9,"phase":"prepare","bundle":"/b"}"#,
            r#"{"version":1,"phase":"prepare"}"#,
            r#"{"version":1,"phase":"frobnicate"}"#,
        ] {
            let response = run_handler_call(request, &env);
            assert_ne!(response.0, 0);
            assert!(response.1.is_empty(), "stdout: {}", response.1);
            assert!(!response.2.is_empty());
        }
    }

    #[test]
    fn select_mode_cpu_only_lease_and_failure_paths() {
        let env_dir = TempDir::new().unwrap();
        let env = env_for(&env_dir, "", &[("NEU_BOX_WORKER_URL", "http://worker")]);
        let (dir, bundle, _) = write_bundle(&managed_body());
        let state = serde_json::to_vec(&serde_json::json!({
            "id": "abc123",
            "bundle": bundle
        }))
        .unwrap();
        let client = MockClient {
            status: 200,
            body:
                br#"{"sandbox_name":"sbx_root_1.slice","sandbox":{"state":"ACTIVE","devices":[]}}"#
                    .to_vec(),
            error: None,
        };
        let stderr = OutputSink::buffer();
        let mut stdin = Cursor::new(state.clone());
        let code = run_select_with_env_and_client(&mut stdin, &stderr, &env, Some(&client));
        assert_eq!(code, 0, "{}", stderr.text());
        let spec: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("config.json")).unwrap())
                .unwrap();
        assert!(
            serde_json::to_string(&spec["process"]["env"])
                .unwrap()
                .contains("NVIDIA_VISIBLE_DEVICES=void")
        );

        let deny_client = MockClient {
            status: 200,
            body: br#"{"sandbox_name":null,"sandbox":null}"#.to_vec(),
            error: None,
        };
        let mut stdin = Cursor::new(state.clone());
        let stderr = OutputSink::buffer();
        let code = run_select_with_env_and_client(&mut stdin, &stderr, &env, Some(&deny_client));
        assert_ne!(code, 0);
        assert!(stderr.text().contains("拒绝容器启动"), "{}", stderr.text());

        let mut stdin = Cursor::new(br#"{"id":"abc"}"#.to_vec());
        let stderr = OutputSink::buffer();
        let code = run_select_with_env_and_client(&mut stdin, &stderr, &env, Some(&deny_client));
        assert_ne!(code, 0);
        assert!(stderr.text().contains("bundle"), "{}", stderr.text());
    }
}

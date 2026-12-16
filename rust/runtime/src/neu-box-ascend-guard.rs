use std::io::{Read, Write};

use serde::Deserialize;

use neubox_runtime::ascendguard;
use neubox_runtime::config::{EnvProvider, SystemEnv};
use neubox_runtime::driver;
use neubox_runtime::output::OutputSink;

fn main() {
    let stderr = OutputSink::stderr();
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let code = run_with_env(&mut stdin, &mut stdout, &stderr, &SystemEnv);
    std::process::exit(code);
}

fn logf(sink: &OutputSink, message: &str) {
    let mut writer = sink.clone();
    let _ = writeln!(writer, "neu-box-ascend-guard: {}", message);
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

fn write_response(stdout: &mut dyn Write, response: &driver::Response) -> Result<(), String> {
    let encoded = serde_json::to_vec(response).map_err(|error| error.to_string())?;
    stdout
        .write_all(&encoded)
        .and_then(|_| stdout.write_all(b"\n"))
        .map_err(|error| error.to_string())
}

pub fn run_with_env(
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
    let settings = ascendguard::load_settings_with_env("", env);
    for warning in &settings.warnings {
        logf(stderr, warning);
    }
    let mode = settings.mode;

    let outcome = match request.phase.as_str() {
        driver::PHASE_PREPARE => {
            if request.bundle.is_empty() {
                logf(stderr, "prepare 阶段缺少 bundle 路径");
                return 1;
            }
            ascendguard::prepare(&request.bundle, &mode)
        }
        driver::PHASE_EXEC => ascendguard::exec(&request.process, &mode),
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
        response.status = driver::STATUS_OK.to_string();
        response.changed = outcome.changed;
    }
    if !outcome.notes.is_empty() {
        response.notes = outcome.notes.clone();
    }
    if let Err(error) = write_response(stdout, &response) {
        logf(stderr, &format!("写答复失败：{}", error));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::io::Cursor;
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

    fn env_with_config(dir: &TempDir, content: &str) -> MapEnv {
        let path = dir.path().join("runtime.env");
        std::fs::write(&path, content).unwrap();
        MapEnv::new(&[("NEU_BOX_CONFIG", &path.to_string_lossy())])
    }

    fn full_caps() -> Vec<String> {
        [
            "CAP_CHOWN",
            "CAP_DAC_OVERRIDE",
            "CAP_DAC_READ_SEARCH",
            "CAP_FOWNER",
            "CAP_FSETID",
            "CAP_KILL",
            "CAP_SETGID",
            "CAP_SETUID",
            "CAP_SETPCAP",
            "CAP_LINUX_IMMUTABLE",
            "CAP_NET_BIND_SERVICE",
            "CAP_NET_BROADCAST",
            "CAP_NET_ADMIN",
            "CAP_NET_RAW",
            "CAP_IPC_LOCK",
            "CAP_IPC_OWNER",
            "CAP_SYS_MODULE",
            "CAP_SYS_RAWIO",
            "CAP_SYS_CHROOT",
            "CAP_SYS_PTRACE",
            "CAP_SYS_PACCT",
            "CAP_SYS_ADMIN",
            "CAP_SYS_BOOT",
            "CAP_SYS_NICE",
            "CAP_SYS_RESOURCE",
            "CAP_SYS_TIME",
            "CAP_SYS_TTY_CONFIG",
            "CAP_MKNOD",
            "CAP_LEASE",
            "CAP_AUDIT_WRITE",
            "CAP_AUDIT_CONTROL",
            "CAP_SETFCAP",
            "CAP_MAC_OVERRIDE",
            "CAP_MAC_ADMIN",
            "CAP_SYSLOG",
            "CAP_WAKE_ALARM",
            "CAP_BLOCK_SUSPEND",
            "CAP_AUDIT_READ",
            "CAP_PERFMON",
            "CAP_BPF",
            "CAP_CHECKPOINT_RESTORE",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect()
    }

    fn write_bundle(body: &Value) -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, serde_json::to_vec(body).unwrap()).unwrap();
        let bundle = dir.path().to_string_lossy().into_owned();
        (dir, bundle)
    }

    fn privileged_bundle() -> (TempDir, String) {
        let caps = full_caps();
        write_bundle(&json!({
            "process": {
                "cwd": "/root",
                "args": ["sh"],
                "env": ["PATH=/usr/bin"],
                "capabilities": {
                    "bounding": caps,
                    "effective": caps,
                    "permitted": caps,
                    "ambient": caps
                }
            }
        }))
    }

    fn run_protocol(request: &str, env: &dyn EnvProvider) -> (i32, String, String) {
        let mut stdin = Cursor::new(request.as_bytes().to_vec());
        let mut stdout = Vec::new();
        let stderr = OutputSink::buffer();
        let code = run_with_env(&mut stdin, &mut stdout, &stderr, env);
        (code, String::from_utf8(stdout).unwrap(), stderr.text())
    }

    fn request_json(phase: &str, bundle: &str, process: &str) -> String {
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

    #[test]
    fn protocol_prepares_drops_and_handles_modes() {
        let env_dir = TempDir::new().unwrap();
        let env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=drop\n");
        let (dir, bundle) = privileged_bundle();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &env);
        assert_eq!(response.0, 0, "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_OK);
        assert!(parsed.changed);
        let raw = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!raw.contains(ascendguard::DROP_CAPABILITY), "{raw}");
        assert!(raw.contains("/root"));

        let (dir, bundle) = write_bundle(&json!({
            "process": {
                "cwd": "/",
                "args": ["true"],
                "capabilities": {
                    "bounding": ["CAP_CHOWN"],
                    "effective": ["CAP_CHOWN"],
                    "permitted": ["CAP_CHOWN"],
                    "ambient": []
                }
            }
        }));
        let before = std::fs::read(dir.path().join("config.json")).unwrap();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &env);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_SKIP);
        assert_eq!(
            std::fs::read(dir.path().join("config.json")).unwrap(),
            before
        );

        let deny_env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=deny\n");
        let (_dir, bundle) = privileged_bundle();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &deny_env);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_DENY);
        assert!(parsed.reason.contains(ascendguard::DROP_CAPABILITY));

        let off_env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=off\n");
        let (_dir, bundle) = privileged_bundle();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &off_env);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_SKIP);

        let bad_env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=paranoid\n");
        let (_dir, bundle) = privileged_bundle();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &bad_env);
        assert_eq!(response.0, 0);
        assert!(response.2.contains("paranoid"), "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_OK);
        assert!(parsed.changed);
    }

    #[test]
    fn protocol_exec_and_bad_requests() {
        let env_dir = TempDir::new().unwrap();
        let env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=drop\n");
        let dir = TempDir::new().unwrap();
        let process_path = dir.path().join("process.json");
        let caps = full_caps();
        let process = json!({
            "cwd": "/root",
            "args": ["python"],
            "capabilities": {
                "bounding": caps,
                "effective": caps,
                "permitted": caps,
                "ambient": caps
            }
        });
        std::fs::write(&process_path, serde_json::to_vec(&process).unwrap()).unwrap();
        let response = run_protocol(
            &request_json(driver::PHASE_EXEC, "", &process_path.to_string_lossy()),
            &env,
        );
        assert_eq!(response.0, 0, "{}", response.2);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert!(parsed.changed);
        let raw = std::fs::read_to_string(&process_path).unwrap();
        assert!(!raw.contains(ascendguard::DROP_CAPABILITY));
        assert!(raw.contains("/root"));

        for request in [
            "",
            "not json",
            r#"{"version":9,"phase":"prepare","bundle":"/b"}"#,
            r#"{"version":1,"phase":"prepare"}"#,
            r#"{"version":1,"phase":"frobnicate","bundle":"/b"}"#,
        ] {
            let response = run_protocol(request, &env);
            assert_ne!(response.0, 0);
            assert!(response.1.is_empty(), "stdout: {}", response.1);
            assert!(!response.2.is_empty());
        }
    }

    #[test]
    fn stdout_is_protocol_only_and_logs_have_prefix() {
        let env_dir = TempDir::new().unwrap();
        let env = env_with_config(&env_dir, "NEU_BOX_CAP_GUARD=drop\n");
        let (_dir, bundle) = privileged_bundle();
        let response = run_protocol(&request_json(driver::PHASE_PREPARE, &bundle, ""), &env);
        assert_eq!(response.0, 0);
        let parsed: driver::Response = serde_json::from_str(&response.1).unwrap();
        assert_eq!(parsed.status, driver::STATUS_OK);
        assert!(
            response.2.contains("neu-box-ascend-guard"),
            "{}",
            response.2
        );
    }
}

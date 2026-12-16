use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use neubox_runtime::config::{self, Config};
use neubox_runtime::http;
use neubox_runtime::output::OutputSink;

const ANNOTATION_KEY: &str = "sandbox_cgroup";
const REGISTER_PATH: &str = "/container/register";
const CONFIG_FILE_NAME: &str = "config.json";
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const ERROR_BODY_LIMIT: usize = 4 << 10;

#[derive(Debug, Default)]
struct State {
    #[allow(dead_code)]
    oci_version: String,
    id: String,
    pid: i64,
    bundle: String,
    annotations: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct RegisterRequest {
    container_id: String,
    host_pid: i64,
    sandbox_cgroup: String,
}

#[derive(Debug, Default)]
struct RegisterOutcome {
    status: u16,
    code: String,
}

trait RegisterTransport: Send + Sync {
    fn post_json(
        &self,
        url: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<http::PostResponse, String>;
}

struct UreqTransport;

impl RegisterTransport for UreqTransport {
    fn post_json(
        &self,
        url: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<http::PostResponse, String> {
        http::ureq_post_json(url, payload, timeout, ERROR_BODY_LIMIT)
    }
}

fn logf(sink: &OutputSink, message: &str) {
    let mut writer = sink.clone();
    let _ = writeln!(writer, "neu-box-hook: {}", message);
}

fn normalize_string_map(raw: &Value, context: &str) -> Result<BTreeMap<String, String>, String> {
    let mut result = BTreeMap::new();
    if matches!(raw, Value::Null) {
        return Ok(result);
    }
    let Value::Object(fields) = raw else {
        return Err(format!("{} 不是字符串映射", context));
    };
    for (key, value) in fields {
        match value {
            Value::String(text) => {
                result.insert(key.clone(), text.clone());
            }
            Value::Null => {
                result.insert(key.clone(), String::new());
            }
            _ => return Err(format!("{} 不是字符串映射", context)),
        }
    }
    Ok(result)
}

fn parse_state_value(value: Value) -> Result<State, String> {
    let object = match value {
        Value::Null => Map::new(),
        Value::Object(object) => object,
        _ => return Err("顶层不是 JSON 对象".to_string()),
    };
    let get_string = |key: &str| -> Result<String, String> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(format!("{} 类型不对", key)),
        }
    };
    let oci_version = get_string("ociVersion")?;
    let id = get_string("id")?;
    let bundle = get_string("bundle")?;
    let pid = match object.get("pid") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(number)) => number.as_i64().ok_or_else(|| "pid 不是整数".to_string())?,
        Some(_) => return Err("pid 类型不对".to_string()),
    };
    let annotations = match object.get("annotations") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(raw) => normalize_string_map(raw, "annotations")?,
    };
    Ok(State {
        oci_version,
        id,
        pid,
        bundle,
        annotations,
    })
}

fn read_state(stdin: &mut dyn Read) -> Result<State, String> {
    let mut deserializer = serde_json::Deserializer::from_reader(stdin);
    let value = Value::deserialize(&mut deserializer).map_err(|error| error.to_string())?;
    parse_state_value(value)
}

fn sandbox_name(state: &State) -> Result<String, String> {
    if let Some(value) = state.annotations.get(ANNOTATION_KEY)
        && !value.is_empty()
    {
        return Ok(value.clone());
    }
    if state.bundle.is_empty() {
        return Err("容器缺少 Neu Box 管理信息，无法确定设备授权".to_string());
    }
    let config_path = Path::new(&state.bundle)
        .join(CONFIG_FILE_NAME)
        .to_string_lossy()
        .into_owned();
    let raw = fs::read(&config_path).map_err(|error| {
        format!(
            "无法读取容器配置 {}，无法确定设备授权：{}",
            config_path, error
        )
    })?;
    let value: Value = serde_json::from_slice(&raw).map_err(|error| {
        format!(
            "容器配置 {} 格式无效，无法确定设备授权：{}",
            config_path, error
        )
    })?;
    let parsed = match value {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "容器配置 {} 格式无效，无法确定设备授权：不是对象",
                config_path
            ));
        }
    };
    let annotations = match parsed.get("annotations") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(raw_annotations) => {
            normalize_string_map(raw_annotations, "annotations").map_err(|error| {
                format!(
                    "容器配置 {} 格式无效，无法确定设备授权：{}",
                    config_path, error
                )
            })?
        }
    };
    let value = annotations.get(ANNOTATION_KEY).cloned().unwrap_or_default();
    if value.is_empty() {
        return Err(format!(
            "容器配置 {} 缺少 Neu Box 管理信息，无法确定设备授权",
            config_path
        ));
    }
    Ok(value)
}

fn parse_outcome_code(body: &[u8]) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return String::new();
    };
    let Value::Object(fields) = value else {
        return String::new();
    };
    match fields.get("code") {
        Some(Value::String(code)) => code.clone(),
        _ => String::new(),
    }
}

fn register_with(
    worker_url: &str,
    body: &RegisterRequest,
    timeout: Duration,
    transport: &dyn RegisterTransport,
) -> (RegisterOutcome, Result<(), String>) {
    let mut outcome = RegisterOutcome::default();
    let payload = match serde_json::to_vec(body) {
        Ok(payload) => payload,
        Err(error) => {
            return (outcome, Err(format!("序列化请求：{}", error)));
        }
    };
    let base = worker_url.strip_suffix('/').unwrap_or(worker_url);
    let url = format!("{}{}", base, REGISTER_PATH);
    let reply = match transport.post_json(&url, &payload, timeout) {
        Ok(reply) => reply,
        Err(error) => {
            let error = http::normalize_timeout_error(&error);
            return (outcome, Err(format!("POST {}：{}", url, error)));
        }
    };
    outcome.status = reply.status_code;
    let limited = &reply.body[..reply.body.len().min(ERROR_BODY_LIMIT)];
    if !(200..=299).contains(&reply.status_code) {
        outcome.code = parse_outcome_code(limited);
        return (
            outcome,
            Err(format!(
                "POST {} 返回 {}：{}",
                url,
                reply.status,
                String::from_utf8_lossy(limited).trim()
            )),
        );
    }
    (outcome, Ok(()))
}

fn run_hook<R: Read>(
    stdin: &mut R,
    cfg: &Config,
    stderr: &OutputSink,
    transport: &dyn RegisterTransport,
) -> i32 {
    let state = match read_state(stdin) {
        Ok(state) => state,
        Err(error) => {
            logf(stderr, &format!("无法读取容器状态：{}", error));
            return 1;
        }
    };
    if state.id.is_empty() || state.pid <= 0 {
        logf(
            stderr,
            &format!(
                "容器状态不完整，无法确认设备授权（id={:?} pid={}）",
                state.id, state.pid
            ),
        );
        return 1;
    };
    let sandbox = match sandbox_name(&state) {
        Ok(sandbox) => sandbox,
        Err(error) => {
            logf(stderr, &error);
            return 1;
        }
    };
    let body = RegisterRequest {
        container_id: state.id.clone(),
        host_pid: state.pid,
        sandbox_cgroup: sandbox.clone(),
    };
    let (_, result) = register_with(&cfg.worker_url, &body, HTTP_TIMEOUT, transport);
    if let Err(error) = result {
        logf(
            stderr,
            &format!(
                "容器 {} 的设备授权失败（沙盒 {}）：{}",
                state.id, sandbox, error
            ),
        );
        return 1;
    }
    0
}

fn main() {
    let stderr = OutputSink::stderr();
    let (cfg, warning) = config::load("");
    if let Some(warning) = warning {
        logf(&stderr, &warning);
    }
    let mut stdin = std::io::stdin().lock();
    let code = run_hook(&mut stdin, &cfg, &stderr, &UreqTransport);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct MockTransport {
        status: u16,
        status_text: String,
        body: Vec<u8>,
        error: Option<String>,
        calls: Mutex<Vec<(String, Vec<u8>, Duration)>>,
    }

    impl MockTransport {
        fn ok(status: u16, body: &str) -> Self {
            Self {
                status,
                status_text: format!("{} OK", status),
                body: body.as_bytes().to_vec(),
                error: None,
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<(String, Vec<u8>, Duration)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RegisterTransport for MockTransport {
        fn post_json(
            &self,
            url: &str,
            payload: &[u8],
            timeout: Duration,
        ) -> Result<http::PostResponse, String> {
            self.calls
                .lock()
                .unwrap()
                .push((url.to_string(), payload.to_vec(), timeout));
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(http::PostResponse {
                status_code: self.status,
                status: format!("{} {}", self.status, self.status_text),
                body: self.body.clone(),
            })
        }
    }

    fn cfg_with_url(url: &str) -> Config {
        Config {
            worker_url: url.to_string(),
            ..Default::default()
        }
    }

    fn state_json(value: Value) -> Vec<u8> {
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn registers_with_exact_three_field_body_and_accepts_2xx() {
        for status in [200, 201] {
            let transport = MockTransport::ok(status, "{}");
            let mut stdin = Cursor::new(state_json(json!({
                "ociVersion": "1.0.2",
                "id": "0123456789abcdef",
                "pid": 4242,
                "bundle": "/unused",
                "annotations": {"sandbox_cgroup": "sbx_abc.slice"}
            })));
            let stderr = OutputSink::buffer();
            let code = run_hook(
                &mut stdin,
                &cfg_with_url("http://worker/"),
                &stderr,
                &transport,
            );
            assert_eq!(code, 0, "{}", stderr.text());
            let calls = transport.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "http://worker/container/register");
            assert_eq!(calls[0].2, HTTP_TIMEOUT);
            let body: Value = serde_json::from_slice(&calls[0].1).unwrap();
            assert_eq!(
                body,
                json!({
                    "container_id": "0123456789abcdef",
                    "host_pid": 4242,
                    "sandbox_cgroup": "sbx_abc.slice"
                })
            );
            assert_eq!(body.as_object().unwrap().len(), 3);
        }
    }

    #[test]
    fn bundle_config_fallback_and_state_annotation_precedence() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"annotations":{"sandbox_cgroup":"from_bundle"}}"#,
        )
        .unwrap();
        let transport = MockTransport::ok(201, "{}");
        let mut stdin = Cursor::new(state_json(json!({
            "id": "abc", "pid": 7, "bundle": dir.path().to_string_lossy()
        })));
        let stderr = OutputSink::buffer();
        assert_eq!(
            run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport),
            0
        );
        let body: Value = serde_json::from_slice(&transport.calls()[0].1).unwrap();
        assert_eq!(body["sandbox_cgroup"], "from_bundle");

        let transport = MockTransport::ok(201, "{}");
        let mut stdin = Cursor::new(state_json(json!({
            "id": "abc", "pid": 7, "bundle": dir.path().to_string_lossy(),
            "annotations": {"sandbox_cgroup": "from_state"}
        })));
        assert_eq!(
            run_hook(
                &mut stdin,
                &cfg_with_url("http://w"),
                &OutputSink::discard(),
                &transport
            ),
            0
        );
        let body: Value = serde_json::from_slice(&transport.calls()[0].1).unwrap();
        assert_eq!(body["sandbox_cgroup"], "from_state");
    }

    #[test]
    fn rejects_non_2xx_and_transport_errors_without_success() {
        for (status, body, needle) in [
            (
                404,
                r#"{"error":"sandbox_cgroup 未匹配到 Worker 沙盒","code":"sandbox_not_found"}"#,
                "sandbox_not_found",
            ),
            (
                409,
                r#"{"error":"sandbox current unavailable","code":"sandbox_not_active"}"#,
                "sandbox_not_active",
            ),
            (400, r#"{"error":"bad request"}"#, "bad request"),
            (302, r#"{}"#, "302"),
            (500, r#"{"error":"boom"}"#, "boom"),
        ] {
            let transport = MockTransport::ok(status, body);
            let mut stdin = Cursor::new(state_json(json!({
                "id": "abc", "pid": 7,
                "annotations": {"sandbox_cgroup": "sbx_a"}
            })));
            let stderr = OutputSink::buffer();
            let code = run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport);
            assert_ne!(code, 0);
            assert!(stderr.text().contains("设备授权失败"), "{}", stderr.text());
            assert!(stderr.text().contains(needle), "{}", stderr.text());
            assert_eq!(transport.calls().len(), 1);
        }

        let transport = MockTransport {
            status: 200,
            status_text: String::new(),
            body: Vec::new(),
            error: Some("connection refused".to_string()),
            calls: Mutex::new(Vec::new()),
        };
        let mut stdin = Cursor::new(state_json(json!({
            "id": "abc", "pid": 7,
            "annotations": {"sandbox_cgroup": "sbx_a"}
        })));
        let stderr = OutputSink::buffer();
        assert_ne!(
            run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport),
            0
        );
        assert!(
            stderr.text().contains("connection refused"),
            "{}",
            stderr.text()
        );
        assert!(!stderr.text().contains("Timeout"), "{}", stderr.text());
    }

    #[test]
    fn timeout_transport_error_has_case_sensitive_marker() {
        let transport = MockTransport {
            status: 200,
            status_text: String::new(),
            body: Vec::new(),
            error: Some("Network Error: timed out reading response".to_string()),
            calls: Mutex::new(Vec::new()),
        };
        let mut stdin = Cursor::new(state_json(json!({
            "id": "abc", "pid": 7,
            "annotations": {"sandbox_cgroup": "sbx_a"}
        })));
        let stderr = OutputSink::buffer();
        let code = run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport);
        assert_ne!(code, 0);
        assert!(stderr.text().contains("Timeout"), "{}", stderr.text());
        assert!(
            stderr.text().contains("timed out reading response"),
            "{}",
            stderr.text()
        );
    }

    #[test]
    fn bad_state_and_missing_annotation_do_not_send_request() {
        let transport = MockTransport::ok(201, "{}");
        for input in [
            "",
            "not json",
            "{}",
            r#"{"id":"abc","pid":0,"annotations":{"sandbox_cgroup":"sbx_a"}}"#,
            r#"{"id":"abc","pid":-1,"annotations":{"sandbox_cgroup":"sbx_a"}}"#,
            r#"{"pid":7,"annotations":{"sandbox_cgroup":"sbx_a"}}"#,
            r#"{"id":"abc","pid":7}"#,
            r#"{"id":"abc","pid":7,"bundle":"/nonexistent-bundle"}"#,
        ] {
            let mut stdin = Cursor::new(input.as_bytes().to_vec());
            let stderr = OutputSink::buffer();
            let code = run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport);
            assert_ne!(code, 0, "input {input}");
            assert!(!stderr.text().is_empty());
        }
        assert!(transport.calls().is_empty());

        let mut stdin = Cursor::new(state_json(json!({"id": "abc", "pid": 7})));
        let stderr = OutputSink::buffer();
        assert_ne!(
            run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport),
            0
        );
        assert!(
            stderr.text().contains("容器缺少 Neu Box 管理信息"),
            "{}",
            stderr.text()
        );

        let malformed_bundle = TempDir::new().unwrap();
        fs::write(malformed_bundle.path().join("config.json"), "{").unwrap();
        let mut stdin = Cursor::new(state_json(json!({
            "id": "abc", "pid": 7, "bundle": malformed_bundle.path().to_string_lossy()
        })));
        let stderr = OutputSink::buffer();
        assert_ne!(
            run_hook(&mut stdin, &cfg_with_url("http://w"), &stderr, &transport),
            0
        );
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn register_outcome_codes_and_timeout_contract() {
        let transport = MockTransport::ok(404, r#"{"code":"missing_sandbox"}"#);
        let body = RegisterRequest {
            container_id: "abc".to_string(),
            host_pid: 7,
            sandbox_cgroup: "sbx".to_string(),
        };
        let (outcome, result) =
            register_with("http://w/", &body, Duration::from_millis(50), &transport);
        assert_eq!(outcome.status, 404);
        assert_eq!(outcome.code, "missing_sandbox");
        assert!(result.is_err());
        assert_eq!(transport.calls()[0].0, "http://w/container/register");
        assert_eq!(transport.calls()[0].2, Duration::from_millis(50));

        let no_code = MockTransport::ok(404, "not-json");
        let (outcome, result) = register_with("http://w", &body, Duration::from_secs(1), &no_code);
        assert_eq!(outcome.code, "");
        assert!(result.is_err());
        assert!(HTTP_TIMEOUT < Duration::from_secs(10));
    }
}

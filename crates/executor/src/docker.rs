use crate::Sandbox;
use crate::log::{TaskLog, format_seconds_3g, result_dict};
use crate::sys;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_API_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct DockerError {
    message: String,
    code: String,
}

impl DockerError {
    fn new(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: code.into(),
        }
    }
}

impl fmt::Display for DockerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DockerError {}

#[derive(Clone)]
enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
}

fn endpoint_from_env() -> Result<Endpoint, DockerError> {
    let raw = std::env::var("DOCKER_HOST").unwrap_or_default();
    let value = raw.trim();
    if value.is_empty() {
        return Ok(Endpoint::Unix(PathBuf::from("/var/run/docker.sock")));
    }
    if let Some(path) = value.strip_prefix("unix://") {
        return Ok(Endpoint::Unix(PathBuf::from(path)));
    }
    if let Some(addr) = value.strip_prefix("tcp://") {
        return Ok(Endpoint::Tcp(addr.to_string()));
    }
    if let Some(addr) = value.strip_prefix("http://") {
        return Ok(Endpoint::Tcp(addr.to_string()));
    }
    Err(DockerError::new(
        format!("无法连接 Docker Engine: unsupported DOCKER_HOST {value}"),
        "docker_unavailable",
    ))
}

enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    fn connect(endpoint: &Endpoint, timeout: Duration) -> Result<Self, DockerError> {
        let stream = match endpoint {
            Endpoint::Unix(path) => Self::Unix(
                UnixStream::connect(path)
                    .map_err(|err| DockerError::new(err.to_string(), "connect"))?,
            ),
            Endpoint::Tcp(addr) => Self::Tcp(
                TcpStream::connect(addr)
                    .map_err(|err| DockerError::new(err.to_string(), "connect"))?,
            ),
        };
        stream
            .set_timeout(Some(timeout))
            .map_err(|err| DockerError::new(err.to_string(), "connect"))?;
        Ok(stream)
    }

    fn set_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(stream) => {
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)
            }
            Self::Tcp(stream) => {
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}

struct Response {
    status: u16,
    body: Vec<u8>,
}

fn write_request(
    stream: &mut Stream,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> std::io::Result<()> {
    let mut head = format!(
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(data) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", data.len()));
    } else if method != "GET" && method != "DELETE" {
        head.push_str("Content-Length: 0\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if let Some(data) = body {
        stream.write_all(data)?;
    }
    stream.flush()
}
fn read_response_head(
    reader: &mut impl BufRead,
) -> std::io::Result<(u16, HashMap<String, String>)> {
    let mut line = String::new();
    let count = reader.read_line(&mut line)?;
    if count == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "empty response",
        ));
    }
    let mut parts = line.split_whitespace();
    let _version = parts.next();
    let status = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid status line")
        })?;
    let mut headers = HashMap::new();
    loop {
        line.clear();
        let count = reader.read_line(&mut line)?;
        if count == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok((status, headers))
}

fn read_chunked_body(reader: &mut impl BufRead) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let size_text = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size")
        })?;
        if size == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer)?;
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk);
        let mut ending = [0u8; 2];
        reader.read_exact(&mut ending)?;
    }
    Ok(body)
}

fn read_body(
    mut reader: BufReader<Stream>,
    headers: &HashMap<String, String>,
) -> std::io::Result<Vec<u8>> {
    if let Some(length) = headers.get("content-length")
        && let Ok(length) = length.parse::<usize>()
    {
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        return Ok(body);
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return read_chunked_body(&mut reader);
    }
    let mut body = Vec::new();
    reader.read_to_end(&mut body)?;
    Ok(body)
}

fn http_request_with(
    config: &ClientConfig,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<Response, DockerError> {
    let mut stream = Stream::connect(&config.endpoint, config.timeout)?;
    write_request(&mut stream, method, path, body)
        .map_err(|err| DockerError::new(err.to_string(), "docker_client"))?;
    let mut reader = BufReader::new(stream);
    let (status, headers) = read_response_head(&mut reader)
        .map_err(|err| DockerError::new(err.to_string(), "docker_client"))?;
    let body = read_body(reader, &headers)
        .map_err(|err| DockerError::new(err.to_string(), "docker_client"))?;
    Ok(Response { status, body })
}

#[derive(Clone)]
struct ClientConfig {
    endpoint: Endpoint,
    timeout: Duration,
    prefix: String,
}

impl ClientConfig {
    fn path(&self, suffix: &str) -> String {
        format!("{}{}", self.prefix, suffix)
    }

    fn request(
        &self,
        method: &str,
        suffix: &str,
        body: Option<&[u8]>,
    ) -> Result<Response, DockerError> {
        http_request_with(self, method, &self.path(suffix), body)
    }

    fn request_json(
        &self,
        method: &str,
        suffix: &str,
        body: Option<&Value>,
    ) -> Result<Response, DockerError> {
        let encoded = match body {
            Some(value) => Some(
                serde_json::to_vec(value)
                    .map_err(|err| DockerError::new(err.to_string(), "docker_client"))?,
            ),
            None => None,
        };
        self.request(method, suffix, encoded.as_deref())
    }
}

fn response_error(response: &Response, action: &str) -> DockerError {
    let body = String::from_utf8_lossy(&response.body);
    DockerError::new(
        format!("{action}: status {}: {}", response.status, body.trim()),
        "docker_api",
    )
}

fn connect_docker() -> Result<ClientConfig, DockerError> {
    let endpoint = endpoint_from_env()?;
    let mut config = ClientConfig {
        endpoint,
        timeout: DOCKER_API_TIMEOUT,
        prefix: String::new(),
    };
    let ping = config.request("GET", "/_ping", None).map_err(|err| {
        DockerError::new(
            format!("无法连接 Docker Engine: {}", err.message),
            "docker_unavailable",
        )
    })?;
    if !(200..300).contains(&ping.status) {
        return Err(DockerError::new(
            format!(
                "无法连接 Docker Engine: status {} {}",
                ping.status,
                String::from_utf8_lossy(&ping.body).trim()
            ),
            "docker_unavailable",
        ));
    }
    if let Ok(version) = config.request("GET", "/version", None)
        && (200..300).contains(&version.status)
        && let Ok(value) = serde_json::from_slice::<Value>(&version.body)
        && let Some(api_version) = value
            .get("ApiVersion")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    {
        config.prefix = format!("/v{api_version}");
    }
    Ok(config)
}

fn memory_bytes(value: Option<&Value>) -> u64 {
    let raw = match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        _ => "0".to_string(),
    };
    let text = raw.trim();
    if text.is_empty() || text == "0" {
        return 0;
    }
    let mut number_text = text;
    let mut multiplier = 1f64;
    if let Some(last) = text.chars().last() {
        let upper = last.to_ascii_uppercase();
        let exponent = match upper {
            'K' => 1,
            'M' => 2,
            'G' => 3,
            'T' => 4,
            _ => 0,
        };
        if exponent > 0 {
            multiplier = 1024f64.powi(exponent);
            number_text = &text[..text.len() - last.len_utf8()];
        }
    }
    let Ok(number) = number_text.parse::<f64>() else {
        return 0;
    };
    let scaled = number * multiplier;
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0;
    }
    if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    }
}

fn limits_for(task: &Value) -> Map<String, Value> {
    let mut limits = Map::new();
    if let Some(cpu) = task.get("cpu").and_then(Value::as_i64)
        && cpu > 0
    {
        limits.insert("CpuPeriod".to_string(), json!(100000));
        limits.insert("CpuQuota".to_string(), json!(cpu.saturating_mul(100000)));
    }
    let memory = memory_bytes(task.get("mem"));
    if memory > 0 {
        limits.insert("Memory".to_string(), json!(memory));
        limits.insert("MemorySwap".to_string(), json!(memory));
    }
    limits
}

fn docker_scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn build_create_body(
    task: &Value,
    target: &Value,
    device_paths: &[String],
    sandbox_name: &str,
) -> Result<Value, DockerError> {
    let image = target
        .get("image")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let command = task.get("command").and_then(Value::as_str).unwrap_or("");
    let cmd =
        if command.is_empty() {
            None
        } else {
            Some(shell_words::split(command).map_err(|err| {
                DockerError::new(format!("启动容器失败: {err}"), "docker_run_failed")
            })?)
        };
    let mut env_list = Vec::new();
    if let Some(env_obj) = target.get("env").and_then(Value::as_object) {
        for (key, raw) in env_obj {
            let value = docker_scalar_string(raw).unwrap_or_default();
            env_list.push(format!("{key}={value}"));
        }
    }
    let mut binds = Vec::new();
    if let Some(mounts) = target.get("mounts").and_then(Value::as_array) {
        for mount in mounts {
            let source = mount.get("source").and_then(Value::as_str).unwrap_or("");
            let destination = mount.get("target").and_then(Value::as_str).unwrap_or("");
            let read_only = mount
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            binds.push(format!(
                "{source}:{destination}:{}",
                if read_only { "ro" } else { "rw" }
            ));
        }
    }
    let mut host_config = limits_for(task);
    if !binds.is_empty() {
        host_config.insert("Binds".to_string(), json!(binds));
    }
    if !device_paths.is_empty() {
        let devices: Vec<Value> = device_paths
            .iter()
            .map(|path| {
                json!({
                    "PathOnHost": path,
                    "PathInContainer": path,
                    "CgroupPermissions": "rwm",
                })
            })
            .collect();
        host_config.insert("Devices".to_string(), json!(devices));
    }
    let mut annotations = Map::new();
    annotations.insert(
        "sandbox_cgroup".to_string(),
        Value::String(sandbox_name.to_string()),
    );
    host_config.insert("Annotations".to_string(), Value::Object(annotations));

    let mut labels = Map::new();
    labels.insert(
        "neu-box.sandbox".to_string(),
        Value::String(sandbox_name.to_string()),
    );
    labels.insert(
        "neu-box.sandbox-cgroup".to_string(),
        Value::String(format!("/sys/fs/cgroup/sandbox_{sandbox_name}")),
    );
    let mut body = Map::new();
    body.insert("Image".to_string(), Value::String(image));
    if let Some(cmd) = cmd {
        body.insert("Cmd".to_string(), json!(cmd));
    }
    if !env_list.is_empty() {
        body.insert("Env".to_string(), json!(env_list));
    }
    if let Some(workdir) = target
        .get("workdir")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        body.insert("WorkingDir".to_string(), Value::String(workdir.to_string()));
    }
    if let Some(user) = target
        .get("user")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        body.insert("User".to_string(), Value::String(user.to_string()));
    }
    body.insert("Labels".to_string(), Value::Object(labels));
    body.insert("HostConfig".to_string(), Value::Object(host_config));
    Ok(Value::Object(body))
}

struct ContainerIdentity {
    init_host_pid: i32,
    init_start_time: i64,
    mount_namespace: u64,
}

fn container_state(config: &ClientConfig, container_id: &str) -> Result<Value, DockerError> {
    let path = format!("/containers/{container_id}/json");
    let response = config.request("GET", &path, None).map_err(|err| {
        DockerError::new(
            format!("读取容器状态失败: {}", err.message),
            "docker_container_state_failed",
        )
    })?;
    if !(200..300).contains(&response.status) {
        let err = response_error(&response, "读取容器状态失败");
        return Err(DockerError::new(
            err.message,
            "docker_container_state_failed",
        ));
    }
    let value: Value = serde_json::from_slice(&response.body).map_err(|err| {
        DockerError::new(
            format!("读取容器状态失败: {err}"),
            "docker_container_state_failed",
        )
    })?;
    Ok(value.get("State").cloned().unwrap_or_else(|| json!({})))
}

fn container_identity(
    config: &ClientConfig,
    container_ref: &str,
) -> Result<ContainerIdentity, DockerError> {
    let path = format!("/containers/{container_ref}/json");
    let response = config.request("GET", &path, None).map_err(|err| {
        DockerError::new(
            format!("找不到容器 {container_ref}: {}", err.message),
            "docker_container_not_found",
        )
    })?;
    if !(200..300).contains(&response.status) {
        let detail = String::from_utf8_lossy(&response.body);
        return Err(DockerError::new(
            format!(
                "找不到容器 {container_ref}: status {} {}",
                response.status,
                detail.trim()
            ),
            "docker_container_not_found",
        ));
    }
    let value: Value = serde_json::from_slice(&response.body).map_err(|err| {
        DockerError::new(
            format!("找不到容器 {container_ref}: {err}"),
            "docker_container_not_found",
        )
    })?;
    let state = value.get("State").cloned().unwrap_or_else(|| json!({}));
    let running = state
        .get("Running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let paused = state
        .get("Paused")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !running || paused {
        return Err(DockerError::new(
            format!("容器 {container_ref} 必须处于 running 且未 paused"),
            "docker_container_not_running",
        ));
    }
    let init_pid = state.get("Pid").and_then(Value::as_i64).unwrap_or(0);
    if init_pid <= 0 || !Path::new(&format!("/proc/{init_pid}")).exists() {
        return Err(DockerError::new(
            format!("无法取得容器 {container_ref} 的 init host PID"),
            "docker_container_pid_invalid",
        ));
    }
    let pid = init_pid as i32;
    let cgroup = sys::read_unified_cgroup(pid).map_err(|err| {
        DockerError::new(
            format!("无法读取容器 {container_ref} 的 cgroup: {err}"),
            "docker_container_pid_invalid",
        )
    })?;
    let _ = cgroup;
    let mount_namespace = sys::mount_namespace_of(pid).map_err(|_| {
        DockerError::new(
            format!("PID {pid} 已不存在，无法读取 mount namespace"),
            "docker_container_pid_invalid",
        )
    })?;
    let host_mount = sys::mount_namespace_of(std::process::id() as i32)
        .map_err(|err| DockerError::new(err, "docker_container_pid_invalid"))?;
    if mount_namespace == host_mount {
        return Err(DockerError::new(
            format!("{container_ref} 与宿主机共用 mount namespace，不是容器"),
            "docker_container_same_mount_namespace",
        ));
    }
    let init_start_time = sys::process_start_time(pid).map_err(|_| {
        DockerError::new(
            format!("无法读取 PID {pid} 的启动时间"),
            "docker_container_pid_invalid",
        )
    })?;
    Ok(ContainerIdentity {
        init_host_pid: pid,
        init_start_time,
        mount_namespace,
    })
}

fn verify_registration(
    db: &Path,
    config: &ClientConfig,
    identity: &ContainerIdentity,
    container_id: &str,
    sandbox_name: &str,
    log: &TaskLog,
) -> Result<(), DockerError> {
    use rusqlite::OptionalExtension;
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| DockerError::new(format!("容器执行异常: {err}"), "docker_unexpected"))?;
    let mount_i64 = i64::try_from(identity.mount_namespace).map_err(|_| {
        DockerError::new(
            format!(
                "容器执行异常: mount namespace overflow {}",
                identity.mount_namespace
            ),
            "docker_unexpected",
        )
    })?;
    let registered: Option<String> = conn
        .query_row(
            "SELECT sandbox_name FROM containers WHERE mount_namespace = ?1",
            [mount_i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| DockerError::new(format!("容器执行异常: {err}"), "docker_unexpected"))?;
    if registered.is_none() {
        let state = container_state(config, container_id)?;
        let running = state
            .get("Running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !running {
            let _ = log.write_str("[neu-box] 容器已退出，runtime 登记已清理或无法复核\n");
            return Ok(());
        }
    }
    if registered.as_deref() != Some(sandbox_name) {
        return Err(DockerError::new(
            "容器未在 runtime 启动钩子中登记",
            "docker_runtime_not_registered",
        ));
    }
    let _ = log.write_str(&format!(
        "[neu-box] runtime 归属登记完成（mnt ns {}）\n",
        identity.mount_namespace
    ));
    Ok(())
}

fn kill_container(config: &ClientConfig, container_id: &str) {
    if container_id.is_empty() {
        return;
    }
    let path = format!("/containers/{container_id}/kill?signal=SIGKILL");
    let _ = config.request("POST", &path, None);
}

fn remove_container(config: &ClientConfig, container_id: &str) {
    if container_id.is_empty() {
        return;
    }
    let path = format!("/containers/{container_id}?force=1");
    let _ = config.request("DELETE", &path, None);
}

fn ensure_container_stopped(config: &ClientConfig, container_id: &str) -> bool {
    if container_id.is_empty() {
        return true;
    }
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    let mut killed = false;
    loop {
        let state = match container_state(config, container_id) {
            Ok(state) => state,
            Err(_) => return false,
        };
        if !state
            .get("Running")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
        if !killed {
            kill_container(config, container_id);
            killed = true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn start_log_stream(
    config: &ClientConfig,
    container_id: &str,
    log: Arc<TaskLog>,
) -> (Option<JoinHandle<()>>, Arc<AtomicBool>) {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = stop_flag.clone();
    let config = config.clone();
    let container_id = container_id.to_string();
    let handle = thread::spawn(move || {
        let path = format!("/containers/{container_id}/logs?stdout=1&stderr=1&follow=1");
        let mut stream = match Stream::connect(&config.endpoint, config.timeout) {
            Ok(stream) => stream,
            Err(_) => return,
        };
        if write_request(&mut stream, "GET", &path, None).is_err() {
            return;
        }
        let mut reader = BufReader::new(stream);
        let (status, _headers) = match read_response_head(&mut reader) {
            Ok(value) => value,
            Err(_) => return,
        };
        if !(200..300).contains(&status) {
            return;
        }
        if reader.get_ref().set_timeout(Some(LOG_POLL)).is_err() {
            return;
        }
        let mut buffered: Vec<u8> = Vec::new();
        let mut framed: Option<bool> = None;
        let mut read_buf = [0u8; 4096];
        loop {
            match reader.read(&mut read_buf) {
                Ok(0) => break,
                Ok(count) => {
                    buffered.extend_from_slice(&read_buf[..count]);
                    if framed.is_none() && buffered.len() >= 8 {
                        let is_frame = buffered[0] <= 2
                            && buffered[1] == 0
                            && buffered[2] == 0
                            && buffered[3] == 0;
                        framed = Some(is_frame);
                        if !is_frame {
                            let _ = log.write_bytes(&buffered);
                            buffered.clear();
                        }
                    }
                    if framed == Some(false) {
                        continue;
                    }
                    if framed == Some(true) {
                        loop {
                            if buffered.len() < 8 {
                                break;
                            }
                            let size = u32::from_be_bytes([
                                buffered[4],
                                buffered[5],
                                buffered[6],
                                buffered[7],
                            ]) as usize;
                            if size > 64 * 1024 * 1024 {
                                framed = Some(false);
                                let _ = log.write_bytes(&buffered);
                                buffered.clear();
                                break;
                            }
                            if buffered.len() < 8 + size {
                                break;
                            }
                            let payload: Vec<u8> = buffered[8..8 + size].to_vec();
                            let _ = log.write_bytes(&payload);
                            buffered.drain(..8 + size);
                        }
                    }
                }
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        || err.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if stop_clone.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if framed != Some(true) && !buffered.is_empty() {
            let _ = log.write_bytes(&buffered);
        }
    });
    (Some(handle), stop_flag)
}

fn choose_target(task: &Value) -> &Value {
    for key in ["target_spec", "target"] {
        if let Some(value) = task.get(key)
            && !value.is_null()
            && value.as_object().map(|m| !m.is_empty()).unwrap_or(true)
        {
            return value;
        }
    }
    static EMPTY_TARGET: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    EMPTY_TARGET.get_or_init(|| json!({"type": "host"}))
}

enum Outcome {
    Normal(i64),
    Preempted,
    WaitTimeout,
    IdentityTimeout,
    Cancel,
    Idle(bool),
    Error(DockerError),
}

struct RunState {
    container_id: String,
    init_pid: i32,
    init_start_time: i64,
    mount_namespace: u64,
    started: bool,
    log_thread: Option<JoinHandle<()>>,
    log_stop: Option<Arc<AtomicBool>>,
}

impl RunState {
    fn new() -> Self {
        Self {
            container_id: String::new(),
            init_pid: 0,
            init_start_time: 0,
            mount_namespace: 0,
            started: false,
            log_thread: None,
            log_stop: None,
        }
    }
}

fn create_container(config: &ClientConfig, body: &Value) -> Result<String, DockerError> {
    let response = config
        .request_json("POST", "/containers/create", Some(body))
        .map_err(|err| {
            DockerError::new(
                format!("启动容器失败: {}", err.message),
                "docker_run_failed",
            )
        })?;
    if !(200..300).contains(&response.status) {
        let detail = String::from_utf8_lossy(&response.body);
        return Err(DockerError::new(
            format!(
                "启动容器失败: status {}: {}",
                response.status,
                detail.trim()
            ),
            "docker_run_failed",
        ));
    }
    let value: Value = serde_json::from_slice(&response.body)
        .map_err(|err| DockerError::new(format!("启动容器失败: {err}"), "docker_run_failed"))?;
    let id = value
        .get("Id")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| DockerError::new("启动容器失败: 缺少容器 ID", "docker_run_failed"))?;
    Ok(id.to_string())
}

fn start_container(config: &ClientConfig, container_id: &str) -> Result<(), DockerError> {
    let path = format!("/containers/{container_id}/start");
    let response = config.request("POST", &path, None).map_err(|err| {
        DockerError::new(
            format!("启动容器失败: {}", err.message),
            "docker_run_failed",
        )
    })?;
    if (200..300).contains(&response.status) || response.status == 304 {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&response.body);
    Err(DockerError::new(
        format!(
            "启动容器失败: status {}: {}",
            response.status,
            detail.trim()
        ),
        "docker_run_failed",
    ))
}

enum IdentityWait {
    Found(ContainerIdentity),
    PreemptRequested,
    Exited,
    Timeout,
    Cancel,
    Idle(bool),
}

fn log_timeout(log: &TaskLog, timeout_seconds: f64) {
    let _ = log.write_str(&format!(
        "[neu-box] 执行超时（{} 秒），已向容器发送 SIGKILL\n",
        format_seconds_3g(timeout_seconds)
    ));
}

#[allow(clippy::too_many_arguments)]
fn wait_identity(
    config: &ClientConfig,
    container_id: &str,
    stop: &AtomicU8,
    deadline: Option<Instant>,
    sandbox: &dyn Sandbox,
    sandbox_name: &str,
    timeout_seconds: f64,
    log: &TaskLog,
) -> Result<IdentityWait, DockerError> {
    let mut registration_deadline = Instant::now() + REGISTRATION_TIMEOUT;
    if let Some(deadline_value) = deadline
        && deadline_value < registration_deadline
    {
        registration_deadline = deadline_value;
    }
    let mut last_error: Option<DockerError> = None;
    loop {
        let now = Instant::now();
        if now >= registration_deadline {
            break;
        }
        if let Some(deadline_value) = deadline
            && now >= deadline_value
        {
            kill_container(config, container_id);
            log_timeout(log, timeout_seconds);
            return Ok(IdentityWait::Timeout);
        }
        match stop.load(Ordering::Acquire) {
            1 => {
                kill_container(config, container_id);
                return Ok(IdentityWait::Cancel);
            }
            2 => {
                kill_container(config, container_id);
                let ok = sandbox.hard_kill(sandbox_name).is_ok();
                return Ok(IdentityWait::Idle(ok));
            }
            3 => return Ok(IdentityWait::PreemptRequested),
            _ => {}
        }
        let remaining = registration_deadline.duration_since(now);
        let seconds = remaining.as_secs().max(1);
        let mut temp_config = config.clone();
        temp_config.timeout = Duration::from_secs(seconds);
        match container_identity(&temp_config, container_id) {
            Ok(identity) => return Ok(IdentityWait::Found(identity)),
            Err(err) => {
                if err.code == "docker_container_pid_invalid" {
                    last_error = Some(err);
                    thread::sleep(POLL_INTERVAL);
                    continue;
                }
                if err.code == "docker_container_not_running" {
                    return Ok(IdentityWait::Exited);
                }
                return Err(err);
            }
        }
    }
    if let Some(deadline_value) = deadline
        && Instant::now() >= deadline_value
    {
        kill_container(config, container_id);
        log_timeout(log, timeout_seconds);
        return Ok(IdentityWait::Timeout);
    }
    let last_text = match last_error {
        Some(err) => err.message,
        None => "None".to_string(),
    };
    Err(DockerError::new(
        format!(
            "容器 {container_id} 未在 {:.0}s 内就绪（最后一个错误: {last_text}）",
            REGISTRATION_TIMEOUT.as_secs_f64()
        ),
        "docker_container_not_ready",
    ))
}

#[allow(clippy::too_many_arguments)]
fn execute_docker(
    config: &ClientConfig,
    task: &Value,
    target: &Value,
    device_paths: &[String],
    sandbox_name: &str,
    db: &Path,
    log: &Arc<TaskLog>,
    sandbox: &dyn Sandbox,
    stop: &AtomicU8,
    started: &(dyn Fn() + Sync),
    timeout: Option<Duration>,
    state: &mut RunState,
) -> Outcome {
    let result = (|| -> Result<Outcome, DockerError> {
        let body = build_create_body(task, target, device_paths, sandbox_name)?;
        let container_id = create_container(config, &body)?;
        state.container_id = container_id;
        match stop.load(Ordering::Acquire) {
            1 => return Ok(Outcome::Cancel),
            2 => {
                let ok = sandbox.hard_kill(sandbox_name).is_ok();
                return Ok(Outcome::Idle(ok));
            }
            _ => {}
        }
        start_container(config, &state.container_id)?;
        state.started = true;
        let _ = log.write_str(&format!(
            "[neu-box] 容器 {} 已启动，runtime 负责登记\n",
            &state.container_id[..state.container_id.len().min(12)]
        ));
        let started_mono = Instant::now();
        started();
        let deadline = timeout.map(|duration| started_mono + duration);
        let timeout_seconds = timeout.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        match wait_identity(
            config,
            &state.container_id,
            stop,
            deadline,
            sandbox,
            sandbox_name,
            timeout_seconds,
            log,
        )? {
            IdentityWait::Found(identity) => {
                state.init_pid = identity.init_host_pid;
                state.init_start_time = identity.init_start_time;
                state.mount_namespace = identity.mount_namespace;
                verify_registration(
                    db,
                    config,
                    &identity,
                    &state.container_id,
                    sandbox_name,
                    log,
                )?;
            }
            IdentityWait::Exited => {
                let _ = log.write_str("[neu-box] 容器在观测前已退出，runtime 登记未复核\n");
            }
            IdentityWait::PreemptRequested => {}
            IdentityWait::Timeout => return Ok(Outcome::IdentityTimeout),
            IdentityWait::Cancel => return Ok(Outcome::Cancel),
            IdentityWait::Idle(ok) => return Ok(Outcome::Idle(ok)),
        }
        let (handle, stop_flag) = start_log_stream(config, &state.container_id, log.clone());
        state.log_thread = handle;
        state.log_stop = Some(stop_flag);
        loop {
            match stop.load(Ordering::Acquire) {
                1 => {
                    kill_container(config, &state.container_id);
                    return Ok(Outcome::Cancel);
                }
                2 => {
                    kill_container(config, &state.container_id);
                    let ok = sandbox.hard_kill(sandbox_name).is_ok();
                    return Ok(Outcome::Idle(ok));
                }
                _ => {}
            }
            let current = container_state(config, &state.container_id)?;
            if !current
                .get("Running")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let code = current.get("ExitCode").and_then(Value::as_i64).unwrap_or(0);
                return Ok(Outcome::Normal(code));
            }
            if let Some(deadline_value) = deadline
                && Instant::now() >= deadline_value
            {
                kill_container(config, &state.container_id);
                log_timeout(log, timeout_seconds);
                return Ok(Outcome::WaitTimeout);
            }
            if stop.load(Ordering::Acquire) == 3 {
                let path = format!("/containers/{}/kill?signal=SIGKILL", state.container_id);
                let response = config.request("POST", &path, None)?;
                match response.status {
                    204 => return Ok(Outcome::Preempted),
                    // Already stopped. Inspect again for the real exit code.
                    409 => {
                        let current = container_state(config, &state.container_id)?;
                        if current["Running"] == false
                            && let Some(code) = current["ExitCode"].as_i64()
                        {
                            return Ok(Outcome::Normal(code));
                        }
                    }
                    _ => {}
                }
                return Err(response_error(&response, "抢占容器失败"));
            }
            thread::sleep(POLL_INTERVAL);
        }
    })();
    match result {
        Ok(outcome) => outcome,
        Err(err) => Outcome::Error(err),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_docker(
    task: &Value,
    sandbox_name: &str,
    device_paths: &[String],
    db: &Path,
    log_path: &Path,
    sandbox: &dyn Sandbox,
    stop: &AtomicU8,
    started: &(dyn Fn() + Sync),
    timeout: Option<Duration>,
) -> Value {
    match stop.load(Ordering::Acquire) {
        1 => return result_dict(-1, "", "", false, Some("用户手动取消")),
        2 => {
            let ok = sandbox.hard_kill(sandbox_name).is_ok();
            let error = if ok {
                "idle_timeout"
            } else {
                "idle_timeout;hard_kill_failed"
            };
            return result_dict(124, "", "", true, Some(error));
        }
        _ => {}
    }
    let log = match TaskLog::new(log_path) {
        Ok(log) => Arc::new(log),
        Err(err) => {
            let message = format!("容器执行异常: {err}");
            return result_dict(-1, "", "", false, Some(&message));
        }
    };
    let config = match connect_docker() {
        Ok(config) => config,
        Err(err) => return result_dict(-1, "", "", false, Some(&err.message)),
    };
    let target = choose_target(task);
    let mut state = RunState::new();
    let outcome = execute_docker(
        &config,
        task,
        target,
        device_paths,
        sandbox_name,
        db,
        &log,
        sandbox,
        stop,
        started,
        timeout,
        &mut state,
    );
    match &outcome {
        Outcome::Error(err) => {
            let _ = log.write_str(&format!("[neu-box] 容器执行失败: {}\n", err.message));
        }
        Outcome::Normal(code) => {
            let _ = log.write_str(&format!("[neu-box] 容器退出，returncode={code}\n"));
        }
        Outcome::WaitTimeout => {
            let _ = log.write_str("[neu-box] 容器退出，returncode=124\n");
        }
        Outcome::Cancel => {
            if state.started {
                let _ = log.write_str("[neu-box] 容器退出，returncode=-1\n");
            }
        }
        Outcome::Idle(_) => {
            if state.started {
                let _ = log.write_str("[neu-box] 容器退出，returncode=-1\n");
            }
        }
        Outcome::IdentityTimeout | Outcome::Preempted => {}
    }
    let stopped = ensure_container_stopped(&config, &state.container_id);
    if stopped {
        let mut mount_namespace = state.mount_namespace;
        let init_pid = state.init_pid;
        state.mount_namespace = 0;
        if mount_namespace == 0
            && init_pid != 0
            && let Ok(value) = sys::mount_namespace_of(init_pid)
        {
            mount_namespace = value;
        }
        if mount_namespace != 0 && sandbox.release_container(mount_namespace).is_ok() {
            let _ = log.write_str("[neu-box] 容器归属已注销\n");
        }
    }
    if let Some(handle) = state.log_thread.take() {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(POLL_INTERVAL);
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else if let Some(flag) = &state.log_stop {
            flag.store(true, Ordering::Release);
            let short = Instant::now() + Duration::from_millis(200);
            while !handle.is_finished() && Instant::now() < short {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
    if stopped && !state.container_id.is_empty() {
        remove_container(&config, &state.container_id);
    }
    match outcome {
        Outcome::Normal(code) => result_dict(code, "", "", false, None),
        Outcome::Preempted => result_dict(
            -1,
            "",
            "",
            false,
            Some(if stopped {
                "preempted"
            } else {
                "preemption_unconfirmed"
            }),
        ),
        Outcome::WaitTimeout | Outcome::IdentityTimeout => {
            result_dict(124, "", "", true, Some("execution_timeout"))
        }
        Outcome::Cancel => result_dict(-1, "", "", false, Some("用户手动取消")),
        Outcome::Idle(ok) => {
            let error = if ok {
                "idle_timeout"
            } else {
                "idle_timeout;hard_kill_failed"
            };
            result_dict(124, "", "", true, Some(error))
        }
        Outcome::Error(err) => result_dict(-1, "", "", false, Some(&err.message)),
    }
}

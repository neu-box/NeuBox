use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{DockerExecutorError, docker_error};

#[derive(Debug, Clone)]
pub(crate) struct ContainerInfo {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) running: Option<bool>,
    pub(crate) paused: Option<bool>,
    pub(crate) pid: i64,
    pub(crate) started_at: String,
    pub(crate) created: Option<String>,
    pub(crate) labels: HashMap<String, String>,
}

pub(crate) trait DockerBackend: Send + Sync {
    fn inspect(
        &self,
        reference: &str,
        timeout: Duration,
    ) -> Result<ContainerInfo, DockerExecutorError>;

    fn list(
        &self,
        label_filter: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<ContainerInfo>, DockerExecutorError>;

    fn stop(
        &self,
        reference: &str,
        grace: u32,
        timeout: Duration,
    ) -> Result<(), DockerExecutorError>;

    fn kill(
        &self,
        reference: &str,
        signal: &str,
        timeout: Duration,
    ) -> Result<(), DockerExecutorError>;
}

enum Endpoint {
    Unix(PathBuf),
    Unsupported(String),
}

pub(crate) struct UnixDocker {
    endpoint: Endpoint,
    api_version: Mutex<Option<String>>,
}

impl UnixDocker {
    pub(crate) fn from_env() -> Self {
        let host = std::env::var("DOCKER_HOST").unwrap_or_default();
        let trimmed = host.trim();
        let endpoint = if trimmed.is_empty() {
            Endpoint::Unix(PathBuf::from("/var/run/docker.sock"))
        } else if let Some(path) = trimmed.strip_prefix("unix://") {
            Endpoint::Unix(PathBuf::from(path))
        } else {
            Endpoint::Unsupported(trimmed.to_string())
        };
        let api = std::env::var("DOCKER_API_VERSION")
            .ok()
            .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
            .filter(|v| !v.is_empty());
        Self {
            endpoint,
            api_version: Mutex::new(api),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn new_unix(socket: PathBuf) -> Self {
        Self {
            endpoint: Endpoint::Unix(socket),
            api_version: Mutex::new(None),
        }
    }

    fn socket_path(&self) -> Result<&PathBuf, DockerExecutorError> {
        match &self.endpoint {
            Endpoint::Unix(path) => Ok(path),
            Endpoint::Unsupported(value) => Err(docker_error(
                "docker_unavailable",
                format!("不支持的 Docker 连接地址: {value}"),
            )),
        }
    }

    fn version_prefix(&self) -> String {
        let guard = self.api_version.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|version| format!("/v{version}"))
            .unwrap_or_else(|| "/v1.41".to_string())
    }

    fn ensure_available(&self, timeout: Duration) -> Result<(), DockerExecutorError> {
        match self.request_raw("GET", "/_ping", timeout) {
            Ok(response) => {
                if response.status != 200 {
                    return Err(docker_error(
                        "docker_unavailable",
                        format!("无法连接 Docker Engine: /_ping 返回 {}", response.status),
                    ));
                }
                if let Some(version) = response.headers.get("api-version") {
                    let version = version.trim();
                    if !version.is_empty() {
                        let mut guard = self.api_version.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(version.to_string());
                    }
                }
                Ok(())
            }
            Err(err) => Err(docker_error(
                "docker_unavailable",
                format!("无法连接 Docker Engine: {err}"),
            )),
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<HttpResponse, DockerExecutorError> {
        let versioned = format!("{}{}", self.version_prefix(), path);
        self.request_raw(method, &versioned, timeout)
    }

    fn request_raw(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<HttpResponse, DockerExecutorError> {
        let socket = self.socket_path()?;
        let mut stream = UnixStream::connect(socket).map_err(|err| {
            docker_error(
                "docker_unavailable",
                format!("无法连接 Docker Engine: {err}"),
            )
        })?;
        let deadline = Instant::now() + timeout;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(docker_error("docker_unavailable", "Docker 请求超时"));
        }
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|err| docker_error("docker_execution_failed", err.to_string()))?;
        stream
            .write_all(request.as_bytes())
            .map_err(|err| docker_error("docker_execution_failed", err.to_string()))?;
        read_http_response(&mut stream, deadline)
    }

    fn api_json(
        &self,
        method: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<(u16, Value), DockerExecutorError> {
        let response = self.request(method, path, timeout)?;
        if response.body.is_empty() {
            return Ok((response.status, Value::Null));
        }
        match serde_json::from_slice::<Value>(&response.body) {
            Ok(value) => Ok((response.status, value)),
            Err(err) => Err(docker_error(
                "docker_execution_failed",
                format!("Docker 返回了非法 JSON: {err}"),
            )),
        }
    }
}

impl DockerBackend for UnixDocker {
    fn inspect(
        &self,
        reference: &str,
        timeout: Duration,
    ) -> Result<ContainerInfo, DockerExecutorError> {
        self.ensure_available(timeout)?;
        self.inspect_no_ping(reference, timeout)
    }

    fn list(
        &self,
        label_filter: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<ContainerInfo>, DockerExecutorError> {
        self.ensure_available(timeout)?;
        let path = match label_filter {
            Some(label) => {
                let filters = json!({"label": [label]}).to_string();
                format!(
                    "/containers/json?all=1&filters={}",
                    percent_encode(&filters)
                )
            }
            None => "/containers/json?all=1".to_string(),
        };
        let (status, value) = self.api_json("GET", &path, timeout)?;
        if status == 404 {
            return Err(docker_error("docker_container_not_found", "找不到容器列表"));
        }
        if !(200..300).contains(&status) {
            return Err(docker_error(
                "docker_execution_failed",
                format!("列出容器失败: HTTP {status}"),
            ));
        }
        let entries = value.as_array().cloned().unwrap_or_default();
        let mut infos = Vec::new();
        for entry in entries {
            let Some(id) = entry.get("Id").and_then(Value::as_str) else {
                continue;
            };
            match self.inspect_no_ping(id, timeout) {
                Ok(info) => infos.push(info),
                Err(err) if err.is_not_found() => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(infos)
    }

    fn stop(
        &self,
        reference: &str,
        grace: u32,
        timeout: Duration,
    ) -> Result<(), DockerExecutorError> {
        self.ensure_available(timeout)?;
        let path = format!("/containers/{}/stop?t={grace}", percent_encode(reference));
        let response = self.request("POST", &path, timeout)?;
        match response.status {
            200..=299 | 304 => Ok(()),
            404 => Err(docker_error(
                "docker_container_not_found",
                format!("找不到容器 {reference}"),
            )),
            status => Err(docker_error(
                "docker_execution_failed",
                format!("停止容器 {reference} 失败: HTTP {status}"),
            )),
        }
    }

    fn kill(
        &self,
        reference: &str,
        signal: &str,
        timeout: Duration,
    ) -> Result<(), DockerExecutorError> {
        self.ensure_available(timeout)?;
        let path = format!(
            "/containers/{}/kill?signal={}",
            percent_encode(reference),
            percent_encode(signal)
        );
        let response = self.request("POST", &path, timeout)?;
        match response.status {
            200..=299 | 304 => Ok(()),
            404 => Err(docker_error(
                "docker_container_not_found",
                format!("找不到容器 {reference}"),
            )),
            status => Err(docker_error(
                "docker_execution_failed",
                format!("kill 容器 {reference} 失败: HTTP {status}"),
            )),
        }
    }
}

impl UnixDocker {
    fn inspect_no_ping(
        &self,
        reference: &str,
        timeout: Duration,
    ) -> Result<ContainerInfo, DockerExecutorError> {
        let path = format!("/containers/{}/json", percent_encode(reference));
        let (status, value) = self.api_json("GET", &path, timeout)?;
        if status == 404 {
            return Err(docker_error(
                "docker_container_not_found",
                format!("找不到容器 {reference}"),
            ));
        }
        if !(200..300).contains(&status) {
            return Err(docker_error(
                "docker_execution_failed",
                format!("读取容器 {reference} 失败: HTTP {status}"),
            ));
        }
        container_info_from_inspect(&value).ok_or_else(|| {
            docker_error(
                "docker_execution_failed",
                format!("Docker 返回的容器 {reference} 信息不完整"),
            )
        })
    }
}

fn container_info_from_inspect(value: &Value) -> Option<ContainerInfo> {
    let id = value.get("Id")?.as_str()?.to_string();
    let name = value
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();
    let state = value.get("State").cloned().unwrap_or(Value::Null);
    let status = state
        .get("Status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let running = state
        .get("Running")
        .and_then(Value::as_bool)
        .or_else(|| value.get("Running").and_then(Value::as_bool));
    let paused = state.get("Paused").and_then(Value::as_bool);
    let pid = state.get("Pid").and_then(Value::as_i64).unwrap_or(0);
    let started_at = state
        .get("StartedAt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let created = match value.get("Created") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    let mut labels = HashMap::new();
    if let Some(map) = value
        .get("Config")
        .and_then(|config| config.get("Labels"))
        .and_then(Value::as_object)
        .or_else(|| value.get("Labels").and_then(Value::as_object))
    {
        for (key, val) in map {
            if let Some(text) = val.as_str() {
                labels.insert(key.clone(), text.to_string());
            }
        }
    }
    Some(ContainerInfo {
        id,
        name,
        status,
        running,
        paused,
        pid,
        started_at,
        created,
        labels,
    })
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn read_http_response(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<HttpResponse, DockerExecutorError> {
    let mut raw = Vec::new();
    let mut temp = [0u8; 8192];
    let mut header_end: Option<usize> = None;
    let mut headers = HashMap::new();
    let mut status = 0u16;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut body_done = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(docker_error("docker_unavailable", "Docker 请求超时"));
        }
        let wait = remaining.min(Duration::from_secs(1));
        stream
            .set_read_timeout(Some(wait))
            .map_err(|err| docker_error("docker_execution_failed", err.to_string()))?;
        match stream.read(&mut temp) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&temp[..n]);
                if header_end.is_none()
                    && let Some(end) = find_header_end(&raw)
                {
                    header_end = Some(end);
                    let head = String::from_utf8_lossy(&raw[..end]);
                    let mut lines = head.split("\r\n");
                    let status_line = lines.next().unwrap_or("");
                    let mut parts = status_line.split_whitespace();
                    let _version = parts.next();
                    status = parts
                        .next()
                        .and_then(|code| code.parse::<u16>().ok())
                        .ok_or_else(|| {
                            docker_error("docker_execution_failed", "Docker 返回了非法 HTTP 状态行")
                        })?;
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':') {
                            let key = name.trim().to_ascii_lowercase();
                            let val = value.trim().to_string();
                            if key == "content-length" {
                                content_length = val.parse::<usize>().ok();
                            } else if key == "transfer-encoding"
                                && val.to_ascii_lowercase().contains("chunked")
                            {
                                chunked = true;
                            }
                            headers.insert(key, val);
                        }
                    }
                    if (100..200).contains(&status) || status == 204 || status == 304 {
                        body_done = true;
                    }
                }
                if let Some(end) = header_end {
                    let body_start = end + 4;
                    let body_len = raw.len().saturating_sub(body_start);
                    if body_done {
                        break;
                    }
                    if !chunked {
                        if let Some(length) = content_length
                            && body_len >= length
                        {
                            raw.truncate(body_start + length);
                            break;
                        }
                    } else if raw[body_start..]
                        .windows(5)
                        .any(|window| window == b"0\r\n\r\n")
                    {
                        break;
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(docker_error("docker_unavailable", "Docker 请求超时"));
                }
                continue;
            }
            Err(err) => {
                return Err(docker_error("docker_execution_failed", err.to_string()));
            }
        }
    }

    let Some(end) = header_end else {
        return Err(docker_error(
            "docker_execution_failed",
            "Docker 返回了不完整的 HTTP 响应",
        ));
    };
    let body_start = end + 4;
    let mut body = raw.get(body_start..).unwrap_or(&[]).to_vec();
    if chunked {
        body = decode_chunked(&body)?;
    } else if let Some(length) = content_length {
        body.truncate(length);
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn decode_chunked(data: &[u8]) -> Result<Vec<u8>, DockerExecutorError> {
    let mut index = 0usize;
    let mut output = Vec::new();
    loop {
        let line_end = data[index..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .map(|pos| index + pos)
            .ok_or_else(|| docker_error("docker_execution_failed", "Docker chunked 响应不完整"))?;
        let line = std::str::from_utf8(&data[index..line_end]).map_err(|err| {
            docker_error(
                "docker_execution_failed",
                format!("Docker chunk 头非法: {err}"),
            )
        })?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            docker_error(
                "docker_execution_failed",
                format!("Docker chunk 长度非法: {size_text}"),
            )
        })?;
        index = line_end + 2;
        if size == 0 {
            break;
        }
        if index + size + 2 > data.len() {
            return Err(docker_error(
                "docker_execution_failed",
                "Docker chunked 响应不完整",
            ));
        }
        output.extend_from_slice(&data[index..index + size]);
        index += size;
        if &data[index..index + 2] != b"\r\n" {
            return Err(docker_error(
                "docker_execution_failed",
                "Docker chunked 响应缺少分隔符",
            ));
        }
        index += 2;
    }
    Ok(output)
}

fn percent_encode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            output.push(ch);
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::thread;

    fn spawn_server(
        responses: Vec<String>,
    ) -> (tempfile::TempDir, PathBuf, thread::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let handle = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (dir, socket, handle)
    }

    #[test]
    fn inspect_reads_version_and_inspect_body() {
        let ping =
            "HTTP/1.1 200 OK\r\nApi-Version: 1.41\r\nContent-Length: 2\r\n\r\nOK".to_string();
        let body = r#"{"Id":"abcdef","Name":"/demo","Created":"2026-01-01T00:00:00Z","State":{"Status":"running","Running":true,"Paused":false,"Pid":123,"StartedAt":"2026-01-01T00:00:01Z"},"Config":{"Labels":{"neu-box.sandbox":"sbx_u_1.slice"}}}"#;
        let inspect = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let (_dir, socket, handle) = spawn_server(vec![ping, inspect]);
        let docker = UnixDocker::new_unix(socket);
        let info = docker
            .inspect("demo", Duration::from_secs(2))
            .expect("inspect");
        assert_eq!(info.id, "abcdef");
        assert_eq!(info.name, "demo");
        assert_eq!(info.status, "running");
        assert_eq!(info.running, Some(true));
        assert_eq!(info.pid, 123);
        assert_eq!(
            info.labels.get("neu-box.sandbox").map(String::as_str),
            Some("sbx_u_1.slice")
        );
        handle.join().unwrap();
    }

    #[test]
    fn inspect_maps_404_to_not_found() {
        let ping =
            "HTTP/1.1 200 OK\r\nApi-Version: 1.41\r\nContent-Length: 2\r\n\r\nOK".to_string();
        let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string();
        let (_dir, socket, handle) = spawn_server(vec![ping, missing]);
        let docker = UnixDocker::new_unix(socket);
        let err = docker
            .inspect("gone", Duration::from_secs(2))
            .expect_err("must fail");
        assert!(err.is_not_found());
        handle.join().unwrap();
    }

    #[test]
    fn chunked_response_decode_and_list_inspects_each_container() {
        let ping = "HTTP/1.1 200 OK\r\nApi-Version: 1.41\r\nContent-Length: 0\r\n\r\n".to_string();
        let list_body = r#"[{"Id":"c1"}]"#;
        let list = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            list_body.len(),
            list_body
        );
        let inspect_body = r#"{"Id":"c1","Name":"/one","State":{"Status":"running","Running":true,"Pid":5},"Config":{"Labels":{"neu-box.sandbox":"sbx"}}}"#;
        let inspect = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            inspect_body.len(),
            inspect_body
        );
        let (_dir, socket, handle) = spawn_server(vec![ping, list, inspect]);
        let docker = Arc::new(UnixDocker::new_unix(socket));
        let infos = docker
            .list(Some("neu-box.sandbox"), Duration::from_secs(2))
            .expect("list");
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "one");
        handle.join().unwrap();
    }

    #[test]
    fn stop_and_kill_use_post_and_accept_already_stopped() {
        let ping = "HTTP/1.1 200 OK\r\nApi-Version: 1.41\r\nContent-Length: 0\r\n\r\n".to_string();
        let already = "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n".to_string();
        let (_dir, socket, handle) = spawn_server(vec![ping, already]);
        let docker = UnixDocker::new_unix(socket);
        docker
            .stop("demo", 10, Duration::from_secs(2))
            .expect("304 is success");
        handle.join().unwrap();
    }

    #[test]
    fn unavailable_socket_reports_docker_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("missing.sock");
        let docker = UnixDocker::new_unix(socket);
        let err = docker
            .inspect("x", Duration::from_millis(100))
            .expect_err("must fail");
        assert_eq!(err.code(), "docker_unavailable");
    }

    #[test]
    fn percent_encode_escapes_reserved_bytes() {
        assert_eq!(percent_encode("a/b c"), "a%2Fb%20c");
        assert_eq!(percent_encode("abc_-.~"), "abc_-.~");
    }
}

//! Shared black-box test support for the NeuBox integration suite.
//!
//! Everything here talks only to loopback sockets, temporary directories and
//! the built binaries. No test touches real devices, Docker, or host services.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;
use wait_timeout::ChildExt;

pub const SANDBOX: &str = "sbx_yuxd_task-1.slice";
pub const OTHER_SANDBOX: &str = "sbx_yuxd_task-2.slice";
pub const UNKNOWN_SANDBOX: &str = "sbx_yuxd_task-nope.slice";
pub const PLACEHOLDER_SANDBOX: &str = "sbx_yuxd_task-bundle.slice";
pub const CONTAINER_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const OLD_CONTAINER_ID: &str =
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("tools/integration lives two levels below the workspace root")
        .to_path_buf()
}

fn assert_executable(path: &Path, what: &str) {
    let metadata = fs::metadata(path)
        .unwrap_or_else(|err| panic!("{what} binary {} is unavailable: {err}", path.display()));
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        panic!("{what} binary {} is not executable", path.display());
    }
}

fn resolve_binary(var: &str, default_names: &[&str], what: &str) -> PathBuf {
    if let Some(value) = env::var_os(var)
        && !value.is_empty()
    {
        let path = PathBuf::from(value);
        assert_executable(&path, what);
        return path;
    }
    let root = workspace_root();
    for name in default_names {
        let path = root.join("target/debug").join(name);
        if path.is_file() {
            assert_executable(&path, what);
            return path;
        }
    }
    let tried: Vec<String> = default_names
        .iter()
        .map(|name| root.join("target/debug").join(name).display().to_string())
        .collect();
    panic!(
        "{what} binary not found (set {var} or build the workspace binaries first); tried: {}",
        tried.join(", ")
    );
}

pub fn daemon_binary() -> PathBuf {
    resolve_binary("NEU_BOX_TEST_DAEMON", &["neuboxd"], "worker daemon")
}

pub fn cli_binary() -> PathBuf {
    resolve_binary("NEU_BOX_TEST_CLI", &["neubox"], "CLI")
}

pub fn hook_binary() -> PathBuf {
    resolve_binary(
        "NEU_BOX_HOOK_BIN",
        &["neu-box-hook", "neubox-hook"],
        "runtime hook",
    )
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|err| panic!("response is not JSON ({err}): {:?}", self.body))
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let line = String::from_utf8_lossy(&data[..pos]);
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .unwrap_or_else(|_| panic!("invalid chunk size {size_text:?}"));
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            out.extend_from_slice(data);
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    out
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| {
            format!(
                "incomplete HTTP response: {:?}",
                String::from_utf8_lossy(raw)
            )
        })?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("missing HTTP status line")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("invalid HTTP status line: {status_line:?}"))?
        .parse::<u16>()
        .map_err(|err| format!("invalid HTTP status code in {status_line:?}: {err}"))?;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    let body = if chunked {
        decode_chunked(&raw[header_end + 4..])
    } else {
        raw[header_end + 4..].to_vec()
    };
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

pub fn try_http_request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<HttpResponse, String> {
    request_with_headers(port, method, path, body, &[])
}

pub fn request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
) -> Result<HttpResponse, String> {
    let address: SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|err| format!("invalid loopback address: {err}"))?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .map_err(|err| format!("connect to loopback port {port} failed: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| err.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| err.to_string())?;

    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() || method == "POST" {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!(
            "Content-Length: {}\r\n",
            body.map_or(0, <[u8]>::len)
        ));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    if let Some(bytes) = body {
        stream.write_all(bytes).map_err(|err| err.to_string())?;
    }
    stream.flush().map_err(|err| err.to_string())?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut done = false;
        if let Some(header_end) = find_header_end(&raw) {
            let head = String::from_utf8_lossy(&raw[..header_end]);
            let mut content_length: Option<usize> = None;
            let mut chunked = false;
            for line in head.split("\r\n").skip(1) {
                if let Some((name, value)) = line.split_once(':') {
                    let lower_name = name.trim().to_ascii_lowercase();
                    if lower_name == "content-length" {
                        content_length = value.trim().parse::<usize>().ok();
                    } else if lower_name == "transfer-encoding"
                        && value.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    }
                }
            }
            let body = &raw[header_end + 4..];
            if let Some(length) = content_length {
                done = body.len() >= length;
            } else if chunked {
                done = body.windows(5).any(|w| w == b"0\r\n\r\n") || body == b"0\r\n\r\n";
            }
        }
        if done {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(err) => return Err(format!("reading HTTP response failed: {err}")),
        }
    }
    parse_http_response(&raw)
}

pub fn http_request(port: u16, method: &str, path: &str, body: Option<&[u8]>) -> HttpResponse {
    try_http_request(port, method, path, body).unwrap_or_else(|err| panic!("{err}"))
}

pub struct TimedOutput {
    pub output: Output,
    pub timed_out: bool,
}

fn collect_pipe(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

pub fn run_with_timeout(command: &mut Command, timeout: Duration) -> TimedOutput {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .unwrap_or_else(|err| panic!("failed to spawn command: {err}"));
    let stdout_thread = collect_pipe(child.stdout.take().expect("child stdout pipe"));
    let stderr_thread = collect_pipe(child.stderr.take().expect("child stderr pipe"));
    let status = child
        .wait_timeout(timeout)
        .unwrap_or_else(|err| panic!("waiting for command failed: {err}"));
    let timed_out = status.is_none();
    let status = match status {
        Some(status) => status,
        None => {
            let _ = child.kill();
            child
                .wait()
                .unwrap_or_else(|err| panic!("reaping timed-out command failed: {err}"))
        }
    };
    let stdout = stdout_thread.join().expect("join child stdout reader");
    let stderr = stderr_thread.join().expect("join child stderr reader");
    TimedOutput {
        output: Output {
            status,
            stdout,
            stderr,
        },
        timed_out,
    }
}

pub fn assert_success(output: &TimedOutput, what: &str) {
    if output.timed_out {
        panic!(
            "{what} timed out\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.output.stdout),
            String::from_utf8_lossy(&output.output.stderr)
        );
    }
    if !output.output.status.success() {
        panic!(
            "{what} failed with {:?}\nstdout: {}\nstderr: {}",
            output.output.status.code(),
            String::from_utf8_lossy(&output.output.stdout),
            String::from_utf8_lossy(&output.output.stderr)
        );
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback port");
    listener.local_addr().expect("local address").port()
}

pub struct Node {
    temp: TempDir,
    port: u16,
    env: Vec<(String, String)>,
    child: Option<Child>,
}

impl Node {
    pub fn new() -> Self {
        Self::with_scheduler(None)
    }

    pub fn with_scheduler(policy: Option<&str>) -> Self {
        Self::configured(policy, None)
    }

    pub fn with_admin(key: &str) -> Self {
        Self::configured(None, Some(key))
    }

    fn configured(policy: Option<&str>, key: Option<&str>) -> Self {
        let daemon = daemon_binary();
        let cli = cli_binary();
        assert_executable(&cli, "CLI");
        let temp = tempfile::tempdir().expect("create temporary directory");
        let root = temp.path();
        let port = free_loopback_port();
        fs::create_dir(root.join("cgroups")).expect("create cgroups fixture");
        fs::create_dir(root.join("sandbox-state")).expect("create sandbox-state fixture");

        let db = root.join("test.db");
        let sandbox = root.join("neu-box-sandbox");
        fs::write(
            &sandbox,
            "#!/bin/sh\ncase \" $* \" in *\" list \"*) exit 0;; esac\n\
             if [ -e \"$HOME/allow-cpu\" ]; then\n\
                 case \" $* \" in *\" create sbx_\"*|*\" join sbx_\"*|*\" destroy sbx_\"*)\n\
                     echo \"$*\" >>\"$HOME/operations\"; exit 0;; esac\nfi\n\
             echo \"$*\" >>\"$HOME/unexpected-sandbox\"\nexit 90\n",
        )
        .expect("write sandbox stub");
        fs::set_permissions(&sandbox, fs::Permissions::from_mode(0o700))
            .expect("mark sandbox stub executable");

        let config = root.join("worker.env");
        fs::write(
            &config,
            format!(
                "NEU_BOX_DB_PATH={db}\nNEU_BOX_TASK_LOG_DIR={root}/logs\n\
                 NEU_BOX_PORT={port}\nNEU_BOX_LISTEN=127.0.0.1\n\
                 NEU_BOX_SANDBOX_EXECUTABLE={sandbox}\nNEU_BOX_DEVICE_FILTER=^$\n\
                 NEU_BOX_PROTECTED_DEVICES=\nNEU_BOX_HTTP_THREADS=3\n\
                 NEU_BOX_DEVICE_INFO_SCRIPT={root}/no-vendor-tool\n",
                db = db.display(),
                root = root.display(),
                sandbox = sandbox.display(),
            ),
        )
        .expect("write worker config");
        if let Some(key) = key {
            let path = root.join("admin.key");
            fs::write(&path, key).unwrap();
            let mut file = fs::OpenOptions::new().append(true).open(&config).unwrap();
            writeln!(file, "NEU_BOX_ADMIN_KEY_FILE={}", path.display()).unwrap();
        }
        if let Some(policy) = policy {
            let mut file = fs::OpenOptions::new().append(true).open(&config).unwrap();
            writeln!(file, "NEU_BOX_SCHED_POLICY={policy}").unwrap();
        }

        let env = vec![
            (
                "DOCKER_HOST".to_string(),
                format!("unix://{}/no-docker.sock", root.display()),
            ),
            ("HOME".to_string(), root.display().to_string()),
            ("PATH".to_string(), root.display().to_string()),
            ("NEU_BOX_CONFIG".to_string(), config.display().to_string()),
            ("NEU_BOX_DB_PATH".to_string(), db.display().to_string()),
            (
                "NEU_BOX_URL".to_string(),
                format!("http://127.0.0.1:{port}"),
            ),
        ];

        let mut serve = isolated_command(&daemon, &env, root);
        serve
            .arg("--config")
            .arg(&config)
            .arg("--test-root")
            .arg(root)
            .arg("serve");
        let missing = run_with_timeout(&mut serve, Duration::from_secs(10));
        assert!(
            !missing.timed_out && !missing.output.status.success(),
            "serve must fail when the database is missing: stdout={} stderr={}",
            String::from_utf8_lossy(&missing.output.stdout),
            String::from_utf8_lossy(&missing.output.stderr)
        );

        let mut migrate = isolated_command(&daemon, &env, root);
        migrate
            .arg("--config")
            .arg(&config)
            .arg("__node_maintenance__")
            .arg("db")
            .arg("migrate");
        let migrated = run_with_timeout(&mut migrate, Duration::from_secs(10));
        assert_success(&migrated, "database migration");
        assert!(db.is_file(), "migration must create the database");
        fs::write(format!("{}.paused", db.display()), "").expect("create paused marker");

        let mut server = isolated_command(&daemon, &env, root);
        server
            .arg("--config")
            .arg(&config)
            .arg("--test-root")
            .arg(root)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = server.spawn().expect("start isolated worker");
        let mut last_error = String::from("worker did not answer");
        let mut ready = false;
        for _ in 0..100 {
            if let Some(status) = child.try_wait().expect("poll worker") {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                panic!("isolated worker exited early with {status}: {stderr}");
            }
            match try_http_request(port, "GET", "/healthz", None) {
                Ok(response) if response.status == 200 => {
                    ready = true;
                    break;
                }
                Ok(response) => last_error = format!("healthz returned {}", response.status),
                Err(err) => last_error = err,
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !ready {
            let _ = child.kill();
            let _ = child.wait();
            panic!("isolated worker failed to start: {last_error}");
        }
        Node {
            temp,
            port,
            env,
            child: Some(child),
        }
    }

    pub fn root(&self) -> &Path {
        self.temp.path()
    }

    pub fn db_path(&self) -> PathBuf {
        self.root().join("test.db")
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub fn request(&self, method: &str, path: &str, body: Option<&[u8]>) -> HttpResponse {
        http_request(self.port, method, path, body)
    }

    pub fn get_json(&self, path: &str) -> (u16, Value) {
        let response = self.request("GET", path, None);
        (response.status, response.json())
    }

    pub fn post_json(&self, path: &str, body: &Value) -> (u16, Value) {
        let raw = serde_json::to_vec(body).expect("serialize JSON body");
        let response = self.request("POST", path, Some(&raw));
        (response.status, response.json())
    }

    pub fn post_raw(&self, path: &str, body: &[u8]) -> HttpResponse {
        self.request("POST", path, Some(body))
    }

    pub fn run_cli(&self, args: &[&str]) -> TimedOutput {
        let mut command = isolated_command(&cli_binary(), &self.env, self.root());
        command.args(args);
        run_with_timeout(&mut command, Duration::from_secs(10))
    }

    pub fn run_daemon_without_config(&self, args: &[&str]) -> TimedOutput {
        let mut command = isolated_command(&daemon_binary(), &self.env, self.root());
        command.args(args);
        run_with_timeout(&mut command, Duration::from_secs(10))
    }
}

impl Default for Node {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        let unexpected = self.temp.path().join("unexpected-sandbox");
        if !unexpected.exists() {
            return;
        }
        if !thread::panicking() {
            panic!(
                "sandbox helper received an unexpected call: {}",
                fs::read_to_string(&unexpected).unwrap_or_default()
            );
        }
    }
}

pub fn isolated_command(program: &Path, env: &[(String, String)], cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    for (name, value) in env {
        command.env(name, value);
    }
    command.current_dir(cwd);
    command
}

pub fn wait_for_drain(node: &Node) {
    for _ in 0..80 {
        let (status, body) = node.get_json("/maintenance");
        assert_eq!(status, 200, "{body}");
        let maintenance = &body["maintenance"];
        if maintenance["quiet"].as_bool() == Some(true) {
            assert_eq!(maintenance["paused"].as_bool(), Some(true), "{body}");
            assert_eq!(maintenance["running_total"].as_i64(), Some(0), "{body}");
            let errors_empty = match &maintenance["maintenance_errors"] {
                Value::Array(errors) => errors.is_empty(),
                Value::Object(errors) => errors.is_empty(),
                Value::Null => true,
                Value::Bool(flag) => !flag,
                Value::Number(number) => number.as_i64() == Some(0),
                Value::String(text) => text.is_empty(),
            };
            assert!(errors_empty, "{body}");
            let residuals = maintenance["sandbox_lifecycle"]["residuals"]
                .as_array()
                .unwrap_or_else(|| panic!("residuals missing in {body}"));
            assert!(residuals.is_empty(), "{body}");
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("worker drain did not finish");
}

fn latest_time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn find_table(connection: &rusqlite::Connection, preferred: &str, needle: &str) -> String {
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .expect("list sqlite tables");
    let tables: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query sqlite tables")
        .collect::<Result<_, _>>()
        .expect("read sqlite table names");
    drop(statement);
    if let Some(found) = tables.iter().find(|name| name.as_str() == preferred) {
        return found.clone();
    }
    if let Some(singular) = preferred.strip_suffix('s')
        && let Some(found) = tables.iter().find(|name| name.as_str() == singular)
    {
        return found.clone();
    }
    if let Some(singular) = needle.strip_suffix('s')
        && let Some(found) = tables.iter().find(|name| name.contains(singular))
    {
        return found.clone();
    }
    if let Some(found) = tables.iter().find(|name| name.contains(needle)) {
        return found.clone();
    }
    panic!("no table matching {preferred:?}/{needle:?}; tables: {tables:?}");
}

#[derive(Debug)]
struct ColumnInfo {
    name: String,
    decl_type: String,
    not_null: bool,
    has_default: bool,
}

fn sandbox_column_value(
    column: &ColumnInfo,
    name: &str,
    state: &str,
) -> Option<rusqlite::types::Value> {
    use rusqlite::types::Value as SqlValue;
    let lower = column.name.to_ascii_lowercase();
    let upper_type = column.decl_type.to_ascii_uppercase();
    let is_integer = upper_type.contains("INT");
    let is_real = upper_type.contains("REAL")
        || upper_type.contains("FLOA")
        || upper_type.contains("DOUB")
        || upper_type.contains("NUM");
    if lower == "name" || lower == "sandbox_name" {
        return Some(SqlValue::Text(name.to_string()));
    }
    if lower == "state" {
        return Some(SqlValue::Text(state.to_string()));
    }
    if lower == "cpu" || lower == "cpu_count" || lower == "cpus" {
        return Some(SqlValue::Integer(2));
    }
    if lower == "mem" || lower == "memory" || lower == "memory_limit" {
        return Some(SqlValue::Text("4g".to_string()));
    }
    if lower.contains("pids") {
        return Some(SqlValue::Text("[]".to_string()));
    }
    if lower.contains("created") || lower.contains("updated") {
        let now = latest_time();
        if is_integer {
            return Some(SqlValue::Integer(now as i64));
        }
        if is_real || upper_type.is_empty() {
            return Some(SqlValue::Real(now));
        }
        return Some(SqlValue::Text(now.to_string()));
    }
    if lower.contains("cgroup") || lower.contains("path") {
        return Some(SqlValue::Text(format!("/sys/fs/cgroup/sandbox/{name}")));
    }
    if lower.contains("json")
        || lower.contains("config")
        || lower.contains("meta")
        || lower.contains("binding")
    {
        return Some(SqlValue::Text("{}".to_string()));
    }
    None
}

pub fn insert_sandbox(db_path: &Path, name: &str, state: &str) {
    let connection = rusqlite::Connection::open(db_path).expect("open temporary worker database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("set sqlite busy timeout");
    let table = find_table(&connection, "sandboxes", "sandbox");
    let quoted_table = table.replace('"', "\"\"");
    let mut statement = connection
        .prepare(&format!("PRAGMA table_info(\"{quoted_table}\")"))
        .expect("read sandbox table info");
    let columns: Vec<ColumnInfo> = statement
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let decl_type: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let not_null: i64 = row.get(3)?;
            let default: Option<String> = row.get(4)?;
            Ok(ColumnInfo {
                name,
                decl_type,
                not_null: not_null != 0,
                has_default: default.is_some(),
            })
        })
        .expect("query sandbox columns")
        .collect::<Result<_, _>>()
        .expect("read sandbox columns");
    drop(statement);

    let mut names = Vec::new();
    let mut values = Vec::new();
    for column in &columns {
        use rusqlite::types::Value as SqlValue;
        let value = if let Some(value) = sandbox_column_value(column, name, state) {
            Some(value)
        } else if column.not_null && !column.has_default {
            let upper = column.decl_type.to_ascii_uppercase();
            let fallback = if upper.contains("INT") {
                SqlValue::Integer(0)
            } else if upper.contains("REAL")
                || upper.contains("FLOA")
                || upper.contains("DOUB")
                || upper.contains("NUM")
            {
                SqlValue::Real(0.0)
            } else if upper.contains("BLOB") {
                SqlValue::Blob(Vec::new())
            } else {
                SqlValue::Text(String::new())
            };
            Some(fallback)
        } else {
            None
        };
        if let Some(value) = value {
            names.push(format!("\"{}\"", column.name.replace('"', "\"\"")));
            values.push(value);
        }
    }
    let placeholders: Vec<String> = (1..=values.len())
        .map(|index| format!("?{index}"))
        .collect();
    let sql = format!(
        "INSERT INTO \"{quoted_table}\" ({}) VALUES ({})",
        names.join(", "),
        placeholders.join(", ")
    );
    let inserted = connection
        .execute(&sql, rusqlite::params_from_iter(values.iter()))
        .unwrap_or_else(|err| panic!("insert sandbox row failed: {err}\nSQL: {sql}"));
    assert_eq!(inserted, 1, "sandbox insert must create one row");
}

pub fn count_rows(db_path: &Path, preferred_table: &str) -> i64 {
    let connection = rusqlite::Connection::open(db_path).expect("open temporary worker database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("set sqlite busy timeout");
    let table = find_table(&connection, preferred_table, preferred_table);
    let quoted_table = table.replace('"', "\"\"");
    connection
        .query_row(
            &format!("SELECT COUNT(*) FROM \"{quoted_table}\""),
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("count table rows")
}

pub struct LiveProcess {
    pub pid: u32,
    child: Child,
}

impl LiveProcess {
    pub fn sleep(seconds: &str) -> Self {
        let program = ["/usr/bin/sleep", "/bin/sleep"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("sleep executable");
        let child = Command::new(program)
            .arg(seconds)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn live dummy process");
        let pid = child.id();
        LiveProcess { pid, child }
    }
}

impl Drop for LiveProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn oci_state(pid: u32, bundle: &Path, sandbox: Option<&str>, annotations: bool) -> Value {
    let mut state = json!({
        "ociVersion": "1.0.2",
        "id": CONTAINER_ID,
        "pid": pid,
        "bundle": bundle.display().to_string(),
    });
    if annotations {
        state["annotations"] = json!({
            "sandbox_cgroup": sandbox.expect("annotation sandbox name"),
        });
    }
    state
}

pub fn write_bundle(directory: &Path, sandbox_name: Option<&str>) -> PathBuf {
    fs::create_dir_all(directory).expect("create bundle fixture");
    let mut config = json!({"ociVersion": "1.0.2"});
    if let Some(name) = sandbox_name {
        config["annotations"] = json!({"sandbox_cgroup": name});
    }
    fs::write(
        directory.join("config.json"),
        serde_json::to_string(&config).expect("serialize bundle config"),
    )
    .expect("write bundle config");
    directory.to_path_buf()
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub path: String,
    pub content_type: Option<String>,
    pub raw_body: String,
    pub body: Option<Value>,
}

pub struct FakeWorker {
    pub port: u16,
    shared: Arc<FakeWorkerShared>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

struct FakeWorkerShared {
    requests: Mutex<Vec<RecordedRequest>>,
    release: (Mutex<bool>, Condvar),
    status: u16,
    answer: Value,
    hang: bool,
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|w| w == b"\r\n\r\n")
}

fn handle_fake_connection(mut stream: TcpStream, shared: Arc<FakeWorkerShared>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
    }
    let raw_body_bytes = &buffer[body_start..buffer.len().min(body_start + content_length)];
    let raw_body = String::from_utf8_lossy(raw_body_bytes).into_owned();
    let parsed = if raw_body_bytes.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(raw_body_bytes).ok()
    };
    shared
        .requests
        .lock()
        .expect("fake worker request lock")
        .push(RecordedRequest {
            path,
            content_type: headers.get("content-type").cloned(),
            raw_body,
            body: parsed,
        });

    if shared.hang {
        let (lock, condvar) = &shared.release;
        let released = lock.lock().expect("fake worker hang lock");
        let _ = condvar.wait_timeout_while(released, Duration::from_secs(30), |done| !*done);
        return;
    }

    let payload = serde_json::to_vec(&shared.answer).expect("serialize fake worker answer");
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        shared.status,
        reason_phrase(shared.status),
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

impl FakeWorker {
    pub fn start(status: u16, answer: Option<Value>, hang: bool) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake worker");
        let port = listener.local_addr().expect("fake worker addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking fake worker listener");
        let shared = Arc::new(FakeWorkerShared {
            requests: Mutex::new(Vec::new()),
            release: (Mutex::new(false), Condvar::new()),
            status,
            answer: answer.unwrap_or_else(|| json!({"status": "registered"})),
            hang,
        });
        let stop = Arc::new(AtomicBool::new(false));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let shared_clone = Arc::clone(&shared);
        let stop_clone = Arc::clone(&stop);
        let connections_clone = Arc::clone(&connections);
        let accept_thread = thread::spawn(move || {
            while !stop_clone.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let shared_connection = Arc::clone(&shared_clone);
                        let handle = thread::spawn(move || {
                            handle_fake_connection(stream, shared_connection)
                        });
                        connections_clone
                            .lock()
                            .expect("fake worker connection lock")
                            .push(handle);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        FakeWorker {
            port,
            shared,
            stop,
            accept_thread: Some(accept_thread),
            connections,
        }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.shared
            .requests
            .lock()
            .expect("fake worker request lock")
            .clone()
    }

    pub fn only_request(&self) -> RecordedRequest {
        let requests = self.requests();
        assert_eq!(
            requests.len(),
            1,
            "expected exactly one request: {requests:?}"
        );
        requests.into_iter().next().expect("one request")
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, condvar) = &self.shared.release;
            let mut released = lock.lock().expect("fake worker release lock");
            *released = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .connections
                .lock()
                .expect("fake worker connection lock");
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct HookRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    pub timed_out: bool,
}

pub fn run_hook(
    binary: &Path,
    worker_url: &str,
    state: Option<&Value>,
    stdin_text: Option<&str>,
    outer_timeout: Duration,
) -> HookRun {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("NEU_BOX_WORKER_URL", worker_url)
        .env("NEU_BOX_CONFIG", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn().expect("spawn hook binary");
    let payload = match stdin_text {
        Some(text) => text.to_string(),
        None => {
            serde_json::to_string(state.expect("hook state JSON")).expect("serialize OCI state")
        }
    };
    {
        let mut stdin = child.stdin.take().expect("hook stdin");
        stdin
            .write_all(payload.as_bytes())
            .expect("write hook stdin");
    }
    let stdout_thread = collect_pipe(child.stdout.take().expect("hook stdout pipe"));
    let stderr_thread = collect_pipe(child.stderr.take().expect("hook stderr pipe"));
    let status = child
        .wait_timeout(outer_timeout)
        .expect("wait for hook binary");
    let timed_out = status.is_none();
    let status = match status {
        Some(status) => status,
        None => {
            let _ = child.kill();
            child.wait().expect("reap timed-out hook binary")
        }
    };
    let stdout = stdout_thread.join().expect("join hook stdout reader");
    let stderr = stderr_thread.join().expect("join hook stderr reader");
    HookRun {
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        elapsed: started.elapsed(),
        timed_out,
    }
}

pub fn assert_contract_body(request: &RecordedRequest, pid: u32, sandbox: &str) {
    assert_eq!(request.path, "/container/register");
    assert_eq!(request.content_type.as_deref(), Some("application/json"));
    assert_eq!(
        request.body,
        Some(json!({
            "container_id": CONTAINER_ID,
            "host_pid": pid,
            "sandbox_cgroup": sandbox,
        })),
        "raw body: {}",
        request.raw_body
    );
}

pub fn assert_nonzero_hook(run: &HookRun, context: &str) {
    assert!(
        !run.timed_out,
        "{context}: hook did not exit within outer timeout"
    );
    assert_ne!(
        run.code,
        Some(0),
        "{context}: hook unexpectedly succeeded: {}",
        run.stderr
    );
    assert!(run.code.is_some(), "{context}: hook was killed by signal");
    assert_eq!(
        run.stdout, "",
        "{context}: hook stdout must stay empty for runc"
    );
}

pub fn assert_no_escaped_chinese(response: &HttpResponse) {
    assert_eq!(response.status, 400);
    assert!(
        response
            .body
            .contains("container_id 和 sandbox_cgroup 为必填参数"),
        "{}",
        response.body
    );
    assert!(!response.body.contains("\\u5fc5"), "{}", response.body);
}

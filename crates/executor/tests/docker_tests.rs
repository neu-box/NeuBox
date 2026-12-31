use neubox_executor::{Sandbox, run};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct FakeSandbox {
    events: Mutex<Vec<String>>,
    hard_kill_fail: AtomicBool,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            hard_kill_fail: AtomicBool::new(false),
        })
    }
    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl Sandbox for FakeSandbox {
    fn join(&self, name: &str, pid: i32) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("join:{name}:{pid}"));
        Ok(())
    }
    fn hard_kill(&self, name: &str) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("hard_kill:{name}"));
        if self.hard_kill_fail.load(Ordering::Acquire) {
            anyhow::bail!("hard kill failed");
        }
        Ok(())
    }
    fn release_container(&self, mnt: u64) -> anyhow::Result<()> {
        self.events.lock().unwrap().push(format!("release:{mnt}"));
        Ok(())
    }
}

type Handler = dyn Fn(&str, &str, &[u8]) -> (u16, Vec<u8>) + Send + Sync;

struct Recorded {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut UnixStream) -> Option<Recorded> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            break;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(Recorded { method, path, body })
}

fn spawn_mock_docker(
    path: PathBuf,
    handler: Arc<Handler>,
) -> (Arc<AtomicBool>, JoinHandle<Vec<Recorded>>) {
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let handle = thread::spawn(move || {
        let mut recorded = Vec::new();
        while !stop_clone.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(mut request) = read_request(&mut stream) else {
                        continue;
                    };
                    let normalized_path = request
                        .path
                        .strip_prefix("/v1.41")
                        .unwrap_or(&request.path)
                        .to_string();
                    let (status, body) = handler(&request.method, &normalized_path, &request.body);
                    let reason = if status == 201 { "Created" } else { "OK" };
                    let head = format!(
                        "HTTP/1.0 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                    request.path = normalized_path;
                    recorded.push(request);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        recorded
    });
    (stop, handle)
}

struct EnvRestore {
    old: Option<std::ffi::OsString>,
}

impl EnvRestore {
    fn set_docker_host(value: &str) -> Self {
        let old = std::env::var_os("DOCKER_HOST");
        unsafe {
            std::env::set_var("DOCKER_HOST", value);
        }
        Self { old }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            if let Some(old) = &self.old {
                std::env::set_var("DOCKER_HOST", old);
            } else {
                std::env::remove_var("DOCKER_HOST");
            }
        }
    }
}

fn docker_task(source: &Path) -> Value {
    json!({
        "task_id": "deadbeef1234",
        "user_id": "1000",
        "command": "printf hello",
        "command_mode": "command",
        "cpu": 2,
        "mem": "1G",
        "target": {
            "type": "docker",
            "image": "repo:tag",
            "workdir": "/work",
            "env": {"A": "B"},
            "user": "1000:1000",
            "mounts": [
                {"source": source, "target": "/mnt/data", "read_only": false}
            ]
        },
        "effective_timeout_seconds": null
    })
}

#[test]
fn docker_mock_lifecycle_and_create_payload() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("data");
    std::fs::create_dir(&source).unwrap();
    let socket = dir.path().join("docker.sock");
    let container_id = "cid1234567890abcdef";
    let inspect = json!({
        "Id": container_id,
        "State": {
            "Running": false,
            "Paused": false,
            "Pid": 0,
            "ExitCode": 7,
            "StartedAt": "2024-01-01T00:00:00Z"
        }
    })
    .to_string()
    .into_bytes();
    let id_for_handler = container_id.to_string();
    let inspect_for_handler = inspect.clone();
    let handler = Arc::new(
        move |method: &str, path: &str, _body: &[u8]| -> (u16, Vec<u8>) {
            match (method, path) {
                ("GET", "/_ping") => (200, b"OK".to_vec()),
                ("GET", "/version") => (200, br#"{"ApiVersion":"1.41"}"#.to_vec()),
                ("POST", "/containers/create") => {
                    (201, json!({"Id": id_for_handler}).to_string().into_bytes())
                }
                ("POST", p) if p == format!("/containers/{container_id}/start") => (204, vec![]),
                ("GET", p) if p == format!("/containers/{container_id}/json") => {
                    (200, inspect_for_handler.clone())
                }
                ("GET", p) if p.starts_with(&format!("/containers/{container_id}/logs")) => {
                    let mut body = Vec::new();
                    body.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 5]);
                    body.extend_from_slice(b"hello");
                    body.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 5]);
                    body.extend_from_slice(b"error");
                    (200, body)
                }
                ("POST", p) if p.starts_with(&format!("/containers/{container_id}/kill")) => {
                    (204, vec![])
                }
                ("DELETE", p) if p == format!("/containers/{container_id}?force=1") => {
                    (204, vec![])
                }
                _ => (404, b"not found".to_vec()),
            }
        },
    );
    let (stop, server) = spawn_mock_docker(socket.clone(), handler);
    let _restore = EnvRestore::set_docker_host(&format!("unix://{}", socket.display()));
    let sandbox = FakeSandbox::new();
    let log_path = dir.path().join("task.log");
    let db_path = dir.path().join("db.sqlite");
    let stop_flag = AtomicU8::new(0);
    let started = Arc::new(AtomicUsize::new(0));
    let started_clone = started.clone();
    let callback = move || {
        started_clone.fetch_add(1, Ordering::AcqRel);
    };
    let task = docker_task(&source);
    let result = run(
        &task,
        "sbx_docker_deadbeef1234",
        &[
            "/dev/davinci0".to_string(),
            "/dev/davinci_manager".to_string(),
        ],
        &db_path,
        &log_path,
        sandbox.as_ref(),
        &stop_flag,
        &callback,
    )
    .unwrap();
    assert_eq!(started.load(Ordering::Acquire), 1);
    assert_eq!(result["returncode"], 7);
    assert_eq!(result["timed_out"], false);
    assert!(result["error"].is_null());
    assert_eq!(result["stdout"], "");
    assert_eq!(result["stderr"], "");
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("容器在观测前已退出，runtime 登记未复核"));
    assert!(log_text.contains("容器退出，returncode=7"));
    assert!(log_text.contains("hello"));
    assert!(log_text.contains("error"));
    stop.store(true, Ordering::Release);
    let requests = server.join().unwrap();
    let create = requests
        .iter()
        .find(|r| r.method == "POST" && r.path == "/containers/create")
        .unwrap();
    assert_eq!(create.path, "/containers/create");
    let payload: Value = serde_json::from_slice(&create.body).unwrap();
    assert_eq!(payload["Image"], "repo:tag");
    assert_eq!(payload["Cmd"], json!(["printf", "hello"]));
    assert_eq!(payload["Env"], json!(["A=B"]));
    assert_eq!(payload["WorkingDir"], "/work");
    assert_eq!(payload["User"], "1000:1000");
    assert_eq!(
        payload["Labels"]["neu-box.sandbox"],
        "sbx_docker_deadbeef1234"
    );
    assert_eq!(
        payload["Labels"]["neu-box.sandbox-cgroup"],
        "/sys/fs/cgroup/sandbox_sbx_docker_deadbeef1234"
    );
    let host_config = &payload["HostConfig"];
    assert_eq!(
        host_config["Annotations"]["sandbox_cgroup"],
        "sbx_docker_deadbeef1234"
    );
    assert_eq!(host_config["CpuPeriod"], 100000);
    assert_eq!(host_config["CpuQuota"], 200000);
    assert_eq!(host_config["Memory"], 1073741824);
    assert_eq!(host_config["MemorySwap"], 1073741824);
    assert_eq!(host_config["Devices"][0]["PathOnHost"], "/dev/davinci0");
    assert_eq!(
        host_config["Devices"][0]["PathInContainer"],
        "/dev/davinci0"
    );
    assert_eq!(host_config["Devices"][0]["CgroupPermissions"], "rwm");
    let bind = format!("{}:/mnt/data:rw", source.display());
    assert_eq!(host_config["Binds"], json!([bind]));
    assert!(
        requests
            .iter()
            .any(|r| r.method == "POST" && r.path.ends_with("/start"))
    );
    assert!(requests.iter().any(|r| r.method == "DELETE"));
    assert!(sandbox.events().iter().all(|e| !e.starts_with("release:")));
}

#[test]
fn docker_create_failure_cleans_up_without_start() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("docker.sock");
    let handler = Arc::new(|method: &str, path: &str, _body: &[u8]| -> (u16, Vec<u8>) {
        match (method, path) {
            ("GET", "/_ping") => (200, b"OK".to_vec()),
            ("GET", "/version") => (200, br#"{"ApiVersion":"1.41"}"#.to_vec()),
            ("POST", "/containers/create") => (500, b"boom".to_vec()),
            _ => (404, b"nope".to_vec()),
        }
    });
    let (stop, server) = spawn_mock_docker(socket.clone(), handler);
    let _restore = EnvRestore::set_docker_host(&format!("unix://{}", socket.display()));
    let sandbox = FakeSandbox::new();
    let source = dir.path().join("data");
    std::fs::create_dir(&source).unwrap();
    let log_path = dir.path().join("task.log");
    let result = run(
        &docker_task(&source),
        "sbx_docker_deadbeef1234",
        &[],
        &dir.path().join("db.sqlite"),
        &log_path,
        sandbox.as_ref(),
        &AtomicU8::new(0),
        &|| {},
    )
    .unwrap();
    assert_eq!(result["returncode"], -1);
    assert_eq!(result["timed_out"], false);
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("启动容器失败"), "error={error}");
    let log_text = std::fs::read_to_string(&log_path).unwrap();
    assert!(log_text.contains("容器执行失败"));
    stop.store(true, Ordering::Release);
    let requests = server.join().unwrap();
    assert!(!requests.iter().any(|r| r.path.ends_with("/start")));
}

#[test]
fn docker_unavailable_and_prestop() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("data");
    std::fs::create_dir(&source).unwrap();
    let missing_socket = dir.path().join("missing.sock");
    let _restore = EnvRestore::set_docker_host(&format!("unix://{}", missing_socket.display()));
    let sandbox = FakeSandbox::new();
    let result = run(
        &docker_task(&source),
        "sbx_docker_deadbeef1234",
        &[],
        &dir.path().join("db.sqlite"),
        &dir.path().join("task.log"),
        sandbox.as_ref(),
        &AtomicU8::new(0),
        &|| {},
    )
    .unwrap();
    assert_eq!(result["returncode"], -1);
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("无法连接 Docker Engine")
    );
    let idle = run(
        &docker_task(&source),
        "sbx_docker_deadbeef1234",
        &[],
        &dir.path().join("db.sqlite"),
        &dir.path().join("task2.log"),
        sandbox.as_ref(),
        &AtomicU8::new(2),
        &|| {},
    )
    .unwrap();
    assert_eq!(idle["returncode"], 124);
    assert_eq!(idle["timed_out"], true);
    assert_eq!(idle["error"], "idle_timeout");
    assert_eq!(sandbox.events().len(), 1);
    assert!(sandbox.events()[0].starts_with("hard_kill:"));
}

#[test]
fn docker_preemption_distinguishes_kill_from_concurrent_exit() {
    let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for response in [204, 409] {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("docker.sock");
        let running = AtomicBool::new(true);
        let handler = Arc::new(move |method: &str, path: &str, _: &[u8]| {
            match (method,path) {
                ("GET","/_ping") => (200,b"OK".to_vec()),
                ("GET","/version") => (200,br#"{"ApiVersion":"1.41"}"#.to_vec()),
                ("POST","/containers/create") => (201,br#"{"Id":"borrower"}"#.to_vec()),
                ("POST","/containers/borrower/start") => (204,vec![]),
                ("GET","/containers/borrower/json") => (200,json!({"State":{
                    "Running":running.load(Ordering::Acquire),"ExitCode":if response==204 {137} else {0}
                }}).to_string().into_bytes()),
                ("POST","/containers/borrower/kill?signal=SIGKILL") => {
                    running.store(false,Ordering::Release);
                    (response,vec![])
                }
                ("DELETE","/containers/borrower?force=1") => (204,vec![]),
                ("GET",p) if p.starts_with("/containers/borrower/logs") => (200,vec![]),
                _ => (404,vec![])
            }
        });
        let (stop, server) = spawn_mock_docker(socket.clone(), handler);
        let _restore = EnvRestore::set_docker_host(&format!("unix://{}", socket.display()));
        let flag = AtomicU8::new(0);
        let result = run(
            &docker_task(dir.path()),
            "sbx_docker_deadbeef1234",
            &[],
            &dir.path().join("db"),
            &dir.path().join("log"),
            FakeSandbox::new().as_ref(),
            &flag,
            &|| flag.store(3, Ordering::Release),
        )
        .unwrap();
        stop.store(true, Ordering::Release);
        let requests = server.join().unwrap();
        assert!(requests.iter().any(|r| r.method == "DELETE"));
        if response == 204 {
            assert_eq!(result["error"], "preempted");
        } else {
            assert!(result["error"].is_null());
            assert_eq!(result["returncode"], 0);
        }
    }
}

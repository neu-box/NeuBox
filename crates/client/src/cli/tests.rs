use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{App, StartedCommand};
use crate::api;

#[derive(Clone)]
struct SharedBuffer(Rc<RefCell<Vec<u8>>>);

impl SharedBuffer {
    fn new() -> Self {
        Self(Rc::new(RefCell::new(Vec::new())))
    }
    fn string(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).to_string()
    }
    fn reset(&self) {
        self.0.borrow_mut().clear();
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct MockRequest {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

impl MockRequest {
    fn query_param(&self, key: &str) -> Option<String> {
        url::form_urlencoded::parse(self.query.as_bytes())
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.to_string())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is JSON")
    }
}

struct MockResponse {
    status: u16,
    body: Vec<u8>,
}

impl MockResponse {
    fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&value).unwrap(),
        }
    }
    fn raw(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
        }
    }
}

struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    stop: Arc<AtomicBool>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let handler = Arc::new(handler);
        let join = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let request = read_request(stream.try_clone().unwrap());
                        let request = match request {
                            Some(request) => request,
                            None => continue,
                        };
                        recorded.lock().unwrap().push(request.clone());
                        let response = handler(request);
                        write_response(stream, response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://{}", address),
            requests,
            stop,
            join: Mutex::new(Some(join)),
        }
    }

    fn url(&self) -> &str {
        &self.url
    }

    fn requests(&self) -> Vec<MockRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.lock().unwrap().take() {
            let _ = join.join();
        }
    }
}

fn read_request(mut stream: TcpStream) -> Option<MockRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) => {
                data.extend_from_slice(&buffer[..count]);
                if let Some(position) = find_bytes(&data, b"\r\n\r\n") {
                    break position;
                }
            }
            Err(_) => return None,
        }
    };
    let header = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = header.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let body_start = header_end + 4;
    let mut body = data[body_start..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => body.extend_from_slice(&buffer[..count]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target, String::new()),
    };
    Some(MockRequest {
        method,
        path,
        query,
        body,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn write_response(mut stream: TcpStream, response: MockResponse) {
    let headers = format!(
        "HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        response.body.len()
    );
    let _ = stream.write_all(headers.as_bytes());
    let _ = stream.write_all(&response.body);
    let _ = stream.flush();
}

fn test_app(server_url: &str) -> (App<'static>, SharedBuffer, SharedBuffer) {
    let out = SharedBuffer::new();
    let err = SharedBuffer::new();
    let app = App::new_for_tests(server_url, Box::new(out.clone()), Box::new(err.clone()));
    (app, out, err)
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn run_cli(app: &mut App<'_>, args: &[&str]) -> i32 {
    let owned = strings(args);
    app.run(&owned)
}

#[derive(Clone, Default)]
struct RecordedCommand {
    path: String,
    argv: Vec<String>,
    env: Vec<String>,
}

#[derive(Clone)]
struct FakeNode {
    inner: Arc<Mutex<FakeNodeInner>>,
    health: Arc<MockServer>,
    _dir: Arc<TempDir>,
}

struct FakeNodeInner {
    daemon: String,
    config: String,
    legacy: String,
    commands: Vec<RecordedCommand>,
    codes: VecDeque<i32>,
    run_error: Option<String>,
    self_check: String,
    answers: BTreeMap<String, String>,
}

impl FakeNode {
    fn new() -> Self {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let daemon = dir.path().join("neuboxd");
        std::fs::write(&daemon, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = dir.path().join("worker.env");
        std::fs::write(&config, "NEU_BOX_PORT=59075\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o640)).unwrap();
        let health = Arc::new(MockServer::start(|_| {
            MockResponse::json(
                200,
                json!({
                    "status": "ok", "role": "worker", "api_version": 2,
                    "version": "0.5.0", "schema_version": 8
                }),
            )
        }));
        let legacy = dir.path().join("neuboxctl").to_string_lossy().to_string();
        Self {
            inner: Arc::new(Mutex::new(FakeNodeInner {
                daemon: daemon.to_string_lossy().to_string(),
                config: config.to_string_lossy().to_string(),
                legacy,
                commands: Vec::new(),
                codes: VecDeque::new(),
                run_error: None,
                self_check: r#"{"role":"worker","maintenance_mode":"embedded","capabilities":["node-local-maintenance"],"api_version":2,"schema_version":8}"#.to_string(),
                answers: BTreeMap::new(),
            })),
            health,
            _dir: dir,
        }
    }

    fn daemon(&self) -> String {
        self.inner.lock().unwrap().daemon.clone()
    }
    fn config(&self) -> String {
        self.inner.lock().unwrap().config.clone()
    }
    fn legacy(&self) -> String {
        self.inner.lock().unwrap().legacy.clone()
    }
    fn dir_path(&self) -> String {
        self._dir.path().to_string_lossy().to_string()
    }
    fn set_self_check(&self, value: &str) {
        self.inner.lock().unwrap().self_check = value.to_string();
    }
    fn set_codes(&self, codes: &[i32]) {
        self.inner.lock().unwrap().codes = codes.iter().copied().collect();
    }
    fn set_run_error(&self, error: Option<&str>) {
        self.inner.lock().unwrap().run_error = error.map(str::to_string);
    }
    fn set_answer(&self, prefix: &str, value: &str) {
        self.inner
            .lock()
            .unwrap()
            .answers
            .insert(prefix.to_string(), value.to_string());
    }
    fn record(&self, path: &str, argv: &[String], env: &[String]) -> Result<i32, String> {
        let mut inner = self.inner.lock().unwrap();
        inner.commands.push(RecordedCommand {
            path: path.to_string(),
            argv: argv.to_vec(),
            env: env.to_vec(),
        });
        if let Some(error) = &inner.run_error {
            return Err(error.clone());
        }
        Ok(inner.codes.pop_front().unwrap_or(0))
    }
    fn commands(&self) -> Vec<RecordedCommand> {
        self.inner.lock().unwrap().commands.clone()
    }
    fn joined(&self) -> Vec<String> {
        self.commands()
            .into_iter()
            .map(|command| command.argv.join(" "))
            .collect()
    }
    fn last(&self) -> RecordedCommand {
        self.commands().last().cloned().unwrap_or_default()
    }
    fn output(&self, path: &str, args: &[String]) -> Result<Vec<u8>, String> {
        let inner = self.inner.lock().unwrap();
        let key = args.join(" ");
        if key.contains("__node_maintenance__") {
            if inner.self_check.is_empty() {
                return Err("unknown command".to_string());
            }
            return Ok(inner.self_check.as_bytes().to_vec());
        }
        if let Some(value) = inner.answers.get(&key) {
            return Ok(value.as_bytes().to_vec());
        }
        if path == "systemctl" || path.ends_with("/systemctl") {
            for (prefix, value) in &inner.answers {
                if key.starts_with(prefix) {
                    return Ok(value.as_bytes().to_vec());
                }
            }
        }
        for (prefix, value) in &inner.answers {
            if key.starts_with(prefix) {
                return Ok(value.as_bytes().to_vec());
            }
        }
        Err("no such package".to_string())
    }
    fn clear_commands(&self) {
        self.inner.lock().unwrap().commands.clear();
    }
}

fn look_path_map(entries: &[(&str, &str)]) -> impl FnMut(&str) -> Result<String, String> + 'static {
    let map: BTreeMap<String, String> = entries
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    move |name| {
        if let Some(value) = map.get(name) {
            Ok(value.clone())
        } else {
            Err(format!("not found: {}", name))
        }
    }
}

fn node_app(
    fake: &FakeNode,
    look_path: &[(&str, &str)],
) -> (App<'static>, SharedBuffer, SharedBuffer) {
    let (mut app, out, err) = test_app("http://127.0.0.1:1");
    app.get_euid = Box::new(|| 0);
    let fake_env = fake.clone();
    app.environ = Some(Box::new(move || {
        let _ = &fake_env;
        vec!["PATH=/usr/bin".to_string()]
    }));
    let fake_run = fake.clone();
    app.run_fn = Box::new(move |path, argv, env| fake_run.record(path, argv, env));
    app.node = Some(super::node::NodeConfig {
        daemon: fake.daemon(),
        worker_config: fake.config(),
        legacy_control: vec![fake.legacy()],
        legacy_root: format!("{}/no-legacy-opt", fake.dir_path()),
        legacy_unit: "neu-box-worker.service".to_string(),
    });
    app.look_path = Box::new(look_path_map(look_path));
    let fake_output = fake.clone();
    let fake_probe = fake.clone();
    app.output_fn = Box::new(move |path, args| fake_output.output(path, args));
    app.probe_fn = Some(Box::new(move |path, args| fake_probe.output(path, args)));
    app.node_worker_client = Some(api::Client::new(fake.health.url()));
    (app, out, err)
}

#[test]
fn help_and_version_contracts() {
    let (mut app, out, err) = test_app("http://127.0.0.1:1");
    assert_eq!(run_cli(&mut app, &["--help"]), 0);
    assert!(err.string().is_empty());
    let main_help = out.string();
    for expected in [
        "neubox submit --wait --device-num 2 -- neubox docker run --rm",
        "neubox submit --wait --device-num 2 -- neubox docker start train-1 -a",
        "neubox submit --wait --device-num 2 --script - <<'SH'\nset -e\n",
        "\ndocker exec dev python /workspace/train.py\nSH\n",
        "neubox docker restart train-1",
        "\n        neubox docker status",
        "priority 1",
        "--timeout DURATION",
        "NEU_BOX_URL",
        "任务不会自动接管运行中容器",
        "硬截止",
        "900 秒",
    ] {
        assert!(main_help.contains(expected), "missing {expected}");
    }
    for forbidden in [
        "sandbox_cgroup",
        "__node_maintenance__",
        "NEU_BOX_NODE_ACTION",
        "help verbose",
    ] {
        assert!(!main_help.contains(forbidden), "stale help {forbidden}");
    }

    let routes: &[&[&str]] = &[
        &[],
        &["help"],
        &["-h"],
        &["--help"],
        &["docker", "help"],
        &["help", "docker"],
        &["docker", "--help"],
    ];
    for args in routes {
        out.reset();
        err.reset();
        assert_eq!(run_cli(&mut app, args), 0, "{args:?}");
        assert!(err.string().is_empty(), "{args:?}: {}", err.string());
        assert_eq!(out.string(), main_help, "route {args:?} differs");
    }

    out.reset();
    assert_eq!(run_cli(&mut app, &["--json", "version"]), 0);
    let value: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["api_version"], 2);
    assert!(
        value["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == "node-local-maintenance")
    );
}

#[test]
fn verbose_help_forms_are_rejected() {
    let rejected: &[&[&str]] = &[
        &["help", "verbose"],
        &["-h", "verbose"],
        &["--help", "verbose"],
        &["help", "docker", "verbose"],
        &["-h", "docker", "verbose"],
        &["--help", "docker", "verbose"],
        &["docker", "help", "verbose"],
        &["docker", "-h", "verbose"],
        &["docker", "--help", "verbose"],
        &["dk", "help", "verbose"],
        &["dk", "-h", "verbose"],
        &["dk", "--help", "verbose"],
    ];
    let (mut app, out, err) = test_app("http://127.0.0.1:1");
    app.look_path = Box::new(|_| panic!("must not resolve external programs"));
    app.exec_fn = Box::new(|_, _, _| panic!("must not execute external programs"));
    app.output_fn = Box::new(|_, _| panic!("must not run external programs"));
    app.run_fn = Box::new(|_, _, _| panic!("must not run external programs"));
    app.start_fn = Box::new(|_, _, _| panic!("must not start external programs"));
    app.probe_fn = Some(Box::new(|_, _| panic!("must not probe external programs")));
    for args in rejected {
        out.reset();
        err.reset();
        assert_eq!(run_cli(&mut app, args), 2, "{args:?}: {}", err.string());
        assert!(out.string().is_empty(), "{args:?}: {}", out.string());
        assert!(err.string().contains("用法:"), "{args:?}: {}", err.string());
        assert!(
            !err.string().contains("verbose"),
            "{args:?}: {}",
            err.string()
        );
    }
}

#[test]
fn help_completeness_covers_commands_aliases_options_and_env() {
    let (mut app, out, _) = test_app("http://127.0.0.1:1");
    assert_eq!(run_cli(&mut app, &["--help"]), 0);
    let help = out.string();
    for expected in [
        "neubox submit | sub",
        "neubox list | ls",
        "neubox tasks | t",
        "neubox result | res | log | l",
        "neubox wait | w",
        "neubox cancel | c",
        "neubox devices | dv",
        "neubox check | ck",
        "neubox docker | dk",
        "neubox node <status|setup|pause|resume|db|sandbox|test|update|help>",
        "neubox version | -v | --version",
        "neubox help | -h | --help [docker|node]",
        "acquire、a、shell、join、j、release、r、status、st",
        "interactive_terminal_removed",
        "-- <命令及参数...>",
        "--command",
        "--script FILE|-",
        "--image IMAGE",
        "--workdir PATH",
        "--container-user USER",
        "--project",
        "--mount SRC:DST[:ro|rw]",
        "--output HOST[:DST]",
        "--device ID",
        "--devices ID1,ID2,...",
        "--device-num N",
        "--cpu N",
        "--mem N",
        "--priority N",
        "--env KEY[=VALUE]",
        "--wait",
        "--timeout DURATION",
        "--history",
        "--since DURATION",
        "--all",
        "--sandboxes",
        "--task-id ID",
        "--hash ID",
        "--status STATUS",
        "--user USER",
        "-u USER",
        "--command REGEX",
        "--topk N | -k N",
        "--no-command",
        "--color | --no-color",
        "--health",
        "--interval DURATION",
        "--kind task|acquire",
        "--json",
        "neubox docker run <docker run 参数...>",
        "-a、--attach",
        "--detach-keys",
        "--checkpoint",
        "--checkpoint-dir",
        "neubox docker exec",
        "neubox docker status",
        "neubox docker restart",
        "--config PATH 或 --config=PATH",
        "--real-runc PATH",
        "--restart-docker",
        "--output-dir DIR",
        "--input FILE",
        "--skip-pause",
        "--managed-majors LIST",
        "--shared-devices LIST",
        "--protected-devices LIST",
        "--device-major MAJOR",
        "bind-container",
        "unbind-container",
        "--deployment-url URL",
        "--deployment-user USER",
        "--deployment-config PATH",
        "--deployment-manifest PATH",
        "--deployment-service UNIT",
        "--deployment-neubox",
        "--deployment-ctl PATH",
        "--task-timeout SECONDS",
        "--reaper-timeout SECONDS",
        "--collect-only",
        "-k EXPR",
        "-q、--quiet",
        "-v、--verbose",
        "--junit-xml PATH",
        "--junitxml PATH",
        "--self-check",
        "NEU_BOX_URL",
        "NEU_BOX_USER",
        "NO_COLOR",
        "TERM",
        "PATH",
        "NEU_BOX_CONFIG",
        "NEU_BOX_BACKUP_DIR",
        "NEU_BOX_COMMAND_TIMEOUT",
        "NEU_BOX_PORT",
        "硬截止",
        "900 秒",
        "未保存的结果或检查点可能丢失",
        "现有工作会中断",
        "低利用率",
    ] {
        assert!(help.contains(expected), "missing {expected}");
    }
    assert!(help.contains("不会根据 NEU_BOX_URL"));
    assert!(!help.contains("yuxd"));
    assert!(!help.contains("sandbox_cgroup"));
}

#[test]
fn help_documents_acceptance_clarifications() {
    let (mut app, out, _) = test_app("http://127.0.0.1:1");
    assert_eq!(run_cli(&mut app, &["--help"]), 0);
    let help = out.string();
    for expected in [
        "不是脱敏",
        "script、command_argv 等字段仍可能包含原始脚本",
        "日志中也可能出现原始命令或参数",
        "发生在未关联沙盒追加到列表",
        "带 --health 且显式给出 --task-id 或 --hash 时不会读取任务队列",
        "JSON 输出是任务健康行的紧凑数组",
        "每次变化输出一行紧凑 JSON 数组",
        "只接受 0 或 1，默认 0",
        "600 秒预热期",
        "900 秒利用率都不超过 1%",
        "即使 CPU 很忙",
        "不论 result.returncode",
        "本地 --timeout 超时退出 1",
        "completed 但返回码非 0 时退出 1",
        "--script FILE|-",
        "宿主机任务以 argv 形式提交命令并保留参数边界",
        "按 shell 风格转义后合并成一个",
        "不校验 role 或 schema_version",
        "docker run 会把容器命令的标准输出与标准错误直接转发到当前终端",
        "不能当作单一干净的 JSON 文档",
        "neubox docker | dk <run|start|restart|status|help>",
        "docker exec 是明确拒绝的入口",
        "一直等待现有工作结束",
        "不会强制杀死正在运行的任务",
        "排队中的任务会保留",
        "可能停止或重启 Worker 或容器",
        "不要假定 Worker 一定处于运行或暂停状态",
        "--restart-docker 请求 setup 在需要时重启 Docker",
        "应在维护窗口使用",
    ] {
        assert!(help.contains(expected), "missing {expected}");
    }
    for forbidden in [
        "--script FILE|-|...",
        "neubox docker | dk <run|start|restart|status|exec|help>",
        "只支持 run、start、restart、status、exec 和 help",
        "只有未加任何筛选、没有隐藏条目且未使用",
        "调度优先级，N 必须是非负整数",
        "任务 completed 且返回码为 0 时退出 0",
        "安装或 setup 失败时 Worker 保持暂停",
        "\n    special\n",
        "\n        neubox node setup\n",
        "\n        neubox node pause\n",
        "\n        neubox node resume\n",
        "\n        neubox node update /path/to/neubox.rpm\n",
    ] {
        assert!(!help.contains(forbidden), "stale help: {forbidden}");
    }
}

#[test]
fn protected_command_passthrough_after_double_dash() {
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let server = MockServer::start(move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/tasks");
        captured.lock().unwrap().push(request.json());
        MockResponse::json(202, json!({"task_id": "passthrough1"}))
    });
    let (mut app, out, err) = test_app(server.url());
    let command = strings(&[
        "neubox",
        "docker",
        "run",
        "--rm",
        "--help",
        "--json",
        "--no-command",
        "--timeout",
        "30m",
        "training:latest",
        "python",
        "train.py",
        "--",
        "--help",
    ]);
    let mut args = strings(&["submit", "--device-num", "2", "--"]);
    args.extend(command.clone());
    assert_eq!(app.run(&args), 0, "{}", err.string());
    let payload = received.lock().unwrap()[0].clone();
    assert_eq!(payload["command_argv"], json!(command));
    assert!(payload.get("command").is_none());
    assert!(payload.get("script").is_none());
    assert!(out.string().contains("passthrough1"));
    assert!(!out.string().contains("完整参考"));
    assert!(!out.string().contains("运行模型与安全边界"));
}

#[test]
fn print_json_decodes_escaped_unicode_exactly() {
    let (mut app, out, _) = test_app("http://127.0.0.1:1");
    app.print_json(br#"{"message":"\u5df2\u91ca\u653e"}"#)
        .unwrap();
    assert_eq!(out.string(), "{\n  \"message\": \"已释放\"\n}\n");
    out.reset();
    app.print_json(b"  \n").unwrap();
    assert_eq!(out.string(), "{}\n");
}

#[test]
fn worker_error_returns_nonzero() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            409,
            json!({"error": "already allocated", "code": "docker_container_pid_changed"}),
        )
    });
    let (mut app, _, err) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["list"]), 1);
    assert!(err.string().contains("http_status:"));
    assert!(err.string().contains("409"));
}

#[test]
fn retired_terminal_commands_stay_local() {
    let server = MockServer::start(|_| MockResponse::json(200, json!({})));
    for args in [
        vec!["acquire"],
        vec!["a", "--device-num", "2"],
        vec!["shell"],
        vec!["join", "sbx"],
        vec!["release"],
        vec!["status"],
    ] {
        let (mut app, out, err) = test_app(server.url());
        app.get_pid = Box::new(|| panic!("removed command must not read pid"));
        app.get_ppid = Box::new(|| panic!("removed command must not read ppid"));
        app.look_path = Box::new(|_| panic!("removed command must not resolve executables"));
        app.exec_fn = Box::new(|_, _, _| panic!("removed command must not exec"));
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
        assert!(out.string().is_empty());
        assert!(
            err.string().contains("interactive_terminal_removed")
                || err.string().contains("已移除")
        );
        assert!(err.string().contains("submit"));
    }
    assert!(server.requests().is_empty());

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    assert_eq!(run_cli(&mut app, &["--json", "status"]), 2);
    assert!(
        err.string()
            .contains("\"code\": \"interactive_terminal_removed\"")
    );
    assert!(err.string().contains("neubox tasks"));
}

#[test]
fn cancel_sends_unified_request_and_validates() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"status": "released", "sandbox_name": "sbx_yuxd_1.slice"}),
        )
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["cancel", "abc123", "--kind", "acquire"]),
        0,
        "{}",
        err.string()
    );
    let requests = server.requests();
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/tasks/abc123");
    assert_eq!(requests[0].query_param("kind").as_deref(), Some("acquire"));
    assert_eq!(requests[0].json()["host_pid"], 222);
    assert!(out.string().contains("cancelled"));
    assert!(out.string().contains("sbx_yuxd_1.slice"));

    for args in [
        vec!["cancel"],
        vec!["cancel", "x", "--kind", "bogus"],
        vec!["cancel", "x", "--nope"],
    ] {
        assert_eq!(run_cli(&mut app, &args), 2);
    }
}

#[test]
fn check_reports_compatibility_and_rejection() {
    let server = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({
                "status": "ok", "role": "worker", "api_version": 2,
                "version": "0.4.0", "schema_version": 3
            }),
        )
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["check"]), 0, "{}", err.string());
    assert!(out.string().contains("api_version:"));
    assert!(out.string().contains("compatible:"));
    assert!(out.string().contains("true"));

    let old = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"status": "ok", "role": "worker", "version": "0.2.1", "schema_version": 2}),
        )
    });
    let (mut app, _, err) = test_app(old.url());
    assert_eq!(run_cli(&mut app, &["check"]), 1);
    assert!(err.string().contains("error"));

    let incompatible = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"status": "ok", "role": "worker", "api_version": 0, "version": "0.3.0", "schema_version": 3}),
        )
    });
    let (mut app, _, _) = test_app(incompatible.url());
    assert_eq!(run_cli(&mut app, &["check"]), 1);
}

fn devices_fixture() -> Value {
    json!({
        "available": true, "reason": null, "vendor": "nvidia",
        "collected_at": 1_700_000_000.0, "age_seconds": 0.2, "stale": false,
        "reservations_known": true,
        "devices": [
            {
                "minor": 0, "path": "/dev/nvidia0", "device": "195:0",
                "vendor": "nvidia", "pci_bus_id": "3b:00.0", "uuid": "GPU-a",
                "numa_node": 0, "protected": true, "protected_idle": false,
                "npu_id": null, "chip_id": null,
                "vendor_visible": true, "busy": true, "scheduler_free": false,
                "memory_total_mb": 24576.0, "memory_used_mb": 1024.0,
                "memory_used_percent": 4.2, "utilization_percent": 37.0,
                "metrics_available": true, "mapping_certain": true,
                "identity_ambiguous": false,
                "processes_known": true, "processes_coverage": "compute",
                "processes": [
                    {"pid": 1234, "uid": 1000, "user": "alice", "name": "python", "alive": true, "memory_mb": 512.0},
                    {"pid": 1235, "uid": 1001, "user": null, "name": null, "alive": true, "memory_mb": null}
                ],
                "users": ["alice"],
                "reservations": [{"sandbox": "sbx_alice_task-1.slice", "owner": "alice", "kind": "task", "task_id": "task-1"}],
                "reservations_known": true
            },
            {
                "minor": 1, "path": "/dev/nvidia1", "device": "195:1",
                "vendor": "nvidia", "pci_bus_id": null, "uuid": null,
                "numa_node": null, "protected": false, "protected_idle": null,
                "npu_id": null, "chip_id": null,
                "vendor_visible": false, "busy": null, "scheduler_free": null,
                "memory_total_mb": null, "memory_used_mb": null,
                "memory_used_percent": null, "utilization_percent": null,
                "metrics_available": false, "mapping_certain": false,
                "identity_ambiguous": false,
                "processes_known": false, "processes_coverage": null,
                "processes": [], "users": [], "reservations": [],
                "reservations_known": true
            }
        ]
    })
}

#[test]
fn devices_show_metrics_users_reservations_and_unknowns() {
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/devices");
        assert_eq!(request.query_param("refresh").as_deref(), Some("1"));
        MockResponse::json(200, devices_fixture())
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["devices"]), 0, "{}", err.string());
    let output = out.string();
    for expected in [
        "devices:",
        "status:",
        "ok",
        "collected:",
        "card:",
        "195:0",
        "4.2%",
        "37.0%",
        "alice (pid 1234)",
        "uid 1001 (pid 1235)",
        "task-1",
        "protected, assigned",
        "NUMA 0",
    ] {
        assert!(output.contains(expected), "missing {expected} in {output}");
    }
    for wrong in ["0.0%", "unknown / unknown (unknown)", "users: none"] {
        assert!(!output.contains(wrong), "unexpected {wrong} in {output}");
    }
    assert!(output.matches("unknown").count() >= 3);

    let json_server = MockServer::start(|_| MockResponse::json(200, devices_fixture()));
    let (mut app, out, err) = test_app(json_server.url());
    assert_eq!(
        run_cli(&mut app, &["--json", "devices"]),
        0,
        "{}",
        err.string()
    );
    let body: Value = serde_json::from_str(&out.string()).unwrap();
    assert!(body["devices"][1]["memory_total_mb"].is_null());
    assert!(body["devices"][1]["scheduler_free"].is_null());
    assert_eq!(body["devices"][0]["scheduler_free"], false);
}

#[test]
fn devices_unavailable_and_worker_failure() {
    let server = MockServer::start(|_| {
        let mut fixture = devices_fixture();
        fixture["available"] = json!(false);
        fixture["reason"] = json!("vendor_unavailable");
        fixture["stale"] = json!(true);
        fixture["devices"] = json!([]);
        MockResponse::json(200, fixture)
    });
    let (mut app, out, _) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["devices"]), 0);
    assert!(out.string().contains("status: unknown"));
    assert!(out.string().contains("vendor_unavailable"));

    let failing =
        MockServer::start(|_| MockResponse::json(503, json!({"error": "设备采集暂不可用"})));
    let (mut app, _, err) = test_app(failing.url());
    assert_eq!(run_cli(&mut app, &["devices"]), 1);
    assert!(err.string().contains("设备采集暂不可用"));
}

#[test]
fn submit_builds_docker_and_host_payloads() {
    let received: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&received);
    let server = MockServer::start(move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/tasks");
        *captured.lock().unwrap() = Some(request.json());
        MockResponse::json(202, json!({"task_id": "abc123", "position": 2}))
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(
            &mut app,
            &[
                "submit",
                "--device",
                "1",
                "--device",
                "3",
                "--cpu",
                "4",
                "--mem",
                "8",
                "--image",
                "training-01",
                "--workdir",
                "/workspace",
                "--container-user",
                "root",
                "--env",
                "MODE=perf",
                "--",
                "python",
                "train.py",
            ]
        ),
        0,
        "{}",
        err.string()
    );
    let payload = received.lock().unwrap().clone().unwrap();
    assert_eq!(payload["device_num"], 0);
    assert_eq!(payload["device_ids"], json!(["1", "3"]));
    assert_eq!(payload["command"], "python train.py");
    assert!(payload.get("command_argv").is_none());
    assert_eq!(payload["target"]["type"], "docker");
    assert_eq!(payload["target"]["image"], "training-01");
    assert_eq!(payload["target"]["env"]["MODE"], "perf");
    assert_eq!(payload["target"]["workdir"], "/workspace");
    assert!(out.string().contains("task:"));
    assert!(out.string().contains("abc123"));
}

#[test]
fn submit_preserves_argv_boundaries_and_script_snapshot() {
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let server = MockServer::start(move |request| {
        captured.lock().unwrap().push(request.json());
        MockResponse::json(202, json!({"task_id": "argv1", "position": 1}))
    });
    let (mut app, _, err) = test_app(server.url());
    let want = strings(&[
        "neubox",
        "docker",
        "run",
        "--rm",
        "training:latest",
        "bash",
        "-c",
        "printf '%s\\n' '$HOME'",
        "",
        "a b",
    ]);
    let mut args = strings(&["submit", "--device-num", "2", "--"]);
    args.extend(want.clone());
    assert_eq!(app.run(&args), 0, "{}", err.string());
    let payload = received.lock().unwrap()[0].clone();
    assert_eq!(payload["command_argv"], json!(want));
    assert!(payload.get("command").is_none());
    assert!(payload.get("script").is_none());

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("train.sh");
    let script = "#!/bin/bash\nset -e\ncd /data/project\ncat <<'EOF'\n  $HOME  \nEOF\n";
    std::fs::write(&path, script).unwrap();
    let (mut app, _, err) = test_app(server.url());
    assert_eq!(
        app.run(&strings(&["submit", "--script", path.to_str().unwrap()])),
        0,
        "{}",
        err.string()
    );
    assert_eq!(received.lock().unwrap()[1]["script"], script);

    let (mut app, _, err) = test_app(server.url());
    app.input = Some(Box::new(std::io::Cursor::new(script.as_bytes().to_vec())));
    assert_eq!(
        run_cli(&mut app, &["submit", "--script", "-"]),
        0,
        "{}",
        err.string()
    );
    assert_eq!(received.lock().unwrap()[2]["script"], script);

    for args in [
        vec!["submit", "--script", "-", "--", "python", "train.py"],
        vec!["submit", "--image", "training:latest", "--script", "-"],
        vec!["submit", "--device-num", "1", "echo ok"],
    ] {
        let (mut app, _, _) = test_app("http://127.0.0.1:1");
        app.input = Some(Box::new(std::io::Cursor::new(Vec::new())));
        assert_eq!(run_cli(&mut app, &args), 2);
    }
}

#[test]
fn submit_host_context_and_mounts() {
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let server = MockServer::start(move |request| {
        captured.lock().unwrap().push(request.json());
        MockResponse::json(202, json!({"task_id": "host1", "position": 1}))
    });
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().to_string_lossy().to_string();
    let (mut app, _, err) = test_app(server.url());
    app.getwd = Box::new({
        let project = project.clone();
        move || Ok(project.clone())
    });
    assert_eq!(
        run_cli(
            &mut app,
            &[
                "submit",
                "--env",
                "NEUBOX_TEST_RUN=abc",
                "--",
                "python",
                "train.py"
            ]
        ),
        0,
        "{}",
        err.string()
    );
    let payload = received.lock().unwrap()[0].clone();
    assert_eq!(payload["target"]["type"], "host");
    assert_eq!(payload["target"]["workdir"], project);
    assert_eq!(payload["target"]["env"]["NEUBOX_TEST_RUN"], "abc");

    let output = temp.path().join("runs/exp1");
    let (mut app, _, err) = test_app(server.url());
    app.getwd = Box::new({
        let project = project.clone();
        move || Ok(project.clone())
    });
    assert_eq!(
        run_cli(
            &mut app,
            &[
                "submit",
                "--image",
                "training:latest",
                "--project",
                "--output",
                output.to_str().unwrap(),
                "--",
                "python",
                "train.py",
            ]
        ),
        0,
        "{}",
        err.string()
    );
    assert!(output.is_dir());
    let payload = received.lock().unwrap()[1].clone();
    assert_eq!(payload["target"]["workdir"], "/workspace");
    let mounts = payload["target"]["mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 2);
    assert_eq!(
        mounts[0],
        json!({"source": project, "target": "/workspace", "read_only": false})
    );
    assert_eq!(
        mounts[1],
        json!({"source": output.to_string_lossy(), "target": "/outputs", "read_only": false})
    );
}

#[test]
fn submit_defaults_priority_timeout_and_validation() {
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&received);
    let server = MockServer::start(move |request| {
        captured.lock().unwrap().push(request.json());
        MockResponse::json(
            202,
            json!({
                "task_id": "abc123", "position": 1, "priority": 1,
                "queue_position": {"priority": 1, "rank": 1},
                "timeout_seconds": 90, "effective_timeout_seconds": 60
            }),
        )
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(
            &mut app,
            &[
                "submit",
                "--device-num",
                "0",
                "--priority",
                "1",
                "--timeout",
                "90s",
                "--",
                "echo",
                "hi"
            ]
        ),
        0,
        "{}",
        err.string()
    );
    let payload = received.lock().unwrap()[0].clone();
    assert_eq!(payload["device_num"], 0);
    assert_eq!(payload["priority"], 1);
    assert_eq!(payload["timeout"], 90);
    assert_eq!(payload["device_ids"], Value::Null);
    assert!(out.string().contains("priority 1, rank 1"));
    assert!(out.string().contains("effective_timeout:"));

    received.lock().unwrap().clear();
    let (mut app, _, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["submit", "--", "echo", "hi"]),
        0,
        "{}",
        err.string()
    );
    let payload = received.lock().unwrap()[0].clone();
    assert_eq!(payload["device_num"], 1);
    assert_eq!(payload["priority"], 0);
    assert!(payload.get("timeout").is_none());

    for args in [
        vec![
            "submit",
            "--device-num",
            "1",
            "--device",
            "3",
            "--",
            "echo",
            "ok",
        ],
        vec![
            "submit",
            "--device-num",
            "1",
            "--timeout",
            "0",
            "--",
            "echo",
            "hi",
        ],
        vec![
            "submit",
            "--device-num",
            "1",
            "--timeout",
            "-1s",
            "--",
            "echo",
            "hi",
        ],
        vec![
            "submit",
            "--device-num",
            "1",
            "--timeout",
            "abc",
            "--",
            "echo",
            "hi",
        ],
        vec![
            "submit",
            "--device-num",
            "1",
            "--timeout",
            "1e999h",
            "--",
            "echo",
            "hi",
        ],
        vec![
            "submit",
            "--device-num",
            "1",
            "--priority",
            "-1",
            "--",
            "echo",
            "hi",
        ],
    ] {
        let (mut app, _, _) = test_app("http://127.0.0.1:1");
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
    }
}

#[test]
fn submit_wait_streams_submitted_task() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tasks" => MockResponse::json(202, json!({"task_id": "task-wait", "position": 1})),
        "/tasks/task-wait" => MockResponse::json(
            200,
            json!({
                "task_id": "task-wait", "status": "completed", "result": {"returncode": 0}
            }),
        ),
        "/tasks/task-wait/log" => MockResponse::json(
            200,
            json!({
                "data": "training done\n", "offset": 0, "total_size": 14
            }),
        ),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["submit", "--wait", "--", "python", "train.py"]),
        0,
        "{}",
        err.string()
    );
    assert!(out.string().contains("training done"));
}

fn tasks_queue_fixture(now: f64) -> Value {
    json!({
        "total_pending": 1,
        "queue": [
            {"task_id": "run-1", "user_id": "yuxd", "command": "python long.py",
             "status": "running", "created_at": now - 10.0 * 3600.0},
            {"task_id": "que-1", "user_id": "yuxd", "command": "echo hi",
             "status": "queued", "position": 1, "eta": 15,
             "queue_position": {"priority": 0, "rank": 1},
             "created_at": now - 3600.0},
            {"task_id": "ok-1", "user_id": "yuxd", "command": "echo ok",
             "status": "completed", "created_at": now - 7200.0, "finished_at": now - 1800.0},
            {"task_id": "old-1", "user_id": "yuxd", "command": "echo old",
             "status": "failed", "created_at": now - 50.0 * 3600.0,
             "finished_at": now - 40.0 * 3600.0},
            {"task_id": "notime-1", "user_id": "yuxd", "command": "echo ?",
             "status": "completed"}
        ]
    })
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn tasks_server() -> MockServer {
    MockServer::start(|request| match request.path.as_str() {
        "/tasks" => MockResponse::json(200, tasks_queue_fixture(now_secs())),
        "/sandbox/list" => MockResponse::json(200, json!({"sandboxes": []})),
        _ => MockResponse::json(404, json!({"error": "not found", "code": "not_found"})),
    })
}

#[test]
fn list_default_history_and_all_windows() {
    let server = tasks_server();
    let (mut app, out, _) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["list"]), 0);
    let text = out.string();
    for visible in ["run-1", "que-1", "priority 0, rank 1"] {
        assert!(text.contains(visible), "missing {visible}: {text}");
    }
    for hidden in ["ok-1", "old-1", "notime-1"] {
        assert!(!text.contains(hidden), "{hidden} should be hidden: {text}");
    }
    assert!(text.contains("hidden:"));
    assert!(text.contains("3"));

    out.reset();
    assert_eq!(run_cli(&mut app, &["list", "--history"]), 0);
    let text = out.string();
    for visible in ["run-1", "que-1", "ok-1", "notime-1"] {
        assert!(text.contains(visible), "missing {visible}: {text}");
    }
    assert!(!text.contains("old-1"));

    out.reset();
    assert_eq!(run_cli(&mut app, &["tasks", "--all"]), 0);
    let text = out.string();
    for visible in ["run-1", "que-1", "ok-1", "old-1", "notime-1"] {
        assert!(text.contains(visible), "missing {visible}: {text}");
    }
    assert!(!text.contains("hidden:"));

    out.reset();
    assert_eq!(run_cli(&mut app, &["tasks", "--since", "4h"]), 0);
    let text = out.string();
    assert!(text.contains("ok-1"));
    assert!(!text.contains("old-1"));
}

#[test]
fn tasks_list_filters_json_health_and_aliases() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tasks" => {
            if request.query_param("mode").is_some() {
                MockResponse::json(500, json!({"error": "unexpected"}))
            } else {
                let queue = json!({
                    "total_pending": 1,
                    "queue": [
                        {"task_id": "run-1", "user_id": "yuxd", "command": "python long.py",
                         "status": "running", "created_at": now_secs() - 36000.0, "eta": 7},
                        {"task_id": "que-1", "user_id": "yuxd", "command": "echo hi",
                         "status": "queued", "position": 1, "eta": 15,
                         "queue_position": {"priority": 0, "rank": 1}},
                        {"task_id": "ok-1", "user_id": "yuxd", "command": "echo ok",
                         "status": "completed", "created_at": now_secs() - 7200.0, "finished_at": now_secs() - 1800.0},
                        {"task_id": "notime-1", "user_id": "yuxd", "command": "echo ?", "status": "completed"}
                    ]
                });
                MockResponse::json(200, queue)
            }
        }
        "/sandbox/list" => MockResponse::json(200, json!({"sandboxes": []})),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, _) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["--json", "tasks"]), 0);
    let response: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(response["total_pending"], 1);
    let queue = response["queue"].as_array().unwrap();
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[1]["eta"], 15);

    let (mut app, out, _) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["--json", "tasks", "--all"]), 0);
    let response: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(response["queue"].as_array().unwrap().len(), 4);

    let args = [
        "tasks",
        "-u",
        "yuxd",
        "--status",
        "completed",
        "--command",
        "^echo ",
        "-k",
        "1",
        "--no-command",
    ];
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &args), 0, "{}", err.string());
    assert!(out.string().contains("ok-1"));
    assert!(!out.string().contains("command:"));
    assert!(!out.string().contains("notime-1"));
    out.reset();
    let mut json_args = strings(&["--json"]);
    json_args.extend(strings(&args));
    assert_eq!(app.run(&json_args), 0);
    let output: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(output["queue"].as_array().unwrap().len(), 1);
    assert_eq!(output["queue"][0]["task_id"], "ok-1");
    assert!(output["queue"][0].get("command").is_none());

    for args in [
        vec!["tasks", "--bogus"],
        vec!["tasks", "--since", "yesterday"],
    ] {
        let (mut app, _, err) = test_app("http://127.0.0.1:0");
        assert_eq!(run_cli(&mut app, &args), 2);
        assert!(!err.string().is_empty());
    }
}

#[test]
fn list_requested_devices_unlinked_sandboxes_and_health_skips_acquire() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tasks" => MockResponse::json(
            200,
            json!({
                "total_pending": 3,
                "queue": [
                    {"kind": "task", "id": "fixed-task", "status": "queued", "device_ids": ["234:0", "234:3"]},
                    {"kind": "acquire", "id": "fixed-acquire", "status": "queued", "device_ids": ["234:0"]},
                    {"kind": "task", "id": "auto-task", "status": "queued", "device_num": 8},
                    {"kind": "acquire", "id": "active-acquire", "status": "active", "device_ids": ["234:2"], "devices": ["234:2"]},
                    {"kind": "acquire", "id": "req-old", "status": "active", "user_id": "alice",
                     "sandbox_name": "sbx_alice_1.slice", "created_at": now_secs() - 4.0 * 3600.0}
                ]
            }),
        ),
        "/sandbox/list" => MockResponse::json(
            200,
            json!({
                "sandboxes": [
                    {"name": "sbx_alice_1.slice", "owner": "alice", "state": "ACTIVE"},
                    {"name": "sbx_bob_2.slice", "owner": "bob", "state": "ACTIVE"}
                ]
            }),
        ),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(run_cli(&mut app, &["list"]), 0, "{}", err.string());
    let text = out.string();
    for (id, devices) in [
        ("fixed-task", "requested 234:0, 234:3"),
        ("fixed-acquire", "requested 234:0"),
        ("auto-task", "requested 8"),
        ("active-acquire", "234:2"),
    ] {
        let block = text
            .split("\n\n")
            .find(|block| block.contains(id))
            .expect(id);
        assert!(block.contains(devices), "{id} missing {devices}: {block}");
        if id == "active-acquire" {
            assert!(!block.contains("requested"));
        }
    }
    assert!(text.contains("sbx_bob_2.slice"));
    assert_eq!(text.matches("sbx_alice_1.slice").count(), 1);
    assert!(text.contains("bob"));

    let health_server = MockServer::start(|request| match request.path.as_str() {
        "/tasks" => MockResponse::json(
            200,
            json!({
                "total_pending": 1,
                "queue": [
                    {"kind": "task", "id": "task-1", "task_id": "task-1", "user_id": "yuxd", "status": "queued", "command": "echo hi"},
                    {"kind": "acquire", "id": "acq-1", "status": "queued", "user_id": "yuxd"},
                    {"kind": "acquire", "id": "acq-2", "status": "active", "user_id": "bob"}
                ]
            }),
        ),
        "/tasks/task-1" => MockResponse::json(
            200,
            json!({
                "task_id": "task-1", "status": "running", "cpu": 2, "mem": "4G", "devices": ["234:0"]
            }),
        ),
        "/tasks/task-1/log" => {
            assert_eq!(request.query_param("tail").as_deref(), Some("1500"));
            MockResponse::raw(200, "line\n")
        }
        _ => {
            panic!("unexpected worker request for {}", request.path);
        }
    });
    let (mut app, out, err) = test_app(health_server.url());
    assert_eq!(
        run_cli(&mut app, &["--json", "tasks", "--health"]),
        0,
        "{}",
        err.string()
    );
    assert!(!out.string().contains("acq-"));
    assert!(out.string().contains("\"task_id\":\"task-1\""));
    assert!(out.string().contains("\"log_tail\":\"line\\n\""));
}

#[test]
fn result_prints_log_summary_and_json() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/tasks/abc123" => MockResponse::json(
            200,
            json!({
                "task_id": "abc123", "user_id": "yuxd", "command": "echo ok", "status": "completed",
                "cpu": 2, "mem": "4G", "device_num": 1, "devices": ["235:0"],
                "finished_at": 1_700_000_000, "result": {"returncode": 0, "timed_out": false}
            }),
        ),
        "/tasks/abc123/log" => MockResponse::raw(200, "hello\n"),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["result", "abc123"]),
        0,
        "{}",
        err.string()
    );
    for expected in [
        "hello",
        "state:",
        "completed",
        "return_code:",
        "devices:",
        "235:0",
        "cpu:",
        "memory:",
    ] {
        assert!(
            out.string().contains(expected),
            "missing {expected}: {}",
            out.string()
        );
    }
    out.reset();
    assert_eq!(run_cli(&mut app, &["--json", "result", "abc123"]), 0);
    let body: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(body["log"], "hello\n");
}

#[test]
fn wait_streams_logs_failures_and_snapshots() {
    let calls = Arc::new(Mutex::new(0usize));
    let call_state = Arc::clone(&calls);
    let offsets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let offset_state = Arc::clone(&offsets);
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/tasks/abc123" => {
            let mut count = call_state.lock().unwrap();
            *count += 1;
            if *count >= 2 {
                MockResponse::json(
                    200,
                    json!({"task_id": "abc123", "status": "completed", "result": {"returncode": 0}}),
                )
            } else {
                MockResponse::json(200, json!({"task_id": "abc123", "status": "running"}))
            }
        }
        "/tasks/abc123/log" => {
            let offset = request.query_param("offset").unwrap();
            offset_state.lock().unwrap().push(offset.clone());
            if offset == "0" {
                MockResponse::json(200, json!({"data": "one\n", "offset": 0, "total_size": 4}))
            } else {
                MockResponse::json(200, json!({"data": "two\n", "offset": 4, "total_size": 8}))
            }
        }
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["wait", "abc123", "--interval", "1ms"]),
        0,
        "{}",
        err.string()
    );
    assert_eq!(out.string(), "one\ntwo\n");
    assert_eq!(offsets.lock().unwrap().as_slice(), ["0", "4"]);
    assert!(err.string().contains("state: running"));
    assert!(err.string().contains("state: completed"));
    assert!(err.string().contains("return_code:"));

    let failed = MockServer::start(|request| {
        if request.path.ends_with("/log") {
            MockResponse::json(200, json!({"data": "boom\n", "offset": 0, "total_size": 5}))
        } else {
            MockResponse::json(
                200,
                json!({
                    "task_id": "failed1", "status": "failed",
                    "result": {"returncode": 2, "timed_out": false, "error": "command failed"}
                }),
            )
        }
    });
    let (mut app, out, err) = test_app(failed.url());
    assert_eq!(
        run_cli(&mut app, &["wait", "failed1", "--interval", "1ms"]),
        1
    );
    assert_eq!(out.string(), "boom\n");
    assert!(err.string().contains("state: failed"));

    let cancelled = MockServer::start(|request| {
        if request.path.ends_with("/log") {
            MockResponse::json(200, json!({"data": "", "offset": 0, "total_size": 0}))
        } else {
            MockResponse::json(200, json!({"task_id": "cancel1", "status": "cancelled"}))
        }
    });
    let (mut app, _, err) = test_app(cancelled.url());
    assert_eq!(run_cli(&mut app, &["wait", "cancel1"]), 130);
    assert!(err.string().contains("state: cancelled"));

    let health_server = MockServer::start(|request| match request.path.as_str() {
        "/tasks/ok/log" | "/tasks/bad/log" | "/tasks/active/log" => {
            assert_eq!(request.query_param("tail").as_deref(), Some("1500"));
            assert_eq!(request.query_param("raw").as_deref(), Some("1"));
            MockResponse::raw(200, "recent log\n")
        }
        "/tasks/active" => {
            MockResponse::json(200, json!({"task_id": "active", "status": "running"}))
        }
        "/tasks/ok" => MockResponse::json(
            200,
            json!({"task_id": "ok", "status": "completed", "result": {"returncode": 0}}),
        ),
        "/tasks/bad" => MockResponse::json(
            200,
            json!({"task_id": "bad", "status": "completed", "result": {"returncode": 1}}),
        ),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    for (args, code) in [
        (vec!["wait", "ok"], 0),
        (vec!["wait", "ok", "bad"], 1),
        (vec!["tasks", "--task-id", "bad", "--health"], 0),
        (vec!["wait", "active", "--timeout", "100ms"], 124),
    ] {
        let (mut app, out, err) = test_app(health_server.url());
        let mut full = strings(&["--json"]);
        full.extend(strings(&args));
        assert_eq!(app.run(&full), code, "{args:?}: {}", err.string());
        if code != 124 {
            assert!(
                out.string().contains("\"log_tail\":\"recent log\\n\""),
                "{args:?}: {}",
                out.string()
            );
        }
    }
}

#[test]
fn wait_rejects_bad_options_and_unknown_state() {
    let (mut app, _, _) = test_app("http://127.0.0.1:1");
    for args in [
        vec!["wait"],
        vec!["wait", "id", "--interval", "0"],
        vec!["wait", "id", "--timeout", "-1s"],
        vec!["wait", "id", "--bogus"],
    ] {
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
    }
    let weird = MockServer::start(|request| {
        if request.path.ends_with("/log") {
            MockResponse::json(200, json!({"data": "", "offset": 0, "total_size": 0}))
        } else {
            MockResponse::json(200, json!({"task_id": "x", "status": "mystery"}))
        }
    });
    let (mut app, _, err) = test_app(weird.url());
    assert_eq!(run_cli(&mut app, &["wait", "x"]), 1);
    assert!(err.string().contains("未知任务状态"));
}

const TEST_CONTAINER_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn docker_inspect_json(running: bool, managed: bool) -> String {
    let annotation = if managed {
        r#"{"sandbox_cgroup":"sbx_yuxd_old.slice"}"#
    } else {
        "null"
    };
    let state = if running { "running" } else { "exited" };
    format!(
        r#"{{"Id":"{}","State":{{"Running":{},"Status":"{}"}},"HostConfig":{{"Annotations":{}}}}}"#,
        TEST_CONTAINER_ID, running, state, annotation
    )
}

struct FakeStarted {
    wait: Box<dyn Fn() -> Result<i32, String> + Send + Sync>,
    kill: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl StartedCommand for FakeStarted {
    fn wait(&self) -> Result<i32, String> {
        (self.wait)()
    }
    fn kill(&self) -> Result<(), String> {
        (self.kill)()
    }
}

#[derive(Default)]
struct RunCall {
    path: String,
    argv: Vec<String>,
    env: Vec<String>,
    inspect: Vec<String>,
    stops: Vec<String>,
}

fn record_run(app: &mut App<'_>, code: i32) -> Rc<RefCell<RunCall>> {
    let call = Rc::new(RefCell::new(RunCall::default()));
    let output_call = Rc::clone(&call);
    app.output_fn = Box::new(move |path, args| {
        if args.first().map(String::as_str) == Some("stop") {
            output_call.borrow_mut().stops.push(args[1].clone());
            return Ok(format!("{}\n", args[1]).into_bytes());
        }
        let mut recorded = output_call.borrow_mut();
        recorded.inspect = vec![path.to_string()];
        recorded.inspect.extend(args.iter().cloned());
        Ok(docker_inspect_json(false, true).into_bytes())
    });
    let run_call = Rc::clone(&call);
    app.run_fn = Box::new(move |path, argv, env| {
        let mut recorded = run_call.borrow_mut();
        recorded.path = path.to_string();
        recorded.argv = argv.to_vec();
        recorded.env = env.to_vec();
        Ok(code)
    });
    let start_call = Rc::clone(&call);
    app.start_fn = Box::new(move |path, argv, env| {
        {
            let mut recorded = start_call.borrow_mut();
            recorded.path = path.to_string();
            recorded.argv = argv.to_vec();
            recorded.env = env.to_vec();
        }
        Ok(Box::new(FakeStarted {
            wait: Box::new(move || Ok(code)),
            kill: Box::new(|| Ok(())),
        }))
    });
    call
}

type RecordedExec = (String, Vec<String>, Vec<String>);

#[test]
fn docker_run_injects_annotation_and_passes_args_through() {
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/sandbox/status");
        assert_eq!(request.query_param("pid").as_deref(), Some("222"));
        MockResponse::json(
            200,
            json!({
                "sandbox_name": "sbx_yuxd_42.slice",
                "sandbox": {"name": "sbx_yuxd_42.slice"}
            }),
        )
    });
    let (mut app, _, err) = test_app(server.url());
    let recorded: Rc<RefCell<Option<RecordedExec>>> = Rc::new(RefCell::new(None));
    let capture = Rc::clone(&recorded);
    app.exec_fn = Box::new(move |path, argv, env| {
        *capture.borrow_mut() = Some((path.to_string(), argv.to_vec(), env.to_vec()));
        Ok(())
    });
    assert_eq!(
        run_cli(
            &mut app,
            &["docker", "run", "--rm", "-it", "ubuntu", "bash"]
        ),
        0,
        "{}",
        err.string()
    );
    let (path, argv, env) = recorded.borrow().clone().unwrap();
    assert_eq!(path, "/usr/bin/docker");
    assert_eq!(
        argv,
        strings(&[
            "/usr/bin/docker",
            "run",
            "--annotation",
            "sandbox_cgroup=sbx_yuxd_42.slice",
            "--rm",
            "-it",
            "ubuntu",
            "bash",
        ])
    );
    assert!(!env.is_empty());

    let passthrough = strings(&[
        "--",
        "-it",
        "--rm",
        "--sandbox",
        "x",
        "--annotation",
        "k=v",
        "ubuntu",
        "bash",
    ]);
    let (mut app, _, err) = test_app(server.url());
    let recorded: Rc<RefCell<Option<Vec<String>>>> = Rc::new(RefCell::new(None));
    let capture = Rc::clone(&recorded);
    app.exec_fn = Box::new(move |_, argv, _| {
        *capture.borrow_mut() = Some(argv.to_vec());
        Ok(())
    });
    let mut args = strings(&["docker", "run"]);
    args.extend(passthrough.clone());
    assert_eq!(app.run(&args), 0, "{}", err.string());
    let mut want = strings(&[
        "/usr/bin/docker",
        "run",
        "--annotation",
        "sandbox_cgroup=sbx_yuxd_42.slice",
    ]);
    want.extend(passthrough);
    assert_eq!(recorded.borrow().clone().unwrap(), want);
}

#[test]
fn docker_run_errors_are_local_and_safe() {
    let no_sandbox = MockServer::start(|_| {
        MockResponse::json(200, json!({"sandbox_name": null, "sandbox": null}))
    });
    let (mut app, _, err) = test_app(no_sandbox.url());
    let executed = Rc::new(RefCell::new(false));
    let marker = Rc::clone(&executed);
    app.exec_fn = Box::new(move |_, _, _| {
        *marker.borrow_mut() = true;
        Ok(())
    });
    assert_ne!(run_cli(&mut app, &["docker", "run", "--rm", "ubuntu"]), 0);
    assert!(!*executed.borrow());
    assert!(err.string().contains("submit"));

    let server = MockServer::start(|_| panic!("container inside must not query worker"));
    let (mut app, _, err) = test_app(server.url());
    app.inside_container = Box::new(|| true);
    assert_ne!(run_cli(&mut app, &["docker", "run", "ubuntu"]), 0);
    assert!(err.string().contains("宿主机终端"));

    let server =
        MockServer::start(|_| MockResponse::json(200, json!({"sandbox_name": "sbx_a.slice"})));
    let (mut app, _, err) = test_app(server.url());
    app.look_path = Box::new(|_| Err("executable file not found in $PATH".to_string()));
    assert_ne!(run_cli(&mut app, &["docker", "run", "ubuntu"]), 0);
    assert!(err.string().contains("docker"));

    for args in [
        vec!["docker"],
        vec!["docker", "ps"],
        vec!["docker", "compose", "up"],
    ] {
        let (mut app, _, err) = test_app("http://127.0.0.1:1");
        let executed = Rc::new(RefCell::new(false));
        let marker = Rc::clone(&executed);
        app.exec_fn = Box::new(move |_, _, _| {
            *marker.borrow_mut() = true;
            Ok(())
        });
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}: {}", err.string());
        assert!(!*executed.borrow());
        assert!(err.string().contains("neubox help") || err.string().contains("docker run"));
    }

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.exec_fn = Box::new(|_, _, _| panic!("must not exec docker"));
    app.run_fn = Box::new(|_, _, _| panic!("must not run docker"));
    assert_eq!(run_cli(&mut app, &["docker", "exec", "train"]), 2);
    for want in ["docker exec", "docker status", "neubox help"] {
        assert!(err.string().contains(want), "missing {want}");
    }
}

struct StartWorkerState {
    lent: Option<Value>,
    queries: Vec<MockRequest>,
    state: String,
    intent_sandbox: String,
    post_status: u16,
}

fn start_worker(
    state: String,
    intent_sandbox: &str,
    post_status: u16,
) -> (MockServer, Arc<Mutex<StartWorkerState>>) {
    let shared = Arc::new(Mutex::new(StartWorkerState {
        lent: None,
        queries: Vec::new(),
        state,
        intent_sandbox: intent_sandbox.to_string(),
        post_status,
    }));
    let handler_state = Arc::clone(&shared);
    let server = MockServer::start(move |request| {
        assert_eq!(request.path, "/container/intent");
        match request.method.as_str() {
            "POST" => {
                let body = request.json();
                let mut locked = handler_state.lock().unwrap();
                locked.lent = Some(body);
                if locked.post_status != 0 {
                    return MockResponse::json(
                        locked.post_status,
                        json!({"error": "PID 222 不在任何沙盒中", "code": "not_in_sandbox"}),
                    );
                }
                MockResponse::json(
                    200,
                    json!({"sandbox_name": "sbx_yuxd_42.slice", "state": "pending"}),
                )
            }
            "GET" => {
                let mut locked = handler_state.lock().unwrap();
                locked.queries.push(request.clone());
                let state = if locked.state.is_empty() {
                    "pending"
                } else {
                    &locked.state
                };
                let sandbox = if locked.intent_sandbox.is_empty() {
                    "sbx_yuxd_42.slice"
                } else {
                    &locked.intent_sandbox
                };
                MockResponse::json(
                    200,
                    json!({
                        "container_id": request.query_param("container_id").unwrap_or_default(),
                        "sandbox_name": sandbox,
                        "state": state,
                    }),
                )
            }
            other => panic!("unexpected method {other}"),
        }
    });
    (server, shared)
}

#[test]
fn docker_start_lends_sandbox_then_confirms_binding() {
    let (server, worker) = start_worker("consumed".to_string(), "", 0);
    let (mut app, out, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    assert_eq!(
        run_cli(&mut app, &["docker", "start", "neu-test"]),
        0,
        "{}",
        err.string()
    );
    {
        let worker = worker.lock().unwrap();
        let lent = worker.lent.as_ref().unwrap();
        assert_eq!(lent["username"], "yuxd");
        assert_eq!(lent["pid"], 222);
        assert_eq!(lent["container_id"], TEST_CONTAINER_ID);
        assert_eq!(worker.queries.len(), 1);
        let query = &worker.queries[0];
        assert_eq!(
            query.query_param("container_id").as_deref(),
            Some(TEST_CONTAINER_ID)
        );
        assert_eq!(query.query_param("username").as_deref(), Some("yuxd"));
        assert_eq!(query.query_param("pid").as_deref(), Some("222"));
    }
    let call = call.borrow();
    assert_eq!(call.path, "/usr/bin/docker");
    assert_eq!(
        call.argv,
        strings(&["/usr/bin/docker", "start", "neu-test"])
    );
    assert!(!call.env.is_empty());
    assert_eq!(
        call.inspect,
        strings(&[
            "/usr/bin/docker",
            "inspect",
            "--format",
            "{{json .}}",
            "neu-test"
        ])
    );
    assert!(out.string().contains("sbx_yuxd_42.slice"));
}

#[test]
fn docker_start_options_and_attach_confirmation() {
    let (server, _) = start_worker("consumed".to_string(), "", 0);
    let (mut app, _, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    assert_eq!(
        run_cli(&mut app, &["docker", "start", "neu-test", "-a", "-i"]),
        0,
        "{}",
        err.string()
    );
    assert_eq!(
        call.borrow().argv,
        strings(&["/usr/bin/docker", "start", "neu-test", "-a", "-i"])
    );

    for option in ["-i", "--interactive", "-i=true", "--interactive=true"] {
        assert!(super::docker::docker_start_attach_option(&strings(&[option])).unwrap());
    }
    for option in ["-i=false", "--interactive=false"] {
        assert!(!super::docker::docker_start_attach_option(&strings(&[option])).unwrap());
    }

    let (server, _) = start_worker("consumed".to_string(), "", 0);
    let (mut app, _, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let wait_release = Arc::clone(&release);
    let kill_release = Arc::clone(&release);
    let start_call = Rc::clone(&call);
    app.start_fn = Box::new(move |path, argv, env| {
        {
            let mut recorded = start_call.borrow_mut();
            recorded.path = path.to_string();
            recorded.argv = argv.to_vec();
            recorded.env = env.to_vec();
        }
        let wait_flag = Arc::clone(&wait_release);
        let kill_flag = Arc::clone(&kill_release);
        Ok(Box::new(FakeStarted {
            wait: Box::new(move || {
                let (lock, condvar) = &*wait_flag;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Ok(23)
            }),
            kill: Box::new(move || {
                let (lock, condvar) = &*kill_flag;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
                Ok(())
            }),
        }))
    });
    let release_controller = Arc::clone(&release);
    let controller_server = server.url().to_string();
    let _controller = thread::spawn(move || {
        // The worker receives the confirmation query while start -a is still
        // waiting for the workload; release it only after a visible delay.
        thread::sleep(Duration::from_millis(50));
        let (lock, condvar) = &*release_controller;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    });
    let started = Instant::now();
    assert_eq!(
        run_cli(&mut app, &["docker", "start", "neu-test", "-a"]),
        23,
        "{}",
        err.string()
    );
    assert!(started.elapsed() >= Duration::from_millis(40));
    assert_eq!(
        call.borrow().argv,
        strings(&["/usr/bin/docker", "start", "neu-test", "-a"])
    );
    let _ = controller_server;
}

#[test]
fn docker_start_rejects_bad_inputs_and_binding_failures() {
    for args in [
        vec!["docker", "start"],
        vec!["docker", "start", "-a", "neu-test"],
        vec!["docker", "start", "neu-test", "other-container"],
        vec!["docker", "start", "neu-test", "--checkpoint", "old"],
    ] {
        let (mut app, _, _) = test_app("http://127.0.0.1:1");
        let call = record_run(&mut app, 0);
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
        assert!(call.borrow().argv.is_empty());
    }

    let (server, worker) = start_worker("consumed".to_string(), "sbx_other.slice", 0);
    let (mut app, _, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    assert_ne!(run_cli(&mut app, &["docker", "start", "neu-test"]), 0);
    assert_eq!(call.borrow().stops, strings(&[TEST_CONTAINER_ID]));
    assert!(err.string().contains("设备授权属于沙盒"));
    drop(worker);

    let (server, worker) = start_worker("consumed".to_string(), "sbx_other.slice", 0);
    let (mut app, _, _err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    let start_call = Rc::clone(&call);
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let wait_release = Arc::clone(&release);
    let kill_release = Arc::clone(&release);
    let killed = Arc::new(AtomicBool::new(false));
    let kill_marker = Arc::clone(&killed);
    app.start_fn = Box::new(move |path, argv, env| {
        {
            let mut recorded = start_call.borrow_mut();
            recorded.path = path.to_string();
            recorded.argv = argv.to_vec();
            recorded.env = env.to_vec();
        }
        let wait_flag = Arc::clone(&wait_release);
        let kill_flag = Arc::clone(&kill_release);
        let marker = Arc::clone(&kill_marker);
        Ok(Box::new(FakeStarted {
            wait: Box::new(move || {
                let (lock, condvar) = &*wait_flag;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Ok(137)
            }),
            kill: Box::new(move || {
                marker.store(true, Ordering::SeqCst);
                let (lock, condvar) = &*kill_flag;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
                Ok(())
            }),
        }))
    });
    assert_ne!(
        run_cli(&mut app, &["docker", "start", "neu-test", "-a"]),
        0,
        "{}",
        err.string()
    );
    assert!(killed.load(Ordering::SeqCst));
    assert_eq!(call.borrow().stops, strings(&[TEST_CONTAINER_ID]));
    drop(worker);

    // Delayed container start after an early stop miss must be retried.
    let (server, _) = start_worker("consumed".to_string(), "sbx_other.slice", 0);
    let (mut app, _, _err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    let inspects = Rc::new(RefCell::new(0usize));
    let stops = Rc::new(RefCell::new(0usize));
    let inspect_state = Rc::clone(&inspects);
    let stop_state = Rc::clone(&stops);
    app.output_fn = Box::new(move |_, args| {
        if args.first().map(String::as_str) == Some("inspect") {
            *inspect_state.borrow_mut() += 1;
            let running = *inspect_state.borrow() >= 3;
            return Ok(docker_inspect_json(running, true).into_bytes());
        }
        if args.first().map(String::as_str) == Some("stop") {
            *stop_state.borrow_mut() += 1;
            if *stop_state.borrow() == 1 {
                return Err("container is not running yet".to_string());
            }
            return Ok(TEST_CONTAINER_ID.as_bytes().to_vec());
        }
        panic!("unexpected docker call: {args:?}");
    });
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let wait_release = Arc::clone(&release);
    let kill_release = Arc::clone(&release);
    app.start_fn = Box::new(move |_, _, _| {
        let wait_flag = Arc::clone(&wait_release);
        let kill_flag = Arc::clone(&kill_release);
        Ok(Box::new(FakeStarted {
            wait: Box::new(move || {
                let (lock, condvar) = &*wait_flag;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Ok(137)
            }),
            kill: Box::new(move || {
                let (lock, condvar) = &*kill_flag;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
                Ok(())
            }),
        }))
    });
    assert_ne!(run_cli(&mut app, &["docker", "start", "neu-test", "-a"]), 0);
    assert_eq!(*stops.borrow(), 2);
    assert!(*inspects.borrow() >= 3);
    let _ = call;

    let (server, worker) = start_worker("consumed".to_string(), "", 409);
    let (mut app, _, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    assert_ne!(run_cli(&mut app, &["docker", "start", "neu-test"]), 0);
    assert!(call.borrow().argv.is_empty());
    assert!(err.string().contains("not_in_sandbox"));
    assert!(worker.lock().unwrap().queries.is_empty());

    let (server, worker) = start_worker("consumed".to_string(), "", 0);
    let (mut app, _, _) = test_app(server.url());
    record_run(&mut app, 125);
    assert_eq!(run_cli(&mut app, &["docker", "start", "neu-test"]), 125);
    assert!(worker.lock().unwrap().queries.is_empty());

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.output_fn = Box::new(|_, _| Ok(docker_inspect_json(false, false).into_bytes()));
    app.run_fn = Box::new(|_, _, _| panic!("unmanaged container should not start"));
    assert_ne!(run_cli(&mut app, &["docker", "start", "neu-test"]), 0);
    assert!(err.string().contains("不受 Neu Box 管理"));

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.inside_container = Box::new(|| true);
    assert_ne!(run_cli(&mut app, &["docker", "start", "neu-test"]), 0);
    assert!(err.string().contains("宿主机终端"));
}

#[test]
fn docker_start_stops_when_lend_is_not_consumed() {
    let (server, _) = start_worker("pending".to_string(), "", 0);
    let (mut app, _, err) = test_app(server.url());
    let call = record_run(&mut app, 0);
    let started = Instant::now();
    assert_ne!(
        run_cli(&mut app, &["docker", "start", "neu-test"]),
        0,
        "{}",
        err.string()
    );
    assert!(started.elapsed() >= Duration::from_millis(2500));
    assert!(!call.borrow().argv.is_empty());
    assert_eq!(call.borrow().stops, strings(&[TEST_CONTAINER_ID]));
    assert!(err.string().contains("sbx_yuxd_42.slice"));
}

#[test]
fn docker_status_and_restart_lifecycle() {
    let server = MockServer::start(|request| {
        assert_eq!(request.path, "/sandbox/status");
        assert_eq!(
            request.query_param("container").as_deref(),
            Some(TEST_CONTAINER_ID)
        );
        MockResponse::json(
            200,
            json!({
                "sandbox_name": "sbx_yuxd_new.slice",
                "sandbox": {"name": "sbx_yuxd_new.slice", "state": "ACTIVE", "devices": ["234:0", "234:1"], "cpu": 4, "mem": "8G"}
            }),
        )
    });
    let (mut app, out, err) = test_app(server.url());
    app.output_fn = Box::new(|_, args| {
        assert_eq!(
            args,
            strings(&["inspect", "--format", "{{json .}}", "train"])
        );
        Ok(docker_inspect_json(true, true).into_bytes())
    });
    assert_eq!(
        run_cli(&mut app, &["docker", "status", "train"]),
        0,
        "{}",
        err.string()
    );
    for want in [
        "container_state: running",
        "sandbox:",
        "sbx_yuxd_new.slice",
        "devices:",
        "234:0, 234:1",
        "cpu:",
        "memory:",
    ] {
        assert!(out.string().contains(want), "missing {want}");
    }

    let (mut app, out, _) = test_app("http://127.0.0.1:1");
    app.output_fn = Box::new(|_, _| Ok(docker_inspect_json(false, true).into_bytes()));
    assert_eq!(run_cli(&mut app, &["docker", "status", "train"]), 0);
    assert!(out.string().contains("managed:"));
    assert!(out.string().contains("sandbox:"));
    assert!(out.string().contains("none"));

    let (mut app, out, _err) = test_app("http://127.0.0.1:1");
    app.output_fn = Box::new(|_, _| Ok(docker_inspect_json(true, true).into_bytes()));
    assert_eq!(run_cli(&mut app, &["docker", "status", "train"]), 1);
    assert!(out.string().contains("unknown"));
    assert!(!out.string().contains("sandbox: none"));

    let stopped = Arc::new(AtomicBool::new(false));
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let server_state = Arc::clone(&stopped);
    let call_log = Arc::clone(&calls);
    let restart_server = MockServer::start(move |request| match request.path.as_str() {
        "/sandbox/status" => {
            if request.query_param("pid").as_deref() == Some("222") {
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_new.slice"}))
            } else {
                assert_eq!(
                    request.query_param("container").as_deref(),
                    Some(TEST_CONTAINER_ID)
                );
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_old.slice"}))
            }
        }
        "/container/intent" => {
            if request.method == "POST" {
                assert!(
                    server_state.load(Ordering::SeqCst),
                    "intent created before stop"
                );
                call_log.lock().unwrap().push("intent".to_string());
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_new.slice"}))
            } else {
                MockResponse::json(
                    200,
                    json!({"state": "consumed", "sandbox_name": "sbx_yuxd_new.slice"}),
                )
            }
        }
        other => panic!("unexpected path: {other}"),
    });
    let (mut app, out, err) = test_app(restart_server.url());
    let stopped_flag = Arc::clone(&stopped);
    let output_calls = Arc::clone(&calls);
    app.output_fn = Box::new(move |_, args| {
        if args[0] == "inspect" {
            return Ok(docker_inspect_json(true, true).into_bytes());
        }
        output_calls.lock().unwrap().push(args[0].clone());
        if args[0] == "stop" {
            stopped_flag.store(true, Ordering::SeqCst);
        }
        Ok(b"train\n".to_vec())
    });
    assert_eq!(
        run_cli(&mut app, &["docker", "restart", "train"]),
        0,
        "{}",
        err.string()
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["stop", "intent", "start"]
    );
    assert!(out.string().contains("restarted"));
    assert!(out.string().contains("sbx_yuxd_new.slice"));

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.output_fn = Box::new(|_, args| {
        if args[0] != "inspect" {
            panic!("must not stop");
        }
        Ok(docker_inspect_json(true, false).into_bytes())
    });
    assert_eq!(run_cli(&mut app, &["docker", "restart", "train"]), 2);
    assert!(err.string().contains("不受 Neu Box 管理"));

    let unavailable = MockServer::start(|request| {
        if request.query_param("pid").as_deref() == Some("222") {
            MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_new.slice"}))
        } else {
            MockResponse::json(503, json!({"error": "unavailable"}))
        }
    });
    let (mut app, _, _) = test_app(unavailable.url());
    app.output_fn = Box::new(|_, args| {
        if args[0] != "inspect" {
            panic!("must not stop");
        }
        Ok(docker_inspect_json(true, true).into_bytes())
    });
    assert_eq!(run_cli(&mut app, &["docker", "restart", "train"]), 1);

    let stopped = Arc::new(AtomicBool::new(false));
    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let server_state = Arc::clone(&stopped);
    let bad_bind_server = MockServer::start(move |request| match request.path.as_str() {
        "/sandbox/status" => {
            if request.query_param("pid").as_deref() == Some("222") {
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_new.slice"}))
            } else if server_state.load(Ordering::SeqCst) {
                MockResponse::json(200, json!({"sandbox_name": null}))
            } else {
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_old.slice"}))
            }
        }
        "/container/intent" => {
            if request.method == "POST" {
                MockResponse::json(200, json!({"sandbox_name": "sbx_yuxd_new.slice"}))
            } else {
                MockResponse::json(500, json!({"error": "hook failed"}))
            }
        }
        other => panic!("unexpected path: {other}"),
    });
    let (mut app, _, _) = test_app(bad_bind_server.url());
    let stopped_flag = Arc::clone(&stopped);
    let output_calls = Arc::clone(&calls);
    app.output_fn = Box::new(move |_, args| {
        if args[0] == "inspect" {
            return Ok(docker_inspect_json(true, true).into_bytes());
        }
        output_calls.lock().unwrap().push(args[0].clone());
        if args[0] == "stop" {
            stopped_flag.store(true, Ordering::SeqCst);
        }
        Ok(b"train\n".to_vec())
    });
    assert_eq!(run_cli(&mut app, &["docker", "restart", "train"]), 1);
    assert_eq!(calls.lock().unwrap().as_slice(), ["stop", "start", "stop"]);
}

const RPM_ARCH: fn() -> String = || match std::env::consts::ARCH {
    "x86_64" => "x86_64".to_string(),
    "aarch64" => "aarch64".to_string(),
    _ => String::new(),
};

fn rpm_arch() -> String {
    RPM_ARCH()
}

fn deb_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "amd64".to_string(),
        "aarch64" => "arm64".to_string(),
        _ => String::new(),
    }
}

fn foreign_rpm_arch() -> String {
    if rpm_arch() == "x86_64" {
        "aarch64".to_string()
    } else {
        "x86_64".to_string()
    }
}

fn foreign_deb_arch() -> String {
    if deb_arch() == "arm64" {
        "amd64".to_string()
    } else {
        "arm64".to_string()
    }
}

fn node_help_contracts() {
    let fake = FakeNode::new();
    let (mut app, out, err) = node_app(&fake, &[]);
    assert_eq!(run_cli(&mut app, &["node"]), 0, "{}", err.string());
    for expected in [
        "neubox node — 本机节点维护完整参考",
        "只作用于运行命令的这台机器",
        "不会根据 NEU_BOX_URL",
        "neubox node update",
        "--config PATH 或 --config=PATH",
        "--real-runc PATH",
        "--restart-docker",
        "--output-dir DIR",
        "restore --input FILE",
        "--skip-pause",
        "--managed-majors LIST",
        "--shared-devices LIST",
        "--protected-devices LIST",
        "--device-major MAJOR",
        "bind-container",
        "unbind-container",
        "--deployment-url URL",
        "--deployment-user USER",
        "--deployment-config PATH",
        "--deployment-manifest PATH",
        "--deployment-service UNIT",
        "--deployment-neubox",
        "--deployment-ctl PATH",
        "--task-timeout SECONDS",
        "--reaper-timeout SECONDS",
        "--collect-only",
        "-k EXPR",
        "-q、--quiet",
        "-v、--verbose",
        "--junit-xml PATH",
        "--junitxml PATH",
        "--self-check",
        "NEU_BOX_CONFIG",
        "NEU_BOX_BACKUP_DIR",
        "NEU_BOX_PORT",
    ] {
        assert!(out.string().contains(expected), "missing {expected}");
    }
    assert!(!out.string().contains("__node_maintenance__"));
    assert!(!out.string().contains("NEU_BOX_NODE_ACTION"));
    for args in [
        vec!["node", "--help"],
        vec!["node", "-h"],
        vec!["node", "help"],
        vec!["help", "node"],
    ] {
        let (mut app, out, err) = node_app(&fake, &[]);
        assert_eq!(run_cli(&mut app, &args), 0, "{args:?}: {}", err.string());
        assert!(out.string().contains("neubox node — 本机节点维护完整参考"));
        assert!(!out.string().contains("终端沙盒:"));
    }
    let (mut app, out, _) = test_app("http://127.0.0.1:1");
    assert_eq!(run_cli(&mut app, &["help"]), 0);
    assert!(out.string().contains("neubox node update"));
}

#[test]
fn node_help_and_maintenance_forwarding() {
    node_help_contracts();
    let fake = FakeNode::new();
    let (mut app, _, err) = node_app(
        &fake,
        &[("rpm", "/usr/bin/rpm"), ("systemctl", "/usr/bin/systemctl")],
    );
    assert_eq!(
        run_cli(
            &mut app,
            &["node", "setup", "--timeout", "30", "--restart-docker"]
        ),
        0,
        "{}",
        err.string()
    );
    let command = fake.last();
    assert_eq!(command.path, fake.daemon());
    assert_eq!(
        command.argv,
        strings(&[
            fake.daemon().as_str(),
            "--config",
            fake.config().as_str(),
            "__node_maintenance__",
            "setup",
            "--timeout",
            "30",
            "--restart-docker",
        ])
    );
    assert!(
        command
            .env
            .iter()
            .any(|entry| entry == "NEU_BOX_NODE_ACTION=setup")
    );

    let custom_dir = tempfile::tempdir().unwrap();
    let custom = custom_dir
        .path()
        .join("custom.env")
        .to_string_lossy()
        .to_string();
    let (mut app, _, _) = node_app(&fake, &[]);
    fake.clear_commands();
    assert_eq!(
        run_cli(&mut app, &["node", "db", "status", "--config", &custom]),
        0
    );
    assert_eq!(
        fake.last().argv,
        strings(&[
            fake.daemon().as_str(),
            "--config",
            &custom,
            "__node_maintenance__",
            "db",
            "status"
        ])
    );

    let before_dir = tempfile::tempdir().unwrap();
    let before = before_dir
        .path()
        .join("before.env")
        .to_string_lossy()
        .to_string();
    let (mut app, _, _) = node_app(&fake, &[]);
    fake.clear_commands();
    assert_eq!(
        run_cli(&mut app, &["node", "--config", &before, "setup"]),
        0
    );
    assert_eq!(
        fake.last().argv,
        strings(&[
            fake.daemon().as_str(),
            "--config",
            &before,
            "__node_maintenance__",
            "setup"
        ])
    );

    for args in [
        vec!["node", "setup", "--config"],
        vec!["node", "status", "--config"],
        vec!["node", "update", "--config"],
        vec!["node", "setup", "--config", ""],
        vec!["node", "setup", "--config", "   "],
        vec!["node", "setup", "--config", "--timeout", "30"],
        vec!["node", "setup", "--config="],
        vec!["node", "setup", "--config=  "],
    ] {
        let local_fake = FakeNode::new();
        let (mut app, _, err) = node_app(&local_fake, &[]);
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
        assert!(local_fake.commands().is_empty());
        assert!(err.string().contains("--config 缺少参数"));
    }
}

#[test]
fn node_maintenance_permissions_and_errors() {
    let fake = FakeNode::new();
    fake.set_codes(&[3]);
    let (mut app, _, err) = node_app(&fake, &[]);
    assert_eq!(run_cli(&mut app, &["node", "pause"]), 3);
    fake.set_run_error(Some("exec failed"));
    assert_eq!(run_cli(&mut app, &["node", "pause"]), 1);
    assert!(err.string().contains("exec failed"));

    let fake = FakeNode::new();
    let (mut app, _, err) = node_app(&fake, &[]);
    app.get_euid = Box::new(|| 1000);
    for action in ["setup", "pause", "resume", "db", "sandbox", "test"] {
        assert_eq!(run_cli(&mut app, &["node", action]), 1, "{action}");
    }
    assert!(fake.commands().is_empty());
    assert!(err.string().contains("sudo neubox node"));

    let missing_dir = tempfile::tempdir().unwrap();
    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.get_euid = Box::new(|| 0);
    app.node = Some(super::node::NodeConfig {
        daemon: missing_dir
            .path()
            .join("missing-neuboxd")
            .to_string_lossy()
            .to_string(),
        worker_config: "/etc/neu-box/worker.env".to_string(),
        legacy_control: vec![],
        legacy_root: missing_dir
            .path()
            .join("none")
            .to_string_lossy()
            .to_string(),
        legacy_unit: "neu-box-worker.service".to_string(),
    });
    let called = Rc::new(RefCell::new(false));
    let marker = Rc::clone(&called);
    app.run_fn = Box::new(move |_, _, _| {
        *marker.borrow_mut() = true;
        Ok(0)
    });
    for action in ["setup", "pause", "resume", "db", "sandbox", "test"] {
        assert_eq!(run_cli(&mut app, &["node", action]), 1, "{action}");
    }
    assert!(!*called.borrow());
    assert!(err.string().contains("本机没有安装节点组件"));
}

#[test]
fn node_status_uses_local_health_and_packages() {
    let fake = FakeNode::new();
    let (mut app, out, err) = node_app(
        &fake,
        &[("rpm", "/usr/bin/rpm"), ("systemctl", "/usr/bin/systemctl")],
    );
    fake.set_answer(
        "-q --queryformat %{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH} neubox",
        &format!("neubox\t0.5.0\t1\t{}\n", rpm_arch()),
    );
    fake.set_answer("is-active neuboxd.service", "active\n");
    app.get_euid = Box::new(|| 1000);
    assert_eq!(
        run_cli(&mut app, &["node", "status"]),
        0,
        "{}",
        err.string()
    );
    let rendered = out.string();
    for expected in [
        "local（只管理本机）",
        &fake.daemon(),
        &format!("0.5.0-1.{}", rpm_arch()),
        "active",
        "embedded",
        "api_version 2",
        "schema_version 8",
        "local-worker-port",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected}: {rendered}"
        );
    }

    // local health must ignore NEU_BOX_URL and connect to worker.env port.
    let remote_hits = Arc::new(Mutex::new(0usize));
    let remote_counter = Arc::clone(&remote_hits);
    let remote = MockServer::start(move |_| {
        *remote_counter.lock().unwrap() += 1;
        MockResponse::json(
            200,
            json!({"status": "ok", "role": "remote-worker", "api_version": 2, "schema_version": 8}),
        )
    });
    let local = MockServer::start(|_| {
        MockResponse::json(
            200,
            json!({"status": "ok", "role": "worker", "api_version": 2, "version": "0.5.0", "schema_version": 8}),
        )
    });
    let fake = FakeNode::new();
    let local_port = local.url().trim_start_matches("http://127.0.0.1:");
    std::fs::write(fake.config(), format!("NEU_BOX_PORT={}\n", local_port)).unwrap();
    let (mut app, out, _) = node_app(
        &fake,
        &[("rpm", "/usr/bin/rpm"), ("systemctl", "/usr/bin/systemctl")],
    );
    fake.set_answer(
        "-q --queryformat %{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH} neubox",
        &format!("neubox\t0.5.0\t1\t{}\n", rpm_arch()),
    );
    fake.set_answer("is-active neuboxd.service", "active\n");
    app.config.worker_url = remote.url().to_string();
    app.worker = api::Client::new(remote.url());
    app.node_worker_client = None;
    assert_eq!(run_cli(&mut app, &["node", "status"]), 0);
    assert_eq!(*remote_hits.lock().unwrap(), 0);
    assert!(out.string().contains("api_version 2"));
}

#[test]
fn node_status_legacy_package_json_and_maintenance_mode() {
    let fake = FakeNode::new();
    let (mut app, out, err) = node_app(
        &fake,
        &[("rpm", "/usr/bin/rpm"), ("systemctl", "/usr/bin/systemctl")],
    );
    fake.set_answer(
        "-q --queryformat %{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH} neuboxd",
        &format!("neuboxd\t0.5.0\t1\t{}\n", rpm_arch()),
    );
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    assert_eq!(
        run_cli(&mut app, &["node", "status"]),
        0,
        "{}",
        err.string()
    );
    let rendered = out.string();
    assert!(!rendered.contains("未安装 "));
    for expected in ["neuboxd", "0.5.0-1.", "迁移"] {
        assert!(
            rendered.contains(expected),
            "missing {expected}: {rendered}"
        );
    }

    let (mut app, out, err) = node_app(&fake, &[("systemctl", "/usr/bin/systemctl")]);
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    assert_eq!(
        run_cli(&mut app, &["node", "status", "--json"]),
        0,
        "{}",
        err.string()
    );
    let payload: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(payload["mode"], "local");

    let fake = FakeNode::new();
    let legacy = fake.legacy();
    std::fs::write(&legacy, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
    fake.set_self_check("");
    let (mut app, out, _) = node_app(&fake, &[("systemctl", "/usr/bin/systemctl")]);
    app.node.as_mut().unwrap().legacy_control = vec![legacy];
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    assert_eq!(run_cli(&mut app, &["node", "status"]), 0);
    assert!(out.string().contains("legacy"));

    let env_dir = tempfile::tempdir().unwrap();
    let env_config = env_dir.path().join("env.env").to_string_lossy().to_string();
    let explicit_dir = tempfile::tempdir().unwrap();
    let explicit = explicit_dir
        .path()
        .join("explicit.env")
        .to_string_lossy()
        .to_string();
    let fake = FakeNode::new();
    let (mut app, _, _) = node_app(&fake, &[]);
    app.getenv = Some(Box::new({
        let env_config = env_config.clone();
        move |name| {
            if name == "NEU_BOX_CONFIG" {
                env_config.clone()
            } else {
                String::new()
            }
        }
    }));
    assert_eq!(run_cli(&mut app, &["node", "setup"]), 0);
    assert!(
        fake.last()
            .argv
            .join(" ")
            .contains(&format!("--config {}", env_config))
    );

    let (mut app, _, _) = node_app(&fake, &[]);
    fake.clear_commands();
    app.getenv = Some(Box::new({
        let env_config = env_config.clone();
        move |name| {
            if name == "NEU_BOX_CONFIG" {
                env_config.clone()
            } else {
                String::new()
            }
        }
    }));
    assert_eq!(
        run_cli(&mut app, &["node", "setup", "--config", &explicit]),
        0
    );
    let joined = fake.last().argv.join(" ");
    assert!(joined.contains(&format!("--config {}", explicit)));
    assert!(!joined.contains(&env_config));

    let port_dir = tempfile::tempdir().unwrap();
    let port_config = port_dir
        .path()
        .join("status.env")
        .to_string_lossy()
        .to_string();
    std::fs::write(&port_config, "NEU_BOX_PORT=61234\n").unwrap();
    fake.clear_commands();
    let (mut app, out, _) = node_app(&fake, &[("systemctl", "/usr/bin/systemctl")]);
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    app.getenv = Some(Box::new({
        let port_config = port_config.clone();
        move |name| {
            if name == "NEU_BOX_CONFIG" {
                port_config.clone()
            } else {
                String::new()
            }
        }
    }));
    assert_eq!(run_cli(&mut app, &["node", "status"]), 0);
    assert!(out.string().contains("61234"));
    assert_eq!(fake.commands().len(), 0);
}

#[test]
fn node_maintenance_rejects_json_and_deb_status() {
    for args in [
        vec!["--json", "node", "setup"],
        vec!["node", "setup", "--json"],
        vec!["--json", "node", "update", "x.rpm"],
    ] {
        let fake = FakeNode::new();
        let (mut app, _, err) = node_app(&fake, &[]);
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
        assert!(fake.commands().is_empty());
        assert!(err.string().contains("--json"));
    }

    let fake = FakeNode::new();
    let (mut app, out, err) = node_app(
        &fake,
        &[
            ("dpkg-query", "/usr/bin/dpkg-query"),
            ("systemctl", "/usr/bin/systemctl"),
        ],
    );
    fake.set_answer(
        "-W -f=${Package}\n${Version}\n${Architecture}\n${Status} neubox",
        &format!("neubox\n0.5.0-1\n{}\ninstall ok installed\n", deb_arch()),
    );
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    assert_eq!(
        run_cli(&mut app, &["node", "status"]),
        0,
        "{}",
        err.string()
    );
    assert!(out.string().contains(&format!("0.5.0-1.{}", deb_arch())));

    let fake = FakeNode::new();
    let (mut app, out, err) = node_app(
        &fake,
        &[
            ("dpkg-query", "/usr/bin/dpkg-query"),
            ("systemctl", "/usr/bin/systemctl"),
        ],
    );
    fake.set_answer(
        "-W -f=${Package}\n${Version}\n${Architecture}\n${Status} neubox",
        &format!(
            "neubox\n0.5.0-1\n{}\ndeinstall ok config-files\n",
            deb_arch()
        ),
    );
    fake.set_answer("is-active neuboxd.service", "inactive\n");
    assert_eq!(
        run_cli(&mut app, &["node", "status"]),
        0,
        "{}",
        err.string()
    );
    assert!(out.string().contains("未安装"));
    assert!(!out.string().contains("0.5.0-1"));
}

fn rpm_line(name: &str, version: &str, release: &str, arch: &str) -> String {
    format!("{}\t{}\t{}\t{}\n", name, version, release, arch)
}

struct RpmState {
    package_file: String,
    installed: String,
    legacy_installed: String,
    silent_noop: bool,
    dnf_seen: bool,
}

struct RpmFixture {
    fake: FakeNode,
    app: App<'static>,
    out: SharedBuffer,
    err: SharedBuffer,
    path: String,
    state: Arc<Mutex<RpmState>>,
    _dir: TempDir,
}

fn new_rpm_fixture(installed: &str) -> RpmFixture {
    let directory = tempfile::tempdir().unwrap();
    let fake = FakeNode::new();
    let path = directory
        .path()
        .join(format!(
            "neubox-nvidia-0.6.0-20250101T000000Z.{}.rpm",
            rpm_arch()
        ))
        .to_string_lossy()
        .to_string();
    std::fs::write(&path, "rpm placeholder").unwrap();
    let state = Arc::new(Mutex::new(RpmState {
        package_file: rpm_line("neubox", "0.6.0", "20250101T000000Z", &rpm_arch()),
        installed: installed.to_string(),
        legacy_installed: String::new(),
        silent_noop: false,
        dnf_seen: false,
    }));
    let (mut app, out, err) = node_app(
        &fake,
        &[
            ("sudo", "/usr/bin/sudo"),
            ("dnf", "/usr/bin/dnf"),
            ("rpm", "/usr/bin/rpm"),
            ("systemctl", "/usr/bin/systemctl"),
        ],
    );
    let fake_run = fake.clone();
    let run_state = Arc::clone(&state);
    app.run_fn = Box::new(move |p, argv, env| {
        let result = fake_run.record(p, argv, env);
        if let Ok(code) = &result
            && *code == 0
            && argv.join(" ").contains("dnf ")
        {
            run_state.lock().unwrap().dnf_seen = true;
        }
        result
    });
    let make_output = |fake: FakeNode, state: Arc<Mutex<RpmState>>| {
        Box::new(
            move |path: &str, args: &[String]| -> Result<Vec<u8>, String> {
                let key = args.join(" ");
                if key.contains("__node_maintenance__") {
                    return fake.output(path, args);
                }
                let inner = state.lock().unwrap();
                if key.starts_with("-qp --queryformat") {
                    if inner.package_file.is_empty() {
                        return Err("package neubox is not installed".to_string());
                    }
                    return Ok(inner.package_file.as_bytes().to_vec());
                }
                if key.starts_with("-q --queryformat") {
                    if key.ends_with(" neuboxd") {
                        if inner.legacy_installed.is_empty() {
                            return Err("package neubox is not installed".to_string());
                        }
                        return Ok(inner.legacy_installed.as_bytes().to_vec());
                    }
                    let value = if inner.dnf_seen && !inner.silent_noop {
                        inner.package_file.clone()
                    } else {
                        inner.installed.clone()
                    };
                    if value.is_empty() {
                        return Err("package neubox is not installed".to_string());
                    }
                    return Ok(value.into_bytes());
                }
                Err("no such package".to_string())
            },
        ) as Box<dyn FnMut(&str, &[String]) -> Result<Vec<u8>, String>>
    };
    let output = make_output(fake.clone(), Arc::clone(&state));
    let probe = make_output(fake.clone(), Arc::clone(&state));
    app.output_fn = output;
    app.probe_fn = Some(probe);
    RpmFixture {
        fake,
        app,
        out,
        err,
        path,
        state,
        _dir: directory,
    }
}

struct DebState {
    package_file: String,
    installed: String,
    silent_noop: bool,
    apt_seen: bool,
    units: BTreeMap<String, String>,
}

struct DebFixture {
    fake: FakeNode,
    app: App<'static>,
    out: SharedBuffer,
    err: SharedBuffer,
    path: String,
    state: Arc<Mutex<DebState>>,
    _dir: TempDir,
}

fn deb_installed(version: &str, status: &str) -> String {
    let status = if status.is_empty() {
        "install ok installed"
    } else {
        status
    };
    format!("neubox\n{}\n{}\n{}\n", version, deb_arch(), status)
}

fn new_deb_fixture(installed: &str) -> DebFixture {
    let directory = tempfile::tempdir().unwrap();
    let fake = FakeNode::new();
    let path = directory
        .path()
        .join(format!(
            "neubox-nvidia_0.6.0-20250101T0000000Z_{}.deb",
            deb_arch()
        ))
        .to_string_lossy()
        .to_string();
    std::fs::write(&path, "deb placeholder").unwrap();
    let state = Arc::new(Mutex::new(DebState {
        package_file: format!("neubox\n0.6.0-20250101T0000000Z\n{}\n", deb_arch()),
        installed: installed.to_string(),
        silent_noop: false,
        apt_seen: false,
        units: BTreeMap::new(),
    }));
    let (mut app, out, err) = node_app(
        &fake,
        &[
            ("sudo", "/usr/bin/sudo"),
            ("apt-get", "/usr/bin/apt-get"),
            ("dpkg-query", "/usr/bin/dpkg-query"),
            ("dpkg-deb", "/usr/bin/dpkg-deb"),
            ("systemctl", "/usr/bin/systemctl"),
        ],
    );
    let fake_run = fake.clone();
    let run_state = Arc::clone(&state);
    app.run_fn = Box::new(move |p, argv, env| {
        let result = fake_run.record(p, argv, env);
        if let Ok(code) = &result
            && *code == 0
            && argv.join(" ").contains("apt-get ")
        {
            run_state.lock().unwrap().apt_seen = true;
        }
        result
    });
    let make_output = |fake: FakeNode, state: Arc<Mutex<DebState>>| {
        Box::new(
            move |path: &str, args: &[String]| -> Result<Vec<u8>, String> {
                let key = args.join(" ");
                if key.contains("__node_maintenance__") {
                    return fake.output(path, args);
                }
                let inner = state.lock().unwrap();
                if key.starts_with("--show --showformat=") {
                    if inner.package_file.is_empty() {
                        return Err("package neubox is not installed".to_string());
                    }
                    return Ok(inner.package_file.as_bytes().to_vec());
                }
                if key.starts_with("-W -f=") {
                    let value = if inner.apt_seen && !inner.silent_noop {
                        format!("{}install ok installed\n", inner.package_file)
                    } else {
                        inner.installed.clone()
                    };
                    if value.is_empty() {
                        return Err("package neubox is not installed".to_string());
                    }
                    return Ok(value.into_bytes());
                }
                if key.starts_with("is-active ") || key.starts_with("is-enabled ") {
                    let unit = args.last().cloned().unwrap_or_default();
                    let map_key = format!("{} {}", args[0], unit);
                    if let Some(value) = inner.units.get(&map_key) {
                        return Ok(format!("{}\n", value).into_bytes());
                    }
                    return Err("unit state unavailable".to_string());
                }
                Err("no such package".to_string())
            },
        ) as Box<dyn FnMut(&str, &[String]) -> Result<Vec<u8>, String>>
    };
    let output = make_output(fake.clone(), Arc::clone(&state));
    let probe = make_output(fake.clone(), Arc::clone(&state));
    app.output_fn = output;
    app.probe_fn = Some(probe);
    DebFixture {
        fake,
        app,
        out,
        err,
        path,
        state,
        _dir: directory,
    }
}

impl RpmFixture {
    fn run_update(&mut self, extra: &[&str]) -> i32 {
        let mut args = strings(&["node", "update"]);
        args.extend(strings(extra));
        args.push(self.path.clone());
        self.app.run(&args)
    }
}

impl DebFixture {
    fn run_update(&mut self, extra: &[&str]) -> i32 {
        let mut args = strings(&["node", "update"]);
        args.extend(strings(extra));
        args.push(self.path.clone());
        self.app.run(&args)
    }
}

#[test]
fn node_update_rpm_sequences_and_reinstall() {
    let target = rpm_line("neubox", "0.6.0", "20250101T000000Z", &rpm_arch());
    let mut fixture = new_rpm_fixture(&target);
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert_eq!(joined.len(), 3, "{joined:?}");
    assert!(joined[0].contains("__node_maintenance__ pause"));
    assert!(joined[1].contains(&format!("dnf reinstall -y {}", fixture.path)));
    assert!(joined[2].contains("__node_maintenance__ setup"));
    assert!(joined[2].contains("--timeout 60"));
    assert!(fixture.out.string().contains("verified"));
    let pause_index = joined[0].find("__node_maintenance__ pause").is_some();
    assert!(pause_index);

    let same = rpm_line("neubox", "0.5.0", "1", &rpm_arch());
    let mut fixture = new_rpm_fixture(&same);
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert_eq!(joined.len(), 3, "{joined:?}");
    assert!(joined[1].contains("dnf install -y"));
    assert!(joined[1].contains(&fixture.path));
    let _ = target;

    let mut fixture = new_rpm_fixture("");
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert!(!joined.join("\n").contains("__node_maintenance__ pause"));
    assert!(joined[0].contains("dnf install -y"));
    assert!(fixture.out.string().contains("跳过"));
}

#[test]
fn node_update_rpm_failures_and_preflights() {
    let target = rpm_line("neubox", "0.6.0", "20250101T000000Z", &rpm_arch());
    let same = rpm_line("neubox", "0.5.0", "1", &rpm_arch());

    let mut fixture = new_rpm_fixture(&same);
    fixture.state.lock().unwrap().silent_noop = true;
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("安装后仍是"));
    assert!(
        !fixture
            .fake
            .joined()
            .iter()
            .any(|command| command.contains("__node_maintenance__ setup"))
    );

    let mut fixture = new_rpm_fixture(&target);
    fixture.fake.set_codes(&[1]);
    assert_eq!(fixture.run_update(&[]), 1);
    assert_eq!(fixture.fake.commands().len(), 1);
    assert!(fixture.err.string().contains("暂停旧 Worker 失败"));

    let mut fixture = new_rpm_fixture(&target);
    fixture.fake.set_codes(&[0, 1]);
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("dnf reinstall 退出码 1"));
    assert!(
        !fixture
            .fake
            .joined()
            .iter()
            .any(|command| command.contains("__node_maintenance__ setup"))
    );

    for code in [2, 7] {
        let mut fixture = new_rpm_fixture(&target);
        fixture.fake.set_codes(&[0, 0, code]);
        assert_eq!(fixture.run_update(&[]), code);
        if code == 2 {
            assert!(fixture.err.string().contains("保持暂停"));
            assert!(fixture.err.string().contains("node resume"));
        } else {
            assert!(fixture.err.string().contains("新版 setup 未成功"));
        }
    }

    let mut fixture = new_rpm_fixture(&target);
    assert_eq!(fixture.run_update(&["--skip-pause", "--timeout", "15"]), 0);
    let joined = fixture.fake.joined();
    assert!(!joined[0].contains("__node_maintenance__ pause"));
    assert!(joined[0].contains("dnf reinstall"));
    assert!(joined.last().unwrap().contains("--timeout 15"));

    let mut fixture = new_rpm_fixture(&target);
    fixture.fake.set_answer("", "");
    let legacy = fixture.fake.legacy();
    std::fs::write(&legacy, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
    fixture.app.node.as_mut().unwrap().legacy_control = vec![legacy.clone()];
    fixture.fake.set_self_check("");
    fixture.fake.set_codes(&[0, 0, 0]);
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert_eq!(joined.len(), 3, "{joined:?}");
    assert!(joined[0].contains(&format!(
        "{} --config {} pause",
        legacy,
        fixture.fake.config()
    )));
    assert!(joined[2].contains("__node_maintenance__ setup"));

    let mut fixture = new_rpm_fixture(&target);
    let legacy = fixture.fake.legacy();
    std::fs::write(&legacy, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o755)).unwrap();
    fixture.app.node.as_mut().unwrap().legacy_control = vec![legacy.clone()];
    fixture.fake.set_codes(&[124]);
    assert_eq!(fixture.run_update(&[]), 124);
    assert_eq!(fixture.fake.commands().len(), 1);
    assert!(!fixture.fake.joined()[0].contains(&legacy));

    let mut fixture = new_rpm_fixture(&target);
    fixture.state.lock().unwrap().package_file = rpm_line("neubox-webui", "1.0", "1", &rpm_arch());
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("不是 neubox"));
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_rpm_fixture("");
    fixture.state.lock().unwrap().legacy_installed = rpm_line("neuboxd", "0.5.0", "1", &rpm_arch());
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("neuboxd"));
    assert!(fixture.err.string().contains("preun") || fixture.err.string().contains("迁移"));
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_rpm_fixture(&target);
    fixture.state.lock().unwrap().package_file =
        rpm_line("neubox", "0.6.0", "20250101T000000Z", &foreign_rpm_arch());
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("架构"));
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_rpm_fixture(&target);
    assert_eq!(
        fixture
            .app
            .run(&strings(&["node", "update", "/nonexistent/neubox.rpm"])),
        1
    );
    assert!(fixture.err.string().contains("找不到安装包"));
    let (mut app, _, _) = node_app(&fixture.fake, &[]);
    assert_eq!(run_cli(&mut app, &["node", "update"]), 2);
    assert_eq!(
        run_cli(&mut app, &["node", "update", "--bogus", &fixture.path]),
        2
    );
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_rpm_fixture(&target);
    fixture.app.look_path = Box::new(look_path_map(&[
        ("rpm", "/usr/bin/rpm"),
        ("systemctl", "/usr/bin/systemctl"),
    ]));
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("尚未停服"));
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_rpm_fixture(&target);
    fixture.app.get_euid = Box::new(|| 1000);
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("sudo neubox node update"));
    assert!(fixture.fake.commands().is_empty());

    // verify setup timeout and that the worker is not required to be reachable
    let mut fixture = new_rpm_fixture(&target);
    fixture.app.config.worker_url = "http://127.0.0.1:1".to_string();
    fixture.app.worker = api::Client::new("http://127.0.0.1:1");
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
}

#[test]
fn node_update_deb_sequences_and_failures() {
    let version = "0.6.0-20250101T0000000Z";
    let mut fixture = new_deb_fixture(&deb_installed(version, ""));
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert_eq!(joined.len(), 3, "{joined:?}");
    assert!(joined[0].contains("__node_maintenance__ pause"));
    assert!(joined[1].contains(&format!(
        "apt-get install -y --reinstall -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold --allow-downgrades {}",
        fixture.path
    )));
    assert!(joined[2].contains("__node_maintenance__ setup"));
    assert!(fixture.out.string().contains("verified"));

    let mut fixture = new_deb_fixture("");
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert!(!joined.join("\n").contains("__node_maintenance__ pause"));
    assert!(joined[0].contains(&format!(
        "apt-get install -y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold --allow-downgrades {}",
        fixture.path
    )));
    assert!(!joined[0].contains("--reinstall"));

    let mut fixture = new_deb_fixture("");
    fixture.state.lock().unwrap().units.insert(
        "is-active neuboxd.service".to_string(),
        "active".to_string(),
    );
    assert_eq!(fixture.run_update(&[]), 0, "{}", fixture.err.string());
    let joined = fixture.fake.joined();
    assert_eq!(joined.len(), 3);
    assert!(joined[0].contains("__node_maintenance__ pause"));

    let mut fixture = new_deb_fixture(&deb_installed(version, ""));
    fixture.app.look_path = Box::new(look_path_map(&[
        ("sudo", "/usr/bin/sudo"),
        ("dpkg-query", "/usr/bin/dpkg-query"),
        ("dpkg-deb", "/usr/bin/dpkg-deb"),
        ("systemctl", "/usr/bin/systemctl"),
    ]));
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.fake.commands().is_empty());
    assert!(fixture.err.string().contains("尚未停服"));

    let mut fixture = new_deb_fixture(&deb_installed(version, ""));
    fixture.state.lock().unwrap().package_file = format!("neubox-webui\n1.0\n{}\n", deb_arch());
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("不是 neubox"));
    assert!(fixture.fake.commands().is_empty());

    for status in [
        "deinstall ok config-files",
        "install ok unpacked",
        "deinstall ok installed",
    ] {
        let mut fixture = new_deb_fixture(&deb_installed(version, status));
        assert_eq!(
            fixture.run_update(&[]),
            0,
            "{status}: {}",
            fixture.err.string()
        );
        let joined = fixture.fake.joined();
        assert!(joined[0].contains("apt-get install -y"));
        assert!(!joined[0].contains("--reinstall"));
        assert!(!joined.join("\n").contains("__node_maintenance__ pause"));
    }

    let mut fixture = new_deb_fixture(&deb_installed(version, ""));
    fixture.state.lock().unwrap().package_file =
        format!("neubox\n{}\n{}\n", version, foreign_deb_arch());
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("架构"));
    assert!(fixture.fake.commands().is_empty());

    let mut fixture = new_deb_fixture(&deb_installed("0.5.0-1", ""));
    fixture.state.lock().unwrap().silent_noop = true;
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.err.string().contains("安装后仍是"));
    assert!(
        !fixture
            .fake
            .joined()
            .iter()
            .any(|command| command.contains("__node_maintenance__ setup"))
    );

    let mut fixture = new_deb_fixture("");
    let legacy_root = fixture.app.node.as_ref().unwrap().legacy_root.clone();
    std::fs::create_dir_all(&legacy_root).unwrap();
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.fake.commands().is_empty());
    assert!(fixture.err.string().contains("旧 /opt"));
    assert!(fixture.err.string().contains("迁移"));

    let mut fixture = new_deb_fixture(&deb_installed(version, ""));
    fixture.state.lock().unwrap().units.insert(
        "is-active neu-box-worker.service".to_string(),
        "active".to_string(),
    );
    // legacy_root path may have been created only by the previous fixture's
    // temp dir; the deployment signal here is the active legacy unit.
    assert_eq!(fixture.run_update(&[]), 1);
    assert!(fixture.fake.commands().is_empty());
    assert!(fixture.err.string().contains("旧 /opt"));

    let mut fixture = new_deb_fixture("");
    let bad = format!("{}/neubox.tar.gz", fixture.fake.dir_path());
    std::fs::write(&bad, "x").unwrap();
    let args = strings(&["node", "update", &bad]);
    assert_eq!(fixture.app.run(&args), 1);
    assert!(fixture.fake.commands().is_empty());
    assert!(fixture.err.string().contains(".rpm 或 .deb"));
}

#[test]
fn sandbox_list_and_wait_single_timeout_and_submit_errors() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/sandbox/list" => MockResponse::json(
            200,
            json!({
                "sandboxes": [{
                    "name": "sbx_yuxd_1.slice", "owner": "alice", "state": "ACTIVE",
                    "devices": ["234:0"], "cpu": 2, "mem": "4G"
                }]
            }),
        ),
        _ => MockResponse::json(404, json!({"error": "not found"})),
    });
    let (mut app, out, err) = test_app(server.url());
    assert_eq!(
        run_cli(&mut app, &["list", "--sandboxes"]),
        0,
        "{}",
        err.string()
    );
    for expected in ["count:", "sbx_yuxd_1.slice", "alice", "234:0", "memory:"] {
        assert!(out.string().contains(expected), "missing {expected}");
    }
    out.reset();
    assert_eq!(run_cli(&mut app, &["--json", "list", "--sandboxes"]), 0);
    let value: Value = serde_json::from_str(&out.string()).unwrap();
    assert_eq!(value["sandboxes"][0]["name"], "sbx_yuxd_1.slice");
    assert_eq!(run_cli(&mut app, &["list", "--sandboxes", "--health"]), 2);

    let running = MockServer::start(|request| {
        if request.path.ends_with("/log") {
            MockResponse::json(200, json!({"data": "", "offset": 0, "total_size": 0}))
        } else {
            MockResponse::json(200, json!({"task_id": "slow", "status": "running"}))
        }
    });
    let (mut app, _, err) = test_app(running.url());
    let started = Instant::now();
    assert_eq!(
        run_cli(
            &mut app,
            &["wait", "slow", "--interval", "1ms", "--timeout", "10ms"]
        ),
        1
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(err.string().contains("等待任务 slow 超时"));

    let (mut app, _, err) = test_app("http://127.0.0.1:1");
    app.input = Some(Box::new(std::io::Cursor::new(b"  \n".to_vec())));
    assert_eq!(run_cli(&mut app, &["submit", "--script", "-"]), 2);
    assert!(err.string().contains("脚本不能为空"));

    let (mut app, _, _) = test_app("http://127.0.0.1:1");
    app.input = Some(Box::new(std::io::Cursor::new(b"echo\0bad".to_vec())));
    assert_eq!(run_cli(&mut app, &["submit", "--script", "-"]), 2);

    for args in [
        vec![
            "submit", "--image", "img", "--mount", "bad", "--", "echo", "hi",
        ],
        vec![
            "submit",
            "--image",
            "img",
            "--mount",
            "/tmp:/x:zz",
            "--",
            "echo",
            "hi",
        ],
        vec![
            "submit", "--image", "img", "--output", "a:b:c", "--", "echo", "hi",
        ],
        vec![
            "submit",
            "--image",
            "img",
            "--output",
            "/tmp:relative",
            "--",
            "echo",
            "hi",
        ],
        vec!["submit", "--container", "x", "--", "echo", "hi"],
        vec!["submit", "--unknown", "--", "echo", "hi"],
    ] {
        let (mut app, _, _) = test_app("http://127.0.0.1:1");
        assert_eq!(run_cli(&mut app, &args), 2, "{args:?}");
    }
}

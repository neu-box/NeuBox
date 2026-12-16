use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::api;
use crate::dockerargs::build_docker_args;

use super::App;
use super::options::null_default;
use super::output::{OutputField, go_quote};

pub(crate) const DOCKER_RUN_USAGE: &str = "neubox docker run <docker run 参数...>";
pub(crate) const DOCKER_START_USAGE: &str =
    "neubox docker start <容器> [docker start 的其他参数...]";
pub(crate) const DOCKER_RESTART_USAGE: &str = "neubox docker restart <容器>";
pub(crate) const DOCKER_STATUS_USAGE: &str = "neubox docker status <容器>";

pub(crate) const DOCKER_START_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const DOCKER_START_CONFIRM_POLL: Duration = Duration::from_millis(100);

impl<'a> App<'a> {
    pub(crate) fn run_docker(&mut self, args: &[String]) -> i32 {
        if args.is_empty() {
            return self.usage_error(&format!("用法: {}", DOCKER_RUN_USAGE));
        }
        match args[0].as_str() {
            "run" => {}
            "start" => return self.run_docker_start(&args[1..]),
            "restart" => return self.run_docker_restart(&args[1..]),
            "status" => return self.run_docker_status(&args[1..]),
            "exec" => {
                return self.usage_error(
                    "neubox docker exec 不支持更换设备授权。请先用 neubox docker status <容器> 查看授权，再使用 docker exec <容器> <命令>；详见 neubox help verbose",
                );
            }
            "help" | "-h" | "--help" => {
                if args.len() == 2 && args[1] == "verbose" {
                    self.print_verbose_help();
                } else if args.len() == 1 {
                    self.print_help();
                } else {
                    return self.usage_error("用法: neubox help [verbose]");
                }
                return 0;
            }
            other => {
                return self
                    .usage_error(&format!("不支持 neubox docker {}；详见 neubox help", other));
            }
        }
        let (sandbox_name, code) = self.resolve_own_sandbox();
        if code != 0 {
            return code;
        }
        let docker_binary = match (self.look_path)("docker") {
            Ok(path) => path,
            Err(_) => {
                self.print_error(
                    "docker_not_found",
                    "未找到 Docker CLI。请确认 Docker 已安装且 docker 命令位于 PATH 中",
                );
                return 1;
            }
        };
        let argv = build_docker_args(&sandbox_name, &args[1..]);
        let mut full = vec![docker_binary.clone()];
        full.extend(argv);
        let environment = self.docker_environment();
        if let Err(error) = (self.exec_fn)(&docker_binary, &full, &environment) {
            self.print_error(
                "docker_exec_failed",
                &format!("启动 docker 失败: {}", error),
            );
            return 1;
        }
        0
    }

    fn run_docker_start(&mut self, args: &[String]) -> i32 {
        if args.is_empty() || args[0].starts_with('-') {
            return self.usage_error(&format!("用法: {}", DOCKER_START_USAGE));
        }
        let attached = match docker_start_attach_option(&args[1..]) {
            Ok(attached) => attached,
            Err(error) => return self.usage_error(&error),
        };
        if (self.inside_container)() {
            return self.usage_error("请在宿主机终端中执行 neubox docker start");
        }
        let container = args[0].clone();
        let docker_binary = match (self.look_path)("docker") {
            Ok(path) => path,
            Err(_) => {
                self.print_error(
                    "docker_not_found",
                    "未找到 Docker CLI。请确认 Docker 已安装且 docker 命令位于 PATH 中",
                );
                return 1;
            }
        };
        let info = match self.inspect_docker_container(&docker_binary, &container) {
            Ok(info) => info,
            Err(error) => return self.internal_error("docker_inspect_failed", &error),
        };
        if info.state_running {
            return self.usage_error(&format!(
                "容器正在运行。如需更换设备授权，请使用 neubox docker restart {}",
                container
            ));
        }
        if info
            .annotations
            .get("sandbox_cgroup")
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
        {
            return self.usage_error(
                "该容器不受 Neu Box 管理，无法分配设备。请使用 neubox docker run 创建容器",
            );
        }
        let sandbox_name = match self.lend_sandbox_to(&info.id) {
            Ok(name) => name,
            Err(error) => return self.internal_error("sandbox_not_lent", &error),
        };
        let mut argv = vec![docker_binary.clone(), "start".to_string()];
        argv.extend(args.iter().cloned());
        if attached {
            return self.run_attached_docker_start(
                &docker_binary,
                argv,
                &container,
                &info.id,
                &sandbox_name,
            );
        }
        let environment = self.docker_environment();
        let status = match (self.run_fn)(&docker_binary, &argv, &environment) {
            Ok(status) => status,
            Err(error) => {
                self.print_error(
                    "docker_exec_failed",
                    &format!("启动 docker 失败: {}", error),
                );
                return 1;
            }
        };
        if status != 0 {
            return status;
        }
        self.confirm_start_binding(&docker_binary, &container, &info.id, &sandbox_name)
    }

    fn run_attached_docker_start(
        &mut self,
        binary: &str,
        argv: Vec<String>,
        container: &str,
        container_id: &str,
        sandbox_name: &str,
    ) -> i32 {
        let environment = self.docker_environment();
        let started = match (self.start_fn)(binary, &argv, &environment) {
            Ok(started) => started,
            Err(error) => return self.internal_error("docker_exec_failed", &error),
        };
        let started: Arc<dyn super::StartedCommand> = Arc::from(started);
        let (sender, receiver) = mpsc::channel::<Result<i32, String>>();
        let waiter = Arc::clone(&started);
        std::thread::spawn(move || {
            let result = waiter.wait();
            let _ = sender.send(result);
        });
        let deadline = Instant::now() + DOCKER_START_CONFIRM_TIMEOUT;
        let mut completed: Option<Result<i32, String>> = None;
        loop {
            let (state, actual_sandbox, error) = self.start_intent_state(container_id);
            if let Err(error) = error {
                self.abort_attached_start(
                    &started,
                    &receiver,
                    binary,
                    container_id,
                    completed.is_some(),
                );
                return self.internal_error("sandbox_binding_unknown", &error);
            }
            if state == "consumed" {
                if actual_sandbox != sandbox_name {
                    self.abort_attached_start(
                        &started,
                        &receiver,
                        binary,
                        container_id,
                        completed.is_some(),
                    );
                    return self.internal_error(
                        "sandbox_binding_mismatch",
                        &format!(
                            "容器 {} 的设备授权属于沙盒 {}，预期为 {}",
                            container,
                            go_quote(&actual_sandbox),
                            go_quote(sandbox_name)
                        ),
                    );
                }
                self.print_started(container, container_id, sandbox_name);
                if completed.is_none() {
                    completed = Some(
                        receiver
                            .recv()
                            .unwrap_or_else(|_| Err("docker start 等待结果失败".to_string())),
                    );
                }
                return match completed.unwrap() {
                    Ok(status) => status,
                    Err(error) => self.internal_error("docker_exec_failed", &error),
                };
            }
            if completed.is_some() || Instant::now() > deadline {
                let had_completed = completed.is_some();
                self.abort_attached_start(&started, &receiver, binary, container_id, had_completed);
                if let Some(result) = &completed {
                    match result {
                        Err(error) => {
                            return self.internal_error("docker_exec_failed", error);
                        }
                        Ok(status) if *status != 0 => return *status,
                        Ok(_) => {}
                    }
                }
                self.print_error(
                    "sandbox_not_bound",
                    &format!(
                        "无法确认容器 {} 对沙盒 {} 的设备授权；已尝试停止容器。请检查容器和 Worker 状态",
                        container, sandbox_name
                    ),
                );
                return 1;
            }
            match receiver.recv_timeout(DOCKER_START_CONFIRM_POLL) {
                Ok(result) => completed = Some(result),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
    }

    fn abort_attached_start(
        &mut self,
        started: &Arc<dyn super::StartedCommand>,
        receiver: &Receiver<Result<i32, String>>,
        binary: &str,
        container_id: &str,
        completed: bool,
    ) {
        if !completed {
            if let Err(error) = started.kill() {
                self.print_warning(
                    "docker_client_kill_failed",
                    &format!("无法中止 docker start -a: {}", error),
                );
            }
            if receiver.recv_timeout(DOCKER_START_CONFIRM_TIMEOUT).is_err() {
                self.print_warning(
                    "docker_client_wait_failed",
                    "中止后 docker start -a 仍未退出",
                );
            }
        }
        self.stop_after_binding_failure(binary, container_id, completed);
    }

    pub(crate) fn confirm_start_binding(
        &mut self,
        docker_binary: &str,
        container: &str,
        container_id: &str,
        sandbox_name: &str,
    ) -> i32 {
        match self.wait_start_binding(container_id, sandbox_name) {
            Err(error) => {
                self.stop_after_binding_failure(docker_binary, container_id, true);
                self.internal_error(
                    "sandbox_binding_unknown",
                    &format!(
                        "无法确认容器 {} 是否已绑定沙盒 {}: {}",
                        container, sandbox_name, error
                    ),
                )
            }
            Ok(true) => self.print_started(container, container_id, sandbox_name),
            Ok(false) => {
                self.stop_after_binding_failure(docker_binary, container_id, true);
                self.print_error(
                    "sandbox_not_bound",
                    &format!(
                        "无法确认容器 {} 对沙盒 {} 的设备授权；已尝试停止容器。请检查容器和 Worker 状态",
                        container, sandbox_name
                    ),
                );
                1
            }
        }
    }

    pub(crate) fn wait_start_binding(
        &mut self,
        container_id: &str,
        expected_sandbox: &str,
    ) -> Result<bool, String> {
        let deadline = Instant::now() + DOCKER_START_CONFIRM_TIMEOUT;
        loop {
            let (state, sandbox_name, error) = self.start_intent_state(container_id);
            error?;
            if state == "consumed" {
                if sandbox_name != expected_sandbox {
                    return Err(format!(
                        "设备授权属于沙盒 {}，预期为 {}",
                        go_quote(&sandbox_name),
                        go_quote(expected_sandbox)
                    ));
                }
                return Ok(true);
            }
            if Instant::now() > deadline {
                break;
            }
            std::thread::sleep(DOCKER_START_CONFIRM_POLL);
        }
        Ok(false)
    }

    fn start_intent_state(&mut self, container_id: &str) -> (String, String, Result<(), String>) {
        let pid = (self.get_pid)();
        let query = vec![
            ("container_id".to_string(), container_id.to_string()),
            ("username".to_string(), self.config.username.clone()),
            ("pid".to_string(), pid.to_string()),
        ];
        let (status, raw) =
            match self
                .worker
                .request("GET", "/container/intent", Some(&query), None)
            {
                Ok(result) => result,
                Err(error) => return (String::new(), String::new(), Err(error)),
            };
        if api::response_error(status, &raw).is_some() {
            let (message, _) = api::error_details(status, &raw);
            return (
                String::new(),
                String::new(),
                Err(format!("HTTP {} {}", status, message)),
            );
        }
        #[derive(Deserialize)]
        struct IntentResponse {
            #[serde(default)]
            state: Option<String>,
            #[serde(default)]
            sandbox_name: Option<String>,
        }
        let response: IntentResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return (String::new(), String::new(), Err(error)),
        };
        match response.state {
            None => (String::new(), String::new(), Ok(())),
            Some(state) => (state, response.sandbox_name.unwrap_or_default(), Ok(())),
        }
    }

    pub(crate) fn stop_after_binding_failure(
        &mut self,
        docker_binary: &str,
        container_id: &str,
        start_completed: bool,
    ) {
        let stop_argv = vec!["stop".to_string(), container_id.to_string()];
        let mut stop_error = match (self.output_fn)(docker_binary, &stop_argv) {
            Ok(_) => return,
            Err(error) => error,
        };
        let mut deadline = Instant::now();
        if !start_completed {
            deadline += Duration::from_secs(2);
        }
        let mut inspect_error: Option<String>;
        loop {
            let inspection = self.inspect_docker_container(docker_binary, container_id);
            match &inspection {
                Ok(info) => {
                    inspect_error = None;
                    if info.state_running {
                        match (self.output_fn)(docker_binary, &stop_argv) {
                            Ok(_) => return,
                            Err(error) => stop_error = error,
                        }
                    }
                }
                Err(error) => inspect_error = Some(error.clone()),
            }
            if Instant::now() > deadline {
                if let Ok(info) = &inspection
                    && !info.state_running
                {
                    return;
                }
                break;
            }
            std::thread::sleep(DOCKER_START_CONFIRM_POLL);
        }
        if let Some(error) = inspect_error {
            self.print_warning(
                "docker_inspect_failed",
                &format!(
                    "停止后无法确认容器 {} 状态: {}",
                    shorthand_container_id(container_id),
                    error
                ),
            );
        }
        self.print_warning(
            "docker_stop_failed",
            &format!(
                "无法停止授权未确认的容器 {}: {}",
                shorthand_container_id(container_id),
                stop_error
            ),
        );
    }

    pub(crate) fn print_started(
        &mut self,
        container: &str,
        container_id: &str,
        sandbox_name: &str,
    ) -> i32 {
        if self.json_output {
            let value = serde_json::json!({
                "container": container,
                "container_id": container_id,
                "sandbox": sandbox_name,
                "bound": true,
            });
            let _ = self.print_json_value(&value);
            return 0;
        }
        self.print_fields(&[
            OutputField::new("result", "started"),
            OutputField::new("container", &shorthand_container_id(container_id)),
            OutputField::new("sandbox", sandbox_name),
        ]);
        0
    }

    pub(crate) fn lend_sandbox_to(&mut self, container_id: &str) -> Result<String, String> {
        let pid = (self.get_pid)();
        let payload = serde_json::json!({
            "username": self.config.username,
            "pid": pid,
            "container_id": container_id,
        });
        let (status, raw) =
            match self
                .worker
                .request("POST", "/container/intent", None, Some(&payload))
            {
                Ok(result) => result,
                Err(error) => return Err(format!("请求 Worker 失败: {}", error)),
            };
        if api::response_error(status, &raw).is_some() {
            let (message, code) = api::error_details(status, &raw);
            if !code.is_empty() {
                return Err(format!("HTTP {} {} ({})", status, message, code));
            }
            return Err(format!("HTTP {} {}", status, message));
        }
        #[derive(Deserialize)]
        struct IntentResponse {
            #[serde(default, deserialize_with = "null_default")]
            sandbox_name: String,
        }
        let response: IntentResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return Err(format!("Worker 返回的不是合法 JSON: {}", error)),
        };
        let sandbox_name = response.sandbox_name.trim().to_string();
        if sandbox_name.is_empty() {
            return Err("Worker 响应缺少沙盒信息".to_string());
        }
        Ok(sandbox_name)
    }

    pub(crate) fn resolve_own_sandbox(&mut self) -> (String, i32) {
        if (self.inside_container)() {
            self.print_error(
                "sandbox_lookup_unsupported",
                "请在宿主机终端中执行 neubox docker run",
            );
            return (String::new(), 1);
        }
        let self_pid = (self.get_pid)();
        let query = vec![("pid".to_string(), self_pid.to_string())];
        let (status, raw) = match self
            .worker
            .request("GET", "/sandbox/status", Some(&query), None)
        {
            Ok(result) => result,
            Err(error) => return (String::new(), self.request_error(&error)),
        };
        if api::response_error(status, &raw).is_some() {
            let code = self.worker_failure(status, &raw);
            return (String::new(), code);
        }
        #[derive(Deserialize)]
        struct StatusResponse {
            #[serde(default)]
            sandbox_name: Option<String>,
        }
        let response: StatusResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => {
                return (
                    String::new(),
                    self.internal_error("invalid_worker_response", &error),
                );
            }
        };
        match response.sandbox_name {
            Some(name) if !name.trim().is_empty() => (name.trim().to_string(), 0),
            _ => {
                self.print_error(
                    "not_in_sandbox",
                    "当前进程未获得设备授权。请在命令任务中使用：neubox submit --wait --device-num N -- neubox docker run ...",
                );
                (String::new(), 1)
            }
        }
    }
}

pub(crate) fn shorthand_container_id(container_id: &str) -> String {
    if container_id.len() > 12 {
        container_id[..12].to_string()
    } else {
        container_id.to_string()
    }
}

pub(crate) fn docker_start_attach_option(options: &[String]) -> Result<bool, String> {
    let mut attached = false;
    let mut index = 0usize;
    while index < options.len() {
        let option = options[index].as_str();
        match option {
            "-a" | "--attach" | "-ai" | "-ia" => attached = true,
            "-i" | "--interactive" => attached = true,
            "--checkpoint" | "--checkpoint-dir" => {
                return Err("neubox docker start 不支持从 checkpoint 恢复容器".to_string());
            }
            "--detach-keys" => {
                index += 1;
                if index == options.len() {
                    return Err(format!("docker start 选项 {} 缺少参数", option));
                }
            }
            "-a=true" | "--attach=true" | "-i=true" | "--interactive=true" => attached = true,
            "-a=false" | "--attach=false" | "-i=false" | "--interactive=false" => {}
            _ if option.starts_with("--checkpoint=")
                || option.starts_with("--checkpoint-dir=")
                || option.starts_with("--detach-keys=") => {}
            _ if option.starts_with('-') => {
                return Err(format!("不支持的 docker start 选项 {}", option));
            }
            _ => {
                return Err(format!(
                    "neubox docker start 只接受一个容器；额外参数 {}",
                    go_quote(option)
                ));
            }
        }
        index += 1;
    }
    Ok(attached)
}

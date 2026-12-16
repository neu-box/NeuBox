use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use crate::api;
use crate::api::path_escape;

use super::App;
use super::options::format_timeout_seconds;
use super::options::{TasksOptions, null_default, option_value, parse_go_duration};
use super::output::{
    OutputField, format_cpu, format_devices, format_memory, format_result_time, go_quote,
    go_sprint_value, trim_crlf,
};
use super::sandbox::{SandboxListResponse, SandboxRecord};
use super::submit::{QueuePosition, format_queue_position};

const TASKS_USAGE: &str = "用法: neubox result <task_id>";

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TaskResult {
    #[serde(default)]
    pub returncode: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    pub timed_out: bool,
    #[serde(default)]
    pub error: Option<Value>,
}

impl serde::Serialize for TaskResult {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("TaskResult", 3)?;
        state.serialize_field("returncode", &self.returncode)?;
        state.serialize_field("timed_out", &self.timed_out)?;
        state.serialize_field("error", &self.error)?;
        state.end()
    }
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct IdleWatchdog {
    #[serde(default, deserialize_with = "null_default")]
    pub phase: String,
    #[serde(default, deserialize_with = "null_default")]
    pub observed_idle_seconds: Option<f64>,
    #[serde(default, deserialize_with = "null_default")]
    pub remaining_seconds: Option<f64>,
    #[serde(default, deserialize_with = "null_default")]
    pub reason: String,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TaskResultResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub task_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub kind: String,
    #[serde(default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub user_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub command: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub position: i64,
    #[serde(default)]
    pub queue_position: Option<QueuePosition>,
    #[serde(default, deserialize_with = "null_default")]
    pub pid: i64,
    #[serde(default, rename = "sandbox_name", deserialize_with = "null_default")]
    pub sandbox: String,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub mem: String,
    #[serde(default, deserialize_with = "null_default")]
    pub device_num: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub device_ids: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    pub devices: Vec<String>,
    #[serde(default)]
    pub created_at: Option<f64>,
    #[serde(default)]
    pub finished_at: Option<f64>,
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
    #[serde(default)]
    pub effective_timeout_seconds: Option<f64>,
    #[serde(default)]
    pub idle_watchdog: Option<IdleWatchdog>,
    #[serde(default)]
    pub result: Option<TaskResult>,
}

#[derive(Deserialize)]
struct TaskQueueResponse {
    #[serde(default, deserialize_with = "null_default")]
    queue: Vec<Value>,
    #[serde(default, deserialize_with = "null_default")]
    total_pending: i64,
}

#[derive(Deserialize)]
struct TaskVisibilityProbe {
    #[serde(default, deserialize_with = "null_default")]
    status: String,
    #[serde(default)]
    created_at: Option<f64>,
    #[serde(default)]
    finished_at: Option<f64>,
}

pub(crate) fn parse_tasks_options(args: &[String]) -> Result<TasksOptions, String> {
    let mut options = TasksOptions::default();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--all" => {
                options.all = true;
                options.history = true;
            }
            "--history" => options.history = true,
            "--sandboxes" => options.sandboxes = true,
            "--health" => options.health = true,
            "--no-command" => options.no_command = true,
            "--color" | "--no-color" => {
                options.color = Some(args[index] == "--color");
            }
            "--topk" | "-k" | "--hash" | "--task-id" | "--status" | "--user" | "-u"
            | "--command" => {
                let name = args[index].clone();
                let raw = option_value(args, &mut index)?;
                match name.as_str() {
                    "--topk" | "-k" => match raw.parse::<i64>() {
                        Ok(value) if value >= -1 => options.topk = value,
                        _ => {
                            return Err(format!(
                                "--topk 必须是大于等于 -1 的整数: {}",
                                go_quote(&raw)
                            ));
                        }
                    },
                    "--hash" | "--task-id" => {
                        if raw.trim().is_empty() {
                            return Err(format!("{} 需要任务 ID", name));
                        }
                        options.ids.push(raw);
                    }
                    "--status" => options.status = raw,
                    "--user" | "-u" => options.user = raw,
                    "--command" => match regex::Regex::new(&raw) {
                        Ok(regex) => options.command = Some(regex),
                        Err(error) => return Err(format!("--command: {}", error)),
                    },
                    _ => {}
                }
            }
            "--since" => {
                let raw = option_value(args, &mut index)?;
                match parse_go_duration(&raw) {
                    Ok(value) if value > 0 => {
                        options.since = Duration::from_nanos(value as u64);
                        options.history = true;
                    }
                    _ => {
                        return Err(format!(
                            "--since 必须是正数时间间隔，例如 30m 或 6h：{}",
                            go_quote(&raw)
                        ));
                    }
                }
            }
            other => return Err(format!("未知 list 选项: {}", other)),
        }
        index += 1;
    }
    if options.sandboxes && (options.history || !options.status.is_empty() || options.health) {
        return Err("--sandboxes 不能与历史记录、状态筛选或 --health 同时使用".to_string());
    }
    Ok(options)
}

impl<'a> App<'a> {
    pub(crate) fn run_tasks(&mut self, args: &[String]) -> i32 {
        self.run_list(args)
    }

    pub(crate) fn run_list(&mut self, args: &[String]) -> i32 {
        let options = match parse_tasks_options(args) {
            Ok(options) => options,
            Err(error) => return self.usage_error(&error),
        };
        if options.sandboxes {
            return self.run_sandbox_list(&[]);
        }
        if options.health && !options.ids.is_empty() {
            let ids = options.ids.clone();
            return self.run_task_health(&ids, &options);
        }
        let (status, raw) = match self.worker.request("GET", "/tasks", None, None) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        let response: TaskQueueResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        let (recent, hidden) = filter_task_list(&response.queue, &options);
        let mut visible = select_tasks(&recent, &options);
        if options.health {
            let mut ids = Vec::new();
            for entry in &visible {
                if let Ok(task) = serde_json::from_value::<TaskResultResponse>(entry.clone())
                    && entry_kind(&task) == "task"
                    && !entry_id(&task).is_empty()
                {
                    ids.push(entry_id(&task));
                }
            }
            return self.run_task_health(&ids, &options);
        }
        let (sandbox_status, sandbox_raw) =
            match self.worker.request("GET", "/sandbox/list", None, None) {
                Ok(result) => result,
                Err(error) => return self.request_error(&error),
            };
        if api::response_error(sandbox_status, &sandbox_raw).is_some() {
            return self.worker_failure(sandbox_status, &sandbox_raw);
        }
        let sandboxes: SandboxListResponse = match api::decode_json(&sandbox_raw) {
            Ok(sandboxes) => sandboxes,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        let mut linked: HashSet<String> = HashSet::new();
        for entry in &visible {
            if let Ok(item) = serde_json::from_value::<TaskResultResponse>(entry.clone())
                && !item.sandbox.is_empty()
            {
                linked.insert(item.sandbox.clone());
            }
        }
        for sandbox in &sandboxes.sandboxes {
            if linked.contains(&sandbox.name) {
                continue;
            }
            visible.push(sandbox_entry(sandbox));
        }

        if self.json_output {
            if hidden == 0 && visible.len() == response.queue.len() && !options.no_command {
                let _ = self.print_json(&raw);
            } else {
                if options.no_command {
                    for entry in &mut visible {
                        let mut fields = match entry.as_object().cloned() {
                            Some(fields) => fields,
                            None => {
                                return self.internal_error(
                                    "invalid_worker_response",
                                    "解析 Worker JSON: 无法解析任务条目",
                                );
                            }
                        };
                        fields.remove("command");
                        *entry = Value::Object(fields);
                    }
                }
                let mut output = serde_json::Map::new();
                output.insert("queue".to_string(), Value::Array(visible));
                output.insert(
                    "total_pending".to_string(),
                    Value::from(response.total_pending),
                );
                let _ = self.print_json_value(&Value::Object(output));
            }
            return 0;
        }
        let mut fields = vec![
            OutputField::new("count", &visible.len().to_string()),
            OutputField::new("pending", &response.total_pending.to_string()),
        ];
        if hidden > 0 {
            fields.push(OutputField::new("hidden", &hidden.to_string()));
        }
        self.print_fields(&fields);
        let mut tasks = Vec::new();
        for entry in &visible {
            if let Ok(task) = serde_json::from_value::<TaskResultResponse>(entry.clone()) {
                tasks.push(task);
            }
        }
        if tasks.is_empty() {
            return 0;
        }
        for task in tasks {
            let _ = std::io::Write::write_all(&mut self.out, b"\n");
            let mut item = vec![
                OutputField::new(
                    "id",
                    &self.task_color(options.color, "1;36", &entry_id(&task)),
                ),
                OutputField::new("kind", &entry_kind(&task)),
                OutputField::new(
                    "state",
                    &self.task_color(options.color, status_color(&task.status), &task.status),
                ),
                OutputField::new("user", &self.task_color(options.color, "35", &task.user_id)),
            ];
            if entry_kind(&task) == "acquire" {
                if task.pid != 0 {
                    item.push(OutputField::new("pid", &task.pid.to_string()));
                }
                if !task.sandbox.is_empty() {
                    item.push(OutputField::new("sandbox", &task.sandbox));
                }
            } else if entry_kind(&task) == "task" && !options.no_command {
                item.push(OutputField::new("command", &task.command));
            }
            if !task.sandbox.is_empty() && entry_kind(&task) != "acquire" {
                item.push(OutputField::new("sandbox", &task.sandbox));
            }
            if task.queue_position.is_some() {
                item.push(OutputField::new(
                    "position",
                    &format_queue_position(&task.queue_position),
                ));
            } else if task.position > 0 {
                item.push(OutputField::new("position", &format!("#{}", task.position)));
            }
            if entry_kind(&task) == "acquire" {
                let devices = task_device_text(&task);
                if !devices.is_empty() {
                    item.push(OutputField::new("devices", &devices));
                }
            } else {
                item.extend(task_resource_fields(&task));
                item.extend(task_timeout_fields(&task));
                item.extend(task_idle_fields(&task));
            }
            self.print_fields(&item);
        }
        0
    }

    pub(crate) fn task_color(&self, color: Option<bool>, style: &str, value: &str) -> String {
        if style.is_empty() || value.is_empty() {
            return value.to_string();
        }
        let enabled = match color {
            Some(enabled) => enabled,
            None => {
                if !self.stdout_is_terminal {
                    false
                } else {
                    !(std::env::var("TERM")
                        .map(|term| term == "dumb")
                        .unwrap_or(false)
                        || std::env::var_os("NO_COLOR").is_some())
                }
            }
        };
        if !enabled {
            value.to_string()
        } else {
            format!("\x1b[{}m{}\x1b[0m", style, value)
        }
    }

    pub(crate) fn run_result(&mut self, args: &[String]) -> i32 {
        if args.len() != 1 || args[0].trim().is_empty() {
            return self.usage_error(TASKS_USAGE);
        }
        let task_id = args[0].trim().to_string();
        let path_id = path_escape(&task_id);
        let (status, raw) =
            match self
                .worker
                .request("GET", &format!("/tasks/{}", path_id), None, None)
            {
                Ok(result) => result,
                Err(error) => return self.request_error(&error),
            };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        let response: TaskResultResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        let log_query = vec![("raw".to_string(), "1".to_string())];
        let (log_status, log_raw) = match self.worker.request(
            "GET",
            &format!("/tasks/{}/log", path_id),
            Some(&log_query),
            None,
        ) {
            Ok(result) => result,
            Err(error) => {
                return self.request_error(&format!("获取任务日志: {}", error));
            }
        };
        if api::response_error(log_status, &log_raw).is_some() {
            return self.worker_failure(log_status, &log_raw);
        }
        if self.json_output {
            let mut output: BTreeMap<String, Value> = match api::decode_json(&raw) {
                Ok(output) => output,
                Err(error) => return self.internal_error("invalid_worker_response", &error),
            };
            output.insert(
                "log".to_string(),
                Value::String(String::from_utf8_lossy(&log_raw).to_string()),
            );
            let mut map = serde_json::Map::new();
            for (key, value) in output {
                map.insert(key, value);
            }
            let mut value = Value::Object(map);
            super::output::normalize_go_json_value(&mut value);
            let _ = self.print_json_value(&value);
            return 0;
        }
        let mut fields = vec![
            OutputField::new("task", &response.task_id),
            OutputField::new("state", &response.status),
        ];
        if let Some(result) = &response.result {
            if let Some(return_code) = result.returncode {
                fields.push(OutputField::new("return_code", &return_code.to_string()));
            }
            if result.timed_out {
                fields.push(OutputField::new("timed_out", "true"));
            }
            if let Some(error) = &result.error {
                fields.push(OutputField::new("error", &go_sprint_value(error)));
            }
        }
        fields.push(OutputField::new("user", &response.user_id));
        fields.push(OutputField::new("command", &response.command));
        fields.extend(task_resource_fields(&response));
        fields.extend(task_timeout_fields(&response));
        fields.extend(task_idle_fields(&response));
        let timestamp = response.finished_at.or(response.created_at);
        if let Some(timestamp) = timestamp {
            fields.push(OutputField::new("time", &format_result_time(timestamp)));
        }
        self.print_fields(&fields);
        if !log_raw.is_empty() {
            let _ = std::io::Write::write_all(&mut self.out, b"\nlog:\n");
            let text = String::from_utf8_lossy(&log_raw);
            let _ = std::io::Write::write_all(
                &mut self.out,
                format!("{}\n", trim_crlf(&text)).as_bytes(),
            );
        }
        0
    }
}

fn select_tasks(queue: &[Value], options: &TasksOptions) -> Vec<Value> {
    let mut selected = Vec::new();
    if !options.ids.is_empty()
        || !options.status.is_empty()
        || !options.user.is_empty()
        || options.command.is_some()
        || options.health
    {
        let ids: HashSet<&str> = options.ids.iter().map(String::as_str).collect();
        for entry in queue {
            let task = match serde_json::from_value::<TaskResultResponse>(entry.clone()) {
                Ok(task) => task,
                Err(_) => continue,
            };
            if options.health && entry_kind(&task) != "task" {
                continue;
            }
            if !ids.is_empty() && !ids.contains(entry_id(&task).as_str()) {
                continue;
            }
            if !options.status.is_empty() && options.status != task.status {
                continue;
            }
            if !options.user.is_empty() && options.user != task.user_id {
                continue;
            }
            if let Some(regex) = &options.command
                && !regex.is_match(&task.command)
            {
                continue;
            }
            selected.push(entry.clone());
        }
    } else {
        selected.extend_from_slice(queue);
    }
    if options.topk >= 0 && (options.topk as usize) < selected.len() {
        selected.truncate(options.topk as usize);
    }
    selected
}

fn filter_task_list(queue: &[Value], options: &TasksOptions) -> (Vec<Value>, usize) {
    if options.all {
        return (queue.to_vec(), 0);
    }
    let include_finished = options.history || !options.status.is_empty();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    let cutoff = now - options.since.as_secs_f64();
    let mut visible = Vec::with_capacity(queue.len());
    for entry in queue {
        if task_entry_visible(entry, cutoff, include_finished) {
            visible.push(entry.clone());
        }
    }
    let hidden = queue.len() - visible.len();
    (visible, hidden)
}

fn task_entry_visible(entry: &Value, cutoff: f64, include_finished: bool) -> bool {
    let probe = match serde_json::from_value::<TaskVisibilityProbe>(entry.clone()) {
        Ok(probe) => probe,
        Err(_) => return true,
    };
    if probe.status == "queued"
        || probe.status == "allocating"
        || probe.status == "running"
        || probe.status == "active"
    {
        return true;
    }
    if !include_finished {
        return false;
    }
    let timestamp = match probe.finished_at.or(probe.created_at) {
        Some(timestamp) => timestamp,
        None => return true,
    };
    let seconds = timestamp.trunc();
    seconds > cutoff
}

pub(crate) fn entry_kind(entry: &TaskResultResponse) -> String {
    if !entry.kind.is_empty() {
        entry.kind.clone()
    } else {
        "task".to_string()
    }
}

pub(crate) fn entry_id(entry: &TaskResultResponse) -> String {
    if !entry.id.is_empty() {
        entry.id.clone()
    } else {
        entry.task_id.clone()
    }
}

fn status_color(status: &str) -> &'static str {
    match status {
        "queued" | "pending" => "1;33",
        "running" => "1;32",
        "completed" => "1;36",
        "failed" => "1;31",
        "cancelled" | "canceled" => "1;90",
        _ => "",
    }
}

pub(crate) fn task_timeout_fields(task: &TaskResultResponse) -> Vec<OutputField> {
    let mut fields = Vec::new();
    if let Some(timeout) = task.timeout_seconds {
        fields.push(OutputField::new(
            "timeout",
            &format_timeout_seconds(timeout),
        ));
    }
    if let Some(effective) = task.effective_timeout_seconds
        && (task.timeout_seconds.is_none() || effective != task.timeout_seconds.unwrap())
    {
        fields.push(OutputField::new(
            "effective_timeout",
            &format_timeout_seconds(effective),
        ));
    }
    fields
}

pub(crate) fn task_idle_fields(task: &TaskResultResponse) -> Vec<OutputField> {
    let watchdog = match &task.idle_watchdog {
        Some(watchdog) => watchdog,
        None => return Vec::new(),
    };
    match watchdog.phase.as_str() {
        "idle" | "warning" | "terminating" | "unknown" => {}
        _ => return Vec::new(),
    }
    let mut fields = vec![OutputField::new("idle", &watchdog.phase)];
    if let Some(observed) = watchdog.observed_idle_seconds {
        fields.push(OutputField::new(
            "idle_for",
            &format_timeout_seconds(observed),
        ));
    }
    if let Some(remaining) = watchdog.remaining_seconds {
        fields.push(OutputField::new(
            "idle_remaining",
            &format_timeout_seconds(remaining),
        ));
    }
    if !watchdog.reason.is_empty() {
        fields.push(OutputField::new("idle_reason", &watchdog.reason));
    }
    fields
}

pub(crate) fn task_device_text(task: &TaskResultResponse) -> String {
    if !task.devices.is_empty() {
        return format_devices(&task.devices);
    }
    if !task.device_ids.is_empty() {
        return format!("requested {}", format_devices(&task.device_ids));
    }
    if task.device_num > 0 {
        return format!("requested {}", task.device_num);
    }
    String::new()
}

pub(crate) fn task_resource_fields(task: &TaskResultResponse) -> Vec<OutputField> {
    let devices = task_device_text(task);
    if task.cpu == 0 && (task.mem.is_empty() || task.mem == "0") && devices.is_empty() {
        return Vec::new();
    }
    let devices = if devices.is_empty() {
        "none".to_string()
    } else {
        devices
    };
    vec![
        OutputField::new("devices", &devices),
        OutputField::new("cpu", &format_cpu(task.cpu)),
        OutputField::new("memory", &format_memory(&task.mem)),
    ]
}

fn sandbox_entry(sandbox: &SandboxRecord) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_string(), Value::String(sandbox.name.clone()));
    map.insert("kind".to_string(), Value::String("sandbox".to_string()));
    map.insert("user_id".to_string(), Value::String(sandbox.owner.clone()));
    map.insert(
        "status".to_string(),
        Value::String(sandbox.state.to_lowercase()),
    );
    map.insert(
        "sandbox_name".to_string(),
        Value::String(sandbox.name.clone()),
    );
    map.insert(
        "devices".to_string(),
        match &sandbox.devices {
            Some(devices) => Value::Array(
                devices
                    .iter()
                    .map(|device| Value::String(device.clone()))
                    .collect(),
            ),
            None => Value::Null,
        },
    );
    map.insert("cpu".to_string(), Value::from(sandbox.cpu));
    map.insert("mem".to_string(), Value::String(sandbox.mem.clone()));
    Value::Object(map)
}

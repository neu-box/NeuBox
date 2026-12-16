use serde_json::{Map, Value, json};
use std::collections::HashMap;

use crate::config::parse_task_timeout;
use crate::identity::{IdentityError, require_non_root_task_user};
use crate::logs;
use crate::model::public_execution_target;
use crate::{Queue, SubmitError, SubmitTask};

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn body_object(body: &Value) -> Map<String, Value> {
    match body {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    }
}

fn query_string<'a>(query: &'a Value, key: &str) -> Option<&'a str> {
    query.get(key).and_then(Value::as_str)
}

fn parse_query_int(query: &Value, key: &str) -> i64 {
    match query.get(key) {
        None | Some(Value::Null) => 0,
        Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn parse_nonnegative_integer(raw: Option<&Value>, label: &str) -> Result<i64, String> {
    let Some(value) = raw else {
        return Ok(0);
    };
    let parsed = match value {
        Value::Bool(value) => i64::from(*value),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
            .ok_or_else(|| format!("{label} 必须是非负整数"))?,
        _ => return Err(format!("{label} 必须是非负整数")),
    };
    if parsed < 0 {
        return Err(format!("{label} 必须是非负整数"));
    }
    Ok(parsed)
}

fn parse_est_time(raw: Option<&Value>) -> i64 {
    let Some(value) = raw else {
        return 0;
    };
    let parsed = match value {
        Value::Bool(value) => i64::from(*value),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok()))
            .unwrap_or(-1),
        _ => return 0,
    };
    if parsed < 0 { 0 } else { parsed }
}

fn parse_host_pid(raw: Option<&Value>) -> Result<Option<i64>, String> {
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let parsed = match value {
        Value::Bool(value) => i64::from(*value),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))
            .ok_or_else(|| "host_pid 必须是整数".to_string())?,
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| "host_pid 必须是整数".to_string())?,
        _ => return Err("host_pid 必须是整数".to_string()),
    };
    Ok(Some(parsed))
}

fn parse_priority(raw: Option<&Value>) -> Result<i64, String> {
    let Some(value) = raw else {
        return Ok(0);
    };
    if let Value::Number(number) = value
        && let Some(parsed) = number.as_i64()
        && (0..=1).contains(&parsed)
    {
        return Ok(parsed);
    }
    Err(format!("priority 只能是 0（普通）或 1（赶论文）: {value}"))
}

fn normalize_device_id(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_string(),
        other => python_str(other).trim().to_string(),
    }
}

fn python_list_repr(values: &[Value]) -> String {
    let parts: Vec<String> = values
        .iter()
        .map(|value| match value {
            Value::String(text) => format!("'{text}'"),
            other => python_str(other),
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

impl Queue {
    pub fn http(
        &self,
        method: &str,
        path: &str,
        query: &Value,
        body: &Value,
        local: bool,
    ) -> (u16, Value) {
        let method = method.to_ascii_uppercase();
        let normalized = if path.len() > 1 && path.ends_with('/') {
            &path[..path.len() - 1]
        } else {
            path
        };
        if normalized == "/tasks" {
            return match method.as_str() {
                "POST" => self.http_create_task(body),
                "DELETE" => self.http_delete_tasks(body),
                "GET" => self.http_list_tasks(query),
                _ => (405, json!({"error": "method not allowed"})),
            };
        }
        if let Some(rest) = normalized.strip_prefix("/tasks/") {
            if rest.is_empty() {
                return (404, json!({"error": "not found"}));
            }
            if let Some(task_id) = rest.strip_suffix("/log") {
                if task_id.is_empty() {
                    return (404, json!({"error": "not found"}));
                }
                if method != "GET" {
                    return (405, json!({"error": "method not allowed"}));
                }
                return self.http_task_log(task_id, query);
            }
            if rest.contains('/') {
                return (404, json!({"error": "not found"}));
            }
            return match method.as_str() {
                "DELETE" => self.http_cancel_entry(rest, query, body),
                "GET" => self.http_get_task(rest),
                _ => (405, json!({"error": "method not allowed"})),
            };
        }
        if normalized == "/maintenance" {
            return if method == "GET" {
                (200, json!({"maintenance": self.maintenance_status()}))
            } else {
                (405, json!({"error": "method not allowed"}))
            };
        }
        if normalized == "/maintenance/pause" {
            if method != "POST" {
                return (405, json!({"error": "method not allowed"}));
            }
            if !local {
                return (403, json!({"error": "维护控制接口仅允许本机访问"}));
            }
            return (
                200,
                json!({
                    "message": "Worker 已暂停接收新任务和分配沙盒",
                    "maintenance": self.set_paused(true, true),
                }),
            );
        }
        if normalized == "/maintenance/resume" {
            if method != "POST" {
                return (405, json!({"error": "method not allowed"}));
            }
            if !local {
                return (403, json!({"error": "维护控制接口仅允许本机访问"}));
            }
            if self.maintenance_in_progress() {
                return (
                    409,
                    json!({
                        "error": "暂停维护正在进行（已排空、尚未停服），不能恢复调度；请等待 pause 完成，或重启服务后再 resume",
                        "code": "maintenance_in_progress",
                    }),
                );
            }
            return (
                200,
                json!({
                    "message": "Worker 已恢复接收新任务和分配沙盒",
                    "maintenance": self.set_paused(false, false),
                }),
            );
        }
        (404, json!({"error": "not found"}))
    }

    fn http_create_task(&self, body: &Value) -> (u16, Value) {
        if !body.is_null() && !body.is_object() {
            return (400, json!({"error": "请求体必须是 JSON 对象"}));
        }
        let body = body_object(body);
        let forms: Vec<&str> = ["command", "command_argv", "script"]
            .into_iter()
            .filter(|name| body.contains_key(*name))
            .collect();
        if forms.len() != 1 {
            return (
                400,
                json!({"error": "必须且只能提供 command、command_argv 或 script 之一"}),
            );
        }
        let form = forms[0];
        let mut command_argv: Option<Vec<String>> = None;
        let command: String;
        let command_mode: String;
        if form == "command_argv" {
            let raw_argv = body.get("command_argv").cloned().unwrap_or(Value::Null);
            let Some(values) = raw_argv.as_array() else {
                return (
                    400,
                    json!({"error": "command_argv 必须是非空字符串参数数组"}),
                );
            };
            if values.is_empty() {
                return (
                    400,
                    json!({"error": "command_argv 必须是非空字符串参数数组"}),
                );
            }
            let mut argv = Vec::with_capacity(values.len());
            for (index, value) in values.iter().enumerate() {
                let Some(text) = value.as_str() else {
                    return (
                        400,
                        json!({"error": "command_argv 必须是非空字符串参数数组"}),
                    );
                };
                if text.contains('\0') || (index == 0 && text.is_empty()) {
                    return (
                        400,
                        json!({"error": "command_argv 必须是非空字符串参数数组"}),
                    );
                }
                argv.push(text.to_string());
            }
            command = shell_words::join(argv.iter().map(String::as_str));
            command_argv = Some(argv);
            command_mode = "argv".to_string();
        } else {
            let raw_command = body.get(form).cloned().unwrap_or(Value::Null);
            let Some(text) = raw_command.as_str() else {
                return (400, json!({"error": format!("{form} 必须是非空字符串")}));
            };
            if text.contains('\0') || text.trim().is_empty() {
                return (400, json!({"error": format!("{form} 必须是非空字符串")}));
            }
            command = if form == "command" {
                text.trim().to_string()
            } else {
                text.to_string()
            };
            command_mode = form.to_string();
        }

        let user_value = body
            .get("user_id")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let user_raw = if python_truthy(&user_value) {
            match user_value {
                Value::String(text) => text,
                _ => {
                    return (400, json!({"error": "user_id 不能为空"}));
                }
            }
        } else {
            String::new()
        };
        let user_id = user_raw.trim().to_string();
        if user_id.is_empty() {
            return (400, json!({"error": "user_id 不能为空"}));
        }
        match require_non_root_task_user(&user_id, true) {
            Ok(()) => {}
            Err(IdentityError::Root(message)) => {
                return (403, json!({"error": message}));
            }
            Err(IdentityError::Unknown(message)) => {
                return (400, json!({"error": message}));
            }
        }

        let cpu = match parse_nonnegative_integer(body.get("cpu"), "cpu") {
            Ok(value) => value,
            Err(error) => return (400, json!({"error": error})),
        };
        let memory = match parse_nonnegative_integer(body.get("memory"), "memory") {
            Ok(value) => value,
            Err(error) => return (400, json!({"error": error})),
        };
        let device_num = match parse_nonnegative_integer(body.get("device_num"), "device_num") {
            Ok(value) => value,
            Err(error) => return (400, json!({"error": error})),
        };
        let mem_unit = body
            .get("mem_unit")
            .map(|value| python_str(value).to_ascii_uppercase())
            .unwrap_or_else(|| "GB".to_string());
        if mem_unit != "GB" && mem_unit != "MB" {
            return (400, json!({"error": "mem_unit 必须是 GB 或 MB"}));
        }
        let mem = if memory == 0 {
            "0".to_string()
        } else {
            format!("{}{}", memory, if mem_unit == "GB" { "G" } else { "M" })
        };

        let raw_ids_value = body.get("device_ids").cloned().unwrap_or(Value::Null);
        let raw_ids_truthy = python_truthy(&raw_ids_value);
        let all_devices =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.backend.managed()))
                .unwrap_or_default();
        if !raw_ids_truthy && device_num > all_devices.len() as i64 {
            return (
                400,
                json!({
                    "error": format!(
                        "设备不足: 需要 {} 个, 系统共 {} 个",
                        device_num,
                        all_devices.len()
                    )
                }),
            );
        }
        let normalized_ids = if raw_ids_truthy {
            let Some(values) = raw_ids_value.as_array() else {
                return (400, json!({"error": "device_ids 必须是数组"}));
            };
            let mut by_minor: HashMap<String, String> = HashMap::new();
            for device in &all_devices {
                if let Some((_major, minor)) = device.split_once(':') {
                    by_minor.insert(minor.to_string(), device.clone());
                }
            }
            let mut result: Vec<String> = Vec::new();
            for value in values {
                let key = normalize_device_id(value);
                let device = if all_devices.contains(&key) {
                    Some(key)
                } else {
                    by_minor.get(&key).cloned()
                };
                let Some(device) = device else {
                    return (
                        400,
                        json!({
                            "error": format!(
                                "device_ids 包含不存在的设备: {}",
                                python_list_repr(values)
                            )
                        }),
                    );
                };
                if !result.contains(&device) {
                    result.push(device);
                }
            }
            Some(result)
        } else {
            None
        };

        let raw_target = body.get("target").cloned().unwrap_or(Value::Null);
        let target = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.backend.normalize_target(&raw_target)
        })) {
            Ok(Ok(target)) => target,
            Ok(Err(error)) => return (400, json!({"error": error.to_string()})),
            Err(_) => return (500, json!({"error": "target normalization failed"})),
        };
        let target_type = target
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("host");
        if target_type == "docker"
            && normalized_ids.as_ref().is_none_or(|ids| ids.is_empty())
            && device_num <= 0
        {
            return (
                400,
                json!({"error": "docker 目标必须通过 device_ids 或 device_num 申请至少一张设备"}),
            );
        }
        if form != "command" && target_type == "docker" {
            return (
                400,
                json!({"error": "script 和 command_argv 需要 host 目标；容器请通过 neubox docker 命令启动"}),
            );
        }

        let est_time = parse_est_time(body.get("est_time"));
        let timeout_seconds = match parse_task_timeout(body.get("timeout")) {
            Ok(value) => value,
            Err(error) => return (400, json!({"error": error})),
        };
        let priority = match parse_priority(body.get("priority")) {
            Ok(value) => value,
            Err(error) => return (400, json!({"error": error})),
        };
        let request = SubmitTask {
            user_id: user_id.clone(),
            command,
            cpu,
            mem,
            device_num: if normalized_ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
                0
            } else {
                device_num
            },
            device_ids: normalized_ids.clone().unwrap_or_default(),
            target: target.clone(),
            est_time,
            priority,
            command_mode,
            command_argv,
            timeout_seconds,
        };
        match self.submit_task(request) {
            Ok(task_id) => {
                let task = self.db.get_task(&task_id).ok().flatten();
                let position = self.position(&task_id);
                let queue_position = self.priority_rank(&task_id).unwrap_or(Value::Null);
                let task_priority = task.as_ref().map(|value| value.priority).unwrap_or(0);
                let effective_timeout = task
                    .as_ref()
                    .and_then(|value| value.effective_timeout_seconds);
                let message = if position > 0 {
                    format!("任务已提交，队列位置 #{position}")
                } else {
                    "任务已提交，正在调度".to_string()
                };
                (
                    202,
                    json!({
                        "task_id": task_id,
                        "position": position,
                        "queue_position": queue_position,
                        "priority": task_priority,
                        "timeout_seconds": timeout_seconds,
                        "effective_timeout_seconds": effective_timeout,
                        "target": public_execution_target(&target),
                        "message": message,
                    }),
                )
            }
            Err(SubmitError::Validation(message)) => (400, json!({"error": message})),
            Err(SubmitError::Root(message)) => (403, json!({"error": message})),
            Err(SubmitError::Unknown(message)) => (400, json!({"error": message})),
            Err(SubmitError::Paused) => (
                503,
                json!({
                    "error": "Worker 处于暂停维护状态，暂不接受新任务",
                    "code": "worker_paused",
                }),
            ),
            Err(SubmitError::Database(error)) => {
                let constraint = matches!(
                    error,
                    rusqlite::Error::SqliteFailure(ref inner, _)
                        if inner.code == rusqlite::ErrorCode::ConstraintViolation
                );
                if constraint {
                    (400, json!({"error": error.to_string()}))
                } else {
                    (500, json!({"error": error.to_string()}))
                }
            }
        }
    }

    fn http_delete_tasks(&self, body: &Value) -> (u16, Value) {
        let body = body_object(body);
        let raw = body.get("task_ids").cloned().unwrap_or(Value::Null);
        if !python_truthy(&raw) {
            return (400, json!({"error": "task_ids 不能为空"}));
        }
        let Some(values) = raw.as_array() else {
            return (400, json!({"error": "task_ids 必须是数组"}));
        };
        let mut task_ids = Vec::with_capacity(values.len());
        for value in values {
            match value {
                Value::String(text) => task_ids.push(text.clone()),
                other => task_ids.push(other.to_string()),
            }
        }
        let deleted = self.delete_tasks(&task_ids);
        (
            200,
            json!({
                "deleted": deleted,
                "message": format!("已删除 {deleted} 个任务"),
            }),
        )
    }

    fn http_list_tasks(&self, query: &Value) -> (u16, Value) {
        let kind = query_string(query, "kind")
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty());
        let state = query_string(query, "state")
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty());
        let queue = match self.get_queue(kind.as_deref(), state.as_deref()) {
            Ok(value) => value,
            Err(error) => return (500, json!({"error": error.to_string()})),
        };
        let total_pending = {
            let state = self.state.lock().unwrap();
            Queue::count_pending_tasks(&state)
        };
        (
            200,
            json!({
                "queue": queue,
                "total_pending": total_pending,
            }),
        )
    }

    fn http_get_task(&self, task_id: &str) -> (u16, Value) {
        match self.get_result(task_id) {
            Ok(Some(result)) => (200, result),
            Ok(None) => (404, json!({"error": "任务不存在"})),
            Err(error) => (500, json!({"error": error.to_string()})),
        }
    }

    fn http_cancel_entry(&self, identifier: &str, query: &Value, body: &Value) -> (u16, Value) {
        let kind = query_string(query, "kind")
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "task".to_string());
        if kind != "task" && kind != "acquire" {
            return (
                400,
                json!({"error": format!("kind 只能是 task 或 acquire: {kind:?}")}),
            );
        }
        let host_pid = if body.is_object() {
            match parse_host_pid(body.get("host_pid")) {
                Ok(value) => value,
                Err(error) => return (400, json!({"error": error})),
            }
        } else {
            None
        };
        let outcome = match self.cancel(&kind, identifier, host_pid) {
            Ok(value) => value,
            Err(crate::control::CancelError::Validation(message)) => {
                return (400, json!({"error": message}));
            }
            Err(crate::control::CancelError::Internal(message)) => {
                return (500, json!({"error": message}));
            }
        };
        let status = outcome.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "unknown" {
            return (
                404,
                json!({"error": "条目不存在或已经结束", "id": identifier}),
            );
        }
        if status == "terminal" && kind == "task" {
            self.delete_task_record(identifier);
            return (
                200,
                json!({"status": "deleted", "id": identifier, "kind": kind}),
            );
        }
        (200, outcome)
    }

    fn http_task_log(&self, task_id: &str, query: &Value) -> (u16, Value) {
        let offset = parse_query_int(query, "offset");
        let limit = parse_query_int(query, "limit");
        let tail = parse_query_int(query, "tail");
        let payload = logs::read_log(&self.logs_dir, task_id, offset, limit, tail);
        if payload.get("error").is_some() {
            return (500, payload);
        }
        let raw = query.get("raw").is_some_and(python_truthy);
        if raw {
            let data = payload
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return (200, Value::String(data));
        }
        (200, payload)
    }
}

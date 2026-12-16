use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::api;
use crate::api::path_escape;

use super::App;
use super::options::{null_default, option_value, parse_go_duration};
use super::output::{OutputField, go_json_marshal_compact, go_quote};
use super::tasks::{TaskResultResponse, task_idle_fields, task_timeout_fields};

const DEFAULT_WAIT_INTERVAL: Duration = Duration::from_secs(2);
const WAIT_LOG_CHUNK_SIZE: i64 = 64 * 1024;
const WAIT_USAGE: &str =
    "用法: neubox wait <task_id> [<task_id> ...] [--interval 2s] [--timeout 0]";

#[derive(Clone)]
pub(crate) struct WaitOptions {
    pub task_ids: Vec<String>,
    pub interval: Duration,
    pub timeout: Duration,
}

#[derive(Default, Deserialize)]
struct TaskLogResponse {
    #[serde(default, deserialize_with = "null_default")]
    data: String,
    #[serde(default, deserialize_with = "null_default")]
    offset: i64,
    #[serde(default, deserialize_with = "null_default")]
    total_size: i64,
}

pub(crate) fn parse_wait_options(args: &[String]) -> Result<WaitOptions, String> {
    let mut options = WaitOptions {
        task_ids: Vec::new(),
        interval: DEFAULT_WAIT_INTERVAL,
        timeout: Duration::ZERO,
    };
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--interval" => {
                let raw = option_value(args, &mut index)?;
                match parse_go_duration(&raw) {
                    Ok(value) if value > 0 => {
                        options.interval = Duration::from_nanos(value as u64);
                    }
                    _ => {
                        return Err(format!(
                            "--interval 必须是正 duration，例如 2s: {}",
                            go_quote(&raw)
                        ));
                    }
                }
            }
            "--timeout" => {
                let raw = option_value(args, &mut index)?;
                if raw == "0" {
                    options.timeout = Duration::ZERO;
                } else {
                    match parse_go_duration(&raw) {
                        Ok(value) if value >= 0 => {
                            options.timeout = Duration::from_nanos(value as u64);
                        }
                        _ => {
                            return Err(format!(
                                "--timeout 必须是非负 duration，例如 30m；0 表示不限: {}",
                                go_quote(&raw)
                            ));
                        }
                    }
                }
            }
            _ => {
                let argument = args[index].trim().to_string();
                if argument.starts_with('-') {
                    return Err(format!("未知 wait 选项: {}", argument));
                }
                if argument.is_empty() {
                    return Err(WAIT_USAGE.to_string());
                }
                options.task_ids.push(argument);
            }
        }
        index += 1;
    }
    if options.task_ids.is_empty() {
        return Err(WAIT_USAGE.to_string());
    }
    Ok(options)
}

impl<'a> App<'a> {
    pub(crate) fn run_wait(&mut self, args: &[String]) -> i32 {
        let options = match parse_wait_options(args) {
            Ok(options) => options,
            Err(error) => return self.usage_error(&error),
        };
        if self.json_output || options.task_ids.len() > 1 {
            return self.wait_for_task_snapshots(&options);
        }
        let task_id = options.task_ids[0].clone();
        let path_id = path_escape(&task_id);
        let started = Instant::now();
        let mut log_offset = 0i64;
        let mut last_status = String::new();
        loop {
            let (response, code) = self.fetch_task_result(&path_id);
            if code != 0 {
                return code;
            }
            if response.status != last_status {
                super::output::print_fields_to(
                    &mut self.err_out,
                    &[
                        OutputField::new("task", &task_id),
                        OutputField::new("state", &response.status),
                    ],
                );
                last_status = response.status.clone();
            }
            let (offset, code) = self.drain_task_log(&path_id, log_offset);
            log_offset = offset;
            if code != 0 {
                return code;
            }
            match response.status.as_str() {
                "completed" => {
                    self.print_wait_result(&response);
                    return 0;
                }
                "failed" => {
                    self.print_wait_result(&response);
                    return 1;
                }
                "cancelled" => {
                    self.print_wait_result(&response);
                    return 130;
                }
                "queued" | "running" => {}
                _ => {
                    return self.internal_error(
                        "invalid_worker_response",
                        &format!("Worker 返回未知任务状态: {}", go_quote(&response.status)),
                    );
                }
            }
            if !options.timeout.is_zero() && started.elapsed() >= options.timeout {
                return self.internal_error(
                    "wait_timeout",
                    &format!("等待任务 {} 超时；远端任务仍会继续运行", task_id),
                );
            }
            std::thread::sleep(options.interval);
        }
    }

    fn wait_for_task_snapshots(&mut self, options: &WaitOptions) -> i32 {
        let deadline = if !options.timeout.is_zero() {
            Some(Instant::now() + options.timeout)
        } else {
            None
        };
        let mut previous: Option<String> = None;
        loop {
            let (rows, code) = self.task_health_snapshot(&options.task_ids, deadline);
            if code != 0 {
                return code;
            }
            let encoded = match go_json_marshal_compact(&rows) {
                Ok(encoded) => encoded,
                Err(error) => {
                    return self.internal_error("invalid_worker_response", &error);
                }
            };
            if previous.as_deref() != Some(encoded.as_str()) {
                if self.json_output {
                    let _ = std::io::Write::write_all(&mut self.out, encoded.as_bytes());
                    let _ = std::io::Write::write_all(&mut self.out, b"\n");
                } else {
                    self.print_task_health(&rows, None);
                }
                previous = Some(encoded);
            }
            let mut terminal = true;
            let mut success = true;
            for row in &rows {
                match row.status.as_str() {
                    "completed" => {
                        success = success
                            && row.result.as_ref().and_then(|result| result.returncode) == Some(0);
                    }
                    "failed" | "cancelled" | "canceled" => success = false,
                    _ => terminal = false,
                }
            }
            if terminal {
                return if success { 0 } else { 1 };
            }
            if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return wait_snapshot_timeout(self);
                }
                let remaining = deadline - now;
                if remaining <= options.interval {
                    std::thread::sleep(remaining);
                    return wait_snapshot_timeout(self);
                }
                std::thread::sleep(options.interval);
            } else {
                std::thread::sleep(options.interval);
            }
        }
    }

    fn fetch_task_result(&mut self, path_id: &str) -> (TaskResultResponse, i32) {
        let (status, raw) =
            match self
                .worker
                .request("GET", &format!("/tasks/{}", path_id), None, None)
            {
                Ok(result) => result,
                Err(error) => return (TaskResultResponse::default(), self.request_error(&error)),
            };
        if api::response_error(status, &raw).is_some() {
            return (
                TaskResultResponse::default(),
                self.worker_failure(status, &raw),
            );
        }
        match api::decode_json(&raw) {
            Ok(response) => (response, 0),
            Err(error) => (
                TaskResultResponse::default(),
                self.internal_error("invalid_worker_response", &error),
            ),
        }
    }

    fn drain_task_log(&mut self, path_id: &str, mut offset: i64) -> (i64, i32) {
        loop {
            let query = vec![
                ("limit".to_string(), WAIT_LOG_CHUNK_SIZE.to_string()),
                ("offset".to_string(), offset.to_string()),
            ];
            let (status, raw) = match self.worker.request(
                "GET",
                &format!("/tasks/{}/log", path_id),
                Some(&query),
                None,
            ) {
                Ok(result) => result,
                Err(error) => {
                    return (
                        offset,
                        self.request_error(&format!("获取任务日志: {}", error)),
                    );
                }
            };
            if api::response_error(status, &raw).is_some() {
                return (offset, self.worker_failure(status, &raw));
            }
            let response: TaskLogResponse = match api::decode_json(&raw) {
                Ok(response) => response,
                Err(error) => {
                    return (
                        offset,
                        self.internal_error("invalid_worker_response", &error),
                    );
                }
            };
            if response.offset < 0 || response.total_size < response.offset {
                return (
                    offset,
                    self.internal_error(
                        "invalid_worker_response",
                        &format!(
                            "Worker 返回非法日志范围: offset={} total_size={}",
                            response.offset, response.total_size
                        ),
                    ),
                );
            }
            if !response.data.is_empty()
                && let Err(error) =
                    std::io::Write::write_all(&mut self.out, response.data.as_bytes())
            {
                return (
                    offset,
                    self.internal_error("log_write_failed", &format!("输出任务日志: {}", error)),
                );
            }
            let available = response.total_size - response.offset;
            let consumed = WAIT_LOG_CHUNK_SIZE.min(available);
            offset = response.offset + consumed;
            if offset >= response.total_size {
                return (offset, 0);
            }
        }
    }

    fn print_wait_result(&mut self, response: &TaskResultResponse) {
        let mut fields = vec![
            OutputField::new("task", &response.task_id),
            OutputField::new("state", &response.status),
        ];
        if let Some(result) = &response.result
            && let Some(return_code) = result.returncode
        {
            fields.push(OutputField::new("return_code", &return_code.to_string()));
        }
        fields.extend(task_timeout_fields(response));
        fields.extend(task_idle_fields(response));
        if let Some(result) = &response.result {
            if result.timed_out {
                fields.push(OutputField::new("timed_out", "true"));
            }
            if let Some(error) = &result.error {
                fields.push(OutputField::new(
                    "error",
                    &super::output::go_sprint_value(error),
                ));
            }
        }
        super::output::print_fields_to(&mut self.err_out, &fields);
    }
}

pub(crate) fn wait_snapshot_timeout(app: &mut App<'_>) -> i32 {
    app.print_error("wait_timeout", "监控超时，远端任务仍会继续运行");
    124
}

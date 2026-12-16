use std::time::Instant;

use serde::Deserialize;

use crate::api;
use crate::api::path_escape;

use super::App;
use super::options::{TasksOptions, null_default};
use super::output::{go_json_marshal_compact, go_sprint_value, trim_crlf};
use super::tasks::{
    TaskResult, TaskResultResponse, entry_id, entry_kind, task_idle_fields, task_resource_fields,
    task_timeout_fields,
};
use super::wait::wait_snapshot_timeout;

#[derive(Clone, Default, Deserialize)]
pub(crate) struct TaskHealth {
    #[serde(default, deserialize_with = "null_default")]
    pub task_id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub mem: String,
    #[serde(default)]
    pub devices: Option<Vec<String>>,
    #[serde(default)]
    pub result: Option<TaskResult>,
    #[serde(default, deserialize_with = "null_default")]
    pub log_tail: String,
}

impl serde::Serialize for TaskHealth {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("TaskHealth", 7)?;
        state.serialize_field("task_id", &self.task_id)?;
        state.serialize_field("status", &self.status)?;
        state.serialize_field("cpu", &self.cpu)?;
        state.serialize_field("mem", &self.mem)?;
        state.serialize_field("devices", &self.devices)?;
        state.serialize_field("result", &self.result)?;
        state.serialize_field("log_tail", &self.log_tail)?;
        state.end()
    }
}

impl<'a> App<'a> {
    pub(crate) fn run_task_health(&mut self, ids: &[String], options: &TasksOptions) -> i32 {
        let (rows, code) = self.task_health_snapshot(ids, None);
        if code == 0 {
            if self.json_output {
                match go_json_marshal_compact(&rows) {
                    Ok(encoded) => {
                        let _ = std::io::Write::write_all(&mut self.out, encoded.as_bytes());
                        let _ = std::io::Write::write_all(&mut self.out, b"\n");
                    }
                    Err(error) => {
                        return self.internal_error("invalid_worker_response", &error);
                    }
                }
            } else {
                self.print_task_health(&rows, options.color);
            }
        }
        code
    }

    pub(crate) fn task_health_snapshot(
        &mut self,
        ids: &[String],
        deadline: Option<Instant>,
    ) -> (Vec<TaskHealth>, i32) {
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            let path = format!("/tasks/{}", path_escape(id));
            let (raw, code) = self.get_task_health_data(&path, None, deadline);
            if code != 0 {
                return (Vec::new(), code);
            }
            let mut row: TaskHealth = match api::decode_json(&raw) {
                Ok(row) => row,
                Err(error) => {
                    return (
                        Vec::new(),
                        self.internal_error("invalid_worker_response", &error),
                    );
                }
            };
            let log_query = vec![
                ("raw".to_string(), "1".to_string()),
                ("tail".to_string(), "1500".to_string()),
            ];
            let (log, code) =
                self.get_task_health_data(&format!("{}/log", path), Some(&log_query), deadline);
            if code != 0 {
                return (Vec::new(), code);
            }
            row.log_tail = String::from_utf8_lossy(&log).to_string();
            rows.push(row);
        }
        (rows, 0)
    }

    fn get_task_health_data(
        &mut self,
        path: &str,
        query: Option<&[(String, String)]>,
        deadline: Option<Instant>,
    ) -> (Vec<u8>, i32) {
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return (Vec::new(), wait_snapshot_timeout(self));
        }
        let request = if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return (Vec::new(), wait_snapshot_timeout(self));
            }
            self.worker.get_with_timeout(path, query, remaining)
        } else {
            self.worker.get(path, query)
        };
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return (Vec::new(), wait_snapshot_timeout(self));
        }
        let (status, raw) = match request {
            Ok(result) => result,
            Err(error) => {
                if let Some(deadline) = deadline
                    && Instant::now() + std::time::Duration::from_millis(20) >= deadline
                {
                    return (Vec::new(), wait_snapshot_timeout(self));
                }
                return (Vec::new(), self.request_error(&error));
            }
        };
        let raw_query = query
            .and_then(|items| items.iter().find(|(key, _)| key == "raw"))
            .map(|(_, value)| value.as_str());
        if !(200..300).contains(&status)
            || (raw_query != Some("1") && api::response_error(status, &raw).is_some())
        {
            return (Vec::new(), self.worker_failure(status, &raw));
        }
        (raw, 0)
    }

    pub(crate) fn print_task_health(&mut self, rows: &[TaskHealth], color: Option<bool>) {
        for row in rows {
            let id = self.task_color(color, "1;36", &row.task_id);
            let status = self.task_color(color, status_color(&row.status), &row.status);
            let devices = format_go_string_slice(row.devices.as_deref().unwrap_or(&[]));
            let _ = std::io::Write::write_all(
                &mut self.out,
                format!(
                    "{} {} CPU={} RAM={} 设备={}",
                    id, status, row.cpu, row.mem, devices
                )
                .as_bytes(),
            );
            if let Some(result) = &row.result {
                if let Some(return_code) = result.returncode {
                    let _ = std::io::Write::write_all(
                        &mut self.out,
                        format!(" rc={}", return_code).as_bytes(),
                    );
                }
                if result.timed_out {
                    let _ = std::io::Write::write_all(&mut self.out, b" timed_out=true");
                }
                if let Some(error) = &result.error {
                    let _ = std::io::Write::write_all(
                        &mut self.out,
                        format!(" error={}", go_sprint_value(error)).as_bytes(),
                    );
                }
            }
            let _ = std::io::Write::write_all(&mut self.out, b"\n");
            if !row.log_tail.is_empty() {
                let _ = std::io::Write::write_all(
                    &mut self.out,
                    format!("{}\n", trim_crlf(&row.log_tail)).as_bytes(),
                );
            }
        }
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

fn format_go_string_slice(values: &[String]) -> String {
    format!("[{}]", values.join(" "))
}

#[allow(dead_code)]
fn task_health_compat(_: &TaskResultResponse, _: &TaskResult) {
    let _ = entry_kind;
    let _ = entry_id;
    let _ = task_resource_fields;
    let _ = task_timeout_fields;
    let _ = task_idle_fields;
}

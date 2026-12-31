use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{SessionData, ShareMode, TaskData};

#[derive(Clone)]
pub(crate) struct Database {
    path: PathBuf,
}

fn parse_string_list(raw: Option<String>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(values)) => values
            .into_iter()
            .map(|value| match value {
                Value::String(text) => text,
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_target(raw: Option<String>) -> Value {
    match raw {
        Some(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value @ Value::Object(_))
                if !value.as_object().is_some_and(|map| map.is_empty()) =>
            {
                value
            }
            _ => serde_json::json!({"type": "host"}),
        },
        None => serde_json::json!({"type": "host"}),
    }
}

fn parse_argv(raw: Option<String>) -> Option<Vec<String>> {
    let raw = raw?;
    serde_json::from_str::<Vec<String>>(&raw).ok()
}

fn row_to_task(row: &Row<'_>) -> rusqlite::Result<TaskData> {
    let created_at: Option<f64> = row.get("created_at")?;
    let returncode: Option<i64> = row.get("returncode")?;
    let timed_out = row.get::<_, Option<i64>>("timed_out")?.unwrap_or(0) != 0;
    let error: Option<String> = row.get("error")?;
    let started_at: Option<f64> = row.get("started_at")?;
    let finished_at: Option<f64> = row.get("finished_at")?;
    let timeout_seconds: Option<f64> = row.get("timeout_seconds")?;
    let effective_timeout_seconds: Option<f64> = row.get("effective_timeout_seconds")?;
    let execution_started_at: Option<f64> = row.get("execution_started_at")?;
    let deadline_at: Option<f64> = row.get("deadline_at")?;
    let timeout_metadata_version: i64 = row
        .get::<_, Option<i64>>("timeout_metadata_version")?
        .unwrap_or(0);
    let share_mode = row
        .get::<_, Option<String>>("share_mode")?
        .as_deref()
        .and_then(ShareMode::parse)
        .unwrap_or(ShareMode::Exclusive);
    Ok(TaskData {
        task_id: row.get::<_, String>("task_id")?,
        user_id: row.get::<_, Option<String>>("user_id")?.unwrap_or_default(),
        command: row.get::<_, Option<String>>("command")?.unwrap_or_default(),
        command_mode: row
            .get::<_, Option<String>>("command_mode")?
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "command".to_string()),
        command_argv: parse_argv(row.get::<_, Option<String>>("command_argv")?),
        share_mode,
        cpu: row.get::<_, Option<i64>>("cpu")?.unwrap_or(0),
        mem: row
            .get::<_, Option<String>>("mem")?
            .unwrap_or_else(|| "0".to_string()),
        device_num: row.get::<_, Option<i64>>("device_num")?.unwrap_or(0),
        device_ids: parse_string_list(row.get::<_, Option<String>>("device_ids")?),
        target: parse_target(row.get::<_, Option<String>>("target_spec")?),
        est_time: row.get::<_, Option<i64>>("est_time")?.unwrap_or(0),
        priority: row.get::<_, Option<i64>>("priority")?.unwrap_or(0),
        devices: parse_string_list(row.get::<_, Option<String>>("devices")?),
        status: row
            .get::<_, Option<String>>("status")?
            .unwrap_or_else(|| "queued".to_string()),
        position: row.get::<_, Option<i64>>("position")?.unwrap_or(0),
        queue_position: None,
        eta: None,
        created_at,
        started_at,
        finished_at,
        timeout_seconds,
        effective_timeout_seconds,
        timeout_metadata_version,
        execution_started_at,
        deadline_at,
        execution_started_mono: None,
        dispatch_seq: None,
        returncode,
        timed_out,
        error,
        result: None,
    })
}

fn row_to_session(row: &Row<'_>) -> rusqlite::Result<SessionData> {
    Ok(SessionData {
        request_id: row.get::<_, String>("request_id")?,
        owner: row.get::<_, Option<String>>("owner")?.unwrap_or_default(),
        pid: row.get::<_, Option<i64>>("pid")?.unwrap_or(0),
        device_num: row.get::<_, Option<i64>>("device_num")?.unwrap_or(0),
        device_ids: parse_string_list(row.get::<_, Option<String>>("device_ids")?),
        priority: row.get::<_, Option<i64>>("priority")?.unwrap_or(0),
        state: row
            .get::<_, Option<String>>("state")?
            .unwrap_or_else(|| "interrupted".to_string()),
        sandbox_name: row.get::<_, Option<String>>("sandbox_name")?,
        devices: parse_string_list(row.get::<_, Option<String>>("devices")?),
        code: row.get::<_, Option<String>>("code")?,
        requested_at: row.get::<_, Option<f64>>("requested_at")?.unwrap_or(0.0),
        acquired_at: row.get::<_, Option<f64>>("acquired_at")?,
        finished_at: row.get::<_, Option<f64>>("finished_at")?,
    })
}

impl Database {
    pub(crate) fn new(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let connection = Connection::open(&path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let _: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        connection.execute_batch("PRAGMA foreign_keys=ON;")?;
        connection.prepare(
            "SELECT task_id, user_id, command, status, position, cpu, mem, \
             devices, stdout, stderr, returncode, timed_out, error, created_at, \
             started_at, finished_at, device_num, device_ids, est_time, \
             target_spec, priority, command_mode, command_argv, timeout_seconds, \
             effective_timeout_seconds, execution_started_at, deadline_at, \
             timeout_metadata_version, share_mode FROM tasks LIMIT 0",
        )?;
        Ok(Self { path })
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys=ON;")?;
        Ok(connection)
    }

    pub(crate) fn insert_task(&self, task: &TaskData) -> rusqlite::Result<()> {
        let connection = self.open()?;
        let argv_json = task
            .command_argv
            .as_ref()
            .map(|argv| serde_json::to_string(argv).unwrap_or_else(|_| "null".to_string()));
        let target_json = serde_json::to_string(&task.target)
            .unwrap_or_else(|_| "{\"type\":\"host\"}".to_string());
        connection.execute(
            "INSERT INTO tasks (task_id, user_id, command, status, position, \
             cpu, mem, devices, created_at, device_num, device_ids, target_spec, \
             est_time, priority, command_mode, command_argv, timeout_seconds, \
             effective_timeout_seconds, timeout_metadata_version, share_mode) \
             VALUES (?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?)",
            params![
                task.task_id,
                task.user_id,
                task.command,
                task.position,
                task.cpu,
                task.mem,
                "[]",
                task.created_at.unwrap_or(0.0),
                task.device_num,
                serde_json::to_string(&task.device_ids).unwrap_or_else(|_| "[]".to_string()),
                target_json,
                task.est_time,
                task.priority,
                task.command_mode,
                argv_json,
                task.timeout_seconds,
                task.effective_timeout_seconds,
                task.share_mode.as_str(),
            ],
        )?;
        Ok(())
    }

    pub(crate) fn update_task_status(
        &self,
        task_id: &str,
        status: &str,
        started_at: Option<f64>,
        devices: Option<&[String]>,
    ) -> rusqlite::Result<()> {
        let connection = self.open()?;
        if let Some(devices) = devices {
            let devices_json = serde_json::to_string(devices).unwrap_or_else(|_| "[]".to_string());
            connection.execute(
                "UPDATE tasks SET status=?, started_at=?, devices=? WHERE task_id=?",
                params![status, started_at, devices_json, task_id],
            )?;
        } else if let Some(started_at) = started_at {
            connection.execute(
                "UPDATE tasks SET status=?, started_at=? WHERE task_id=?",
                params![status, started_at, task_id],
            )?;
        } else {
            connection.execute(
                "UPDATE tasks SET status=? WHERE task_id=?",
                params![status, task_id],
            )?;
        }
        Ok(())
    }

    pub(crate) fn requeue_preempted(&self, task_id: &str) -> rusqlite::Result<()> {
        let rows = self.open()?.execute(
            "UPDATE tasks SET status='queued', devices='[]', started_at=NULL, \
             execution_started_at=NULL, deadline_at=NULL, finished_at=NULL, \
             returncode=NULL, timed_out=0, error=NULL \
             WHERE task_id=? AND status='running'",
            [task_id],
        )?;
        if rows != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    pub(crate) fn update_task_execution_start(
        &self,
        task_id: &str,
        execution_started_at: f64,
        deadline_at: Option<f64>,
    ) -> rusqlite::Result<()> {
        let connection = self.open()?;
        connection.execute(
            "UPDATE tasks SET execution_started_at=?, deadline_at=? WHERE task_id=?",
            params![execution_started_at, deadline_at, task_id],
        )?;
        Ok(())
    }

    pub(crate) fn update_task_timeout_metadata(
        &self,
        task_id: &str,
        timeout_seconds: Option<f64>,
        effective_timeout_seconds: Option<f64>,
        version: i64,
    ) -> rusqlite::Result<()> {
        let connection = self.open()?;
        connection.execute(
            "UPDATE tasks SET timeout_seconds=?, effective_timeout_seconds=?, \
             timeout_metadata_version=? WHERE task_id=?",
            params![timeout_seconds, effective_timeout_seconds, version, task_id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_task_result(
        &self,
        task_id: &str,
        status: &str,
        returncode: i64,
        stdout: &str,
        stderr: &str,
        timed_out: bool,
        error: Option<&str>,
        finished_at: Option<f64>,
    ) -> rusqlite::Result<()> {
        let finished_at = match finished_at {
            Some(value) if value != 0.0 => value,
            _ => crate::model::wall_now(),
        };
        let connection = self.open()?;
        connection.execute(
            "UPDATE tasks SET status=?, returncode=?, stdout=?, stderr=?, \
             timed_out=?, error=?, finished_at=? WHERE task_id=?",
            params![
                status,
                returncode,
                stdout,
                stderr,
                if timed_out { 1_i64 } else { 0_i64 },
                error,
                finished_at,
                task_id
            ],
        )?;
        Ok(())
    }

    pub(crate) fn get_task(&self, task_id: &str) -> rusqlite::Result<Option<TaskData>> {
        let connection = self.open()?;
        connection
            .query_row(
                "SELECT * FROM tasks WHERE task_id=?",
                params![task_id],
                row_to_task,
            )
            .optional()
    }

    pub(crate) fn get_queue_tasks(&self) -> rusqlite::Result<Vec<TaskData>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT * FROM tasks WHERE status IN ('queued','running') \
             ORDER BY CASE WHEN status='running' THEN 0 ELSE 1 END, \
             priority DESC, created_at ASC, task_id ASC",
        )?;
        let rows = statement.query_map([], row_to_task)?;
        rows.collect()
    }

    pub(crate) fn get_recent_tasks(&self, limit: i64) -> rusqlite::Result<Vec<TaskData>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT * FROM tasks WHERE status IN ('completed','failed','cancelled') \
             ORDER BY finished_at DESC LIMIT ?",
        )?;
        let rows = statement.query_map(params![limit], row_to_task)?;
        rows.collect()
    }

    pub(crate) fn delete_task(&self, task_id: &str) -> rusqlite::Result<()> {
        let connection = self.open()?;
        connection.execute("DELETE FROM tasks WHERE task_id=?", params![task_id])?;
        Ok(())
    }

    pub(crate) fn cleanup_old_tasks(&self, keep: i64) -> rusqlite::Result<usize> {
        let connection = self.open()?;
        connection.execute(
            "DELETE FROM tasks WHERE task_id IN (\
               SELECT task_id FROM tasks \
               WHERE status IN ('completed','failed','cancelled') \
               ORDER BY finished_at DESC \
               LIMIT -1 OFFSET ?\
             )",
            params![keep],
        )
    }

    pub(crate) fn close_interrupted_sessions(&self) -> rusqlite::Result<usize> {
        let connection = self.open()?;
        connection.execute(
            "UPDATE sessions SET state='interrupted', finished_at=? \
             WHERE state IN ('queued','allocating') \
                OR (state='active' AND (sandbox_name IS NULL OR sandbox_name NOT IN \
                    (SELECT name FROM sandboxes)))",
            params![crate::model::wall_now()],
        )
    }

    pub(crate) fn list_active_sessions(&self) -> rusqlite::Result<Vec<SessionData>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT * FROM sessions WHERE state IN ('queued','allocating','active') \
             ORDER BY CASE state WHEN 'active' THEN 0 WHEN 'allocating' THEN 1 ELSE 2 END, \
             priority DESC, requested_at ASC, request_id ASC",
        )?;
        let rows = statement.query_map([], row_to_session)?;
        rows.collect()
    }

    pub(crate) fn list_recent_sessions(&self, limit: i64) -> rusqlite::Result<Vec<SessionData>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT * FROM sessions WHERE state IN \
             ('released','cancelled','failed','interrupted') \
             ORDER BY finished_at DESC LIMIT ?",
        )?;
        let rows = statement.query_map(params![limit], row_to_session)?;
        rows.collect()
    }

    pub(crate) fn cleanup_old_sessions(&self, keep: i64) -> rusqlite::Result<usize> {
        let connection = self.open()?;
        connection.execute(
            "DELETE FROM sessions WHERE state IN \
             ('released','cancelled','failed','interrupted') AND \
             request_id NOT IN (SELECT request_id FROM sessions \
             WHERE state IN ('released','cancelled','failed','interrupted') \
             ORDER BY finished_at DESC LIMIT ?)",
            params![keep],
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_session_state(
        &self,
        request_id: &str,
        state: &str,
        sandbox_name: Option<&str>,
        devices: Option<&[String]>,
        code: Option<&str>,
        acquired_at: Option<f64>,
        finished_at: Option<f64>,
    ) -> rusqlite::Result<bool> {
        let mut assignments: Vec<String> = vec!["state=?".to_string()];
        let mut values: Vec<SqlValue> = vec![SqlValue::Text(state.to_string())];
        if let Some(sandbox_name) = sandbox_name {
            assignments.push("sandbox_name=?".to_string());
            values.push(SqlValue::Text(sandbox_name.to_string()));
        }
        if let Some(devices) = devices {
            assignments.push("devices=?".to_string());
            values.push(SqlValue::Text(
                serde_json::to_string(devices).unwrap_or_else(|_| "[]".to_string()),
            ));
        }
        if let Some(code) = code {
            assignments.push("code=?".to_string());
            values.push(SqlValue::Text(code.to_string()));
        }
        if let Some(acquired_at) = acquired_at {
            assignments.push("acquired_at=?".to_string());
            values.push(SqlValue::Real(acquired_at));
        }
        if let Some(finished_at) = finished_at {
            assignments.push("finished_at=?".to_string());
            values.push(SqlValue::Real(finished_at));
        }
        values.push(SqlValue::Text(request_id.to_string()));
        let sql = format!(
            "UPDATE sessions SET {} WHERE request_id=?",
            assignments.join(", ")
        );
        let connection = self.open()?;
        let changed = connection.execute(&sql, params_from_iter(values))?;
        Ok(changed == 1)
    }

    pub(crate) fn get_sandbox(&self, name: &str) -> rusqlite::Result<Option<String>> {
        let connection = self.open()?;
        connection
            .query_row(
                "SELECT name FROM sandboxes WHERE name=?",
                params![name],
                |row| row.get::<_, String>(0),
            )
            .optional()
    }
}

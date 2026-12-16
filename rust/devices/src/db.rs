use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

pub(crate) struct SandboxRecord {
    pub name: Option<String>,
    pub devices: Vec<Value>,
    pub devices_valid: bool,
    pub created_at: Value,
}

fn open_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("无法打开数据库 {}", path.display()))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .context("无法设置数据库忙等待超时")?;
    Ok(connection)
}

fn parse_devices(raw: Option<String>) -> (Vec<Value>, bool) {
    let Some(raw) = raw else {
        return (Vec::new(), true);
    };
    if raw.trim().is_empty() {
        return (Vec::new(), true);
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(values)) => (values, true),
        _ => (Vec::new(), false),
    }
}

fn value_ref_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::from(number),
        ValueRef::Real(number) => Value::from(number),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
    }
}

pub(crate) fn list_sandboxes(path: &Path) -> Result<Vec<SandboxRecord>> {
    let connection = open_connection(path)?;
    let mut statement = connection
        .prepare("SELECT * FROM sandboxes")
        .context("读取沙盒表失败")?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(|name| name.to_string())
        .collect();
    let name_index = columns.iter().position(|column| column == "name");
    let devices_index = columns.iter().position(|column| column == "devices");
    let created_index = columns.iter().position(|column| column == "created_at");
    let mut rows = statement.query([]).context("查询沙盒表失败")?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().context("读取沙盒记录失败")? {
        let name = match name_index {
            Some(index) => row
                .get::<_, Option<String>>(index)
                .context("读取沙盒名称失败")?,
            None => None,
        };
        let devices_raw = match devices_index {
            Some(index) => row
                .get::<_, Option<String>>(index)
                .context("读取沙盒设备字段失败")?,
            None => None,
        };
        let created_at = match created_index {
            Some(index) => value_ref_to_json(row.get_ref(index).context("读取沙盒创建时间失败")?),
            None => Value::Null,
        };
        let (devices, devices_valid) = parse_devices(devices_raw);
        result.push(SandboxRecord {
            name,
            devices,
            devices_valid,
            created_at,
        });
    }
    Ok(result)
}

pub(crate) struct TaskRecord {
    pub task_id: String,
    pub user_id: String,
    pub status: String,
}

pub(crate) fn queue_tasks(path: &Path) -> Result<Vec<TaskRecord>> {
    let connection = open_connection(path)?;
    let mut statement = connection
        .prepare(
            "SELECT task_id, user_id, status FROM tasks \
             WHERE status IN ('queued','running')",
        )
        .context("读取任务表失败")?;
    let mut rows = statement.query([]).context("查询任务表失败")?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().context("读取任务记录失败")? {
        let task_id = row
            .get::<_, Option<String>>(0)
            .context("读取任务 ID 失败")?
            .unwrap_or_default();
        let user_id = row
            .get::<_, Option<String>>(1)
            .context("读取任务用户失败")?
            .unwrap_or_default();
        let status = row
            .get::<_, Option<String>>(2)
            .context("读取任务状态失败")?
            .unwrap_or_default();
        result.push(TaskRecord {
            task_id,
            user_id,
            status,
        });
    }
    Ok(result)
}

pub(crate) fn task_sandbox_name(user_id: &str, task_id: &str) -> String {
    format!("sbx_{user_id}_{task_id}.slice")
}

pub(crate) fn owner_from_sandbox(name: &str) -> String {
    if !name.starts_with("sbx_") {
        return String::new();
    }
    let stem = name.strip_suffix(".slice").unwrap_or(name);
    let payload = &stem[4..];
    match payload.rsplit_once('_') {
        Some((owner, _identifier)) => owner.to_string(),
        None => String::new(),
    }
}

pub(crate) fn load_reservations(path: &Path) -> Result<(Vec<Value>, bool)> {
    let sandboxes = list_sandboxes(path)?;
    let tasks: HashMap<String, TaskRecord> = queue_tasks(path)?
        .into_iter()
        .filter(|task| task.status == "running")
        .map(|task| (task_sandbox_name(&task.user_id, &task.task_id), task))
        .collect();
    let mut reservations = Vec::new();
    if sandboxes.iter().any(|record| !record.devices_valid) {
        anyhow::bail!("沙盒设备字段不是合法的 JSON 数组");
    }
    for record in sandboxes {
        let Some(name) = record.name.clone() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let task = tasks.get(&name);
        let mut owner = owner_from_sandbox(&name);
        let kind;
        if let Some(task) = task {
            kind = "task";
            if !task.user_id.is_empty() {
                owner = task.user_id.clone();
            }
        } else if name
            .rsplit_once('_')
            .map(|(_, suffix)| suffix.ends_with(".slice"))
            .unwrap_or_else(|| name.ends_with(".slice"))
            || name.starts_with("sbx_")
        {
            kind = "session";
        } else {
            kind = "sandbox";
        }
        let owner_value = if owner.is_empty() {
            Value::Null
        } else {
            Value::String(owner)
        };
        let task_id_value = match task {
            Some(task) => Value::String(task.task_id.clone()),
            None => Value::Null,
        };
        reservations.push(serde_json::json!({
            "sandbox": name,
            "owner": owner_value,
            "kind": kind,
            "task_id": task_id_value,
            "created_at": record.created_at,
            "devices": record.devices,
        }));
    }
    Ok((reservations, true))
}

pub(crate) fn all_sandbox_devices(path: &Path) -> Result<Vec<String>> {
    let records = list_sandboxes(path)?;
    let mut devices = Vec::new();
    for record in records {
        if !record.devices_valid {
            anyhow::bail!("沙盒设备字段不是合法的 JSON 数组");
        }
        for value in record.devices {
            match value {
                Value::String(text) => devices.push(text),
                Value::Null => {}
                other => {
                    anyhow::bail!("沙盒设备字段不是字符串: {other}");
                }
            }
        }
    }
    Ok(devices)
}

pub(crate) fn sandboxes_with_device_strings(
    path: &Path,
) -> Result<Vec<(Option<String>, Vec<String>)>> {
    let records = list_sandboxes(path)?;
    let mut result = Vec::new();
    for record in records {
        if !record.devices_valid {
            anyhow::bail!("沙盒设备字段不是合法的 JSON 数组");
        }
        let mut devices = Vec::new();
        for value in record.devices {
            match value {
                Value::String(text) => devices.push(text),
                Value::Null => {}
                _other => {}
            }
        }
        result.push((record.name, devices));
    }
    Ok(result)
}

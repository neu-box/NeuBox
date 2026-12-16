use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

pub(crate) fn safe_task_id(task_id: &str) -> bool {
    if task_id.is_empty() || task_id == "." || task_id == ".." {
        return false;
    }
    if task_id.contains('\0') || task_id.contains('/') || task_id.contains('\\') {
        return false;
    }
    let mut components = Path::new(task_id).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(crate) fn log_path(logs_dir: &Path, task_id: &str) -> Option<PathBuf> {
    if !safe_task_id(task_id) {
        return None;
    }
    Some(logs_dir.join(format!("{task_id}.log")))
}

pub(crate) fn append_log(logs_dir: &Path, task_id: &str, chunk: &str) {
    let Some(path) = log_path(logs_dir, task_id) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(chunk.as_bytes());
        let _ = file.flush();
    }
}

pub(crate) fn remove_log(logs_dir: &Path, task_id: &str) {
    let Some(path) = log_path(logs_dir, task_id) else {
        return;
    };
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            let _ = fs::remove_file(&path);
        }
        _ => {}
    }
}

pub(crate) fn read_log(
    logs_dir: &Path,
    task_id: &str,
    offset: i64,
    limit: i64,
    tail: i64,
) -> Value {
    let mut payload = Map::new();
    let Some(path) = log_path(logs_dir, task_id) else {
        payload.insert("data".into(), json!(""));
        payload.insert("offset".into(), json!(0));
        payload.insert("total_size".into(), json!(0));
        return Value::Object(payload);
    };
    if !path.is_file() {
        payload.insert("data".into(), json!(""));
        payload.insert("offset".into(), json!(0));
        payload.insert("total_size".into(), json!(0));
        return Value::Object(payload);
    }
    let size = match fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            payload.insert("data".into(), json!(""));
            payload.insert("offset".into(), json!(0));
            payload.insert("total_size".into(), json!(0));
            payload.insert("error".into(), json!(error.to_string()));
            return Value::Object(payload);
        }
    };
    let size_i64 = i64::try_from(size).unwrap_or(i64::MAX);
    let mut offset = offset;
    let mut limit = limit;
    if tail > 0 {
        offset = (size_i64 - tail).max(0);
        limit = tail.min(size_i64);
    } else if limit == 0 && offset == 0 {
        limit = size_i64;
    }
    offset = offset.clamp(0, size_i64);
    let remaining = (size_i64 - offset).max(0);
    limit = limit.clamp(1, remaining.max(1));
    if remaining == 0 {
        limit = 0;
    }
    let mut data = String::new();
    let mut error_value: Option<String> = None;
    match fs::File::open(&path) {
        Ok(mut file) => {
            if let Err(error) = file.seek(SeekFrom::Start(offset as u64)) {
                error_value = Some(error.to_string());
            } else if limit > 0 {
                let mut buffer = vec![0_u8; limit as usize];
                match file.read(&mut buffer) {
                    Ok(count) => {
                        buffer.truncate(count);
                        data = String::from_utf8_lossy(&buffer).into_owned();
                    }
                    Err(error) => error_value = Some(error.to_string()),
                }
            }
        }
        Err(error) => error_value = Some(error.to_string()),
    }
    if let Some(error) = error_value {
        payload.insert("data".into(), json!(""));
        payload.insert("offset".into(), json!(0));
        payload.insert("total_size".into(), json!(size_i64));
        payload.insert("error".into(), json!(error));
    } else {
        payload.insert("data".into(), json!(data));
        payload.insert("offset".into(), json!(offset));
        payload.insert("total_size".into(), json!(size_i64));
    }
    Value::Object(payload)
}

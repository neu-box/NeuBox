//! Effective execution-timeout parsing with the same safety bounds as the
//! first-party timeout contract.

use serde_json::Value;
use std::time::Duration;

pub(crate) const MAX_TASK_TIMEOUT_SECONDS: f64 = 10.0 * 365.0 * 24.0 * 60.0 * 60.0;

pub(crate) fn effective_timeout(task: &Value) -> Result<Option<Duration>, String> {
    let Some(raw) = task.get("effective_timeout_seconds") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    if !raw.is_number() || raw.is_boolean() {
        return Err("timeout 必须是正数秒（不能是布尔值或字符串）".to_string());
    }
    let Some(value) = raw.as_f64() else {
        return Err("timeout 必须是有限正数秒".to_string());
    };
    if !value.is_finite() || value <= 0.0 {
        return Err("timeout 必须是有限正数秒".to_string());
    }
    if value > MAX_TASK_TIMEOUT_SECONDS {
        return Err(format!("timeout 不能超过 {} 秒", MAX_TASK_TIMEOUT_SECONDS));
    }
    Ok(Some(Duration::from_secs_f64(value)))
}

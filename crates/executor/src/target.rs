//! Structured execution-target validation matching the first-party contract.

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::path::Path;

const IMAGE_PATTERN: &str = r"^[A-Za-z0-9][A-Za-z0-9_.:/@-]{0,255}$";
const ENV_NAME_PATTERN: &str = r"^[A-Za-z_][A-Za-z0-9_]*$";

fn reject_unknown(raw: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    let mut unknown: Vec<&str> = raw
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        bail!("target 包含不支持的字段: {}", unknown.join(", "));
    }
    Ok(())
}

fn full_match(regex: &Regex, text: &str) -> bool {
    regex
        .find(text)
        .is_some_and(|found| found.start() == 0 && found.end() == text.len())
}

pub(crate) fn posix_normpath(value: &str) -> String {
    if value.is_empty() {
        return ".".to_string();
    }
    let leading = value.chars().take_while(|ch| *ch == '/').count();
    let initial_slashes = match leading {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 1,
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in value.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last().is_some_and(|last| *last == "..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = comps.join("/");
    if initial_slashes > 0 {
        format!("{}{}", "/".repeat(initial_slashes), joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn normalize_workdir(value: Option<&Value>) -> Result<String> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    if value.is_null() || value.as_str() == Some("") {
        return Ok(String::new());
    }
    let Some(text) = value.as_str() else {
        bail!("target.workdir 必须是合法字符串");
    };
    if text.contains('\0') {
        bail!("target.workdir 必须是合法字符串");
    }
    if !text.starts_with('/') {
        bail!("target.workdir 必须是容器内绝对路径");
    }
    let normalized = posix_normpath(text);
    if normalized.chars().count() > 4096 {
        bail!("target.workdir 过长");
    }
    Ok(normalized)
}

fn normalize_user(value: Option<&Value>) -> Result<String> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    if value.is_null() || value.as_str() == Some("") {
        return Ok(String::new());
    }
    let Some(text) = value.as_str() else {
        bail!("target.user 必须是字符串");
    };
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 128 || text.contains('\0') {
        bail!("target.user 无效");
    }
    Ok(text.to_string())
}

fn python_float_string(float: f64) -> String {
    if !float.is_finite() {
        return if float.is_nan() {
            "nan".to_string()
        } else if float.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    let mut rendered = format!("{:?}", float);
    if !rendered.contains('.') && !rendered.contains('e') && !rendered.contains('E') {
        rendered.push_str(".0");
    }
    if let Some((mantissa, exponent)) = rendered.split_once(['e', 'E']) {
        let exp: i32 = exponent.parse().unwrap_or(0);
        let sign = if exp >= 0 { "+" } else { "-" };
        rendered = format!("{}e{}{:02}", mantissa, sign, exp.abs());
    }
    rendered
}

fn python_scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(int.to_string())
            } else if let Some(uint) = number.as_u64() {
                Some(uint.to_string())
            } else {
                number.as_f64().map(python_float_string)
            }
        }
        _ => None,
    }
}

fn normalize_environment(value: Option<&Value>) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    let Some(value) = value else {
        return Ok(result);
    };
    if value.is_null() {
        return Ok(result);
    }
    let Some(map) = value.as_object() else {
        bail!("target.env 必须是对象");
    };
    if map.is_empty() {
        return Ok(result);
    }
    if map.len() > 128 {
        bail!("target.env 最多包含 128 项");
    }
    let env_re = Regex::new(ENV_NAME_PATTERN).expect("valid env regex");
    for (key, raw_value) in map {
        if !full_match(&env_re, key) {
            bail!("target.env 变量名无效: {:?}", key);
        }
        let Some(normalized) = python_scalar_string(raw_value) else {
            bail!("target.env[{:?}] 必须是字符串或标量", key);
        };
        if normalized.contains('\0') || normalized.chars().count() > 32768 {
            bail!("target.env[{:?}] 的值无效或过长", key);
        }
        result.insert(key.clone(), Value::String(normalized));
    }
    Ok(result)
}

fn normalize_mounts(value: Option<&Value>) -> Result<Vec<Value>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(list) = value.as_array() else {
        bail!("target.mounts 必须是最多 32 项的数组");
    };
    if list.is_empty() {
        return Ok(Vec::new());
    }
    if list.len() > 32 {
        bail!("target.mounts 必须是最多 32 项的数组");
    }
    let mut mounts = Vec::new();
    let mut destinations = std::collections::HashSet::new();
    for (index, mount) in list.iter().enumerate() {
        let Some(obj) = mount.as_object() else {
            bail!("target.mounts[{}] 必须是对象", index);
        };
        reject_unknown(obj, &["source", "target", "read_only"])?;
        let source = obj.get("source");
        let target = obj.get("target");
        let read_only = obj.get("read_only").cloned().unwrap_or(Value::Bool(true));
        let Some(source_text) = source.and_then(Value::as_str) else {
            bail!("target.mounts[{}].source 必须是宿主机绝对路径", index);
        };
        if !source_text.starts_with('/') || source_text.contains('\0') || source_text.contains(':')
        {
            bail!("target.mounts[{}].source 必须是宿主机绝对路径", index);
        }
        let source_norm = posix_normpath(source_text);
        if !Path::new(&source_norm).exists() {
            bail!("挂载源不存在: {}", source_norm);
        }
        let Some(target_text) = target.and_then(Value::as_str) else {
            bail!("target.mounts[{}].target 必须是容器内绝对路径", index);
        };
        if !target_text.starts_with('/') || target_text.contains('\0') || target_text.contains(':')
        {
            bail!("target.mounts[{}].target 必须是容器内绝对路径", index);
        }
        let target_norm = posix_normpath(target_text);
        if !destinations.insert(target_norm.clone()) {
            bail!("重复的容器挂载路径: {}", target_norm);
        }
        let Some(read_only_bool) = read_only.as_bool() else {
            bail!("target.mounts[{}].read_only 必须是布尔值", index);
        };
        mounts.push(json!({
            "source": source_norm,
            "target": target_norm,
            "read_only": read_only_bool,
        }));
    }
    Ok(mounts)
}

pub fn normalize_target(raw: &Value) -> Result<Value> {
    if raw.is_null() || raw.as_object().is_some_and(|map| map.is_empty()) {
        return Ok(json!({"type": "host"}));
    }
    let Some(obj) = raw.as_object() else {
        bail!("target 必须是对象");
    };

    let target_type = match obj.get("type") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_lowercase(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "true".to_string(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(map)) if map.is_empty() => String::new(),
        Some(_) => "invalid".to_string(),
    };
    let target_type = if target_type.is_empty() {
        "host".to_string()
    } else {
        target_type
    };
    if target_type != "host" && target_type != "docker" {
        bail!("target.type 必须是 host 或 docker；在已有容器里执行已不再支持");
    }
    if target_type == "host" {
        reject_unknown(obj, &["type", "workdir", "env"])?;
        return Ok(json!({
            "type": "host",
            "workdir": normalize_workdir(obj.get("workdir"))?,
            "env": normalize_environment(obj.get("env"))?,
        }));
    }

    reject_unknown(obj, &["type", "image", "workdir", "env", "user", "mounts"])?;
    let Some(image_raw) = obj.get("image").and_then(Value::as_str) else {
        bail!("docker 目标必须提供 target.image");
    };
    let image = image_raw.trim();
    let image_re = Regex::new(IMAGE_PATTERN).expect("valid image regex");
    if !full_match(&image_re, image) {
        bail!("target.image 名称或标签无效");
    }
    Ok(json!({
        "type": "docker",
        "image": image,
        "workdir": normalize_workdir(obj.get("workdir"))?,
        "env": normalize_environment(obj.get("env"))?,
        "user": normalize_user(obj.get("user"))?,
        "mounts": normalize_mounts(obj.get("mounts"))?,
    }))
}

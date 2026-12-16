use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::context::Context;
use crate::system::{
    dev_major, dev_minor, env_text, sanitize_execution_environment, strip_env_text,
};

pub(crate) const DEVICE_FILTER_ENV: &str = "NEU_BOX_DEVICE_FILTER";
pub(crate) const AUXILIARY_DEVICES_ENV: &str = "NEU_BOX_AUXILIARY_DEVICES";
pub(crate) const DEVICE_INFO_SCRIPT_ENV: &str = "NEU_BOX_DEVICE_INFO_SCRIPT";

pub(crate) fn scan_nodes(ctx: &Context) -> Vec<(String, String)> {
    let pattern = env_text(ctx.env.as_ref(), DEVICE_FILTER_ENV, "");
    if pattern.is_empty() {
        return Vec::new();
    }
    let regex = match Regex::new(&pattern) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let root = &ctx.cfg.dev_root;
    let Ok(entries) = ctx.fs.read_dir(root) else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for entry in entries {
        let full_match = regex
            .find(&entry)
            .map(|found| found.start() == 0 && found.end() == entry.len())
            .unwrap_or(false);
        if !full_match {
            continue;
        }
        let path = root.join(&entry);
        let Ok(stat) = ctx.fs.stat(&path) else {
            continue;
        };
        if !stat.is_char() {
            continue;
        }
        let device = format!("{}:{}", dev_major(stat.rdev), dev_minor(stat.rdev));
        nodes.push((path.to_string_lossy().into_owned(), device));
    }
    nodes.sort_by_key(|(_, device)| {
        device
            .split_once(':')
            .and_then(|(_, minor)| minor.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    });
    nodes
}

pub(crate) fn discover_nodes(ctx: &Context) -> Vec<String> {
    scan_nodes(ctx)
        .into_iter()
        .map(|(_path, device)| device)
        .collect()
}

fn packaged_worker_default(ctx: &Context, key: &str) -> Option<String> {
    let raw = ctx.fs.read(&ctx.cfg.packaged_default).ok()?;
    let text = String::from_utf8(raw).ok()?;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !stripped.contains('=') {
            continue;
        }
        let (name, value) = stripped.split_once('=').unwrap();
        if name.trim() != key {
            continue;
        }
        let value = value.trim();
        let value = value.trim_matches('"');
        let value = value.trim_matches('\'');
        return Some(value.to_string());
    }
    None
}

pub(crate) fn auxiliary_device_names(ctx: &Context) -> Vec<String> {
    let mut raw = ctx.env.get(AUXILIARY_DEVICES_ENV);
    if raw.is_none() {
        raw = packaged_worker_default(ctx, AUXILIARY_DEVICES_ENV);
    }
    let Some(raw) = raw else {
        return Vec::new();
    };
    let raw = strip_env_text(&raw);
    let raw = raw.trim();
    raw.split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string())
        .collect()
}

pub(crate) fn auxiliary_node_paths(ctx: &Context) -> Vec<String> {
    let mut paths = Vec::new();
    for name in auxiliary_device_names(ctx) {
        let path = ctx.cfg.dev_root.join(name);
        let Ok(stat) = ctx.fs.stat(&path) else {
            continue;
        };
        if stat.is_char() {
            paths.push(path.to_string_lossy().into_owned());
        }
    }
    paths
}

pub(crate) fn info_script_data(ctx: &Context, timeout: f64, details: bool) -> Option<Value> {
    let path = env_text(ctx.env.as_ref(), DEVICE_INFO_SCRIPT_ENV, "");
    if path.is_empty() {
        return None;
    }
    let mut environment = sanitize_execution_environment(
        &ctx.env.vars(),
        ctx.env.as_ref(),
        ctx.private_library_dirs.as_deref(),
        ctx.fs.as_ref(),
    );
    environment.insert(
        "NEU_BOX_DEVICE_INFO_DETAILS".to_string(),
        if details { "1" } else { "0" }.to_string(),
    );
    let timeout = Duration::from_secs_f64(timeout);
    let output = match ctx.runner.run(Path::new(&path), &[], &environment, timeout) {
        Ok(output) => output,
        Err(_) => return None,
    };
    if output.status != 0 {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    if data.is_object() { Some(data) } else { None }
}

fn parse_decimal_i64(text: &str) -> Option<i128> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (sign, digits) = match trimmed.as_bytes()[0] {
        b'+' => (1i128, &trimmed[1..]),
        b'-' => (-1i128, &trimmed[1..]),
        _ => (1i128, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let bytes = digits.as_bytes();
    let mut cleaned = String::with_capacity(digits.len());
    for (index, byte) in bytes.iter().enumerate() {
        if byte.is_ascii_digit() {
            cleaned.push(*byte as char);
        } else if *byte == b'_' {
            let prev_digit = index > 0 && bytes[index - 1].is_ascii_digit();
            let next_digit = index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit();
            if !prev_digit || !next_digit {
                return None;
            }
        } else {
            return None;
        }
    }
    let value = cleaned.parse::<i128>().ok()?;
    Some(sign * value)
}

pub(crate) fn python_int(value: &Value) -> Option<i128> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(if *flag { 1 } else { 0 }),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value as i128)
            } else if let Some(value) = number.as_u64() {
                Some(value as i128)
            } else {
                let value = number.as_f64()?;
                if value.is_finite() {
                    Some(value.trunc() as i128)
                } else {
                    None
                }
            }
        }
        Value::String(text) => parse_decimal_i64(text),
        _ => None,
    }
}

pub(crate) fn external_busy(ctx: &Context) -> Option<HashSet<String>> {
    let managed: HashSet<String> = discover_nodes(ctx).into_iter().collect();
    let data = info_script_data(ctx, 10.0, false)?;
    if !managed.is_empty() {
        let total = data
            .get("total")
            .map(python_int)
            .unwrap_or(Some(0))
            .unwrap_or(0);
        if total <= 0 {
            return None;
        }
    }
    let busy_ids: HashSet<i128> = match data.get("busy_ids") {
        None => HashSet::new(),
        Some(Value::Array(values)) => {
            let mut result = HashSet::new();
            for value in values {
                result.insert(python_int(value)?);
            }
            result
        }
        Some(Value::String(text)) => {
            // Mirror Python iteration over a string only to reject malformed
            // payloads safely: single-character numbers would be misleading.
            let mut result = HashSet::new();
            for ch in text.chars() {
                let value = python_int(&Value::String(ch.to_string()))?;
                result.insert(value);
            }
            result
        }
        Some(_) => return None,
    };
    let mut busy = HashSet::new();
    for device in managed {
        let Some((_, minor_text)) = device.split_once(':') else {
            continue;
        };
        let Ok(minor) = minor_text.parse::<i128>() else {
            continue;
        };
        if busy_ids.contains(&minor) {
            busy.insert(device);
        }
    }
    Some(busy)
}

pub(crate) fn device_major(ctx: &Context) -> anyhow::Result<Option<u32>> {
    let mut majors = std::collections::BTreeSet::new();
    for device in discover_nodes(ctx) {
        if let Some((major_text, _)) = device.split_once(':')
            && let Ok(major) = major_text.parse::<u32>()
        {
            majors.insert(major);
        }
    }
    if majors.is_empty() {
        return Ok(None);
    }
    if majors.len() > 1 {
        anyhow::bail!(
            "受管设备包含多个 major，native sandbox 不支持: {:?}",
            majors.iter().copied().collect::<Vec<_>>()
        );
    }
    Ok(majors.into_iter().next())
}

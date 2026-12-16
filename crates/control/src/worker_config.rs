use crate::config::expanduser;
use anyhow::{Result, bail};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const LEGACY_CONFIG_KEYS: &[(&str, &str)] = &[
    ("listen", "NEU_BOX_LISTEN"),
    ("port", "NEU_BOX_PORT"),
    ("device_filter", "NEU_BOX_DEVICE_FILTER"),
    ("sandbox_reaper_interval", "NEU_BOX_SANDBOX_REAPER_INTERVAL"),
    ("command_timeout", "NEU_BOX_COMMAND_TIMEOUT"),
    ("command_max_completed", "NEU_BOX_COMMAND_MAX_COMPLETED"),
    ("command_queue_recent", "NEU_BOX_COMMAND_QUEUE_RECENT"),
];

fn unquote(value: &str) -> String {
    let mut value = value.trim().to_string();
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2
        && chars[0] == chars[chars.len() - 1]
        && (chars[0] == '"' || chars[0] == '\'')
    {
        return chars[1..chars.len() - 1].iter().collect();
    }
    if let Some(pos) = value.find(" #") {
        value = value[..pos].trim_end().to_string();
    }
    value
}

fn basename(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn legacy_value(key: &str, value: &str) -> Option<(String, String)> {
    let value = unquote(value);
    if value.is_empty() {
        return None;
    }
    if key == "db_dir" {
        let dir = expanduser(&value).join("neu_box.db");
        let rendered = if let Some(stripped) = dir.to_string_lossy().strip_prefix("./") {
            stripped.to_string()
        } else {
            dir.to_string_lossy().to_string()
        };
        return Some(("NEU_BOX_DB_PATH".to_string(), rendered));
    }
    if let Some((_, canonical)) = LEGACY_CONFIG_KEYS.iter().find(|(legacy, _)| *legacy == key) {
        return Some(((*canonical).to_string(), value));
    }
    match key {
        "dev_info_script_path" => {
            return Some((
                "NEU_BOX_DEVICE_INFO_SCRIPT".to_string(),
                format!("/usr/share/neu-box/info/{}", basename(&value)),
            ));
        }
        "sandbox_script_path" | "NEU_BOX_SANDBOX_SCRIPT" => {
            return Some((
                "NEU_BOX_SANDBOX_EXECUTABLE".to_string(),
                "/usr/libexec/neu-box/neu-box-sandbox".to_string(),
            ));
        }
        "NEU_BOX_SANDBOX_EXECUTABLE" => {
            if value.ends_with("sandbox.sh") || value.starts_with("/opt/neu-box/current/") {
                return Some((
                    key.to_string(),
                    "/usr/libexec/neu-box/neu-box-sandbox".to_string(),
                ));
            }
        }
        "NEU_BOX_DEVICE_INFO_SCRIPT"
            if value.contains("/share/neu-box/info/")
                || value.starts_with("/opt/neu-box/current/") =>
        {
            return Some((
                key.to_string(),
                format!("/usr/share/neu-box/info/{}", basename(&value)),
            ));
        }
        _ => {}
    }
    None
}

fn split_lines_keepends(source: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let bytes = source.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            lines.push(source[start..=i].to_string());
            i += 1;
            start = i;
        } else if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                lines.push(source[start..=i + 1].to_string());
                i += 2;
                start = i;
            } else {
                lines.push(source[start..=i].to_string());
                i += 1;
                start = i;
            }
        } else {
            i += 1;
        }
    }
    if start < source.len() {
        lines.push(source[start..].to_string());
    }
    lines
}

pub fn migrate_config(config: Option<&Path>) -> Result<()> {
    let Some(config) = config else {
        return Ok(());
    };
    if !config.is_file() {
        return Ok(());
    }
    let source = fs::read_to_string(config)
        .map_err(|err| anyhow::anyhow!("读取配置失败: {}: {err}", config.display()))?;
    let mut lines = split_lines_keepends(&source);
    let mut entries: Vec<(usize, String, String)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !stripped.contains('=') {
            continue;
        }
        let Some((key, value)) = stripped.split_once('=') else {
            continue;
        };
        entries.push((index, key.trim().to_string(), value.to_string()));
    }
    let canonical_present: Vec<String> = entries
        .iter()
        .filter_map(|(_, key, value)| {
            if (key.starts_with("NEU_BOX_") || key == "LOG_LEVEL") && !unquote(value).is_empty() {
                Some(key.clone())
            } else {
                None
            }
        })
        .collect();
    let mut updates: Vec<(String, String)> = Vec::new();
    let mut original_values: Vec<(String, String)> = Vec::new();
    for (index, key, value) in &entries {
        let Some((new_key, new_value)) = legacy_value(key, value) else {
            continue;
        };
        if key != &new_key && canonical_present.iter().any(|item| item == &new_key) {
            continue;
        }
        if !updates.iter().any(|(existing, _)| existing == &new_key) {
            updates.push((new_key.clone(), new_value.clone()));
        }
        if !original_values
            .iter()
            .any(|(existing, _)| existing == &new_key)
        {
            original_values.push((new_key.clone(), unquote(value)));
        }
        lines[*index] = format!("{new_key}={new_value}\n");
    }
    let existing: Vec<String> = lines
        .iter()
        .filter_map(|line| line.split_once('=').map(|(key, _)| key.trim().to_string()))
        .collect();
    if let Some(last) = lines.last_mut()
        && !last.ends_with('\n')
        && !last.ends_with('\r')
    {
        last.push('\n');
    }
    for (key, value) in &updates {
        if !existing.iter().any(|item| item == key) {
            lines.push(format!("{key}={value}\n"));
        }
    }
    for (key, value) in &updates {
        let current = env::var_os(key);
        let old = original_values
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| OsString::from(value));
        let replace = match (&current, &old) {
            (None, _) => true,
            (Some(current), Some(old)) => current == old,
            (Some(_), None) => false,
        };
        if replace {
            // SAFETY: startup/migration path is single-threaded; tests serialize
            // any environment mutation behind a mutex.
            unsafe {
                env::set_var(key, value);
            }
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    let file_name = config
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let temporary = config.with_file_name(format!(".{file_name}.migrate-{}", std::process::id()));
    let write_result = (|| -> Result<()> {
        fs::write(&temporary, lines.concat())?;
        let mode = fs::metadata(config)?.permissions().mode() & 0o777;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode))?;
        fs::rename(&temporary, config)?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temporary);
        bail!("写入迁移后配置失败: {}: {err}", config.display());
    }
    Ok(())
}

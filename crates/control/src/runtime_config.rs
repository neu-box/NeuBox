use crate::config::{expanduser_path, resolve_expanded};
use anyhow::{Result, bail};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const VERSION: &str = "1";
const DEFAULT_HOOK: &str = "/usr/libexec/neu-box/neu-box-hook";
const FORMER_PACKAGED_HOOK: &str = "/usr/local/bin/neu-box-hook";
const DEFAULT_PHASE: &str = "createRuntime";
const DEFAULT_RUNC: &str = "/usr/local/bin/runc";
const RUNC_PATHS: &[&str] = &[
    "/usr/local/bin/runc",
    "/usr/bin/runc",
    "/bin/runc",
    "/usr/local/sbin/runc",
    "/usr/sbin/runc",
];
const DOCKER_PATHS: &[&str] = &[
    "/usr/local/bin/docker",
    "/usr/bin/docker",
    "/bin/docker",
    "/usr/local/sbin/docker",
    "/usr/sbin/docker",
];
const KEYS: &[&str] = &[
    "NEU_BOX_CONFIG_VERSION",
    "NEU_BOX_WORKER_URL",
    "NEU_BOX_HOOK",
    "NEU_BOX_HOOK_PHASE",
    "NEU_BOX_REAL_RUNC",
    "NEU_BOX_DRIVER_HANDLER",
    "NEU_BOX_DRIVER_TIMEOUT",
];
const DEFAULT_DRIVER_HANDLER: &str = "/usr/libexec/neu-box/neu-box-nvidia-guard";
const PACKAGED_DEFAULTS: &str = "/usr/share/neu-box/runtime.env.example";
const DISABLED_DRIVER_HANDLER: &str = "none";
const DEFAULT_DRIVER_TIMEOUT: &str = "10";
const HEADER: &str = "# Neu Box Runtime configuration (managed by neubox node setup)\n# Custom values and comments are preserved when setup runs again.\n";

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub path: PathBuf,
    pub worker_url: String,
    pub hook: String,
    pub hook_phase: String,
    pub real_runc: String,
    pub driver_handler: String,
    pub driver_timeout: String,
}

pub(crate) fn split_lines_keepends(source: &str) -> Vec<String> {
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

pub(crate) fn assignment(line: &str) -> Option<(String, String)> {
    let stripped = line.trim();
    if stripped.is_empty() || stripped.starts_with('#') || !stripped.contains('=') {
        return None;
    }
    let (key, value) = stripped.split_once('=')?;
    let mut key = key.trim().to_string();
    if let Some(rest) = key.strip_prefix("export ") {
        key = rest.trim().to_string();
    }
    if key.is_empty() {
        return None;
    }
    let value = value.trim();
    let chars: Vec<char> = value.chars().collect();
    let value = if !chars.is_empty() && (chars[0] == '"' || chars[0] == '\'') {
        let quote = chars[0];
        let end = chars[1..].iter().position(|c| *c == quote).map(|p| p + 1);
        match end {
            Some(end) => chars[1..end].iter().collect(),
            None => chars[1..].iter().collect(),
        }
    } else {
        let mut cut = None;
        for index in 1..chars.len() {
            if chars[index] == '#' && chars[index - 1].is_whitespace() {
                cut = Some(index);
                break;
            }
        }
        match cut {
            Some(index) => chars[..index].iter().collect::<String>().trim().to_string(),
            None => value.to_string(),
        }
    };
    Some((key, value))
}

pub(crate) fn comment(value: &str) -> String {
    let body = value.trim_end_matches(['\r', '\n']);
    let stripped = body.trim_start();
    let chars: Vec<char> = stripped.chars().collect();
    if !chars.is_empty() && (chars[0] == '"' || chars[0] == '\'') {
        let quote = chars[0];
        return match chars[1..].iter().position(|c| *c == quote) {
            Some(pos) => chars[pos + 2..].iter().collect(),
            None => String::new(),
        };
    }
    let body_chars: Vec<char> = body.chars().collect();
    for index in 1..body_chars.len() {
        if body_chars[index] == '#' && body_chars[index - 1].is_whitespace() {
            let mut start = index - 1;
            while start > 0 && body_chars[start - 1].is_whitespace() {
                start -= 1;
            }
            return body_chars[start..].iter().collect();
        }
    }
    String::new()
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn which(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn discover_binary(name: &str, locations: &[&str]) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = which(name) {
        candidates.push(path);
    }
    for location in locations {
        candidates.push(PathBuf::from(location));
    }
    for path in candidates {
        if is_executable(&path) {
            return Some(resolve_expanded(&path));
        }
    }
    None
}

fn binary(path: &str, label: &str, wrapper: Option<&Path>) -> Result<String> {
    let candidate = expanduser_path(Path::new(path));
    if !candidate.is_absolute() {
        bail!("{label} 必须是绝对路径: {path}");
    }
    let resolved = resolve_expanded(&candidate);
    if !is_executable(&resolved) {
        bail!("{label} 不存在或不可执行: {}", resolved.display());
    }
    if let Some(wrapper) = wrapper
        && resolved == resolve_expanded(wrapper)
    {
        bail!(
            "runc 的实际路径不能指向 Neu Box 运行时自身：{}",
            resolved.display()
        );
    }
    Ok(resolved.to_string_lossy().to_string())
}

pub(crate) fn encode_value(key: &str, value: &str) -> Result<String> {
    if value.contains('\n') || value.contains('\r') {
        bail!("{key} 不能包含换行符");
    }
    let chars: Vec<char> = value.chars().collect();
    let needs_quotes = !chars.is_empty()
        && (chars[0] == '"'
            || chars[0] == '\''
            || (1..chars.len()).any(|i| chars[i] == '#' && chars[i - 1].is_whitespace()));
    if !needs_quotes {
        return Ok(value.to_string());
    }
    for quote in ['\'', '"'] {
        if !value.contains(quote) {
            return Ok(format!("{quote}{value}{quote}"));
        }
    }
    bail!("{key} 含有无法写入 runtime.env 的引号和注释符");
}

fn write_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let result = (|| -> Result<()> {
        let mut temporary = tempfile::Builder::new()
            .prefix(&format!(".{file_name}."))
            .tempfile_in(parent)?;
        use std::io::Write;
        temporary.write_all(content.as_bytes())?;
        temporary.flush()?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o640))?;
        temporary.persist(path).map_err(|err| err.error)?;
        Ok(())
    })();
    result.map_err(|err| anyhow::anyhow!("写入 runtime 配置失败: {}: {err}", path.display()))
}

pub(crate) fn render(lines: &[String], updates: &[(String, String)]) -> Result<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut output: Vec<String> = Vec::new();
    for line in lines {
        let parsed = assignment(line);
        let key = parsed
            .as_ref()
            .map(|(key, _)| key.clone())
            .unwrap_or_default();
        let Some((_, new_value)) = updates.iter().find(|(update_key, _)| update_key == &key) else {
            output.push(line.clone());
            continue;
        };
        if !seen.iter().any(|item| item == &key) {
            seen.push(key.clone());
        }
        if parsed.as_ref().map(|(_, value)| value) == Some(new_value) {
            output.push(line.clone());
            continue;
        }
        let (prefix, old_value) = line.split_once('=').unwrap();
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let encoded = encode_value(&key, new_value)?;
        output.push(format!("{prefix}={encoded}{}{ending}", comment(old_value)));
    }
    if let Some(last) = output.last_mut()
        && !last.ends_with('\n')
        && !last.ends_with('\r')
    {
        last.push('\n');
    }
    for key in KEYS {
        if !seen.iter().any(|item| item == key)
            && let Some((_, value)) = updates.iter().find(|(update_key, _)| update_key == key)
        {
            output.push(format!("{key}={}\n", encode_value(key, value)?));
        }
    }
    Ok(output.concat())
}

fn packaged_default(key: &str) -> Option<String> {
    let text = fs::read_to_string(PACKAGED_DEFAULTS).ok()?;
    for line in text.lines() {
        if let Some((name, value)) = assignment(line)
            && name == key
        {
            return Some(value);
        }
    }
    None
}

fn default_driver_handler() -> String {
    let packaged = packaged_default("NEU_BOX_DRIVER_HANDLER")
        .unwrap_or_default()
        .trim()
        .to_string();
    if packaged == DISABLED_DRIVER_HANDLER
        || (!packaged.is_empty() && Path::new(&packaged).is_absolute())
    {
        return packaged;
    }
    DEFAULT_DRIVER_HANDLER.to_string()
}

fn driver_settings(values: &[(String, String)]) -> Result<(String, String)> {
    let raw_handler = values
        .iter()
        .find(|(key, _)| key == "NEU_BOX_DRIVER_HANDLER")
        .map(|(_, value)| value.clone());
    let handler = match raw_handler {
        None => default_driver_handler(),
        Some(raw) if raw.trim().is_empty() => default_driver_handler(),
        Some(raw) => {
            let handler = raw.trim().to_string();
            if handler != DISABLED_DRIVER_HANDLER && !Path::new(&handler).is_absolute() {
                bail!(
                    "无效的 NEU_BOX_DRIVER_HANDLER: {}（必须是绝对路径或 'none'；留空表示使用打包的 {}）",
                    crate::config::py_repr(&raw),
                    default_driver_handler()
                );
            }
            handler
        }
    };
    if handler != DISABLED_DRIVER_HANDLER {
        binary(&handler, "驱动处理程序", None)?;
    }
    let raw_timeout = values
        .iter()
        .find(|(key, _)| key == "NEU_BOX_DRIVER_TIMEOUT")
        .map(|(_, value)| value.trim().to_string())
        .unwrap_or_default();
    let timeout = if raw_timeout.is_empty() {
        DEFAULT_DRIVER_TIMEOUT.to_string()
    } else {
        let seconds: i64 = crate::config::parse_python_int(&raw_timeout).ok_or_else(|| {
            anyhow::anyhow!(
                "无效的 NEU_BOX_DRIVER_TIMEOUT: {}（必须是整数秒）",
                crate::config::py_repr(&raw_timeout)
            )
        })?;
        if !(1..=300).contains(&seconds) {
            bail!(
                "无效的 NEU_BOX_DRIVER_TIMEOUT: {}（必须在 1..300 之间）",
                crate::config::py_repr(&raw_timeout)
            );
        }
        seconds.to_string()
    };
    Ok((handler, timeout))
}

pub fn ensure_runtime_config(
    path: &Path,
    port: i64,
    real_runc: Option<&str>,
    wrapper: &Path,
) -> Result<RuntimeConfig> {
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => HEADER.to_string(),
        Err(err) => bail!("读取 runtime 配置失败: {}: {err}", path.display()),
    };
    let lines = split_lines_keepends(&source);
    let mut values: Vec<(String, String)> = Vec::new();
    for line in &lines {
        if let Some((key, value)) = assignment(line) {
            if let Some((_, existing)) = values.iter_mut().find(|(k, _)| k == &key) {
                *existing = value;
            } else {
                values.push((key, value));
            }
        }
    }
    let raw_version = values
        .iter()
        .find(|(key, _)| key == "NEU_BOX_CONFIG_VERSION")
        .map(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "0".to_string());
    let version: i64 = crate::config::parse_python_int(&raw_version).ok_or_else(|| {
        anyhow::anyhow!(
            "runtime 配置版本不是整数: {}",
            crate::config::py_repr(&raw_version)
        )
    })?;
    if version != 0 && version != 1 {
        bail!("不支持的 runtime 配置版本: {version}");
    }

    let docker_present = discover_binary("docker", DOCKER_PATHS).is_some();
    let discovered = discover_binary("runc", RUNC_PATHS);
    let existing_runc = values
        .iter()
        .find(|(key, _)| key == "NEU_BOX_REAL_RUNC")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let use_existing_runc = (!existing_runc.is_empty() && existing_runc != DEFAULT_RUNC)
        || (existing_runc == DEFAULT_RUNC && is_executable(Path::new(&existing_runc)));
    let effective_runc = if let Some(real_runc) = real_runc {
        binary(real_runc, "真实 runc", Some(wrapper))?
    } else if use_existing_runc {
        existing_runc.clone()
    } else if let Some(ref discovered) = discovered {
        binary(&discovered.to_string_lossy(), "真实 runc", Some(wrapper))?
    } else if existing_runc.is_empty() {
        DEFAULT_RUNC.to_string()
    } else {
        existing_runc.clone()
    };

    let configured_hook = values
        .iter()
        .find(|(key, _)| key == "NEU_BOX_HOOK")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let effective_hook = if configured_hook.is_empty() || configured_hook == FORMER_PACKAGED_HOOK {
        DEFAULT_HOOK.to_string()
    } else {
        configured_hook
    };
    if docker_present {
        if discovered.is_none() && existing_runc.is_empty() && real_runc.is_none() {
            bail!(
                "已安装 Docker，但找不到 runc；请用 sudo {} node setup --real-runc /真实/runc/路径",
                crate::paths::NEUBOX_BIN
            );
        }
        binary(&effective_runc, "真实 runc", Some(wrapper))?;
        binary(&effective_hook, "OCI hook", None)?;
    }

    let (effective_handler, driver_timeout) = driver_settings(&values)?;
    let config = RuntimeConfig {
        path: path.to_path_buf(),
        worker_url: format!("http://127.0.0.1:{port}"),
        hook: effective_hook,
        hook_phase: values
            .iter()
            .find(|(key, _)| key == "NEU_BOX_HOOK_PHASE")
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_PHASE.to_string()),
        real_runc: effective_runc,
        driver_handler: effective_handler,
        driver_timeout,
    };
    let updates = vec![
        ("NEU_BOX_CONFIG_VERSION".to_string(), VERSION.to_string()),
        ("NEU_BOX_WORKER_URL".to_string(), config.worker_url.clone()),
        ("NEU_BOX_HOOK".to_string(), config.hook.clone()),
        ("NEU_BOX_HOOK_PHASE".to_string(), config.hook_phase.clone()),
        ("NEU_BOX_REAL_RUNC".to_string(), config.real_runc.clone()),
        (
            "NEU_BOX_DRIVER_HANDLER".to_string(),
            config.driver_handler.clone(),
        ),
        (
            "NEU_BOX_DRIVER_TIMEOUT".to_string(),
            config.driver_timeout.clone(),
        ),
    ];
    let rendered = render(&lines, &updates)?;
    let needs_write = rendered != source
        || !path.is_file()
        || fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o777 != 0o640)
            .unwrap_or(true);
    if needs_write {
        write_file(path, &rendered)?;
    }
    Ok(config)
}

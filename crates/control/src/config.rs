use anyhow::{Context, Result, bail};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub fn py_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn strip_env_quotes(value: &str) -> String {
    let value = value.trim();
    let value = value.trim_matches('"');
    value.trim_matches('\'').to_string()
}

pub fn env_text(name: &str, default: &str) -> String {
    match env::var(name) {
        Ok(value) => strip_env_quotes(&value),
        Err(_) => strip_env_quotes(default),
    }
}

pub(crate) fn parse_python_int(value: &str) -> Option<i64> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    let (sign, rest) = match text.as_bytes()[0] {
        b'+' => (1i64, &text[1..]),
        b'-' => (-1i64, &text[1..]),
        _ => (1i64, text),
    };
    if rest.is_empty() {
        return None;
    }
    let chars: Vec<char> = rest.chars().collect();
    let mut digits = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_ascii_digit() {
            digits.push(ch);
            index += 1;
            continue;
        }
        if ch == '_'
            && !digits.is_empty()
            && index + 1 < chars.len()
            && chars[index + 1].is_ascii_digit()
        {
            index += 1;
            continue;
        }
        return None;
    }
    let magnitude = digits.parse::<i128>().ok()?;
    let signed = magnitude * i128::from(sign);
    if signed < i128::from(i64::MIN) || signed > i128::from(i64::MAX) {
        return None;
    }
    Some(signed as i64)
}

pub fn env_int(name: &str, default: i64) -> Result<i64> {
    let default_text = default.to_string();
    let value = env_text(name, &default_text);
    parse_python_int(&value)
        .ok_or_else(|| anyhow::anyhow!("{name} 必须是整数，实际为 {}", py_repr(&value)))
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expanduser(value: &str) -> PathBuf {
    if value == "~" {
        return home_dir();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(value)
}

pub fn expanduser_path(value: &Path) -> PathBuf {
    let text = value.to_string_lossy();
    expanduser(&text)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut prefix = PathBuf::new();
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::RootDir => prefix.push("/"),
            Component::Prefix(prefix_component) => {
                prefix.push(prefix_component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !parts.is_empty() {
                    parts.pop();
                }
            }
            Component::Normal(part) => parts.push(part.to_os_string()),
        }
    }
    let mut out = prefix;
    for part in parts {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

pub fn resolve_path(path: &Path) -> PathBuf {
    let expanded = expanduser_path(path);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    if let Ok(canonical) = fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut existing = absolute.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if existing.exists()
            && let Ok(canonical) = fs::canonicalize(&existing)
        {
            let mut out = canonical;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return normalize_lexical(&out);
        }
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !existing.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    normalize_lexical(&absolute)
}

pub fn resolve_expanded(path: &Path) -> PathBuf {
    resolve_path(&expanduser_path(path))
}

pub fn abspath(path: &Path) -> PathBuf {
    let expanded = expanduser_path(path);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    normalize_lexical(&absolute)
}

pub fn user_data_dir(role: &str) -> PathBuf {
    let root = env::var("XDG_DATA_HOME")
        .unwrap_or_default()
        .trim()
        .to_string();
    let base = if !root.is_empty() {
        expanduser(&root)
    } else {
        home_dir().join(".local").join("share")
    };
    resolve_path(&base.join("neu-box").join(role))
}

pub fn configured_path(name: &str, default: &Path) -> PathBuf {
    let value = env_text(name, "");
    if value.is_empty() {
        resolve_expanded(default)
    } else {
        resolve_expanded(Path::new(&value))
    }
}

pub fn sandbox_executable_path() -> PathBuf {
    configured_path(
        "NEU_BOX_SANDBOX_EXECUTABLE",
        Path::new("/usr/libexec/neu-box/neu-box-sandbox"),
    )
}

pub fn database_path() -> PathBuf {
    let explicit = env_text("NEU_BOX_DB_PATH", "");
    if !explicit.is_empty() {
        return abspath(Path::new(&explicit));
    }
    user_data_dir("worker").join("neu_box.db")
}

pub fn pause_marker_path() -> PathBuf {
    let mut marker = database_path().into_os_string();
    marker.push(".paused");
    PathBuf::from(marker)
}

fn decode_double_quoted(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('a') => out.push('\x07'),
            Some('b') => out.push('\x08'),
            Some('f') => out.push('\x0c'),
            Some('v') => out.push('\x0b'),
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('"') => out.push('"'),
            Some('x') => {
                let rest: String = chars.clone().take(2).collect();
                if rest.len() == 2
                    && let Ok(byte) = u8::from_str_radix(&rest, 16)
                {
                    for _ in 0..2 {
                        chars.next();
                    }
                    out.push(byte as char);
                    continue;
                }
                out.push('x');
            }
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn interpolate(value: &str, resolved: &[(String, String)]) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let lookup = |name: &str| -> Option<String> {
        if let Ok(existing) = env::var(name) {
            return Some(existing);
        }
        resolved
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1] == '{' {
            let mut j = i + 2;
            while j < chars.len() && chars[j] != '}' {
                j += 1;
            }
            if j < chars.len() {
                let name: String = chars[i + 2..j].iter().collect();
                if let Some(found) = lookup(&name) {
                    out.push_str(&found);
                }
                i = j + 1;
                continue;
            }
        }
        let mut j = i + 1;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            j += 1;
        }
        if j > i + 1 {
            let name: String = chars[i + 1..j].iter().collect();
            if let Some(found) = lookup(&name) {
                out.push_str(&found);
            }
            i = j;
            continue;
        }
        out.push('$');
        i += 1;
    }
    out
}

fn skip_eol(chars: &[char], i: &mut usize) {
    let len = chars.len();
    if *i < len && chars[*i] == '\r' {
        *i += 1;
        if *i < len && chars[*i] == '\n' {
            *i += 1;
        }
    } else if *i < len && chars[*i] == '\n' {
        *i += 1;
    }
}

fn parse_dotenv(source: &str) -> Vec<(String, String)> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let chars: Vec<char> = source.chars().collect();
    let mut entries: Vec<(String, String)> = Vec::new();
    let len = chars.len();
    let mut i = 0;
    while i < len {
        while i < len && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if chars[i] == '\r' || chars[i] == '\n' {
            skip_eol(&chars, &mut i);
            continue;
        }
        if chars[i] == '#' {
            while i < len && chars[i] != '\n' && chars[i] != '\r' {
                i += 1;
            }
            skip_eol(&chars, &mut i);
            continue;
        }
        let mut j = i;
        if j + 7 <= len
            && chars[j..j + 6].iter().collect::<String>() == "export"
            && chars[j + 6].is_whitespace()
            && chars[j + 6] != '\r'
            && chars[j + 6] != '\n'
        {
            j += 6;
            while j < len && (chars[j] == ' ' || chars[j] == '\t') {
                j += 1;
            }
        }
        let key_start = j;
        while j < len && chars[j] != '=' && chars[j] != '\n' && chars[j] != '\r' {
            j += 1;
        }
        if j >= len || chars[j] != '=' {
            while j < len && chars[j] != '\n' && chars[j] != '\r' {
                j += 1;
            }
            skip_eol(&chars, &mut j);
            i = j;
            continue;
        }
        let key: String = chars[key_start..j].iter().collect();
        let key = key.trim().to_string();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            while j < len && chars[j] != '\n' && chars[j] != '\r' {
                j += 1;
            }
            skip_eol(&chars, &mut j);
            i = j;
            continue;
        }
        j += 1;
        while j < len && (chars[j] == ' ' || chars[j] == '\t') {
            j += 1;
        }
        if j < len && (chars[j] == '\'' || chars[j] == '"') {
            let quote = chars[j];
            j += 1;
            let mut raw = String::new();
            while j < len {
                let c = chars[j];
                if quote == '"' && c == '\\' {
                    raw.push(c);
                    if j + 1 < len {
                        raw.push(chars[j + 1]);
                        j += 2;
                    } else {
                        j += 1;
                    }
                    continue;
                }
                if c == quote {
                    j += 1;
                    break;
                }
                raw.push(c);
                j += 1;
            }
            while j < len && chars[j] != '\n' && chars[j] != '\r' {
                j += 1;
            }
            skip_eol(&chars, &mut j);
            let value = if quote == '\'' {
                raw
            } else {
                interpolate(&decode_double_quoted(&raw), &entries)
            };
            entries.push((key, value));
            i = j;
            continue;
        }
        let mut raw = String::new();
        let mut prev_ws = false;
        while j < len && chars[j] != '\n' && chars[j] != '\r' {
            let c = chars[j];
            if c == '#' && prev_ws {
                break;
            }
            raw.push(c);
            prev_ws = c.is_whitespace();
            j += 1;
        }
        while j < len && chars[j] != '\n' && chars[j] != '\r' {
            j += 1;
        }
        skip_eol(&chars, &mut j);
        let raw = raw.trim().to_string();
        let value = interpolate(&raw, &entries);
        entries.push((key, value));
        i = j;
    }
    entries
}

fn load_dotenv(path: &Path, override_existing: bool) -> Result<()> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("读取配置文件失败: {}", path.display()))?;
    let mut values: Vec<(String, String)> = Vec::new();
    for (key, value) in parse_dotenv(&source) {
        if key.contains('=') || key.contains('\0') || value.contains('\0') {
            bail!("非法配置项: {key}");
        }
        if let Some((_, existing)) = values.iter_mut().find(|(existing, _)| existing == &key) {
            *existing = value;
        } else {
            values.push((key, value));
        }
    }
    for (key, value) in values {
        if !override_existing && env::var_os(&key).is_some() {
            continue;
        }
        // SAFETY: documented to be called during single-threaded startup. Tests
        // serialize env mutations behind a process-wide lock.
        unsafe {
            env::set_var(&key, &value);
        }
    }
    Ok(())
}

pub fn load_role_environment(role: &str, explicit: Option<&str>) -> Result<Option<PathBuf>> {
    let env_path = env::var("NEU_BOX_CONFIG")
        .unwrap_or_default()
        .trim()
        .to_string();
    let raw_path = match explicit {
        Some(value) if !value.is_empty() => Some(value.to_string()),
        _ => {
            if env_path.is_empty() {
                None
            } else {
                Some(env_path)
            }
        }
    };
    if let Some(raw) = raw_path {
        let path = resolve_expanded(Path::new(&raw));
        if !path.is_file() {
            bail!("配置文件不存在: {}", path.display());
        }
        load_dotenv(&path, false)?;
        return Ok(Some(path));
    }
    let system_path = PathBuf::from(format!("/etc/neu-box/{role}.env"));
    if system_path.is_file() {
        load_dotenv(&system_path, false)?;
        return Ok(Some(system_path));
    }
    Ok(None)
}

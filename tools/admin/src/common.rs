use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use time::OffsetDateTime;

pub fn expanduser(value: &str) -> PathBuf {
    if value == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

enum ResolutionStep {
    Normal(OsString),
    Parent,
}

/// Resolve symlinks and `..` along the existing prefix, leaving a missing tail
/// as normalized components. This mirrors Python's `Path.resolve(strict=False)`.
pub fn resolve_lenient(path: &Path) -> io::Result<PathBuf> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut steps = Vec::new();
    loop {
        match fs::canonicalize(&current) {
            Ok(mut base) => {
                for step in steps.into_iter().rev() {
                    match step {
                        ResolutionStep::Normal(name) => base.push(name),
                        ResolutionStep::Parent => {
                            base.pop();
                        }
                    }
                }
                return Ok(base);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match current.components().next_back() {
                    Some(Component::Normal(name)) => {
                        steps.push(ResolutionStep::Normal(name.to_os_string()));
                        current.pop();
                    }
                    Some(Component::ParentDir) => {
                        steps.push(ResolutionStep::Parent);
                        current.pop();
                    }
                    Some(Component::CurDir) => {
                        current.pop();
                    }
                    _ => {
                        return Ok(current);
                    }
                }
            }
            Err(err) => return Err(err),
        }
    }
}

pub fn rooted(root: &Path, value: &str) -> Result<PathBuf, String> {
    if root == Path::new("/") {
        return Ok(PathBuf::from(value));
    }
    let relative = value.trim_start_matches('/');
    if relative.is_empty() {
        return Err("path resolves to the root directory".to_string());
    }
    let path = root.join(relative);
    let resolved_root = resolve_lenient(root).map_err(|err| err.to_string())?;
    let resolved_path = resolve_lenient(&path).map_err(|err| err.to_string())?;
    if !resolved_path.starts_with(&resolved_root) {
        return Err(format!("path escapes --root: {value}"));
    }
    Ok(path)
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex_encode(&digest)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn fsync_dir(directory: &Path) {
    if let Ok(handle) = File::open(directory) {
        let _ = handle.sync_all();
    }
}

pub fn atomic_write_bytes(destination: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempfile_in(parent)?;
    {
        let handle = temporary.as_file_mut();
        handle.write_all(data)?;
        handle.flush()?;
        handle.sync_all()?;
    }
    let temporary_path = temporary.into_temp_path();
    fs::set_permissions(&temporary_path, fs::Permissions::from_mode(mode))?;
    fs::rename(&temporary_path, destination)?;
    let _ = temporary_path.close();
    fsync_dir(parent);
    Ok(())
}

pub fn atomic_copy(source: &Path, destination: &Path, mode: u32) -> io::Result<()> {
    let data = fs::read(source)?;
    atomic_write_bytes(destination, &data, mode)
}

pub fn file_mode(path: &Path) -> io::Result<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o7777)
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let safe = value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn utc_compact_now() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

pub fn utc_iso_now() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.microsecond()
    )
}

pub fn default_backup_id(version: &str) -> String {
    let now = OffsetDateTime::now_utc();
    let suffix = random_hex_3();
    let prefix: String = version.chars().take(12).collect();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}{:06}Z-{}-{}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.microsecond(),
        prefix,
        suffix
    )
}

fn random_hex_3() -> String {
    let mut bytes = [0_u8; 3];
    if let Ok(mut handle) = File::open("/dev/urandom")
        && handle.read_exact(&mut bytes).is_ok()
    {
        return format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2]);
    }
    let fallback = format!(
        "{}{}",
        std::process::id(),
        OffsetDateTime::now_utc().unix_timestamp_nanos()
    );
    let digest = sha256_bytes(fallback.as_bytes());
    digest[..6].to_string()
}

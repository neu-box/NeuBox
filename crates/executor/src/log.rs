use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) struct TaskLog {
    path: PathBuf,
    lock: Mutex<()>,
}

impl TaskLog {
    pub(crate) fn new(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            lock: Mutex::new(()),
        })
    }

    pub(crate) fn write_str(&self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(text.as_bytes())?;
        file.flush()
    }

    pub(crate) fn write_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(bytes);
        self.write_str(&text)
    }
}

pub(crate) fn result_dict(
    returncode: i64,
    stdout: &str,
    stderr: &str,
    timed_out: bool,
    error: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "returncode": returncode,
        "stdout": stdout,
        "stderr": stderr,
        "timed_out": timed_out,
        "error": error,
    })
}

fn format_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let exponent = value.abs().log10().floor() as i32;
    if !(-4..3).contains(&exponent) {
        let mantissa = value / 10f64.powi(exponent);
        let mut rendered = format!("{:.2}", mantissa);
        while rendered.ends_with('0') {
            rendered.pop();
        }
        if rendered.ends_with('.') {
            rendered.pop();
        }
        let sign = if exponent >= 0 { "+" } else { "-" };
        format!("{}e{}{:02}", rendered, sign, exponent.abs())
    } else {
        let decimals = (2 - exponent).max(0) as usize;
        let mut rendered = format!("{:.*}", decimals, value);
        if rendered.contains('.') {
            while rendered.ends_with('0') {
                rendered.pop();
            }
            if rendered.ends_with('.') {
                rendered.pop();
            }
        }
        rendered
    }
}

pub(crate) fn format_seconds_3g(value: f64) -> String {
    format_g(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_and_flushes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("task.log");
        let log = TaskLog::new(&path).unwrap();
        log.write_str("hello").unwrap();
        log.write_bytes(b"\xffworld").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("hello"));
        assert!(text.ends_with("world"));
    }

    #[test]
    fn formats_timeout_number() {
        assert_eq!(format_seconds_3g(1.0), "1");
        assert_eq!(format_seconds_3g(1.5), "1.5");
        assert_eq!(format_seconds_3g(0.00123), "0.00123");
    }
}

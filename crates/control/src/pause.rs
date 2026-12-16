use crate::commands::{run_checked, run_output};
use crate::config::{
    database_path, env_text, resolve_expanded, sandbox_executable_path, user_data_dir,
};
use crate::markers::mark_paused;
use crate::migrations::backup_database;
use crate::paths::RUNTIME_CONFIG_PATH;
use anyhow::{Result, bail};
use serde_json::Value;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SERVICE: &str = "neuboxd.service";

#[derive(Debug)]
pub enum RequestError {
    Transport(anyhow::Error),
    Json(anyhow::Error),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestError::Transport(err) | RequestError::Json(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RequestError {}

fn timeout_duration(timeout: f64) -> Duration {
    if timeout <= 0.0 {
        Duration::from_millis(1)
    } else {
        Duration::from_secs_f64(timeout)
    }
}

pub fn request_worker(
    port: i64,
    path: &str,
    method: &str,
    timeout: f64,
) -> std::result::Result<Value, RequestError> {
    let url = format!("http://127.0.0.1:{port}{path}");
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout_duration(timeout))
        .build();
    let response = match method {
        "POST" => agent
            .request("POST", &url)
            .send_string("")
            .map_err(|err| RequestError::Transport(anyhow::anyhow!(err))),
        _ => agent
            .request(method, &url)
            .call()
            .map_err(|err| RequestError::Transport(anyhow::anyhow!(err))),
    }?;
    let mut body = String::new();
    response
        .into_reader()
        .read_to_string(&mut body)
        .map_err(|err| RequestError::Transport(anyhow::anyhow!(err)))?;
    serde_json::from_str::<Value>(&body).map_err(|err| RequestError::Json(anyhow::anyhow!(err)))
}

fn print_payload(value: &Value) -> Result<()> {
    match value.get("message") {
        Some(Value::String(text)) => println!("{text}"),
        Some(other) => println!("{other}"),
        None => bail!("响应缺少 message"),
    }
    Ok(())
}

pub fn control_worker(command: &str, port: i64) -> Result<Value> {
    let payload = request_worker(port, &format!("/maintenance/{command}"), "POST", 5.0)?;
    print_payload(&payload)?;
    match payload.get("maintenance") {
        Some(value) => Ok(value.clone()),
        None => bail!("响应缺少 maintenance"),
    }
}

pub fn require_root() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("维护操作需要 root");
    }
    unsafe {
        libc::umask(0o077);
    }
    Ok(())
}

pub fn stop_worker_after_cleanup() -> Result<()> {
    let output = run_output(
        "systemctl",
        &["show", "--property=MainPID", "--value", SERVICE],
    )?;
    if !output.status.success() {
        bail!(
            "Command systemctl show returned non-zero exit status {}",
            output.status.code().unwrap_or(-1)
        );
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let pid: i32 = text
        .parse()
        .map_err(|_| anyhow::anyhow!("无法取得 Worker MainPID"))?;
    if pid <= 1 || pid == std::process::id() as i32 {
        bail!("Worker MainPID 无效: {pid}");
    }
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc != 0 {
        bail!("{}", std::io::Error::last_os_error());
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    parent.join(format!("{stem}{suffix}"))
}

fn copy_file(source: &Path, destination: &Path) -> Result<()> {
    let data = fs::read(source)?;
    fs::write(destination, data)?;
    Ok(())
}

fn status_quiet(status: &Value) -> Result<bool> {
    match status.get("quiet") {
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Null) => Ok(false),
        Some(Value::Number(number)) => Ok(number.as_f64().unwrap_or(0.0) != 0.0),
        Some(Value::String(text)) => Ok(!text.is_empty()),
        Some(Value::Array(items)) => Ok(!items.is_empty()),
        Some(Value::Object(map)) => Ok(!map.is_empty()),
        None => bail!("响应缺少 quiet"),
    }
}

fn timeout_error(status: &Value) -> anyhow::Error {
    anyhow::anyhow!(
        "等待维护超时，Worker 保持暂停，尚未停止服务或清理资源。请重试 neubox node pause，或重启服务后执行 neubox node resume。当前状态：{}",
        serde_json::to_string(status).unwrap_or_else(|_| "{}".to_string())
    )
}

pub fn pause(port: i64, timeout: i64, config: Option<&Path>) -> Result<()> {
    require_root()?;
    let deadline = if timeout != 0 {
        Some(Instant::now() + Duration::from_secs(timeout.max(0) as u64))
    } else {
        None
    };
    mark_paused()?;
    let mut status = control_worker("pause", port)?;
    println!("正在等待运行中的任务结束及沙盒回收；排队任务保留。");
    while !status_quiet(&status)? {
        let remaining = match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64(),
            None => f64::INFINITY,
        };
        if remaining <= 0.0 {
            return Err(timeout_error(&status));
        }
        let request_timeout = if remaining.is_finite() {
            remaining.min(5.0)
        } else {
            5.0
        };
        let payload = request_worker(port, "/maintenance", "GET", request_timeout)?;
        status = payload
            .get("maintenance")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("响应缺少 maintenance"))?;
        if !status_quiet(&status)? {
            let sleep_seconds = match deadline {
                Some(deadline) => deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .clamp(0.0, 1.0),
                None => 1.0,
            };
            std::thread::sleep(Duration::from_secs_f64(sleep_seconds));
        }
    }
    let raw_dir = env_text("NEU_BOX_BACKUP_DIR", "");
    let backup_dir = if raw_dir.is_empty() {
        let data = user_data_dir("worker");
        data.parent()
            .map(Path::to_path_buf)
            .unwrap_or(data)
            .join("backups")
    } else {
        resolve_expanded(Path::new(&raw_dir))
    };
    let backup = backup_database(&database_path(), &backup_dir, "worker")?;
    println!("数据库备份: {}", backup.display());
    if let Some(config) = config {
        let config_backup = with_suffix(&backup, ".env");
        copy_file(config, &config_backup)?;
        println!("配置备份: {}", config_backup.display());
    }
    let runtime_path = Path::new(RUNTIME_CONFIG_PATH);
    if runtime_path.is_file() {
        let runtime_backup = with_suffix(&backup, ".runtime.env");
        copy_file(runtime_path, &runtime_backup)?;
        println!("运行时配置备份: {}", runtime_backup.display());
    }
    run_checked(&sandbox_executable_path().to_string_lossy(), &["cleanup"])?;
    stop_worker_after_cleanup()?;
    println!("Worker 已停止，设备隔离状态已清理。现在可以安装新版 RPM。");
    Ok(())
}

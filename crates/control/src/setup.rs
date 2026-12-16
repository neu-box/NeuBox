use crate::commands::run_checked;
use crate::config::{database_path, env_int, py_repr};
use crate::docker_config::{activate_docker_config, prepare_docker_config, verify_docker_ready};
use crate::markers::{clear_pause_marker, mark_paused};
use crate::migrations::{check_database_status, migrate_database};
use crate::paths::{DAEMON_CONFIG, RUNTIME_BIN, RUNTIME_CONFIG_PATH};
use crate::pause::{RequestError, SERVICE, control_worker, request_worker, require_root};
use crate::runtime_config::{RuntimeConfig, ensure_runtime_config};
use crate::worker_config::migrate_config;
use anyhow::{Result, bail};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

const API_VERSION: i64 = 2;

fn values_equal(observed: &Value, expected: &Value) -> bool {
    match (observed, expected) {
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => a == b,
        },
        (Value::Bool(a), Value::Number(b)) => b.as_f64() == Some(if *a { 1.0 } else { 0.0 }),
        (Value::Number(a), Value::Bool(b)) => a.as_f64() == Some(if *b { 1.0 } else { 0.0 }),
        _ => observed == expected,
    }
}

fn repr_value(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::String(text)) => py_repr(text),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn initialize_runtime_config(
    port: i64,
    real_runc: Option<&str>,
    runtime_config_path: &Path,
) -> Result<RuntimeConfig> {
    ensure_runtime_config(runtime_config_path, port, real_runc, Path::new(RUNTIME_BIN))
}

pub fn setup(
    timeout: i64,
    config: Option<&Path>,
    real_runc: Option<&str>,
    restart_docker: Option<bool>,
) -> Result<bool> {
    require_root()?;
    if run_checked_status("systemctl", &["is-active", "--quiet", SERVICE])? {
        bail!("Worker 正在运行。请先执行 neubox node pause");
    }
    migrate_config(config)?;
    let port = env_int("NEU_BOX_PORT", 59075)?;
    if !(1..=65535).contains(&port) {
        bail!("NEU_BOX_PORT 必须在 1-65535 之间，实际为 {port}");
    }
    let runtime = initialize_runtime_config(port, real_runc, Path::new(RUNTIME_CONFIG_PATH))?;
    let docker = prepare_docker_config(Path::new(DAEMON_CONFIG))?;
    println!(
        "运行时配置: {}\nWorker 地址: {}\nOCI Hook:    {}\nrunc:        {}\n驱动处理程序: {}（超时 {}s）",
        runtime.path.display(),
        runtime.worker_url,
        runtime.hook,
        runtime.real_runc,
        runtime.driver_handler,
        runtime.driver_timeout
    );
    let migrated = migrate_database(&database_path())?;
    println!("数据库迁移: schema {}", migrated.current);
    let status = check_database_status(&database_path())?;
    println!("数据库检查: schema {}", status.current);

    mark_paused()?;
    run_checked("systemctl", &["daemon-reload"])?;
    run_checked("systemctl", &["enable", "--now", SERVICE])?;
    println!("Worker 正在启动，等待健康检查。");
    let expected = vec![
        ("status", Value::String("ok".to_string())),
        ("role", Value::String("worker".to_string())),
        ("api_version", Value::from(API_VERSION)),
        ("schema_version", Value::from(status.current)),
    ];
    let deadline = Instant::now() + Duration::from_secs(timeout.max(0) as u64);
    loop {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        if remaining <= 0.0 {
            bail!("Worker 健康检查超时，调度保持暂停。请查看 journalctl -u neuboxd.service");
        }
        let request_timeout = remaining.min(5.0);
        match request_worker(port, "/healthz", "GET", request_timeout) {
            Ok(health) => {
                let mut mismatched = Vec::new();
                for (key, value) in &expected {
                    let observed = health.get(key);
                    let matches = observed
                        .map(|observed| values_equal(observed, value))
                        .unwrap_or(false);
                    if !matches {
                        mismatched.push(format!(
                            "{key}={}（期望 {}）",
                            repr_value(observed),
                            repr_value(Some(value))
                        ));
                    }
                }
                if !mismatched.is_empty() {
                    bail!(
                        "Worker 健康检查未通过，调度保持暂停：{}",
                        mismatched.join(", ")
                    );
                }
                break;
            }
            Err(RequestError::Transport(_)) => {
                let sleep_seconds = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .clamp(0.0, 1.0);
                std::thread::sleep(Duration::from_secs_f64(sleep_seconds));
                continue;
            }
            Err(RequestError::Json(err)) => return Err(err),
        }
    }
    if !activate_docker_config(docker.as_ref(), restart_docker)? {
        return Ok(false);
    }
    control_worker("resume", port)?;
    clear_pause_marker()?;
    println!("Worker 已就绪，任务调度已恢复。");
    Ok(true)
}

fn run_checked_status(program: &str, args: &[&str]) -> Result<bool> {
    let status = std::process::Command::new(program).args(args).status()?;
    Ok(status.success())
}

pub fn resume(port: i64) -> Result<()> {
    verify_docker_ready(Path::new(DAEMON_CONFIG))?;
    control_worker("resume", port)?;
    clear_pause_marker()?;
    Ok(())
}

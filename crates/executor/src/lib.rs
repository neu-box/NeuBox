mod docker;
mod env;
mod host;
mod log;
mod sys;
mod target;
mod timeout;

pub use target::normalize_target;

pub trait Sandbox: Send + Sync {
    fn join(&self, name: &str, pid: i32) -> anyhow::Result<()>;
    fn hard_kill(&self, name: &str) -> anyhow::Result<()>;
    fn release_container(&self, mnt: u64) -> anyhow::Result<()>;
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    task: &serde_json::Value,
    sandbox_name: &str,
    device_paths: &[String],
    db: &std::path::Path,
    log: &std::path::Path,
    sandbox: &dyn Sandbox,
    stop: &std::sync::atomic::AtomicU8,
    started: &(dyn Fn() + Sync),
) -> anyhow::Result<serde_json::Value> {
    let timeout = match timeout::effective_timeout(task) {
        Ok(timeout) => timeout,
        Err(message) => {
            return Ok(log::result_dict(-1, "", "", false, Some(&message)));
        }
    };
    let target_type = task
        .get("target")
        .and_then(serde_json::Value::as_object)
        .and_then(|map| map.get("type"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("host")
        .trim()
        .to_ascii_lowercase();
    let value = if target_type == "docker" {
        docker::run_docker(
            task,
            sandbox_name,
            device_paths,
            db,
            log,
            sandbox,
            stop,
            started,
            timeout,
        )
    } else {
        host::run_host(task, sandbox_name, log, sandbox, stop, started, timeout)
    };
    Ok(value)
}

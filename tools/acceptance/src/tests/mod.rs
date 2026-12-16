use crate::runner::{TestFn, TestOutcome, TestSpec};
use crate::support::{Deployment, Prerequisite, minor_of, run_command, run_command_full, which};
use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;
use std::thread;
use std::time::{Duration, Instant};

pub mod basic;
pub mod client;
pub mod client_docker;
pub mod containers;
pub mod host;
pub mod isolation;
pub mod maintenance;
pub mod multi;
pub mod reaper;
pub mod scheduling;
pub mod submit_script;

pub fn test(
    id: &'static str,
    category: &'static str,
    name: &'static str,
    description: &'static str,
    restart: bool,
    func: TestFn,
) -> TestSpec {
    TestSpec {
        id,
        category,
        name,
        description,
        restart,
        func,
    }
}

pub fn plain(
    id: &'static str,
    category: &'static str,
    name: &'static str,
    description: &'static str,
    func: TestFn,
) -> TestSpec {
    test(id, category, name, description, false, func)
}

pub fn registry() -> Vec<TestSpec> {
    let mut specs = Vec::new();
    specs.extend(basic::registry());
    specs.extend(host::registry());
    specs.extend(multi::registry());
    specs.extend(scheduling::registry());
    specs.extend(isolation::registry());
    specs.extend(containers::registry());
    specs.extend(client::registry());
    specs.extend(client_docker::registry());
    specs.extend(submit_script::registry());
    specs.extend(reaper::registry());
    specs.extend(maintenance::registry());
    specs
}

pub fn pass() -> Result<TestOutcome> {
    Ok(TestOutcome::Pass)
}

pub fn skip(reason: impl Into<String>) -> Result<TestOutcome> {
    Ok(TestOutcome::Skip(reason.into()))
}

pub fn require_service_control(deployment: &Deployment) -> Result<()> {
    deployment
        .check_service_control()
        .map_err(|reason| anyhow!(reason))?;
    deployment.ensure_no_foreign_work()?;
    Ok(())
}

pub fn container_prereqs(deployment: &mut Deployment) -> Result<Prerequisite<String>> {
    match deployment.require_container_runtime()? {
        Prerequisite::Skip(reason) => return Ok(Prerequisite::Skip(reason)),
        Prerequisite::Ready(()) => {}
    }
    deployment.require_container_image()
}

pub fn task_status(task: &Value) -> &str {
    task.get("status").and_then(Value::as_str).unwrap_or("")
}

pub fn task_result(task: &Value) -> &Value {
    static NULL: Value = Value::Null;
    task.get("result").unwrap_or(&NULL)
}

pub fn task_returncode(task: &Value) -> Option<i64> {
    task_result(task).get("returncode").and_then(Value::as_i64)
}

pub fn task_error(task: &Value) -> String {
    task_result(task)
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn task_devices_minors(task: &Value) -> Vec<u64> {
    task.get("devices")
        .and_then(Value::as_array)
        .map(|devices| {
            devices
                .iter()
                .filter_map(|device| match device {
                    Value::String(text) => minor_of(text),
                    Value::Number(number) => number.as_u64(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn require_status(task: &Value, expected: &str) -> Result<()> {
    let actual = task_status(task);
    if actual != expected {
        bail!("expected task status {expected:?}, got {actual:?}: {task}");
    }
    Ok(())
}

pub fn timestamp_cmp(left: &Value, right: &Value) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a
            .as_f64()
            .and_then(|a| b.as_f64().and_then(|b| a.partial_cmp(&b))),
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        _ => {
            if left.is_null() || right.is_null() {
                None
            } else {
                Some(left.to_string().cmp(&right.to_string()))
            }
        }
    }
}

pub fn ts_lt(left: &Value, right: &Value) -> bool {
    timestamp_cmp(left, right) == Some(std::cmp::Ordering::Less)
}

pub fn parse_task_id(output: &str) -> Result<String> {
    let pattern = Regex::new(r"\b([0-9a-f]{12})\b").unwrap();
    let matched = pattern
        .find(output)
        .with_context(|| format!("output has no 12-hex task_id:\n{output}"))?;
    Ok(matched.as_str().to_string())
}

pub fn neubox_env(deployment: &Deployment) -> Vec<(String, String)> {
    vec![
        ("NEU_BOX_URL".to_string(), deployment.url.clone()),
        ("NEU_BOX_USER".to_string(), deployment.user.clone()),
    ]
}

pub fn client_binary() -> Option<String> {
    let override_path = std::env::var("NEU_BOX_CLIENT_BIN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !override_path.is_empty() {
        return which(&override_path).map(|path| path.to_string_lossy().into_owned());
    }
    which("/usr/local/bin/neubox")
        .or_else(|| which("neubox"))
        .map(|path| path.to_string_lossy().into_owned())
}

pub fn require_client_binary(_deployment: &mut Deployment) -> Result<String> {
    let Some(binary) = client_binary() else {
        bail!(
            "required prerequisite failed: neubox client binary not found; install it or set NEU_BOX_CLIENT_BIN"
        );
    };
    check_client_capabilities(&binary)?;
    Ok(binary)
}

fn check_client_capabilities(binary: &str) -> Result<()> {
    let help = run_command(&[binary.to_string(), "help".to_string()], None, 10.0);
    let help_text = match help {
        Ok(result) if result.returncode == Some(0) && !result.timed_out => result.combined(),
        Ok(result) => {
            bail!(
                "required prerequisite failed: neubox help failed (exit {:?}); cannot verify client capabilities",
                result.returncode
            );
        }
        Err(error) => {
            bail!("required prerequisite failed: failed to run neubox help: {error}");
        }
    };
    let required = [
        "submit",
        "cancel",
        "docker run",
        "docker status",
        "docker restart",
        "docker start",
    ];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|marker| !help_text.contains(marker))
        .collect();
    if !missing.is_empty() {
        bail!(
            "required prerequisite failed: neubox {binary} lacks required client capabilities: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

pub fn neubox_cli_env(
    deployment: &Deployment,
    binary: &str,
    args: &[String],
    input: Option<&str>,
    timeout: f64,
) -> Result<String> {
    let mut argv = vec![binary.to_string()];
    argv.extend(args.iter().cloned());
    let result = run_command_full(&argv, &neubox_env(deployment), input, timeout, None)?;
    let output = format!("{}\n{}", result.stdout, result.stderr)
        .trim()
        .to_string();
    if result.timed_out || result.returncode != Some(0) {
        bail!(
            "`neubox {}` failed (exit {:?}, timed_out={}):\n{}",
            args.join(" "),
            result.returncode,
            result.timed_out,
            output
        );
    }
    Ok(output)
}

pub fn wait_device_idle(deployment: &Deployment, device: u64, timeout: f64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    while Instant::now() < deadline {
        if deployment.idle_minors()?.contains(&device) {
            return Ok(());
        }
        thread::sleep(Duration::from_secs_f64(deployment.poll));
    }
    bail!(
        "device {device} did not return to the idle pool; dev_status={:?}",
        deployment.status()?.get("dev_status")
    )
}

pub fn require_basic_fields(deployment: &Deployment) -> Result<Value> {
    let health = deployment.client.healthz()?;
    if health.status != 200 {
        bail!(
            "GET /healthz returned HTTP {}: {}",
            health.status,
            health.text
        );
    }
    let payload = health.json()?;
    let api_version = payload.get("api_version").and_then(Value::as_i64);
    if !matches!(api_version, Some(version) if version >= 2) {
        bail!(
            "/healthz api_version={:?}, expected >= 2",
            payload.get("api_version")
        );
    }
    if payload.get("role").and_then(Value::as_str) != Some("worker") {
        bail!("/healthz role={:?}, expected worker", payload.get("role"));
    }
    let status = deployment.status()?;
    for field in [
        "total_devices",
        "idle_devices",
        "active_sandboxes",
        "dev_status",
    ] {
        if status.get(field).is_none() {
            bail!("/status missing {field:?}: {status}");
        }
    }
    Ok(status)
}

#[test]
fn client_capability_check_uses_plain_help() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let client = dir.path().join("neubox");
    fs::write(
        &client,
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = help ] || exit 2
echo 'submit cancel docker run docker status docker restart docker start'
"#,
    )
    .unwrap();
    fs::set_permissions(&client, fs::Permissions::from_mode(0o700)).unwrap();
    check_client_capabilities(client.to_str().unwrap()).unwrap();
}

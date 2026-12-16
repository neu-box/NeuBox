use super::{
    pass, plain, require_basic_fields, task_devices_minors, task_error, task_returncode,
    task_status,
};
use crate::runner::TestSpec;
use crate::support::{Deployment, TaskRequest, process_cgroup, shell_quote, unique_token};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "basic::healthz_reports_api_version",
            "basic",
            "healthz_reports_api_version",
            "health endpoint, role, API version and schema version are current",
            test_healthz_reports_api_version,
        ),
        plain(
            "basic::root_endpoint",
            "basic",
            "root_endpoint",
            "root endpoint reports neuboxd and agrees with healthz version",
            test_root_endpoint,
        ),
        plain(
            "basic::version_agrees_across_manifest_healthz_schema",
            "basic",
            "version_agrees_across_manifest_healthz_schema",
            "manifest, healthz and database schema versions agree",
            test_version_agrees,
        ),
        plain(
            "basic::status_baseline_is_self_consistent",
            "basic",
            "status_baseline_is_self_consistent",
            "resource status baseline is internally consistent",
            test_status_baseline,
        ),
        plain(
            "basic::removed_routes_are_gone",
            "basic",
            "removed_routes_are_gone",
            "legacy routes return 404 while current task route stays live",
            test_removed_routes,
        ),
        plain(
            "basic::removed_terminal_routes_fail_closed",
            "basic",
            "removed_terminal_routes_fail_closed",
            "removed interactive terminal routes return 410 without side effects",
            test_removed_terminal_routes,
        ),
        plain(
            "basic::submit_with_unknown_user_is_rejected",
            "basic",
            "submit_with_unknown_user_is_rejected",
            "submission for a missing Linux user is rejected with a clear error",
            test_unknown_user_rejected,
        ),
        plain(
            "basic::unknown_task_id_returns_404",
            "basic",
            "unknown_task_id_returns_404",
            "querying an unknown task id returns a JSON 404",
            test_unknown_task_id,
        ),
        plain(
            "basic::zero_device_task_runs_and_logs",
            "basic",
            "zero_device_task_runs_and_logs",
            "zero-device command task completes, has no devices and logs marker",
            test_zero_device_task,
        ),
        plain(
            "basic::shell_syntax_error_lands_in_log",
            "basic",
            "shell_syntax_error_lands_in_log",
            "shell syntax error fails the task and appears in its log",
            test_shell_syntax_error,
        ),
        plain(
            "basic::log_streaming_by_offset_and_limit",
            "basic",
            "log_streaming_by_offset_and_limit",
            "incremental log reads with offset/limit reconstruct output",
            test_log_streaming,
        ),
        plain(
            "basic::log_tail_and_raw",
            "basic",
            "log_tail_and_raw",
            "raw and tail log reads match the full log",
            test_log_tail_and_raw,
        ),
        plain(
            "basic::log_offset_beyond_end_is_clamped",
            "basic",
            "log_offset_beyond_end_is_clamped",
            "offset beyond log end returns empty and clamps offset to size",
            test_log_offset_beyond_end,
        ),
        plain(
            "basic::priority_bounds",
            "basic",
            "priority_bounds",
            "priority accepts only 0 or 1 and rejects out-of-range values",
            test_priority_bounds,
        ),
        plain(
            "basic::delete_completed_task_and_log",
            "basic",
            "delete_completed_task_and_log",
            "deleting an owned completed task removes it and its log",
            test_delete_completed_task,
        ),
        plain(
            "basic::delete_queued_task_never_runs",
            "basic",
            "delete_queued_task_never_runs",
            "cancelling an owned queued task leaves cancelled record and never executes",
            test_delete_queued_task,
        ),
        plain(
            "basic::cgroup_cpu_and_memory_limits",
            "basic",
            "cgroup_cpu_and_memory_limits",
            "root observer verifies kernel cgroup cpu.max and memory.max limits",
            test_cgroup_limits,
        ),
    ]
}

fn test_healthz_reports_api_version(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let result = d.client.healthz()?;
    if result.status != 200 {
        bail!(
            "GET /healthz returned HTTP {}: {}",
            result.status,
            result.text
        );
    }
    let payload = result.json()?;
    if payload.get("status").and_then(Value::as_str) != Some("ok") {
        bail!("/healthz status is not ok: {payload}");
    }
    if payload.get("role").and_then(Value::as_str) != Some("worker") {
        bail!("/healthz role is not worker: {payload}");
    }
    let api_version = payload.get("api_version").and_then(Value::as_i64);
    if !matches!(api_version, Some(version) if version >= 2) {
        bail!(
            "/healthz api_version={:?}, expected >= 2",
            payload.get("api_version")
        );
    }
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    if version.trim().is_empty() {
        bail!("/healthz version is empty: {:?}", payload.get("version"));
    }
    let schema_version = payload.get("schema_version").and_then(Value::as_i64);
    if !matches!(schema_version, Some(version) if version >= 1) {
        bail!(
            "/healthz schema_version is not a positive integer: {:?}",
            payload.get("schema_version")
        );
    }
    pass()
}

fn test_root_endpoint(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let result = d.client.root()?;
    if result.status != 200 {
        bail!("GET / returned HTTP {}: {}", result.status, result.text);
    }
    let payload = result.json()?;
    if payload.get("service").and_then(Value::as_str) != Some("neuboxd") {
        bail!("GET / service is not neuboxd: {payload}");
    }
    let version = payload.get("version").and_then(Value::as_str).unwrap_or("");
    if version.trim().is_empty() {
        bail!("GET / version is empty: {payload}");
    }
    let health = d.client.healthz()?.json()?;
    if payload.get("version") != health.get("version") {
        bail!("GET / and /healthz report different versions: {payload} vs {health}");
    }
    pass()
}

fn test_version_agrees(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let manifest = d.manifest()?;
    let health = d.client.healthz()?.json()?;
    for field in [
        "component",
        "version",
        "api_version",
        "schema_version",
        "migrations",
    ] {
        if manifest.get(field).is_none() {
            bail!("manifest.json is missing field {field:?}: {manifest}");
        }
    }
    if manifest.get("component").and_then(Value::as_str) != Some("neubox") {
        bail!(
            "manifest component is not \"neubox\": {}",
            manifest["component"]
        );
    }
    if manifest.get("version") != health.get("version") {
        bail!(
            "manifest version {:?} differs from /healthz version {:?}",
            manifest.get("version"),
            health.get("version")
        );
    }
    if manifest.get("api_version") != health.get("api_version") {
        bail!(
            "manifest api_version={:?}, /healthz api_version={:?}",
            manifest.get("api_version"),
            health.get("api_version")
        );
    }
    let migrations = manifest
        .get("migrations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if migrations.is_empty() {
        bail!("manifest migrations is empty: {migrations:?}");
    }
    let pattern = Regex::new(r"^([0-9]{4})_").unwrap();
    let mut numbers = Vec::new();
    for name in migrations {
        let text = name.as_str().unwrap_or("");
        let Some(captures) = pattern.captures(text) else {
            bail!("migration name is not compliant: {name:?}");
        };
        numbers.push(captures[1].parse::<i64>()?);
    }
    let max = *numbers.iter().max().unwrap();
    if manifest.get("schema_version").and_then(Value::as_i64) != Some(max) {
        bail!(
            "manifest schema_version {:?} does not match max migration number {max}",
            manifest.get("schema_version")
        );
    }
    if manifest.get("schema_version") != health.get("schema_version") {
        bail!(
            "manifest schema_version={:?}, Worker database schema_version={:?}",
            manifest.get("schema_version"),
            health.get("schema_version")
        );
    }
    pass()
}

fn test_status_baseline(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let status = require_basic_fields(d)?;
    let health = d.client.healthz()?.json()?;
    if status.get("status").and_then(Value::as_str) != Some("online") {
        bail!("/status status is not online: {status}");
    }
    if status.get("api_version") != health.get("api_version") {
        bail!(
            "/status api_version={:?} differs from /healthz {:?}",
            status.get("api_version"),
            health.get("api_version")
        );
    }
    let total = status
        .get("total_devices")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let idle = status
        .get("idle_devices")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if total < 0 || idle < 0 || idle > total {
        bail!("idle_devices={idle} not in 0..total_devices={total}");
    }
    let dev_status = status
        .get("dev_status")
        .and_then(Value::as_object)
        .context("/status dev_status is not an object")?;
    if dev_status.len() as i64 != total {
        bail!(
            "total_devices={total} differs from dev_status entries {}",
            dev_status.len()
        );
    }
    let busy = dev_status
        .values()
        .filter(|value| match value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_i64().unwrap_or(1) != 0,
            _ => false,
        })
        .count() as i64;
    if idle != total - busy {
        bail!("idle_devices={idle}, but dev_status has {busy} busy of {total}");
    }
    let active = status.get("active_sandboxes").and_then(Value::as_i64);
    if !matches!(active, Some(value) if value >= 0) {
        bail!(
            "/status active_sandboxes is invalid: {:?}",
            status.get("active_sandboxes")
        );
    }
    let total_cpu = status
        .get("total_cpu")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let idle_cpu = status
        .get("idle_cpu")
        .and_then(Value::as_f64)
        .unwrap_or(-1.0);
    let total_mem = status
        .get("total_mem")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let idle_mem = status
        .get("idle_mem")
        .and_then(Value::as_f64)
        .unwrap_or(-1.0);
    if total_cpu <= 0.0 {
        bail!("/status total_cpu={total_cpu}");
    }
    if !(0.0..=100.0).contains(&idle_cpu) {
        bail!("/status idle_cpu={idle_cpu}");
    }
    if total_mem <= 0.0 {
        bail!("/status total_mem={total_mem}");
    }
    if idle_mem < 0.0 || idle_mem > total_mem {
        bail!("/status idle_mem={idle_mem} total_mem={total_mem}");
    }
    let maintenance = status
        .get("maintenance")
        .and_then(Value::as_object)
        .context("/status maintenance is not an object")?;
    if maintenance.get("paused").and_then(Value::as_bool) != Some(false) {
        bail!(
            "/status maintenance.paused={:?}; acceptance requires normal scheduling",
            maintenance.get("paused")
        );
    }
    pass()
}

fn test_removed_routes(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    for (method, path) in [
        ("GET", "/command/queue"),
        ("POST", "/sandbox/gate"),
        ("POST", "/sandbox/container"),
    ] {
        let payload = if method == "POST" {
            Some(json!({}))
        } else {
            None
        };
        let result = d.client.request(method, path, payload)?;
        if result.status != 404 {
            bail!(
                "{method} {path} returned HTTP {}, expected 404; legacy route was re-registered:\n{}",
                result.status,
                result.text.chars().take(500).collect::<String>()
            );
        }
        if d.client.list_tasks()?.status != 200 {
            bail!("GET /tasks is not live (reverse control for removed routes)");
        }
    }
    pass()
}

fn test_removed_terminal_routes(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let before: HashSet<String> = d
        .sandboxes(None)?
        .iter()
        .filter_map(|item| {
            item.get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    for (method, path, payload) in [
        (
            "POST",
            "/sandbox/acquire",
            json!({"username": "nobody", "pid": 1}),
        ),
        (
            "POST",
            "/sandbox/join",
            json!({"username": "nobody", "pid": 1, "sandbox_name": "sbx_nobody_1.slice"}),
        ),
    ] {
        let result = d.client.request(method, path, Some(payload))?;
        if result.status != 410 {
            bail!(
                "{method} {path} returned HTTP {}, expected 410; interactive terminal creation was reopened:\n{}",
                result.status,
                result.text.chars().take(500).collect::<String>()
            );
        }
        if result.value("code")?.as_str() != Some("interactive_terminal_removed") {
            bail!("{method} {path} response code mismatch: {}", result.text);
        }
        let after: HashSet<String> = d
            .sandboxes(None)?
            .iter()
            .filter_map(|item| {
                item.get("name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        if after != before {
            bail!("removed {path} changed sandbox set: before={before:?} after={after:?}");
        }
    }
    pass()
}

fn test_unknown_user_rejected(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let missing = format!("neu_box_missing_{}", unique_token());
    let payload = json!({
        "user_id": missing,
        "command": "true",
        "device_num": 0,
        "cpu": 0,
        "memory": 0,
        "mem_unit": "GB",
    });
    let result = d.client.create_task(&payload)?;
    if result.status != 400 {
        bail!(
            "unknown user {missing} was not rejected (HTTP {}):\n{}",
            result.status,
            result.text.chars().take(500).collect::<String>()
        );
    }
    let error = result.value("error")?.as_str().unwrap_or("").to_string();
    if !error.contains(&missing) || !error.contains("不存在") {
        bail!("error does not explain missing user: {error:?}");
    }
    pass()
}

fn test_unknown_task_id(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let missing = unique_token();
    let result = d.client.task(&missing)?;
    if result.status != 404 {
        bail!(
            "unknown task {missing} returned HTTP {}, expected 404:\n{}",
            result.status,
            result.text.chars().take(500).collect::<String>()
        );
    }
    let payload = result.json()?;
    if payload
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
    {
        bail!("404 response error is empty: {}", result.text);
    }
    pass()
}

fn test_zero_device_task(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let marker = format!("neu-box-smoke-{}", unique_token());
    let command = format!("printf '%s\\n' {}", shell_quote(&marker));
    let task_id = d.submit(TaskRequest::new(command).device_num(0))?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "completed" {
        bail!(
            "zero-device task {task_id} status={} result={}\nlog:\n{}",
            task_status(&task),
            task.get("result").cloned().unwrap_or(Value::Null),
            d.task_log_text(&task_id)?
                .chars()
                .take(2000)
                .collect::<String>()
        );
    }
    if task.pointer("/result/returncode").and_then(Value::as_i64) != Some(0) {
        bail!("zero-device task returncode mismatch: {task}");
    }
    if !task_devices_minors(&task).is_empty() {
        bail!("zero-device task was allocated devices: {task}");
    }
    if !d.task_log_text(&task_id)?.contains(&marker) {
        bail!("task log missing expected marker {marker}");
    }
    pass()
}

fn test_shell_syntax_error(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let task_id = d.submit(TaskRequest::new("if").device_num(0))?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "failed" {
        bail!(
            "syntax error task status should be failed, got {}: {task}",
            task_status(&task)
        );
    }
    if task_returncode(&task) == Some(0) || task_returncode(&task).is_none() {
        bail!("syntax error task should have nonzero returncode: {task}");
    }
    let text = d.task_log_text(&task_id)?;
    let pattern = Regex::new(r"(?i)syntax error|unexpected end|语法错误").unwrap();
    if !pattern.is_match(&text) {
        bail!(
            "log does not include shell parse error:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }
    pass()
}

fn read_all_chunks(d: &Deployment, task_id: &str) -> Result<(String, Vec<String>, bool)> {
    let window = 4096_u64;
    let offset = std::cell::Cell::new(0_u64);
    let mut previous_total = 0_u64;
    let mut combined = String::new();
    let mut states = Vec::new();
    let mut saw_running_chunk = false;
    let deadline = Instant::now() + Duration::from_secs_f64(d.task_timeout);
    while Instant::now() < deadline {
        let status = task_status(&d.get_task(task_id)?).to_string();
        states.push(status.clone());
        let result = d.client.task_log_offset(task_id, offset.get(), window)?;
        if result.status != 200 {
            bail!("log read failed: {}", result.text);
        }
        let payload = result.json()?;
        for field in ["data", "offset", "total_size"] {
            if payload.get(field).is_none() {
                bail!("log response missing {field:?}: {payload}");
            }
        }
        if payload["offset"].as_u64() != Some(offset.get()) {
            bail!(
                "log offset not contiguous: requested {}, response {}",
                offset.get(),
                payload["offset"]
            );
        }
        let total = payload["total_size"].as_u64().unwrap_or(0);
        if total < previous_total {
            bail!("log total_size regressed: {previous_total} -> {total}");
        }
        previous_total = total;
        let chunk = payload["data"].as_str().unwrap_or("").to_string();
        offset.set(offset.get() + chunk.len() as u64);
        combined.push_str(&chunk);
        if status == "running" && !combined.is_empty() {
            saw_running_chunk = true;
        }
        if matches!(status.as_str(), "completed" | "failed") && offset.get() >= total {
            return Ok((combined, states, saw_running_chunk));
        }
        thread::sleep(Duration::from_secs_f64(d.poll));
    }
    bail!(
        "task {task_id} log not finished within {:.0}s (offset={}, total={previous_total})",
        d.task_timeout,
        offset.get()
    )
}

fn test_log_streaming(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let first = format!("STREAM_FIRST_{}", unique_token());
    let second = format!("STREAM_SECOND_{}", unique_token());
    let third = format!("STREAM_THIRD_{}", unique_token());
    let command = format!(
        "printf '%s\\n' {}; sleep 2; printf '%s\\n' {}; sleep 2; printf '%s\\n' {}",
        shell_quote(&first),
        shell_quote(&second),
        shell_quote(&third)
    );
    let task_id = d.submit(TaskRequest::new(command).device_num(0))?;
    let (combined, states, saw_running) = read_all_chunks(d, &task_id)?;
    if states.last().map(String::as_str) != Some("completed") {
        bail!("log streaming task final state mismatch: {states:?}\n{combined}");
    }
    if !saw_running {
        bail!("no log chunk observed while task was running; logging may not be streaming");
    }
    for marker in [&first, &second, &third] {
        if !combined.contains(marker) {
            bail!("reconstructed log missing {marker}:\n{combined}");
        }
    }
    pass()
}

fn test_log_tail_and_raw(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let marker = format!("TAIL_{}", unique_token());
    let command = format!(
        "printf '%s\\n' {}; printf 'x%.0s' $(seq 1 512)",
        shell_quote(&marker)
    );
    let task_id = d.submit(TaskRequest::new(command).device_num(0))?;
    d.wait_task(&task_id, None)?;
    let full = d.task_log_text(&task_id)?;
    if !full.contains(&marker) {
        bail!("full log missing marker: {full}");
    }
    let raw = d.client.task_log_raw(&task_id)?;
    if raw.status != 200 {
        bail!("raw log read failed: {}", raw.text);
    }
    if raw.text != full {
        bail!("raw log differs from full log");
    }
    let tail = d.client.task_log_tail(&task_id, 128)?;
    if tail.status != 200 {
        bail!("tail log read failed: {}", tail.text);
    }
    let payload = tail.json()?;
    let data = payload["data"].as_str().unwrap_or("");
    let bytes = full.as_bytes();
    if bytes.len() <= 128 {
        bail!(
            "sample log too short for tail assertion: {} bytes",
            bytes.len()
        );
    }
    let expected = String::from_utf8_lossy(&bytes[bytes.len() - 128..]);
    if data != expected {
        bail!("tail=128 did not return last 128 bytes: got {data:?}, expected {expected:?}");
    }
    if payload["total_size"].as_u64() != Some(bytes.len() as u64) {
        bail!("tail response total_size mismatch: {payload}");
    }
    if data.len() > 128 {
        bail!("tail response exceeded 128 bytes: {payload}");
    }
    pass()
}

fn test_log_offset_beyond_end(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let task_id = d.submit(TaskRequest::new("printf 'hello\\n'").device_num(0))?;
    d.wait_task(&task_id, None)?;
    let total = d
        .client
        .task_log(&task_id)?
        .value("total_size")?
        .as_u64()
        .unwrap_or(0);
    if total == 0 {
        bail!("log total_size is zero");
    }
    let result = d.client.task_log_offset(&task_id, total + 4096, 4096)?;
    if result.status != 200 {
        bail!(
            "out-of-range offset failed (HTTP {}): {}",
            result.status,
            result.text
        );
    }
    let payload = result.json()?;
    if payload["data"].as_str() != Some("") {
        bail!(
            "out-of-range offset still returned data: {}",
            payload["data"]
        );
    }
    if payload["offset"].as_u64() != Some(total) {
        bail!(
            "out-of-range offset was not clamped: requested {}, response offset={}, total={}",
            total + 4096,
            payload["offset"],
            payload["total_size"]
        );
    }
    if payload["total_size"].as_u64() != Some(total) {
        bail!("total_size changed: {payload}");
    }
    pass()
}

fn test_priority_bounds(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    for invalid in [-1_i64, 2_i64] {
        let payload = d.task_payload(&TaskRequest::new("true").device_num(0).priority(invalid));
        let result = d.client.create_task(&payload)?;
        if result.status != 400 {
            bail!(
                "priority={invalid} was not rejected (HTTP {}):\n{}",
                result.status,
                result.text.chars().take(500).collect::<String>()
            );
        }
        let error = result.value("error")?.as_str().unwrap_or("").to_string();
        if !error.to_ascii_lowercase().contains("priority") {
            bail!("priority={invalid} error is unclear: {error:?}");
        }
    }
    for valid in [0_i64, 1_i64] {
        let task_id = d.submit(TaskRequest::new("true").device_num(0).priority(valid))?;
        let task = d.wait_task(&task_id, None)?;
        if task_status(&task) != "completed" {
            bail!("priority={valid} task did not complete: {task}");
        }
        if task.get("priority").and_then(Value::as_i64) != Some(valid) {
            bail!(
                "priority={valid} task stored priority={:?}",
                task.get("priority")
            );
        }
    }
    pass()
}

fn test_delete_completed_task(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let task_id = d.submit(TaskRequest::new("printf 'delete-me\\n'").device_num(0))?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "completed" {
        bail!("task did not complete: {task}");
    }
    let ids = vec![task_id.clone()];
    let result = d.delete_owned_tasks(&ids)?;
    if result.status != 200 {
        bail!("delete task failed: {}", result.text);
    }
    if result.value("deleted")?.as_i64() != Some(1) {
        bail!("deleted count mismatch: {}", result.text);
    }
    if d.client.task(&task_id)?.status != 404 {
        bail!("deleted task is still queryable");
    }
    let log = d.client.task_log_raw(&task_id)?;
    if log.status != 200 || !log.text.is_empty() {
        bail!(
            "log after deletion should be empty 200, got {} {:?}",
            log.status,
            log.text
        );
    }
    pass()
}

fn test_delete_queued_task(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let blocker = d.submit(TaskRequest::new("sleep 60").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let marker = format!("SHOULD_NOT_RUN_{}", unique_token());
    let queued = d.submit(
        TaskRequest::new(format!("printf '%s\\n' {}", shell_quote(&marker))).device_ids(&[device]),
    )?;
    let state = task_status(&d.get_task(&queued)?).to_string();
    if state != "queued" {
        bail!("second task on same device should stay queued, got {state}");
    }
    let ids = vec![queued.clone()];
    let result = d.delete_owned_tasks(&ids)?;
    if result.status != 200 || result.value("deleted")?.as_i64() != Some(1) {
        bail!("cancel queued task failed: {}", result.text);
    }
    let cancelled = d.get_task(&queued)?;
    if task_status(&cancelled) != "cancelled" {
        bail!("cancelled queued task status={}", task_status(&cancelled));
    }
    if !task_error(&cancelled).contains("取消") {
        bail!(
            "cancelled task error lacks cancellation reason: {}",
            cancelled
        );
    }
    if d.task_log_text(&queued)?.contains(&marker) {
        bail!("cancelled queued task was executed");
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_cgroup_limits(d: &mut Deployment) -> Result<crate::runner::TestOutcome> {
    if unsafe { libc::geteuid() } != 0 {
        bail!(
            "required prerequisite failed: cgroup_cpu_and_memory_limits requires root test process to read private cgroup files; run with sudo"
        );
    }
    let task_id = d.submit(
        TaskRequest::new("printf 'NEU_CGROUP_RUNNING\\n'; sleep 15")
            .device_num(0)
            .cpu(1)
            .memory(128, "MB"),
    )?;
    let running = d.wait_task_running(&task_id, None)?;
    let mut sandbox_name = running
        .get("sandbox_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sandboxes = d.sandboxes(Some(&d.user))?;
    if sandbox_name.is_empty() {
        let matches: Vec<String> = sandboxes
            .iter()
            .filter_map(|item| item.get("name").and_then(Value::as_str))
            .filter(|name| name.contains(&task_id))
            .map(ToString::to_string)
            .collect();
        if matches.len() != 1 {
            bail!(
                "cannot uniquely locate own sandbox for task={task_id}, matches={matches:?}, task_view={running}"
            );
        }
        sandbox_name = matches[0].clone();
    }
    let pattern = Regex::new(&format!(
        r"^sbx_{}_[0-9a-f]+\.slice$",
        regex::escape(&d.user)
    ))?;
    if !pattern.is_match(&sandbox_name) {
        bail!("own sandbox name is not compliant: {sandbox_name:?}");
    }
    let record = sandboxes
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(sandbox_name.as_str()))
        .with_context(|| {
            format!("/sandbox/list missing own sandbox {sandbox_name:?}: {sandboxes:?}")
        })?;
    let pids: Vec<u32> = record
        .get("pids")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| {
                    value
                        .as_u64()
                        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
                        .map(|pid| pid as u32)
                })
                .collect()
        })
        .unwrap_or_default();
    if pids.is_empty() {
        bail!("own sandbox {sandbox_name:?} has no PIDs: {record}");
    }
    let suffix = format!("/sandbox_{sandbox_name}");
    if !pids.iter().any(|pid| {
        process_cgroup(*pid)
            .trim_end_matches('/')
            .ends_with(&suffix)
    }) {
        bail!("own sandbox PIDs {pids:?} are not in expected cgroup suffix {suffix:?}");
    }
    let cgroup = std::path::Path::new("/sys/fs/cgroup").join(format!("sandbox_{sandbox_name}"));
    let cpu_path = cgroup.join("cpu.max");
    let memory_path = cgroup.join("memory.max");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if cpu_path.is_file() && memory_path.is_file() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !cpu_path.is_file() {
        bail!(
            "own task cgroup is missing kernel cpu.max: {}",
            cpu_path.display()
        );
    }
    if !memory_path.is_file() {
        bail!(
            "own task cgroup is missing kernel memory.max: {}",
            memory_path.display()
        );
    }
    let cpu_max = std::fs::read_to_string(&cpu_path)?.trim().to_string();
    let memory_max = std::fs::read_to_string(&memory_path)?.trim().to_string();
    if cpu_max != "100000 100000" {
        bail!(
            "1-core task kernel cpu.max should be '100000 100000', got {cpu_max:?} in {}",
            cgroup.display()
        );
    }
    if memory_max != "134217728" {
        bail!(
            "128 MB task kernel memory.max should be 134217728, got {memory_max:?} in {}",
            cgroup.display()
        );
    }
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "completed" {
        bail!(
            "resource-limit task did not complete (status {}):\n{}",
            task_status(&task),
            d.task_log_text(&task_id)?
                .chars()
                .take(2000)
                .collect::<String>()
        );
    }
    pass()
}

use super::{
    pass, plain, require_status, task_devices_minors, task_error, task_returncode, task_status,
    timestamp_cmp, ts_lt,
};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, TaskRequest, shell_quote, unique_token};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "host::device_task_allocates_and_releases",
            "host",
            "device_task_allocates_and_releases",
            "single-device task allocates the requested device and releases it on completion",
            test_device_task_allocates_and_releases,
        ),
        plain(
            "host::device_saturated_task_queues_instead_of_failing",
            "host",
            "device_saturated_task_queues_instead_of_failing",
            "task targeting a busy device queues instead of failing",
            test_device_saturated_queues,
        ),
        plain(
            "host::unknown_device_id_is_rejected",
            "host",
            "unknown_device_id_is_rejected",
            "requesting an unknown device id fails validation and acquire stays 410",
            test_unknown_device_id,
        ),
        plain(
            "host::device_num_beyond_total_is_rejected",
            "host",
            "device_num_beyond_total_is_rejected",
            "requesting more devices than the host total is rejected clearly",
            test_device_num_beyond_total,
        ),
        plain(
            "host::same_device_not_handed_to_two_sandboxes",
            "host",
            "same_device_not_handed_to_two_sandboxes",
            "a device cannot be assigned to two concurrent task sandboxes",
            test_same_device_not_handed_twice,
        ),
        plain(
            "host::concurrent_same_device_tasks_do_not_overlap",
            "host",
            "concurrent_same_device_tasks_do_not_overlap",
            "concurrently submitted tasks on one device serialize without overlap",
            test_concurrent_same_device,
        ),
        plain(
            "host::priority_jump_and_fifo",
            "host",
            "priority_jump_and_fifo",
            "mixed priorities follow the configured node policy",
            test_priority_jump_and_fifo,
        ),
        plain(
            "host::cancel_running_task_releases_device",
            "host",
            "cancel_running_task_releases_device",
            "cancelling a running task yields cancelled and returns its device",
            test_cancel_running_task,
        ),
        plain(
            "host::memory_limit_blocks_overcommit",
            "host",
            "memory_limit_blocks_overcommit",
            "256 MiB allocation fails under a 128 MiB task memory limit",
            test_memory_limit_blocks_overcommit,
        ),
    ]
}

fn test_device_task_allocates_and_releases(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let marker = format!("neu-box-device-{}", unique_token());
    let command = format!(
        "printf '%s-start\\n' {}; sleep 4; printf '%s-done\\n' {}",
        shell_quote(&marker),
        shell_quote(&marker)
    );
    let task_id = d.submit(TaskRequest::new(command).device_ids(&[device]))?;
    let running = d.wait_task_running(&task_id, None)?;
    let devices = task_devices_minors(&running);
    if devices != vec![device] {
        bail!(
            "requested device {device}, got {:?} from {running}",
            running.get("devices")
        );
    }
    d.wait_idle_at_most(baseline - 1, 30.0)?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "completed" {
        bail!("device task did not complete: {task}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_device_saturated_queues(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let blocker = d.submit(TaskRequest::new("sleep 8").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let queued = d.submit(TaskRequest::new("sleep 1").device_ids(&[device]))?;
    let task = d.get_task(&queued)?;
    if task_status(&task) != "queued" {
        bail!(
            "new task on saturated device has status {}, expected queued: {task}",
            task_status(&task)
        );
    }
    let entry = d
        .queue_entry(&queued)?
        .ok_or_else(|| anyhow::anyhow!("queued task {queued} missing from /tasks queue"))?;
    let position = entry.get("position").and_then(Value::as_i64).unwrap_or(0);
    if position < 1 {
        bail!("queued task has invalid queue position: {entry}");
    }
    d.wait_task(&blocker, None)?;
    require_status(&d.wait_task(&queued, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_unknown_device_id(d: &mut Deployment) -> Result<TestOutcome> {
    let missing = d.total_devices()? + 999;
    let payload = d.task_payload(&TaskRequest::new("true").device_ids(&[missing as u64]));
    let result = d.client.create_task(&payload)?;
    if result.status != 400 {
        bail!(
            "requesting unknown device {missing} returned HTTP {}, expected 400:\n{}",
            result.status,
            result.text.chars().take(500).collect::<String>()
        );
    }
    let error = result.value("error")?.as_str().unwrap_or("").to_string();
    if !error.contains(&missing.to_string()) {
        bail!("error does not identify device {missing}: {error:?}");
    }
    let removed = d.client.post(
        "/sandbox/acquire",
        Some(json!({"username": d.user, "pid": std::process::id()})),
    )?;
    if removed.status != 410
        || removed.value("code")?.as_str() != Some("interactive_terminal_removed")
    {
        bail!(
            "removed acquire endpoint returned HTTP {}: {}",
            removed.status,
            removed.text
        );
    }
    pass()
}

fn test_device_num_beyond_total(d: &mut Deployment) -> Result<TestOutcome> {
    let total = d.total_devices()?;
    let wanted = total + 1;
    let payload = d.task_payload(&TaskRequest::new("true").device_num(wanted));
    let result = d.client.create_task(&payload)?;
    if result.status != 400 {
        bail!(
            "requesting {wanted} devices (total {total}) returned HTTP {}, expected 400:\n{}",
            result.status,
            result.text.chars().take(500).collect::<String>()
        );
    }
    let error = result.value("error")?.as_str().unwrap_or("").to_string();
    if !error.contains("设备不足") {
        bail!("error does not explain insufficient devices: {error:?}");
    }
    pass()
}

fn test_same_device_not_handed_twice(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let first = d.submit(TaskRequest::new("sleep 300").device_ids(&[device]))?;
    let first_state = d.wait_task_running(&first, None)?;
    if task_devices_minors(&first_state) != vec![device] {
        bail!("first task did not get device {device}: {first_state}");
    }
    let second = d.submit(TaskRequest::new("sleep 300").device_ids(&[device]))?;
    let deadline = Instant::now() + Duration::from_secs_f64(d.task_timeout);
    let mut saw_running = None;
    while Instant::now() < deadline {
        let state = d.get_task(&second)?;
        match task_status(&state) {
            "running" => {
                saw_running = Some(state);
                break;
            }
            "completed" | "failed" | "cancelled" => {
                bail!("waiting task {second} ended prematurely: {state}");
            }
            _ => {}
        }
        thread::sleep(Duration::from_secs_f64(d.poll));
    }
    let _ = d.cancel_owned_entry(&first);
    if !d.created_tasks.contains(&first) {
        d.created_tasks.push(first.clone());
    }
    if !d.created_tasks.contains(&second) {
        d.created_tasks.push(second.clone());
    }
    let _ = d.wait_task(&first, None);
    let _ = d.wait_task_running(&second, None);
    let _ = d.cancel_owned_entry(&second);
    let _ = d.wait_task(&second, None);
    let _ = d.cancel_owned_entry(&first);
    let _ = d.cancel_owned_entry(&second);
    if let Some(state) = saw_running {
        bail!(
            "device {device} was allocated simultaneously to tasks {first} and {second}: {state}"
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_concurrent_same_device(d: &mut Deployment) -> Result<TestOutcome> {
    d.ensure_live_task_user()?;
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let payload = d.task_payload(&TaskRequest::new("sleep 2").device_ids(&[device]));
    let client = d.client.clone();
    let results: Vec<Result<String>> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..4 {
            let client = client.clone();
            let payload = payload.clone();
            handles.push(scope.spawn(move || -> Result<String> {
                let result = client.create_task(&payload)?;
                if result.status != 202 {
                    bail!(
                        "concurrent submit returned HTTP {}: {}",
                        result.status,
                        result.text
                    );
                }
                Ok(result.value("task_id")?.as_str().unwrap_or("").to_string())
            }));
        }
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("submit thread panicked")))
            })
            .collect()
    });
    let mut task_ids = Vec::new();
    for result in results {
        let task_id = result?;
        if !d.created_tasks.contains(&task_id) {
            d.created_tasks.push(task_id.clone());
        }
        task_ids.push(task_id);
    }
    let mut tasks = Vec::new();
    for task_id in &task_ids {
        let task = d.wait_task(task_id, None)?;
        if task_status(&task) != "completed" {
            bail!(
                "concurrent task did not complete: {task}\n{}",
                d.task_log_text(task_id)?
                    .chars()
                    .take(1000)
                    .collect::<String>()
            );
        }
        let started = task.get("started_at").cloned().unwrap_or(Value::Null);
        let finished = task.get("finished_at").cloned().unwrap_or(Value::Null);
        if started.is_null() || finished.is_null() {
            bail!("concurrent task lacks timestamps: {task}");
        }
        tasks.push(task);
    }
    tasks.sort_by(|left, right| {
        timestamp_cmp(
            left.get("started_at").unwrap_or(&Value::Null),
            right.get("started_at").unwrap_or(&Value::Null),
        )
        .unwrap_or(std::cmp::Ordering::Equal)
    });
    for pair in tasks.windows(2) {
        let earlier = &pair[0];
        let later = &pair[1];
        if ts_lt(
            later.get("started_at").unwrap_or(&Value::Null),
            earlier.get("finished_at").unwrap_or(&Value::Null),
        ) {
            bail!(
                "device time windows overlap: earlier={:?} later={:?}",
                (earlier.get("started_at"), earlier.get("finished_at")),
                (later.get("started_at"), later.get("finished_at"))
            );
        }
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_priority_jump_and_fifo(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let blocker = d.submit(TaskRequest::new("sleep 8").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let normal = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[device])
            .priority(0),
    )?;
    let high_first = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[device])
            .priority(1),
    )?;
    let high_second = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[device])
            .priority(1),
    )?;
    let mut entries = HashMap::new();
    for task_id in [&normal, &high_first, &high_second] {
        let entry = d
            .queue_entry(task_id)?
            .ok_or_else(|| anyhow::anyhow!("task {task_id} missing from /tasks queue"))?;
        entries.insert(task_id.clone(), entry);
    }
    if entries[&high_first]["priority"].as_i64() != Some(1)
        || entries[&high_second]["priority"].as_i64() != Some(1)
        || entries[&normal]["priority"].as_i64() != Some(0)
    {
        bail!("queue entries reported wrong priorities: {entries:?}");
    }
    let p_high_first = entries[&high_first]["position"].as_i64().unwrap_or(0);
    let p_high_second = entries[&high_second]["position"].as_i64().unwrap_or(0);
    let p_normal = entries[&normal]["position"].as_i64().unwrap_or(0);
    let fifo = matches!(
        d.status()?["scheduler"]["policy"].as_str(),
        Some("fifo" | "preemptive")
    );
    let ordered = if fifo {
        p_normal < p_high_first && p_high_first < p_high_second
    } else {
        p_high_first < p_high_second && p_high_second < p_normal
    };
    if !ordered {
        bail!(
            "priority ordering wrong: high1={p_high_first}, high2={p_high_second}, normal={p_normal}"
        );
    }
    let mut started = HashMap::new();
    for task_id in [&blocker, &high_first, &high_second, &normal] {
        let task = d.wait_task(task_id, None)?;
        if task_status(&task) != "completed" {
            bail!(
                "priority task {task_id} status={}: {task}",
                task_status(&task)
            );
        }
        started.insert(
            task_id.clone(),
            task.get("started_at").cloned().unwrap_or(Value::Null),
        );
    }
    let ordered = if fifo {
        ts_lt(&started[&normal], &started[&high_first])
    } else {
        ts_lt(&started[&high_second], &started[&normal])
    };
    if !ordered || !ts_lt(&started[&high_first], &started[&high_second]) {
        bail!("actual start order wrong: {started:?}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_cancel_running_task(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let task_id = d.submit(TaskRequest::new("sleep 300").device_ids(&[device]))?;
    d.wait_task_running(&task_id, None)?;
    let ids = vec![task_id.clone()];
    let result = d.delete_owned_tasks(&ids)?;
    if result.status != 200 || result.value("deleted")?.as_i64() != Some(1) {
        bail!("cancel running task failed: {}", result.text);
    }
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "cancelled" {
        bail!(
            "cancelled task status={}, expected cancelled: {task}",
            task_status(&task)
        );
    }
    if !task_error(&task).contains("手动取消") {
        bail!("cancel reason unclear: {task}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    if !d.idle_minors()?.contains(&device) {
        bail!("device {device} did not return to idle pool after cancel");
    }
    pass()
}

fn test_memory_limit_blocks_overcommit(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = *d.require_idle(1)?.first().unwrap();
    let task_id = d.submit(
        TaskRequest::new("dd if=/dev/zero of=/dev/null bs=256M count=1")
            .device_ids(&[device])
            .memory(128, "MB"),
    )?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "failed" {
        bail!(
            "256 MiB allocation succeeded under 128 MiB limit (status {}): {task}",
            task_status(&task)
        );
    }
    if task_returncode(&task) == Some(0) || task_returncode(&task).is_none() {
        bail!("memory-limit task should exit nonzero: {task}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

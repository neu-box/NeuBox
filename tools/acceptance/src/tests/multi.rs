use super::{pass, plain, require_status, task_devices_minors, task_error, task_status, ts_lt};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, TaskRequest};
use anyhow::{Result, bail};
use serde_json::Value;
use std::thread;
use std::time::Duration;

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "multi::two_devices_run_concurrently",
            "multi",
            "two_devices_run_concurrently",
            "two tasks on different devices really overlap in time",
            test_two_devices_run_concurrently,
        ),
        plain(
            "multi::single_task_takes_two_devices",
            "multi",
            "single_task_takes_two_devices",
            "one task can hold two explicitly requested devices and release both",
            test_single_task_takes_two_devices,
        ),
        plain(
            "multi::auto_allocation_reports_device_num",
            "multi",
            "auto_allocation_reports_device_num",
            "automatic device allocation by device_num assigns unique devices",
            test_auto_allocation_reports_device_num,
        ),
        plain(
            "multi::multi_device_request_is_not_partially_allocated",
            "multi",
            "multi_device_request_is_not_partially_allocated",
            "multi-device request waits atomically without reserving partial devices",
            test_multi_device_request_not_partial,
        ),
        plain(
            "multi::high_priority_head_reserves_needed_free_device",
            "multi",
            "high_priority_head_reserves_needed_free_device",
            "ordinary tail cannot take a free device reserved by a queued high-priority head",
            test_high_priority_head_reserves,
        ),
        plain(
            "multi::multi_device_cancel_releases_all_devices",
            "multi",
            "multi_device_cancel_releases_all_devices",
            "cancelling a multi-device task returns every assigned device",
            test_multi_device_cancel_releases_all,
        ),
        plain(
            "multi::device_ids_override_device_num",
            "multi",
            "device_ids_override_device_num",
            "explicit device_ids overrides device_num and clears stored device_num",
            test_device_ids_override_device_num,
        ),
        plain(
            "multi::duplicate_device_ids_are_deduplicated",
            "multi",
            "duplicate_device_ids_are_deduplicated",
            "duplicate device ids in one request are treated as a single device",
            test_duplicate_device_ids,
        ),
        plain(
            "multi::externally_busy_device_is_not_allocated",
            "multi",
            "externally_busy_device_is_not_allocated",
            "device reported busy by external telemetry queues rather than being assigned",
            test_externally_busy_device,
        ),
    ]
}

fn test_two_devices_run_concurrently(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let first_task = d.submit(TaskRequest::new("sleep 8").device_ids(&[first]))?;
    let second_task = d.submit(TaskRequest::new("sleep 8").device_ids(&[second]))?;
    let first_running = d.wait_task_running(&first_task, None)?;
    let second_running = d.wait_task_running(&second_task, None)?;
    if task_devices_minors(&first_running) != vec![first] {
        bail!("first running task got wrong devices: {first_running}");
    }
    if task_devices_minors(&second_running) != vec![second] {
        bail!("second running task got wrong devices: {second_running}");
    }
    d.wait_idle_at_most(baseline - 2, 30.0)?;
    let first_done = d.wait_task(&first_task, None)?;
    let second_done = d.wait_task(&second_task, None)?;
    require_status(&first_done, "completed")?;
    require_status(&second_done, "completed")?;
    if !ts_lt(
        second_done.get("started_at").unwrap_or(&Value::Null),
        first_done.get("finished_at").unwrap_or(&Value::Null),
    ) {
        bail!(
            "second task started only after first finished: second.started_at={:?}, first.finished_at={:?}",
            second_done.get("started_at"),
            first_done.get("finished_at")
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_single_task_takes_two_devices(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let task_id = d.submit(TaskRequest::new("sleep 4").device_ids(&[first, second]))?;
    let running = d.wait_task_running(&task_id, None)?;
    let devices = task_devices_minors(&running);
    if devices != vec![first, second] {
        bail!("multi-device task should hold {first}/{second}, got {devices:?}");
    }
    if running.get("device_num").and_then(Value::as_i64) != Some(0) {
        bail!(
            "explicit device_ids should leave device_num=0, got {:?}",
            running.get("device_num")
        );
    }
    d.wait_idle_at_most(baseline - 2, 30.0)?;
    require_status(&d.wait_task(&task_id, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_auto_allocation_reports_device_num(d: &mut Deployment) -> Result<TestOutcome> {
    d.wait_idle_at_least(2, 60.0)?;
    let baseline = d.idle_devices()?;
    let task_id = d.submit(TaskRequest::new("sleep 2").device_num(2))?;
    let running = d.wait_task_running(&task_id, None)?;
    let devices = task_devices_minors(&running);
    if devices.len() != 2 {
        bail!("device_num=2 should allocate two devices, got {devices:?}");
    }
    let unique: std::collections::HashSet<u64> = devices.iter().copied().collect();
    if unique.len() != devices.len() {
        bail!("automatic allocation returned duplicate devices: {devices:?}");
    }
    if running.get("device_num").and_then(Value::as_i64) != Some(2) {
        bail!(
            "auto allocation device_num should be 2, got {:?}",
            running.get("device_num")
        );
    }
    require_status(&d.wait_task(&task_id, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_multi_device_request_not_partial(d: &mut Deployment) -> Result<TestOutcome> {
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let baseline = d.idle_devices()?;
    let blocker = d.submit(TaskRequest::new("sleep 20").device_ids(&[first]))?;
    d.wait_task_running(&blocker, None)?;
    d.wait_idle_at_most(baseline - 1, 30.0)?;
    let task_id = d.submit(TaskRequest::new("sleep 2").device_ids(&[first, second]))?;
    for _ in 0..4 {
        let entry = d.queue_entry(&task_id)?;
        match entry {
            Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
            Some(ref entry) => {
                bail!(
                    "multi-device task {task_id} blocked on {first} is in status {:?}: {entry}",
                    entry.get("status")
                );
            }
            None => bail!("multi-device task {task_id} missing from queue while blocked"),
        }
        if !d.idle_minors()?.contains(&second) {
            bail!(
                "waiting multi-device request locked free device {second}: idle={:?}",
                d.idle_minors()?
            );
        }
        thread::sleep(Duration::from_secs_f64(d.poll));
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    let task = d.wait_task(&task_id, None)?;
    require_status(&task, "completed")?;
    let mut devices = task_devices_minors(&task);
    let mut expected = vec![first, second];
    devices.sort_unstable();
    expected.sort_unstable();
    if devices != expected {
        bail!(
            "completed multi-device task got {:?}, expected {expected:?}",
            task.get("devices")
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_high_priority_head_reserves(d: &mut Deployment) -> Result<TestOutcome> {
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let baseline = d.idle_devices()?;
    let blocker = d.submit(TaskRequest::new("sleep 20").device_ids(&[first]))?;
    d.wait_task_running(&blocker, None)?;
    let head = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[first, second])
            .priority(1),
    )?;
    let tail = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[second])
            .priority(0),
    )?;
    thread::sleep(Duration::from_secs_f64(d.poll * 2.0));
    let tail_entry = d.queue_entry(&tail)?;
    match tail_entry {
        Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
        other => bail!("tail task should be queued: {other:?}"),
    }
    let entry = d.queue_entry(&head)?;
    match entry {
        Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
        other => bail!("high-priority head {head} should still be queued: {other:?}"),
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    let head_task = d.wait_task(&head, None)?;
    require_status(&head_task, "completed")?;
    let mut devices = task_devices_minors(&head_task);
    let mut expected = vec![first, second];
    devices.sort_unstable();
    expected.sort_unstable();
    if devices != expected {
        bail!("head task got {:?}, expected {expected:?}", head_task);
    }
    require_status(&d.wait_task(&tail, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_multi_device_cancel_releases_all(d: &mut Deployment) -> Result<TestOutcome> {
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let baseline = d.idle_devices()?;
    let task_id = d.submit(TaskRequest::new("sleep 300").device_ids(&[first, second]))?;
    let running = d.wait_task_running(&task_id, None)?;
    let mut devices = task_devices_minors(&running);
    let mut expected = vec![first, second];
    devices.sort_unstable();
    expected.sort_unstable();
    if devices != expected {
        bail!("running multi-device task got wrong devices: {running}");
    }
    d.wait_idle_at_most(baseline - 2, 30.0)?;
    let ids = vec![task_id.clone()];
    let result = d.delete_owned_tasks(&ids)?;
    if result.status != 200 {
        bail!("cancel multi-device task failed: {}", result.text);
    }
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "cancelled" {
        bail!(
            "cancelled multi-device task status={}, expected cancelled: {task}",
            task_status(&task)
        );
    }
    if !task_error(&task).contains("手动取消") {
        bail!("cancel reason unclear: {task}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    let idle = d.idle_minors()?;
    if !idle.contains(&first) || !idle.contains(&second) {
        bail!("devices {first}/{second} not returned after multi-device cancel: idle={idle:?}");
    }
    pass()
}

fn test_device_ids_override_device_num(d: &mut Deployment) -> Result<TestOutcome> {
    let device = d.require_idle(1)?[0];
    let task_id = d.submit(TaskRequest::new("true").device_ids(&[device]).device_num(3))?;
    let task = d.wait_task(&task_id, None)?;
    require_status(&task, "completed")?;
    if task_devices_minors(&task) != vec![device] {
        bail!(
            "task with device_ids=[{device}] and device_num=3 got devices {:?}",
            task.get("devices")
        );
    }
    if task.get("device_num").and_then(Value::as_i64) != Some(0) {
        bail!(
            "device_num should be 0 when device_ids is set, got {:?}",
            task.get("device_num")
        );
    }
    pass()
}

fn test_duplicate_device_ids(d: &mut Deployment) -> Result<TestOutcome> {
    let device = d.require_idle(1)?[0];
    let task_id = d.submit(TaskRequest::new("true").device_ids(&[device, device]))?;
    let task = d.wait_task(&task_id, None)?;
    require_status(&task, "completed")?;
    if task_devices_minors(&task) != vec![device] {
        bail!(
            "device_ids=[{device},{device}] allocated {:?}, expected one device",
            task.get("devices")
        );
    }
    pass()
}

fn test_externally_busy_device(d: &mut Deployment) -> Result<TestOutcome> {
    let busy = d.externally_busy_minors()?;
    if busy.is_empty() {
        bail!(
            "precondition unmet: no device is currently reported busy by an external workload; share-runtime scenario is not present"
        );
    }
    let minor = busy[0];
    let task_id = d.submit(TaskRequest::new("true").device_ids(&[minor]))?;
    for _ in 0..4 {
        let entry = d
            .queue_entry(&task_id)?
            .ok_or_else(|| anyhow::anyhow!("task {task_id} missing from queue"))?;
        if entry.get("status").and_then(Value::as_str) != Some("queued") {
            bail!(
                "device {minor} is externally busy {busy:?}, but task {task_id} status is {:?}",
                entry.get("status")
            );
        }
        let devices = entry
            .get("devices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !devices.is_empty() {
            bail!("queued task already holds devices: {entry}");
        }
        thread::sleep(Duration::from_secs_f64(d.poll));
    }
    let ids = vec![task_id.clone()];
    let deleted = d.delete_owned_tasks(&ids)?;
    if deleted.status != 200 {
        bail!(
            "cancel queued external-device task failed: {}",
            deleted.text
        );
    }
    let cancelled = d.get_task(&task_id)?;
    if task_status(&cancelled) != "cancelled" {
        bail!(
            "cancelled queued task status={}, expected cancelled",
            task_status(&cancelled)
        );
    }
    pass()
}

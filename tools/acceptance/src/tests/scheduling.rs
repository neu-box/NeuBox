use super::{pass, plain, require_status, task_devices_minors, task_status};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, TaskRequest};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "scheduling::priority_does_not_leave_a_free_device_idle",
            "scheduling",
            "priority_does_not_leave_a_free_device_idle",
            "single-card head permits disjoint work only under window",
            test_priority_does_not_leave_free_device_idle,
        ),
        plain(
            "scheduling::card_less_tasks_are_not_blocked_by_a_queued_card_task",
            "scheduling",
            "card_less_tasks_are_not_blocked_by_a_queued_card_task",
            "zero-device tasks run while a queued card task waits for a busy device",
            test_card_less_tasks_not_blocked,
        ),
        plain(
            "scheduling::priority_multi_card_request_is_not_half_allocated",
            "scheduling",
            "priority_multi_card_request_is_not_half_allocated",
            "high-priority two-device request stays atomic and reserves target devices",
            test_priority_multi_card_not_half_allocated,
        ),
        plain(
            "scheduling::queue_positions_stay_contiguous_after_cancel",
            "scheduling",
            "queue_positions_stay_contiguous_after_cancel",
            "cancel keeps queue positions contiguous and relative order stable",
            test_queue_positions_contiguous,
        ),
        plain(
            "scheduling::many_equal_priority_tasks_keep_submission_order",
            "scheduling",
            "many_equal_priority_tasks_keep_submission_order",
            "eight equal-priority tasks start in strict submission order",
            test_many_equal_priority_fifo,
        ),
    ]
}

fn test_priority_does_not_leave_free_device_idle(d: &mut Deployment) -> Result<TestOutcome> {
    let idle = d.require_idle(2)?;
    let (first, second) = (idle[0], idle[1]);
    let baseline = d.idle_devices()?;
    let blocker = d.submit(TaskRequest::new("sleep 20").device_ids(&[first]))?;
    d.wait_task_running(&blocker, None)?;
    let high = d.submit(TaskRequest::new("sleep 1").device_ids(&[first]).priority(1))?;
    let low = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[second])
            .priority(0),
    )?;
    if matches!(
        d.status()?["scheduler"]["policy"].as_str(),
        Some("fifo" | "preemptive")
    ) {
        std::thread::sleep(std::time::Duration::from_secs_f64(d.poll * 2.0));
        require_status(&d.get_task(&low)?, "queued")?;
        d.delete_owned_tasks(std::slice::from_ref(&blocker))?;
        d.wait_task(&blocker, None)?;
        require_status(&d.wait_task(&high, None)?, "completed")?;
        require_status(&d.wait_task(&low, None)?, "completed")?;
        d.wait_idle_at_least(baseline, 60.0)?;
        return pass();
    }
    let low_task = d.wait_task(&low, None)?;
    if task_status(&low_task) != "completed" {
        bail!("low-priority task on free device {second} did not complete: {low_task}");
    }
    if task_devices_minors(&low_task) != vec![second] {
        bail!("low task got wrong devices: {low_task}");
    }
    let entry = d.queue_entry(&high)?;
    match entry {
        Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
        other => bail!("high-priority task {high} should still be queued: {other:?}"),
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    require_status(&d.wait_task(&high, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_card_less_tasks_not_blocked(d: &mut Deployment) -> Result<TestOutcome> {
    let first = d.require_idle(1)?[0];
    let baseline = d.idle_devices()?;
    let blocker = d.submit(TaskRequest::new("sleep 10").device_ids(&[first]))?;
    d.wait_task_running(&blocker, None)?;
    let blocked = d.submit(TaskRequest::new("sleep 1").device_ids(&[first]))?;
    let card_less: Vec<String> = (0..3)
        .map(|index| {
            d.submit(TaskRequest::new(format!("printf 'bucket0-{index}\\n'")).device_num(0))
        })
        .collect::<Result<Vec<_>>>()?;
    let entry = d.queue_entry(&blocked)?;
    match entry {
        Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
        other => bail!("blocked card task should be queued: {other:?}"),
    }
    for task_id in &card_less {
        let task = d.wait_task(task_id, Some(60.0))?;
        if task_status(&task) != "completed" {
            bail!("zero-device task {task_id} did not complete: {task}");
        }
        if !task_devices_minors(&task).is_empty() {
            bail!("zero-device task got devices: {task}");
        }
    }
    let entry = d.queue_entry(&blocked)?;
    match entry {
        Some(ref entry) if entry.get("status").and_then(Value::as_str) == Some("queued") => {}
        other => bail!("blocked card task should still be queued: {other:?}"),
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    require_status(&d.wait_task(&blocked, None)?, "completed")?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_priority_multi_card_not_half_allocated(d: &mut Deployment) -> Result<TestOutcome> {
    let idle = d.require_idle(2)?;
    let (free, busy) = (idle[0], idle[1]);
    let baseline = d.idle_devices()?;
    let blocker = d.submit(TaskRequest::new("sleep 120").device_ids(&[busy]))?;
    d.wait_task_running(&blocker, None)?;
    d.wait_idle_at_most(baseline - 1, 30.0)?;
    let high = d.submit(
        TaskRequest::new("sleep 1")
            .device_ids(&[free, busy])
            .device_num(2)
            .priority(1),
    )?;
    let preemptive = d.status()?["scheduler"]["policy"] == "preemptive";
    let command = if preemptive { "sleep 10" } else { "sleep 1" };
    let low = d.submit(TaskRequest::new(command).device_ids(&[free]).priority(0))?;
    let entry = d
        .queue_entry(&high)?
        .ok_or_else(|| anyhow::anyhow!("high task not in queue"))?;
    if entry.get("status").and_then(Value::as_str) != Some("queued") {
        bail!("high task should be queued: {entry}");
    }
    if !entry
        .get("devices")
        .and_then(Value::as_array)
        .map(|v| v.is_empty())
        .unwrap_or(false)
    {
        bail!("queued atomic request pre-allocated devices: {entry}");
    }
    if preemptive {
        let borrower = d.wait_task_running(&low, Some(15.0))?;
        if borrower["preemptible"] != true {
            bail!("backfill is not marked preemptible: {borrower}");
        }
    } else {
        require_status(&d.get_task(&low)?, "queued")?;
    }
    let entry = d
        .queue_entry(&high)?
        .ok_or_else(|| anyhow::anyhow!("high task disappeared from queue"))?;
    if entry.get("status").and_then(Value::as_str) != Some("queued") {
        bail!("high task {high} should still be queued while device {busy} is held: {entry}");
    }
    if !entry
        .get("devices")
        .and_then(Value::as_array)
        .map(|v| v.is_empty())
        .unwrap_or(false)
    {
        bail!("high task acquired partial devices: {entry}");
    }
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    let high_task = d.wait_task(&high, None)?;
    require_status(&high_task, "completed")?;
    let mut actual = task_devices_minors(&high_task);
    let mut expected = vec![free, busy];
    actual.sort_unstable();
    expected.sort_unstable();
    if actual != expected {
        bail!("atomic request got {actual:?}, expected {expected:?}");
    }
    if preemptive {
        let replay = d.wait_task_running(&low, Some(15.0))?;
        if replay["preempt_count"] != 1 || replay["preemptible"] != false {
            bail!("expected one normal replay after preemption: {replay}");
        }
    }
    let low_task = d.wait_task(&low, None)?;
    require_status(&low_task, "completed")?;
    if task_devices_minors(&low_task) != vec![free] {
        bail!("low task got wrong devices: {low_task}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_queue_positions_contiguous(d: &mut Deployment) -> Result<TestOutcome> {
    let device = d.require_idle(1)?[0];
    let blocker = d.submit(TaskRequest::new("sleep 120").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let first = d.submit(TaskRequest::new("printf 'first\\n'").device_ids(&[device]))?;
    let second = d.submit(TaskRequest::new("printf 'second\\n'").device_ids(&[device]))?;

    fn waiting_entries(d: &Deployment) -> Result<Vec<Value>> {
        let entries: Vec<Value> = d
            .queue(None, None)?
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry.get("status").and_then(Value::as_str),
                    Some("queued") | Some("allocating")
                )
            })
            .collect();
        let positions: Vec<i64> = entries
            .iter()
            .map(|entry| entry.get("position").and_then(Value::as_i64).unwrap_or(-1))
            .collect();
        let expected: Vec<i64> = (1..=entries.len() as i64).collect();
        if positions != expected {
            bail!("queue positions not contiguous: {entries:?}");
        }
        let fifo = matches!(
            d.status()?["scheduler"]["policy"].as_str(),
            Some("fifo" | "preemptive")
        );
        let mut ranks: HashMap<i64, i64> = HashMap::new();
        for entry in &entries {
            let priority = entry.get("priority").and_then(Value::as_i64).unwrap_or(0);
            let rank = ranks.entry(if fifo { 0 } else { priority }).or_insert(0);
            *rank += 1;
            let queue_position = entry.get("queue_position");
            if queue_position.and_then(Value::as_object).map(|value| {
                value.get("priority").and_then(Value::as_i64) == Some(priority)
                    && value.get("rank").and_then(Value::as_i64) == Some(*rank)
            }) != Some(true)
            {
                bail!("queue_position mismatch for {entry}");
            }
        }
        Ok(entries)
    }

    let before = waiting_entries(d)?;
    let before_ids: Vec<String> = before
        .iter()
        .filter_map(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    if !before_ids.contains(&first) || !before_ids.contains(&second) {
        bail!("waiting queue missing first/second: {before:?}");
    }
    let pos_first = before_ids.iter().position(|id| id == &first).unwrap();
    let pos_second = before_ids.iter().position(|id| id == &second).unwrap();
    if pos_first >= pos_second {
        bail!("first task should precede second in queue: {before_ids:?}");
    }
    let ids = vec![first.clone()];
    let cancelled = d.delete_owned_tasks(&ids)?;
    if cancelled.status != 200 {
        bail!("cancel queued first task failed: {}", cancelled.text);
    }
    let after = waiting_entries(d)?;
    let after_ids: Vec<String> = after
        .iter()
        .filter_map(|entry| {
            entry
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    if after_ids.contains(&first) || !after_ids.contains(&second) {
        bail!("queue order after cancel wrong: before={before_ids:?} after={after_ids:?}");
    }
    let common: HashSet<&String> = before_ids
        .iter()
        .collect::<HashSet<_>>()
        .intersection(&after_ids.iter().collect::<HashSet<_>>())
        .copied()
        .collect();
    let before_common: Vec<&String> = before_ids.iter().filter(|id| common.contains(id)).collect();
    let after_common: Vec<&String> = after_ids.iter().filter(|id| common.contains(id)).collect();
    if before_common != after_common {
        bail!("relative order changed after cancel: before={before_ids:?} after={after_ids:?}");
    }
    d.wait_task(&first, None)?;
    let second_ids = vec![second.clone()];
    d.delete_owned_tasks(&second_ids)?;
    d.wait_task(&second, None)?;
    let blocker_ids = vec![blocker.clone()];
    d.delete_owned_tasks(&blocker_ids)?;
    d.wait_task(&blocker, None)?;
    pass()
}

fn test_many_equal_priority_fifo(d: &mut Deployment) -> Result<TestOutcome> {
    let baseline = d.idle_devices()?;
    let device = d.require_idle(1)?[0];
    let mut tasks = Vec::new();
    for _ in 0..8 {
        tasks.push(d.submit(TaskRequest::new("sleep 0.3").device_ids(&[device]))?);
    }
    let mut started = Vec::new();
    for task_id in &tasks {
        let task = d.wait_task(task_id, Some(120.0))?;
        if task_status(&task) != "completed" {
            bail!("equal-priority task {task_id} failed: {task}");
        }
        started.push(task.get("started_at").cloned().unwrap_or(Value::Null));
    }
    for pair in started.windows(2) {
        if super::ts_lt(&pair[1], &pair[0]) {
            bail!("equal-priority task start timestamps out of order: {started:?}");
        }
    }
    let unique: HashSet<String> = started.iter().map(Value::to_string).collect();
    if unique.len() != started.len() {
        bail!("tasks have identical timestamps so order cannot be determined: {started:?}");
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

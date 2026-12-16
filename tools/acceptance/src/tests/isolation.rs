use super::{pass, plain, require_status, task_devices_minors, task_status};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{
    Deployment, OPEN_DENIED, OPEN_INCONCLUSIVE, OPEN_OK, OPEN_TIMEOUT, TaskRequest, inside_sandbox,
    unique_token,
};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "isolation::device_isolation_blocks_outside_open",
            "isolation",
            "device_isolation_blocks_outside_open",
            "host non-root process cannot open a reserved device while another sandbox without it is denied",
            test_device_isolation_blocks_outside_open,
        ),
        plain(
            "isolation::protected_idle_card_denies_outside_open_but_remains_schedulable",
            "isolation",
            "protected_idle_card_denies_outside_open_but_remains_schedulable",
            "idle protected-pool device denies host open yet remains schedulable by NeuBox",
            test_protected_idle_card,
        ),
        plain(
            "isolation::protected_pool_telemetry_separates_membership_from_owner",
            "isolation",
            "protected_pool_telemetry_separates_membership_from_owner",
            "protected pool telemetry marks membership without marking idle devices busy",
            test_protected_pool_telemetry,
        ),
    ]
}

fn assert_open_state(state: i32, node: &str, expect: i32, context: &str, hint: &str) -> Result<()> {
    if state == expect {
        return Ok(());
    }
    let name = |value: i32| match value {
        OPEN_OK => "opened",
        OPEN_DENIED => "denied (EPERM/EACCES)",
        OPEN_INCONCLUSIVE => "inconclusive (non-permission error)",
        OPEN_TIMEOUT => "timeout",
        _ => "unknown",
    };
    bail!(
        "{context}: got {}, expected {} (node {node}). {hint}",
        name(state),
        name(expect)
    );
}

fn test_device_isolation_blocks_outside_open(d: &mut Deployment) -> Result<TestOutcome> {
    if inside_sandbox() {
        bail!(
            "required prerequisite failed: acceptance process is inside a NeuBox sandbox and cannot act as the host-side control; run on the host"
        );
    }
    let baseline = d.idle_devices()?;
    let protected: HashSet<u64> = d.protected_minors()?.into_iter().collect();
    let idle = d.idle_minors()?;
    if idle.is_empty() {
        bail!("required prerequisite failed: no idle devices available for isolation test");
    }
    let device = idle
        .iter()
        .copied()
        .find(|minor| !protected.contains(minor))
        .unwrap_or(idle[0]);
    let node = d.device_node(device)?;
    let expect_idle_open = if protected.contains(&device) {
        OPEN_DENIED
    } else {
        OPEN_OK
    };
    let state = d.probe_device_open(&node, 10, None, true)?;
    assert_open_state(
        state,
        &node,
        expect_idle_open,
        &format!(
            "host non-root user {} opens idle device (protected={})",
            d.user,
            protected.contains(&device)
        ),
        "device node permissions/groups/driver/SELinux may be wrong, not isolation itself; protected idle devices should be denied",
    )?;

    let hold = 10_u64;
    let task_id = d.submit(TaskRequest::new(d.probe_command(&node, hold)).device_ids(&[device]))?;
    d.wait_log_contains(&task_id, "INSIDE_OPEN_OK", 60.0)?;
    let state = d.probe_device_open(&node, 10, None, true)?;
    assert_open_state(
        state,
        &node,
        OPEN_DENIED,
        &format!(
            "host non-root user {} opens device while sandbox holds it",
            d.user
        ),
        "host non-root process could open a reserved device; device reservation/isolation is not effective",
    )?;
    if unsafe { libc::geteuid() } == 0 {
        let state = d.probe_device_open_as_root(&node, 10)?;
        assert_open_state(
            state,
            &node,
            OPEN_OK,
            "host root opens reserved device",
            "host-root exception is not effective; check BPF host_user_ns identity",
        )?;
    }
    if task_status(&d.get_task(&task_id)?) != "running" {
        bail!("task {task_id} ended before control probes; hold window too short");
    }
    let bystander = d.submit(TaskRequest::new(d.probe_command(&node, 0)).device_num(0))?;
    d.wait_log_contains(&bystander, "INSIDE_OPEN_DENIED", 30.0)?;
    let task = d.wait_task(&task_id, None)?;
    require_status(&task, "completed")?;
    if task_devices_minors(&task) != vec![device] {
        bail!(
            "isolation task got wrong devices: {:?}",
            task.get("devices")
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_protected_idle_card(d: &mut Deployment) -> Result<TestOutcome> {
    if inside_sandbox() {
        bail!("required prerequisite failed: acceptance process is inside a sandbox");
    }
    let protected: HashSet<u64> = d.protected_minors()?.into_iter().collect();
    if protected.is_empty() {
        return super::skip("current profile/config does not enable NEU_BOX_PROTECTED_DEVICES");
    }
    let idle_protected: Vec<u64> = d
        .idle_minors()?
        .into_iter()
        .filter(|minor| protected.contains(minor))
        .collect();
    if idle_protected.is_empty() {
        bail!(
            "required prerequisite failed: protected pool {:?} has no idle devices to test; idle={:?}",
            protected,
            d.idle_minors()?
        );
    }
    let device = idle_protected[0];
    let node = d.device_node(device)?;
    let baseline = d.idle_devices()?;
    let state = d.probe_device_open(&node, 10, None, true)?;
    assert_open_state(
        state,
        &node,
        OPEN_DENIED,
        &format!("idle protected-pool device {device} deny host ordinary user"),
        "protected map did not take effect or device is not in protected list",
    )?;
    let marker = format!("PROTECTED_IDLE_TASK_OK_{}", unique_token());
    let task_id =
        d.submit(TaskRequest::new(format!("echo {marker}; sleep 2")).device_ids(&[device]))?;
    d.wait_log_contains(&task_id, &marker, 60.0)?;
    d.wait_idle_at_most(baseline - 1, 30.0)?;
    let task = d.wait_task(&task_id, None)?;
    require_status(&task, "completed")?;
    if task_devices_minors(&task) != vec![device] {
        bail!(
            "protected task got wrong devices: {:?}",
            task.get("devices")
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_protected_pool_telemetry(d: &mut Deployment) -> Result<TestOutcome> {
    let status = d.status()?;
    let protected: HashSet<u64> = d.protected_minors()?.into_iter().collect();
    if protected.is_empty() {
        return super::skip("current profile/config does not enable NEU_BOX_PROTECTED_DEVICES");
    }
    let telemetry = status
        .get("device_telemetry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if telemetry
        .get("protected_pool_known")
        .and_then(Value::as_bool)
        != Some(true)
    {
        bail!("telemetry protected_pool_known is not true: {telemetry:?}");
    }
    let mut cards = HashMap::new();
    if let Some(devices) = telemetry.get("devices").and_then(Value::as_array) {
        for card in devices {
            if let Some(minor) = card.get("minor").and_then(Value::as_u64) {
                cards.insert(minor, card.clone());
            }
        }
    }
    for minor in &protected {
        let card = cards.get(minor).ok_or_else(|| {
            anyhow::anyhow!(
                "protected device {minor} missing from telemetry cards: {:?}",
                cards.keys()
            )
        })?;
        if card.get("protected").and_then(Value::as_bool) != Some(true) {
            bail!("protected device {minor} telemetry card is not protected=true: {card}");
        }
    }
    let idle = status
        .get("dev_status")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for minor in &protected {
        let Some(card) = cards.get(minor) else {
            continue;
        };
        if card.get("protected_idle").and_then(Value::as_bool) == Some(true) {
            let busy = idle.get(&minor.to_string());
            let is_idle = match busy {
                Some(Value::Bool(flag)) => !*flag,
                Some(Value::Number(number)) => number.as_i64() == Some(0),
                Some(Value::String(text)) => text == "0",
                _ => false,
            };
            if !is_idle {
                bail!(
                    "protected device {minor} is protected_idle in telemetry but busy in dev_status: {:?}",
                    idle.get(&minor.to_string())
                );
            }
        }
    }
    pass()
}

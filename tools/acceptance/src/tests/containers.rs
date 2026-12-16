use super::{container_prereqs, pass, plain, task_devices_minors, task_status};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{
    CONTAINER_OPEN_OK, CONTAINER_PROBE_MARKER, Deployment, Prerequisite, TaskRequest,
    container_probe_command, run_container, shell_quote, unique_token, wait_container_log_count,
    which,
};
use anyhow::{Result, bail};
use serde_json::{Value, json};

const RUNTIME_BINARY: &str = "/usr/libexec/neu-box/neu-box-runtime";
const HOOK_BINARY: &str = "/usr/libexec/neu-box/neu-box-hook";

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "docker::default_runtime_points_at_neu_box_runtime",
            "docker",
            "default_runtime_points_at_neu_box_runtime",
            "dockerd default-runtime is neu-box-runtime and runtime/hook binaries exist",
            test_default_runtime,
        ),
        plain(
            "docker::annotated_container_is_registered_and_reaches_device",
            "docker",
            "annotated_container_is_registered_and_reaches_device",
            "container with sandbox annotation registers and can open its assigned device",
            test_annotated_container_reaches_device,
        ),
        plain(
            "docker::container_without_annotation_gets_no_device",
            "docker",
            "container_without_annotation_gets_no_device",
            "unannotated container gets no device authorization and no registration",
            test_unannotated_container_denied,
        ),
        plain(
            "docker::annotation_pointing_at_unknown_sandbox_is_rejected",
            "docker",
            "annotation_pointing_at_unknown_sandbox_is_rejected",
            "container annotated for a missing sandbox fails to start and registers nothing",
            test_unknown_annotation_rejected,
        ),
        plain(
            "docker::unrelated_container_unaffected",
            "docker",
            "unrelated_container_unaffected",
            "ordinary container without annotations runs normally",
            test_unrelated_container,
        ),
        plain(
            "docker::submit_docker_task_e2e",
            "docker",
            "submit_docker_task_e2e",
            "docker target task runs through scheduler/executor with registration and cleanup",
            test_submit_docker_task_e2e,
        ),
        plain(
            "docker::submit_docker_task_requires_device",
            "docker",
            "submit_docker_task_requires_device",
            "docker target task without device request is rejected by the API",
            test_submit_docker_task_requires_device,
        ),
        plain(
            "docker::container_exit_unregisters",
            "docker",
            "container_exit_unregisters",
            "stopping container unregisters it without releasing the sandbox device",
            test_container_exit_unregisters,
        ),
        plain(
            "docker::container_restart_registers_again",
            "docker",
            "container_restart_registers_again",
            "restarting container re-registers idempotently and restores authorization",
            test_container_restart_registers_again,
        ),
        plain(
            "docker::docker_task_opens_only_its_reserved_devices",
            "docker",
            "docker_task_opens_only_its_reserved_devices",
            "docker task can open its own device and is denied another sandbox's device",
            test_docker_task_only_reserved_devices,
        ),
    ]
}

fn require_image(d: &mut Deployment) -> Result<Option<String>> {
    match container_prereqs(d)? {
        Prerequisite::Ready(image) => Ok(Some(image)),
        Prerequisite::Skip(reason) => {
            super::skip(reason)?;
            Ok(None)
        }
    }
}

fn test_default_runtime(d: &mut Deployment) -> Result<TestOutcome> {
    if d.require_docker().is_err() {
        return super::skip("docker command is not installed");
    }
    let runtime = d.default_runtime()?;
    let expected = std::env::var("NEU_BOX_CONTAINER_RUNTIME")
        .unwrap_or_else(|_| "neu-box-runtime".to_string());
    if runtime != expected {
        bail!(
            "dockerd default-runtime is {:?}, expected {:?}; OCI runtime wrapper will not be invoked (configure /etc/docker/daemon.json and restart docker)",
            if runtime.is_empty() {
                "(empty)"
            } else {
                &runtime
            },
            expected
        );
    }
    let info = d.docker_info()?;
    if !info.contains("neu-box-runtime") {
        bail!(
            "docker info runtimes list does not contain neu-box-runtime:\n{}",
            info.chars().take(2000).collect::<String>()
        );
    }
    if which(RUNTIME_BINARY).is_none() {
        bail!(
            "default-runtime points to neu-box-runtime but {RUNTIME_BINARY} is missing or not executable"
        );
    }
    if which(HOOK_BINARY).is_none() {
        bail!("missing OCI hook binary {HOOK_BINARY}");
    }
    pass()
}

fn test_annotated_container_reaches_device(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let baseline = d.idle_devices()?;
    let node = d.device_node(device)?;
    d.with_task_sandbox(&[device], 0, 300, |d, name| {
        let command = container_probe_command(&node, 60);
        let (reference, result) = run_container(d, &image, Some(name), &command, true, 180.0)?;
        if result.returncode != Some(0) {
            bail!(
                "annotated container failed to start (exit {:?}):\n{}",
                result.returncode,
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        let container_id = d.container_id_of(&reference)?;
        let registered = d.wait_container_registered(&container_id, 60.0)?;
        if registered != name {
            bail!("container registered to sandbox {registered}, expected {name}");
        }
        let text = wait_container_log_count(d, &reference, CONTAINER_PROBE_MARKER, 1, 60.0)?;
        if !text.contains(CONTAINER_OPEN_OK) {
            bail!(
                "container could not open device node {node} despite registration:\n{}",
                text.chars().take(2000).collect::<String>()
            );
        }
        d.remove_container(&reference);
        Ok(())
    })?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_unannotated_container_denied(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    let command = container_probe_command(&node, 60);
    let (reference, result) = run_container(d, &image, None, &command, true, 180.0)?;
    if result.returncode != Some(0) {
        bail!(
            "unannotated container should still start; exit {:?}:\n{}",
            result.returncode,
            result.combined().chars().take(2000).collect::<String>()
        );
    }
    let text = wait_container_log_count(d, &reference, CONTAINER_PROBE_MARKER, 1, 60.0)?;
    if text.contains(CONTAINER_OPEN_OK) {
        bail!(
            "unregistered container opened device node {node}; container authorization is not fail-closed:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }
    let container_id = d.container_id_of(&reference)?;
    let status = d.sandbox_of_container(&container_id)?;
    if status.status != 200 {
        bail!("sandbox status for container failed: {}", status.text);
    }
    let payload = status.json()?;
    let registered = payload
        .get("sandbox_name")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    if registered {
        bail!("unannotated container has a registration: {}", status.text);
    }
    d.remove_container(&reference);
    pass()
}

fn test_unknown_annotation_rejected(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let missing = format!("sbx_{}_{}.slice", d.user, unique_token());
    let (reference, result) = run_container(
        d,
        &image,
        Some(&missing),
        "echo should-not-run",
        true,
        180.0,
    )?;
    if result.returncode == Some(0) {
        bail!(
            "container with unknown sandbox annotation {missing} started successfully:\n{}",
            result.combined().chars().take(2000).collect::<String>()
        );
    }
    let created = d.docker(&["inspect", "--format", "{{.Id}}", &reference], 30.0)?;
    if created.returncode == Some(0) {
        let id = created.stdout.trim();
        let status = d.sandbox_of_container(id)?;
        if status.status != 200 {
            bail!("sandbox status failed: {}", status.text);
        }
        let payload = status.json()?;
        if payload
            .get("sandbox_name")
            .map(|value| !value.is_null())
            .unwrap_or(false)
        {
            bail!("rejected container still registered: {}", status.text);
        }
    }
    d.remove_container(&reference);
    pass()
}

fn test_unrelated_container(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let marker = format!("plain-container-{}", unique_token());
    let (reference, result) =
        run_container(d, &image, None, &format!("echo {marker}"), false, 180.0)?;
    if result.returncode != Some(0) {
        bail!(
            "plain container without annotation failed to start:\n{}",
            result.combined().chars().take(2000).collect::<String>()
        );
    }
    if !result.stdout.contains(&marker) {
        bail!(
            "plain container output missing marker:\n{}",
            result.stdout.chars().take(1000).collect::<String>()
        );
    }
    d.remove_container(&reference);
    pass()
}

fn test_submit_docker_task_e2e(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let baseline = d.idle_devices()?;
    let node = d.device_node(device)?;
    let marker = format!("docker-task-{}", unique_token());
    let command = format!(
        "sh -c 'echo {marker}; sleep 2; if : <{node}; then echo NODE_OPEN_OK; else echo NODE_OPEN_DENIED; fi'"
    );
    let task_id = d.submit(
        TaskRequest::new(command)
            .device_ids(&[device])
            .target(json!({"type": "docker", "image": image})),
    )?;
    let task = d.wait_task(&task_id, Some(d.task_timeout.max(90.0)))?;
    if task_status(&task) != "completed" {
        bail!(
            "docker target task did not complete: {task}\n{}",
            d.task_log_text(&task_id)?
                .chars()
                .take(2000)
                .collect::<String>()
        );
    }
    if task.pointer("/result/returncode").and_then(Value::as_i64) != Some(0) {
        bail!("docker target task returncode mismatch: {task}");
    }
    if task_devices_minors(&task) != vec![device] {
        bail!(
            "docker target task got wrong devices: {:?}",
            task.get("devices")
        );
    }
    let text = d.task_log_text(&task_id)?;
    if !text.contains(&marker) {
        bail!(
            "docker task log missing marker:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }
    if !(text.contains("runtime 归属登记完成") || text.contains("runtime 登记已清理或无法复核"))
    {
        bail!(
            "DockerCommandExecutor did not handle runtime registration:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }
    if !text.contains("NODE_OPEN_OK") {
        bail!(
            "docker task could not open device node:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }
    let sandbox_name = format!("sbx_{}_{}.slice", d.user, task_id);
    let leftovers = d.docker(
        &[
            "ps",
            "-a",
            "--filter",
            &format!("label=neu-box.sandbox={sandbox_name}"),
            "--format",
            "{{.ID}}",
        ],
        60.0,
    )?;
    if !leftovers.stdout.trim().is_empty() {
        bail!(
            "docker target task left containers behind:\n{}",
            leftovers.stdout
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_submit_docker_task_requires_device(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let payload =
        d.task_payload(&TaskRequest::new("true").target(json!({"type": "docker", "image": image})));
    let result = d.create_task(&payload)?;
    if result.status != 400 {
        bail!(
            "docker task without device request returned HTTP {}: {}",
            result.status,
            result.text
        );
    }
    let error = result.value("error")?.as_str().unwrap_or("").to_string();
    if !(error.contains("设备") || error.to_ascii_lowercase().contains("device")) {
        bail!("error does not mention device requirement: {error:?}");
    }
    pass()
}

fn test_container_exit_unregisters(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let baseline = d.idle_devices()?;
    let node = d.device_node(device)?;
    d.with_task_sandbox(&[device], 0, 300, |d, name| {
        let command = container_probe_command(&node, 60);
        let (reference, result) = run_container(d, &image, Some(name), &command, true, 180.0)?;
        if result.returncode != Some(0) {
            bail!("annotated container failed: {}", result.combined().chars().take(2000).collect::<String>());
        }
        let container_id = d.container_id_of(&reference)?;
        if d.wait_container_registered(&container_id, 60.0)? != name {
            bail!("container did not register to {name}");
        }
        let stopped = d.docker(&["stop", "-t", "2", &reference], 90.0)?;
        if stopped.returncode != Some(0) {
            bail!("docker stop failed: {}", stopped.combined().chars().take(2000).collect::<String>());
        }
        d.wait_container_unregistered(&container_id, 90.0)?;
        let record = d
            .find_sandbox(name)?
            .ok_or_else(|| anyhow::anyhow!("container exit destroyed sandbox {name}; only release/reaper may destroy it"))?;
        if record.get("state").and_then(Value::as_str) != Some("ACTIVE") {
            bail!("sandbox {name} state changed after container exit: {record}");
        }
        if d.idle_devices()? != baseline - 1 {
            bail!(
                "device {device} returned to idle pool after container exit while sandbox {name} still holds it"
            );
        }
        d.remove_container(&reference);
        Ok(())
    })?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_container_restart_registers_again(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    d.with_task_sandbox(&[device], 0, 300, |d, name| {
        let command = container_probe_command(&node, 60);
        let (reference, result) = run_container(d, &image, Some(name), &command, true, 180.0)?;
        if result.returncode != Some(0) {
            bail!(
                "annotated container failed: {}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        let container_id = d.container_id_of(&reference)?;
        if d.wait_container_registered(&container_id, 60.0)? != name {
            bail!("container did not register to {name}");
        }
        let first_run = wait_container_log_count(d, &reference, CONTAINER_PROBE_MARKER, 1, 60.0)?;
        if !first_run.contains(CONTAINER_OPEN_OK) {
            bail!(
                "pre-restart probe did not open device:\n{}",
                first_run.chars().take(2000).collect::<String>()
            );
        }
        let restarted = d.docker(&["restart", "-t", "2", &reference], 90.0)?;
        if restarted.returncode != Some(0) {
            bail!(
                "docker restart failed: {}",
                restarted.combined().chars().take(2000).collect::<String>()
            );
        }
        if d.wait_container_registered(&container_id, 60.0)? != name {
            bail!("container was not re-registered after restart");
        }
        let text = wait_container_log_count(d, &reference, CONTAINER_PROBE_MARKER, 2, 60.0)?;
        if text.matches(CONTAINER_OPEN_OK).count() < 2 {
            bail!(
                "device open failed after container restart:\n{}",
                text.chars().take(2000).collect::<String>()
            );
        }
        d.remove_container(&reference);
        Ok(())
    })?;
    pass()
}

fn test_docker_task_only_reserved_devices(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let devices = d.require_idle(2)?;
    let (first, bystander) = (devices[0], devices[1]);
    let first_node = d.device_node(first)?;
    let bystander_node = d.device_node(bystander)?;
    let baseline = d.idle_devices()?;
    d.with_task_sandbox(&[bystander], 0, 300, |d, _| {
        let probes = format!(
            "export LC_ALL=C; out=$( ( exec 3<{first_node} ) 2>&1 ); rc=$?; printf \"SBX_PROBE_{first}=%s\\n\" \"$rc\"; printf \"SBX_PROBE_MSG_{first}=%s\\n\" \"$out\"; out=$( ( exec 3<{bystander_node} ) 2>&1 ); rc=$?; printf \"SBX_PROBE_{bystander}=%s\\n\" \"$rc\"; printf \"SBX_PROBE_MSG_{bystander}=%s\\n\" \"$out\""
        );
        let task_id = d.submit(
            TaskRequest::new(format!("sh -c {}", shell_quote(&probes)))
                .device_ids(&[first])
                .target(json!({"type": "docker", "image": image})),
        )?;
        let task = d.wait_task(&task_id, Some(d.task_timeout.max(90.0)))?;
        if task_status(&task) != "completed" {
            bail!(
                "docker task did not complete: {task}\n{}",
                d.task_log_text(&task_id)?.chars().take(2000).collect::<String>()
            );
        }
        if task_devices_minors(&task) != vec![first] {
            bail!("docker task got wrong devices: {:?}", task.get("devices"));
        }
        let text = d.task_log_text(&task_id)?;
        if !text.contains(&format!("SBX_PROBE_{first}=0")) {
            bail!(
                "container could not open own device {first} ({first_node}):\n{}",
                text.chars().take(2000).collect::<String>()
            );
        }
        let rc_prefix = format!("SBX_PROBE_{bystander}=");
        let msg_prefix = format!("SBX_PROBE_MSG_{bystander}=");
        let bystander_rc = text
            .lines()
            .find_map(|line| line.strip_prefix(&rc_prefix))
            .map(ToString::to_string);
        let bystander_msg = text
            .lines()
            .find_map(|line| line.strip_prefix(&msg_prefix))
            .unwrap_or("")
            .to_string();
        let denied = ["Permission denied", "Operation not permitted", "权限不够", "不允许的操作"]
            .iter()
            .any(|reason| bystander_msg.contains(reason));
        if !(bystander_rc.as_deref().map(|rc| rc != "0").unwrap_or(false) && denied) {
            bail!(
                "device {bystander} reserved by another sandbox did not get clear permission denial (rc={bystander_rc:?}, msg={bystander_msg:?}):\n{}",
                text.chars().take(2000).collect::<String>()
            );
        }
        Ok(())
    })?;
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

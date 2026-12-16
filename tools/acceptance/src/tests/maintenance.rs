use super::{container_prereqs, pass, require_service_control, task_error, task_status};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{
    Deployment, Prerequisite, TaskRequest, require_container_not_running, run_container,
    shell_quote, unique_token,
};
use anyhow::{Result, bail};
use serde_json::Value;

pub fn registry() -> Vec<TestSpec> {
    vec![
        super::test(
            "maintenance::pause_refuses_new_work_until_restart",
            "maintenance",
            "pause_refuses_new_work_until_restart",
            "maintenance pause rejects new work and resume until restart",
            true,
            test_pause_refuses_new_work,
        ),
        super::test(
            "maintenance::restart_recovers_state",
            "maintenance",
            "restart_recovers_state",
            "restart fails running orphan task and restores device and maintenance state",
            true,
            test_restart_recovers_state,
        ),
        super::test(
            "maintenance::worker_down_blocks_annotated_container",
            "maintenance",
            "worker_down_blocks_annotated_container",
            "hook refuses annotated container while worker is down; recovery registers new sandbox",
            true,
            test_worker_down_blocks_container,
        ),
        super::test(
            "maintenance::node_pause_setup_roundtrip",
            "maintenance",
            "node_pause_setup_roundtrip",
            "public neubox node pause and setup roundtrip works with backups",
            true,
            test_node_pause_setup_roundtrip,
        ),
        super::test(
            "maintenance::pause_keeps_queued_task_until_setup",
            "maintenance",
            "pause_keeps_queued_task_until_setup",
            "queued task survives pause and runs after setup restart",
            true,
            test_pause_keeps_queued_task,
        ),
        super::test(
            "maintenance::restart_fails_running_task_and_cleans_its_sandbox",
            "maintenance",
            "restart_fails_running_task_and_cleans_its_sandbox",
            "restart fails running device task, removes its sandbox and reclaims device",
            true,
            test_restart_fails_running_task_and_cleans_sandbox,
        ),
    ]
}

fn test_pause_refuses_new_work(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let health = d.client.maintenance()?;
    if health.status != 200 {
        bail!(
            "GET /maintenance returned HTTP {}: {}",
            health.status,
            health.text
        );
    }
    if health
        .value("maintenance")?
        .get("paused")
        .and_then(Value::as_bool)
        != Some(false)
    {
        bail!("Worker was already paused before test; cannot verify pause effect");
    }
    let paused = d.pause_worker()?;
    if paused.status != 200 {
        bail!("POST /maintenance/pause failed: {}", paused.text);
    }
    let state = paused.value("maintenance")?;
    if state.get("paused").and_then(Value::as_bool) != Some(true)
        || state.get("pause_in_progress").and_then(Value::as_bool) != Some(true)
    {
        bail!("pause response maintenance state mismatch: {state}");
    }
    let payload = d.task_payload(&TaskRequest::new("true").device_num(0));
    let task = d.create_task(&payload)?;
    if task.status != 503 || task.value("code")?.as_str() != Some("worker_paused") {
        bail!(
            "new task during pause returned HTTP {}: {}",
            task.status,
            task.text
        );
    }
    let removed = d.client.post(
        "/sandbox/acquire",
        Some(serde_json::json!({"username": "nobody", "pid": 1})),
    )?;
    if removed.status != 410
        || removed.value("code")?.as_str() != Some("interactive_terminal_removed")
    {
        bail!(
            "removed acquire during pause returned HTTP {}: {}",
            removed.status,
            removed.text
        );
    }
    let resumed = d.client.resume()?;
    if resumed.status != 409 || resumed.value("code")?.as_str() != Some("maintenance_in_progress") {
        bail!(
            "resume during maintenance returned HTTP {}: {}",
            resumed.status,
            resumed.text
        );
    }
    let still = d.client.maintenance()?.value("maintenance")?;
    if still.get("paused").and_then(Value::as_bool) != Some(true) {
        bail!("Worker resumed scheduling after rejected resume: {still}");
    }
    d.restart_worker(90.0)?;
    let restored = d.create_task(&payload)?;
    if restored.status != 202 {
        bail!(
            "after restart Worker still rejects new tasks (HTTP {}): {}",
            restored.status,
            restored.text
        );
    }
    let task_id = restored
        .value("task_id")?
        .as_str()
        .unwrap_or("")
        .to_string();
    if !task_id.is_empty() {
        if !d.created_tasks.contains(&task_id) {
            d.created_tasks.push(task_id.clone());
        }
        d.wait_task(&task_id, None)?;
    }
    pass()
}

fn test_restart_recovers_state(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let baseline_idle = d.idle_devices()?;
    let baseline_total = d.total_devices()?;
    let task_id = d.submit(TaskRequest::new("sleep 20").device_num(0))?;
    let running = d.wait_task_running(&task_id, None)?;
    if task_status(&running) != "running" {
        bail!("task should be running before restart: {running}");
    }
    d.restart_worker(90.0)?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "failed" {
        bail!(
            "running task after restart should be failed, got {}: {task}",
            task_status(&task)
        );
    }
    if !task_error(&task).contains("重启") {
        bail!("orphan task failure reason did not mention restart: {task}");
    }
    let status = d.status()?;
    if status.get("total_devices").and_then(Value::as_i64) != Some(baseline_total) {
        bail!(
            "total_devices changed after restart: {baseline_total} -> {:?}",
            status.get("total_devices")
        );
    }
    if status
        .pointer("/maintenance/paused")
        .and_then(Value::as_bool)
        != Some(false)
    {
        bail!("maintenance paused after restart: {status}");
    }
    d.wait_idle_at_least(baseline_idle, 60.0)?;
    let sandboxes = d.sandboxes(None)?;
    for record in sandboxes {
        let state = record.get("state").and_then(Value::as_str).unwrap_or("");
        if !matches!(state, "ACTIVE" | "CREATING" | "DESTROYING") {
            bail!(
                "sandbox {:?} has unusual state {state:?} after restart",
                record.get("name")
            );
        }
    }
    let fresh = d.submit(TaskRequest::new("printf 'after-restart\\n'").device_num(0))?;
    if task_status(&d.wait_task(&fresh, None)?) != "completed" {
        bail!("fresh task after restart did not complete");
    }
    pass()
}

fn test_worker_down_blocks_container(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let image = match container_prereqs(d)? {
        Prerequisite::Ready(image) => image,
        Prerequisite::Skip(reason) => return super::skip(reason),
    };
    d.with_task_sandbox(&[], 0, 300, |d, name| {
        d.stop_worker(60.0)?;
        let check: Result<()> = (|| {
            let (reference, down) = run_container(d, &image, Some(name), "sleep 60", false, 180.0)?;
            if down.returncode == Some(0) {
                bail!(
                    "annotated container started while Worker was down:\n{}",
                    down.combined().chars().take(2000).collect::<String>()
                );
            }
            require_container_not_running(
                d,
                &reference,
                "hook could not reach Worker while it was stopped",
            )?;
            d.remove_container(&reference);
            Ok(())
        })();
        let started = d.start_worker(90.0);
        check?;
        started?;
        Ok(())
    })?;
    d.with_task_sandbox(&[], 0, 300, |d, recovered| {
        let reference = format!("neu-box-acc-{}", unique_token());
        let command = "sleep 60";
        let result = {
            let devices = d.container_devices()?;
            let mut args = vec!["--name".to_string(), reference.clone()];
            args.push("--annotation".to_string());
            args.push(format!("sandbox_cgroup={recovered}"));
            for node in devices {
                args.push("--device".to_string());
                args.push(node);
            }
            args.extend([
                "--entrypoint".to_string(),
                "sh".to_string(),
                image.clone(),
                "-c".to_string(),
                command.to_string(),
            ]);
            if !d.created_containers.contains(&reference) {
                d.created_containers.push(reference.clone());
            }
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            d.docker_run(&arg_refs, true, 180.0)?
        };
        if result.returncode != Some(0) {
            bail!(
                "container still failed after Worker recovery (exit {:?}):\n{}",
                result.returncode,
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        let container_id = d.container_id_of(&reference)?;
        if d.wait_container_registered(&container_id, 60.0)? != recovered {
            bail!("recovered container did not register to {recovered}");
        }
        d.remove_container(&reference);
        Ok(())
    })?;
    pass()
}

fn test_node_pause_setup_roundtrip(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let before = d.status()?;
    if before
        .pointer("/maintenance/paused")
        .and_then(Value::as_bool)
        != Some(false)
    {
        bail!("Worker was not unpaused before test: {before}");
    }
    let paused = d.run_node(
        &[
            "pause".to_string(),
            "--timeout".to_string(),
            "60".to_string(),
        ],
        90.0,
    )?;
    if !paused.stdout.contains("数据库备份:") {
        bail!(
            "node pause output missing database backup line:\n{}",
            paused.combined()
        );
    }
    if !paused.stdout.contains("配置备份:") {
        bail!(
            "node pause output missing config backup line:\n{}",
            paused.combined()
        );
    }
    if d.service_active()? {
        bail!("service still active after neubox node pause returned");
    }
    d.wait_worker_down(20.0)?;
    d.start_worker(90.0)?;
    let health = d.client.healthz()?;
    if health.status != 200 {
        bail!(
            "healthz after setup returned HTTP {}: {}",
            health.status,
            health.text
        );
    }
    if health.json()?.get("status").and_then(Value::as_str) != Some("ok") {
        bail!("healthz status after setup is not ok: {}", health.text);
    }
    let after = d.status()?;
    if after
        .pointer("/maintenance/paused")
        .and_then(Value::as_bool)
        != Some(false)
    {
        bail!("Worker maintenance.paused should be false after setup: {after}");
    }
    if after.get("active_sandboxes").and_then(Value::as_i64) != Some(0) {
        bail!("active_sandboxes should be zero after setup: {after}");
    }
    pass()
}

fn test_pause_keeps_queued_task(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let baseline = d.idle_devices()?;
    let device = d.require_idle(1)?[0];
    let marker = format!("PAUSED_QUEUED_{}", unique_token());
    let blocker = d.submit(TaskRequest::new("sleep 8").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let queued = d.submit(
        TaskRequest::new(format!("printf '%s\\n' {}", shell_quote(&marker))).device_ids(&[device]),
    )?;
    let paused = d.pause_worker()?;
    if paused.status != 200 {
        bail!("pause failed: {}", paused.text);
    }
    if paused
        .value("maintenance")?
        .get("paused")
        .and_then(Value::as_bool)
        != Some(true)
    {
        bail!("pause response did not mark paused: {}", paused.text);
    }
    d.wait_task(&blocker, None)?;
    let entry = d
        .queue_entry(&queued)?
        .ok_or_else(|| anyhow::anyhow!("queued task {queued} missing during pause"))?;
    if entry.get("status").and_then(Value::as_str) != Some("queued") {
        bail!("queued task {queued} was dropped or executed during pause: {entry}");
    }
    if d.client.task(&queued)?.status != 200 {
        bail!("task query failed during pause");
    }
    d.restart_worker(90.0)?;
    let task = d.wait_task(&queued, None)?;
    if task_status(&task) != "completed" {
        bail!("queued task did not complete after setup: {task}");
    }
    if !d.task_log_text(&queued)?.contains(&marker) {
        bail!(
            "queued task did not execute after recovery:\n{}",
            d.task_log_text(&queued)?
                .chars()
                .take(1000)
                .collect::<String>()
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    pass()
}

fn test_restart_fails_running_task_and_cleans_sandbox(d: &mut Deployment) -> Result<TestOutcome> {
    require_service_control(d)?;
    let baseline = d.idle_devices()?;
    let device = d.require_idle(1)?[0];
    let task_id = d.submit(TaskRequest::new("sleep 600").device_ids(&[device]))?;
    d.wait_task_running(&task_id, None)?;
    d.wait_idle_at_most(baseline - 1, 30.0)?;
    d.restart_worker(90.0)?;
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "failed" {
        bail!(
            "running device task after restart should be failed, got {}: {task}",
            task_status(&task)
        );
    }
    if !task_error(&task).contains("重启") {
        bail!("failure reason did not mention restart: {task}");
    }
    let sandbox = format!("sbx_{}_{}.slice", d.user, task_id);
    d.wait_sandbox_gone(&sandbox, 60.0)?;
    d.wait_idle_at_least(baseline, 60.0)?;
    let maintenance = d.client.maintenance()?.json()?;
    let errors = maintenance
        .get("maintenance")
        .and_then(|value| value.get("maintenance_errors"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if errors.contains_key(&sandbox) {
        bail!("orphan sandbox {sandbox} still recorded as maintenance error: {errors:?}");
    }
    pass()
}

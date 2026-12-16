use super::{
    container_prereqs, neubox_cli_env, pass, plain, require_client_binary, task_status,
    wait_device_idle,
};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, Prerequisite, TaskRequest, shell_quote, unique_token};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::Value;

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "submit::submit_file_snapshots_multiline_heredoc_before_queue_runs",
            "submit",
            "submit_file_snapshots_multiline_heredoc_before_queue_runs",
            "submit --script snapshots a multiline heredoc before queued execution",
            test_submit_file_snapshot,
        ),
        plain(
            "submit::submit_stdin_script_reports_main_exit_code",
            "submit",
            "submit_stdin_script_reports_main_exit_code",
            "submit --script - preserves the script exit code as task failure",
            test_submit_stdin_exit_code,
        ),
        plain(
            "submit::submit_script_docker_run_rm_binds_card_and_cleans_up",
            "submit",
            "submit_script_docker_run_rm_binds_card_and_cleans_up",
            "scripted neubox docker run --rm binds card and cleans up container",
            test_submit_script_docker_rm,
        ),
        plain(
            "submit::cancel_running_script_stops_rm_container_and_returns_its_card",
            "submit",
            "cancel_running_script_stops_rm_container_and_returns_its_card",
            "cancelling script with foreground container marks cancelled and reclaims container/card",
            test_cancel_running_script,
        ),
        plain(
            "submit::submit_script_starts_stopped_container_and_preserves_it",
            "submit",
            "submit_script_starts_stopped_container_and_preserves_it",
            "script can restart a stopped managed container, use it, and preserve container id",
            test_submit_script_stops_container_preserved,
        ),
    ]
}

fn require_client(d: &mut Deployment) -> Result<Option<String>> {
    Ok(Some(require_client_binary(d)?))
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

fn submit_script(
    d: &mut Deployment,
    binary: &str,
    options: &[String],
    script_input: Option<&str>,
) -> Result<String> {
    let mut args = vec!["submit".to_string()];
    args.extend(options.iter().cloned());
    let output = neubox_cli_env(d, binary, &args, script_input, 30.0)?;
    let pattern = Regex::new(r"(?m)^task:\s*([0-9a-f]{12})\s*$").unwrap();
    let task_id = pattern
        .captures(&output)
        .map(|captures| captures[1].to_string())
        .with_context(|| format!("submit response has no task_id:\n{output}"))?;
    if !d.created_tasks.contains(&task_id) {
        d.created_tasks.push(task_id.clone());
    }
    Ok(task_id)
}

fn test_submit_file_snapshot(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let blocker = d.submit(TaskRequest::new("sleep 120").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let original = format!("script-original-{}", unique_token());
    let changed = format!("script-changed-{}", unique_token());
    let source = d
        .tempdir
        .path()
        .join(format!("submit-{}.sh", unique_token()));
    let script = format!(
        "#!/bin/bash\nset -e\nwords=(alpha beta)\ncat <<'EOF'\n{}\n  $HOME literal\nEOF\nprintf 'bash=%s\\n' \"${{words[1]}}\"\n",
        original
    );
    std::fs::write(&source, script)?;
    let tempdir = d.tempdir.path().to_string_lossy().into_owned();
    let task_id = submit_script(
        d,
        &binary,
        &[
            "--device".to_string(),
            device.to_string(),
            "--workdir".to_string(),
            tempdir,
            "--script".to_string(),
            source.to_string_lossy().into_owned(),
        ],
        None,
    )?;
    let snapshot_result: Result<()> = (|| {
        let queued = d
            .queue_entry(&task_id)?
            .ok_or_else(|| anyhow::anyhow!("submitted script task missing from queue"))?;
        if queued.get("status").and_then(Value::as_str) != Some("queued") {
            bail!("script task should be queued: {queued}");
        }
        std::fs::write(&source, format!("echo {changed}\n"))?;
        Ok(())
    })();
    let blocker_ids = vec![blocker.clone()];
    let _ = d.delete_owned_tasks(&blocker_ids);
    let _ = d.wait_task(&blocker, None);
    snapshot_result?;
    let task = d.wait_task(&task_id, None)?;
    let log = d.task_log_text(&task_id)?;
    if task_status(&task) != "completed"
        || task.pointer("/result/returncode").and_then(Value::as_i64) != Some(0)
    {
        bail!(
            "script task failed: {task}\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    if !log.contains(&original) || !log.contains("  $HOME literal") || !log.contains("bash=beta") {
        bail!("script output mismatch:\n{log}");
    }
    if log.contains(&changed) {
        bail!("task used script modified after queuing:\n{log}");
    }
    wait_device_idle(d, device, 60.0)?;
    pass()
}

fn test_submit_stdin_exit_code(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    d.require_idle(1)?;
    let before = format!("before-exit-{}", unique_token());
    let after = format!("after-exit-{}", unique_token());
    let script = format!(
        "#!/bin/bash\nprintf '%s\\n' {}\nexit 23\necho {}\n",
        shell_quote(&before),
        shell_quote(&after)
    );
    let tempdir = d.tempdir.path().to_string_lossy().into_owned();
    let task_id = submit_script(
        d,
        &binary,
        &[
            "--device-num".to_string(),
            "0".to_string(),
            "--workdir".to_string(),
            tempdir,
            "--script".to_string(),
            "-".to_string(),
        ],
        Some(&script),
    )?;
    let task = d.wait_task(&task_id, None)?;
    let log = d.task_log_text(&task_id)?;
    if task_status(&task) != "failed"
        || task.pointer("/result/returncode").and_then(Value::as_i64) != Some(23)
    {
        bail!(
            "business exit code was lost: {task}\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    if !log.contains(&before) || log.contains(&after) {
        bail!("script output mismatch:\n{log}");
    }
    pass()
}

fn test_submit_script_docker_rm(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    let name = format!("neu-box-submit-{}", unique_token());
    let marker = format!("script-docker-ok-{}", unique_token());
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let probe = format!(
        "(exec 3<{}) 2>/dev/null && echo {}",
        shell_quote(&node),
        shell_quote(&marker)
    );
    let docker_command = [
        binary.clone(),
        "docker".to_string(),
        "run".to_string(),
        "--rm".to_string(),
        "--name".to_string(),
        name.clone(),
        "--device".to_string(),
        node.clone(),
        "--entrypoint".to_string(),
        "sh".to_string(),
        image,
        "-c".to_string(),
        probe,
    ]
    .iter()
    .map(|part| shell_quote(part))
    .collect::<Vec<_>>()
    .join(" ");
    let script = format!("#!/bin/bash\nset -e\n{docker_command}\n");
    let tempdir = d.tempdir.path().to_string_lossy().into_owned();
    let task_id = submit_script(
        d,
        &binary,
        &[
            "--device".to_string(),
            device.to_string(),
            "--workdir".to_string(),
            tempdir,
            "--script".to_string(),
            "-".to_string(),
        ],
        Some(&script),
    )?;
    let task = d.wait_task(&task_id, Some(d.task_timeout.max(90.0)))?;
    let log = d.task_log_text(&task_id)?;
    if task_status(&task) != "completed"
        || task.pointer("/result/returncode").and_then(Value::as_i64) != Some(0)
    {
        bail!(
            "container script failed: {task}\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    if !log.contains(&marker) {
        bail!(
            "container did not read authorized device node {node}:\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    d.wait_container_removed(&name, 90.0)?;
    wait_device_idle(d, device, 60.0)?;
    pass()
}

fn test_cancel_running_script(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    let name = format!("neu-box-submit-cancel-{}", unique_token());
    let marker = format!("container-ready-{}", unique_token());
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let payload = format!(
        "(exec 3<{}) 2>/dev/null && echo {} && sleep 300",
        shell_quote(&node),
        shell_quote(&marker)
    );
    let docker_command = [
        binary.clone(),
        "docker".to_string(),
        "run".to_string(),
        "--rm".to_string(),
        "--name".to_string(),
        name.clone(),
        "--device".to_string(),
        node,
        "--entrypoint".to_string(),
        "sh".to_string(),
        image,
        "-c".to_string(),
        payload,
    ]
    .iter()
    .map(|part| shell_quote(part))
    .collect::<Vec<_>>()
    .join(" ");
    let script = format!("#!/bin/bash\nset -e\n{docker_command}\n");
    let tempdir = d.tempdir.path().to_string_lossy().into_owned();
    let task_id = submit_script(
        d,
        &binary,
        &[
            "--device".to_string(),
            device.to_string(),
            "--workdir".to_string(),
            tempdir,
            "--script".to_string(),
            "-".to_string(),
        ],
        Some(&script),
    )?;
    let mut cancel_requested = false;
    let result: Result<()> = (|| {
        d.wait_task_running(&task_id, Some(60.0))?;
        d.wait_log_contains(&task_id, &marker, 60.0)?;
        let container_id = d.container_id_of(&name)?;
        let sandbox = d.wait_container_registered(&container_id, 30.0)?;
        let expected = format!("sbx_{}_{}.slice", d.user, task_id);
        if sandbox != expected {
            bail!("container registered to {sandbox}, expected task sandbox {expected}");
        }
        let _ = neubox_cli_env(
            d,
            &binary,
            &["cancel".to_string(), task_id.clone()],
            None,
            30.0,
        )?;
        cancel_requested = true;
        let task = d.wait_task(&task_id, Some(d.task_timeout.max(90.0)))?;
        if task_status(&task) != "cancelled" {
            bail!(
                "task should be cancelled after cancel: {task}\n{}",
                d.task_log_text(&task_id)?
                    .chars()
                    .take(2000)
                    .collect::<String>()
            );
        }
        d.wait_container_removed(&name, 90.0)?;
        wait_device_idle(d, device, 60.0)?;
        Ok(())
    })();
    if !cancel_requested {
        let ids = vec![task_id];
        let _ = d.delete_owned_tasks(&ids);
    }
    result?;
    pass()
}

fn test_submit_script_stops_container_preserved(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    let tag = unique_token();
    let name = format!("neu-box-submit-staged-{tag}");
    let marker = format!("staged-exec-ok-{tag}");
    let gate_dir = d.tempdir.path().join(format!("staged-gate-{tag}"));
    std::fs::create_dir_all(&gate_dir)?;
    let release_gate = gate_dir.join("continue");
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let mut container_id = String::new();
    let mut old_sandbox = String::new();
    d.with_task_sandbox(&[device], 0, 300, |d, sandbox| {
        old_sandbox = sandbox.to_string();
        let created = d.docker(
            &[
                "create",
                "--name",
                &name,
                "--annotation",
                &format!("sandbox_cgroup={sandbox}"),
                "--device",
                &node,
                "-v",
                &format!("{}:/neu-box-gate:ro", gate_dir.to_string_lossy()),
                "--entrypoint",
                "sh",
                &image,
                "-c",
                "sleep 300",
            ],
            180.0,
        )?;
        if created.returncode != Some(0) {
            bail!(
                "native docker create failed:\n{}",
                created.combined().chars().take(2000).collect::<String>()
            );
        }
        container_id = d.container_id_of(&name)?;
        d.wait_container_stopped(&name, 90.0)?;
        Ok(())
    })?;
    d.wait_sandbox_gone(&old_sandbox, 60.0)?;
    wait_device_idle(d, device, 60.0)?;
    let probe = format!(
        "(exec 3<{} ) 2>/dev/null || exit 41; echo {}; i=0; while [ \"$i\" -lt 60 ]; do [ -e /neu-box-gate/continue ] && exit 0; i=$((i+1)); sleep 1; done; exit 42",
        shell_quote(&node),
        shell_quote(&marker)
    );
    let start = [
        binary.clone(),
        "docker".to_string(),
        "start".to_string(),
        name.clone(),
    ]
    .iter()
    .map(|part| shell_quote(part))
    .collect::<Vec<_>>()
    .join(" ");
    let exec = [
        "docker".to_string(),
        "exec".to_string(),
        name.clone(),
        "sh".to_string(),
        "-c".to_string(),
        probe,
    ]
    .iter()
    .map(|part| shell_quote(part))
    .collect::<Vec<_>>()
    .join(" ");
    let stop = ["docker".to_string(), "stop".to_string(), name.clone()]
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!("#!/bin/bash\nset -e\n{start}\n{exec}\n{stop}\n");
    let tempdir = d.tempdir.path().to_string_lossy().into_owned();
    let task_id = submit_script(
        d,
        &binary,
        &[
            "--device".to_string(),
            device.to_string(),
            "--workdir".to_string(),
            tempdir,
            "--script".to_string(),
            "-".to_string(),
        ],
        Some(&script),
    )?;
    let bind_result: Result<()> = (|| {
        d.wait_task_running(&task_id, Some(60.0))?;
        d.wait_log_contains(&task_id, &marker, 60.0)?;
        let bound = d.wait_container_registered(&container_id, 30.0)?;
        let expected = format!("sbx_{}_{}.slice", d.user, task_id);
        if bound != expected {
            bail!("container {container_id} bound to {bound}, expected task sandbox {expected}");
        }
        Ok(())
    })();
    std::fs::write(&release_gate, "")?;
    bind_result?;
    let task = d.wait_task(&task_id, Some(d.task_timeout.max(90.0)))?;
    let log = d.task_log_text(&task_id)?;
    if task_status(&task) != "completed"
        || task.pointer("/result/returncode").and_then(Value::as_i64) != Some(0)
    {
        bail!(
            "stopped-container script failed: {task}\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    if !log.contains(&marker) {
        bail!(
            "docker exec could not read device node {node}:\n{}",
            log.chars().take(2000).collect::<String>()
        );
    }
    d.wait_container_stopped(&name, 90.0)?;
    d.wait_container_unregistered(&container_id, 90.0)?;
    if d.container_id_of(&name)? != container_id {
        bail!("existing container id changed after task ended");
    }
    wait_device_idle(d, device, 60.0)?;
    pass()
}

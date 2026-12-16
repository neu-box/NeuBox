use super::{neubox_cli_env, parse_task_id, pass, plain, require_client_binary, task_status};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{Deployment, TaskRequest, run_command_full, unique_token};
use anyhow::{Result, bail};

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "submit::client_submit_and_result",
            "submit",
            "client_submit_and_result",
            "real neubox submit/result for a zero-device task",
            test_client_submit_and_result,
        ),
        plain(
            "submit::client_cancel_queued_task",
            "submit",
            "client_cancel_queued_task",
            "real neubox cancel on a queued task leaves a cancelled record",
            test_client_cancel_queued,
        ),
        plain(
            "submit::client_cancel_running_task_releases_device",
            "submit",
            "client_cancel_running_task_releases_device",
            "real neubox cancel on a running task cancels it and releases the device",
            test_client_cancel_running,
        ),
        plain(
            "submit::client_interactive_terminal_commands_are_removed",
            "submit",
            "client_interactive_terminal_commands_are_removed",
            "removed interactive CLI commands fail locally and point users to submit",
            test_client_removed_commands,
        ),
    ]
}

fn require_client(d: &mut Deployment) -> Result<Option<String>> {
    Ok(Some(require_client_binary(d)?))
}

fn test_client_submit_and_result(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    d.require_idle(1)?;
    let marker = format!("neubox-client-{}", unique_token());
    let output = neubox_cli_env(
        d,
        &binary,
        &[
            "submit".to_string(),
            "--device-num".to_string(),
            "0".to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            format!("echo {marker}"),
        ],
        None,
        120.0,
    )?;
    let task_id = parse_task_id(&output)?;
    if !d.created_tasks.contains(&task_id) {
        d.created_tasks.push(task_id.clone());
    }
    let result = neubox_cli_env(
        d,
        &binary,
        &["result".to_string(), task_id.clone()],
        None,
        120.0,
    )?;
    if !result.contains(&marker) {
        bail!("neubox result did not include marker {marker}:\n{result}");
    }
    pass()
}

fn test_client_cancel_queued(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let blocker = d.submit(TaskRequest::new("sleep 30").device_ids(&[device]))?;
    d.wait_task_running(&blocker, None)?;
    let result: Result<()> = (|| {
        let output = neubox_cli_env(
            d,
            &binary,
            &[
                "submit".to_string(),
                "--devices".to_string(),
                device.to_string(),
                "--".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                "echo should-not-run".to_string(),
            ],
            None,
            120.0,
        )?;
        let queued = parse_task_id(&output)?;
        if !d.created_tasks.contains(&queued) {
            d.created_tasks.push(queued.clone());
        }
        let cancelled = neubox_cli_env(
            d,
            &binary,
            &["cancel".to_string(), queued.clone()],
            None,
            120.0,
        )?;
        let lowered = cancelled.to_ascii_lowercase();
        if !lowered.contains("cancel") && !cancelled.contains("取消") {
            bail!("neubox cancel output unclear: {cancelled}");
        }
        let status = neubox_cli_env(
            d,
            &binary,
            &["result".to_string(), queued.clone()],
            None,
            120.0,
        )?;
        if !status.contains("cancelled") {
            bail!("cancelled task result should contain cancelled:\n{status}");
        }
        Ok(())
    })();
    let blocker_ids = vec![blocker.clone()];
    let _ = d.delete_owned_tasks(&blocker_ids);
    let _ = d.wait_task(&blocker, None);
    result?;
    pass()
}

fn test_client_cancel_running(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let baseline = d.idle_devices()?;
    let device = d.require_idle(1)?[0];
    let output = neubox_cli_env(
        d,
        &binary,
        &[
            "submit".to_string(),
            "--devices".to_string(),
            device.to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "sleep 300".to_string(),
        ],
        None,
        120.0,
    )?;
    let task_id = parse_task_id(&output)?;
    if !d.created_tasks.contains(&task_id) {
        d.created_tasks.push(task_id.clone());
    }
    d.wait_task_running(&task_id, None)?;
    let cancelled = neubox_cli_env(
        d,
        &binary,
        &["cancel".to_string(), task_id.clone()],
        None,
        120.0,
    )?;
    if !cancelled.to_ascii_lowercase().contains("cancel") && !cancelled.contains("取消") {
        bail!("neubox cancel output unclear: {cancelled}");
    }
    let task = d.wait_task(&task_id, None)?;
    if task_status(&task) != "cancelled" {
        bail!(
            "cancelled task status={}, expected cancelled: {task}",
            task_status(&task)
        );
    }
    d.wait_idle_at_least(baseline, 60.0)?;
    if !d.idle_minors()?.contains(&device) {
        bail!("device {device} did not return to idle pool after CLI cancel");
    }
    pass()
}

fn test_client_removed_commands(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let cases: Vec<Vec<&str>> = vec![
        vec!["acquire", "--device-num", "1"],
        vec!["a"],
        vec!["shell", "--device-num", "1"],
        vec!["join", "sbx_user_1.slice"],
        vec!["j", "sbx_user_1.slice"],
        vec!["release"],
        vec!["r", "sbx_user_1.slice"],
        vec!["status"],
        vec!["st"],
    ];
    for args in cases {
        let mut argv = vec![binary.clone()];
        argv.extend(args.iter().map(|arg| (*arg).to_string()));
        let result = run_command_full(&argv, &super::neubox_env(d), None, 30.0, None)?;
        let output = format!("{}\n{}", result.stdout, result.stderr);
        if result.returncode == Some(0) || result.timed_out {
            bail!(
                "`neubox {}` unexpectedly succeeded (exit {:?}):\n{}",
                args.join(" "),
                result.returncode,
                output.chars().take(1000).collect::<String>()
            );
        }
        if !output.contains("已移除") || !output.contains("submit") {
            bail!(
                "`neubox {}` did not print removal/submit migration hint:\n{}",
                args.join(" "),
                output.chars().take(1000).collect::<String>()
            );
        }
    }
    pass()
}

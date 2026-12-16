use super::{
    container_prereqs, neubox_cli_env, pass, plain, require_client_binary, wait_device_idle,
};
use crate::runner::{TestOutcome, TestSpec};
use crate::support::{
    Deployment, Prerequisite, TaskRequest, run_command_full, shell_quote, unique_token,
};
use anyhow::{Result, bail};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;

pub fn registry() -> Vec<TestSpec> {
    vec![
        plain(
            "submit::client_docker_run_in_command_task_registers_and_sees_card",
            "submit",
            "client_docker_run_in_command_task_registers_and_sees_card",
            "neubox docker run inside command task injects annotation, registers and opens only its device",
            test_client_docker_run,
        ),
        plain(
            "submit::client_docker_run_refuses_without_sandbox",
            "submit",
            "client_docker_run_refuses_without_sandbox",
            "neubox docker run outside a task sandbox refuses instead of spawning bare container",
            test_client_docker_run_refused,
        ),
        plain(
            "submit::client_docker_start_in_new_command_task_rebinds_stopped_container",
            "submit",
            "client_docker_start_in_new_command_task_rebinds_stopped_container",
            "neubox docker start in a new task rebinds a stopped container without changing its id",
            test_client_docker_start_rebinds,
        ),
        plain(
            "submit::client_docker_status_and_restart_rebind_running_container",
            "submit",
            "client_docker_status_and_restart_rebind_running_container",
            "neubox docker status/restart rebind running container to a new task sandbox without losing state",
            test_client_docker_status_and_restart,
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

fn docker_run_args(name: &str, node: &str, image: &str, command: &str) -> Vec<String> {
    vec![
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--device".to_string(),
        node.to_string(),
        "--entrypoint".to_string(),
        "sh".to_string(),
        image.to_string(),
        "-c".to_string(),
        command.to_string(),
    ]
}

fn command(binary: &str, args: &[String]) -> String {
    let mut parts = vec![binary.to_string(), "docker".to_string()];
    parts.extend(args.iter().cloned());
    parts
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

fn assert_open(
    d: &Deployment,
    reference: &str,
    node: &str,
    expect_ok: bool,
    context: &str,
) -> Result<()> {
    let script = format!("(exec 3<{node}) 2>/dev/null && echo OK || echo DENIED");
    let probe = d.docker(&["exec", reference, "sh", "-c", &script], 60.0)?;
    let verdict = probe.stdout.trim();
    if expect_ok {
        if verdict != "OK" {
            bail!(
                "{context}, but container could not open {node}: verdict={verdict:?} rc={:?} output={}",
                probe.returncode,
                probe.stdout.chars().take(300).collect::<String>()
            );
        }
    } else if verdict.contains("OK") {
        bail!(
            "{context}, but container opened {node}: verdict={verdict:?} output={}",
            probe.stdout.chars().take(300).collect::<String>()
        );
    }
    Ok(())
}

fn fields(output: &str) -> HashMap<String, String> {
    let pattern = Regex::new(r"(?m)^([a-z_]+):[ \t]+([^\r\n]+)$").unwrap();
    pattern
        .captures_iter(output)
        .filter_map(|captures| {
            Some((
                captures.get(1)?.as_str().to_string(),
                captures.get(2)?.as_str().to_string(),
            ))
        })
        .collect()
}

fn sandbox_of(map: &HashMap<String, String>, key: &str) -> String {
    map.get(key).cloned().unwrap_or_default()
}

fn test_client_docker_run(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let other = d.idle_minors()?.into_iter().find(|minor| *minor != device);
    let node = d.device_node(device)?;
    let name = format!("neu-box-client-{}", unique_token());
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let run = command(&binary, &docker_run_args(&name, &node, &image, "sleep 600"));
    let task_id = d.submit(TaskRequest::new(format!("{run}\nsleep 600")).device_ids(&[device]))?;
    let sandbox = format!("sbx_{}_{}.slice", d.user, task_id);
    let outcome: Result<()> = (|| {
        d.wait_task_running(&task_id, None)?;
        let container_id = d.container_id_of(&name)?;
        if d.wait_container_registered(&container_id, 60.0)? != sandbox {
            bail!("container did not register to task sandbox {sandbox}");
        }
        let annotations = d.docker(
            &[
                "inspect",
                "-f",
                "{{index .HostConfig.Annotations \"sandbox_cgroup\"}}",
                &name,
            ],
            60.0,
        )?;
        if annotations.returncode != Some(0) {
            bail!(
                "inspect annotations failed: {}",
                annotations.stderr.chars().take(500).collect::<String>()
            );
        }
        if annotations.stdout.trim() != sandbox {
            bail!(
                "container annotation is {:?}, expected {sandbox:?}",
                annotations.stdout.trim()
            );
        }
        assert_open(
            d,
            &name,
            &node,
            true,
            &format!("task sandbox {sandbox} holds device {device}"),
        )?;
        if let Some(other) = other {
            let other_node = d.device_node(other)?;
            assert_open(
                d,
                &name,
                &other_node,
                false,
                &format!("task sandbox {sandbox} only holds {device}, device {other} is idle"),
            )?;
        }
        Ok(())
    })();
    let _ = d.cancel_owned_entry(&task_id);
    let _ = d.wait_task(&task_id, None);
    let _ = d.wait_container_stopped(&name, 90.0);
    let _ = d.wait_sandbox_gone(&sandbox, 60.0);
    d.remove_container(&name);
    outcome?;
    wait_device_idle(d, device, 60.0)?;
    pass()
}

fn test_client_docker_run_refused(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let argv = vec![
        binary,
        "docker".to_string(),
        "run".to_string(),
        "--rm".to_string(),
        "--entrypoint".to_string(),
        "true".to_string(),
        image,
    ];
    let result = run_command_full(&argv, &super::neubox_env(d), None, 120.0, None)?;
    let output = format!("{}\n{}", result.stdout, result.stderr);
    if result.returncode == Some(0) || result.timed_out {
        bail!(
            "neubox docker run outside sandbox unexpectedly succeeded (exit {:?}):\n{}",
            result.returncode,
            output.chars().take(1000).collect::<String>()
        );
    }
    if !output.contains("submit") || !output.contains("沙盒") {
        bail!(
            "error does not explain submitting in a command task:\n{}",
            output.chars().take(1000).collect::<String>()
        );
    }
    pass()
}

fn test_client_docker_start_rebinds(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let device = d.require_idle(1)?[0];
    let node = d.device_node(device)?;
    let name = format!("neu-box-client-{}", unique_token());
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let run = command(&binary, &docker_run_args(&name, &node, &image, "sleep 600"));
    let setup_task = d.submit(TaskRequest::new(run).device_ids(&[device]))?;
    d.wait_task(&setup_task, None)?;
    let old_sandbox = format!("sbx_{}_{}.slice", d.user, setup_task);
    d.wait_sandbox_gone(&old_sandbox, 60.0)?;
    d.wait_container_stopped(&name, 90.0)?;
    let container_id = d.container_id_of(&name)?;
    let annotation = d.docker(
        &[
            "inspect",
            "-f",
            "{{index .HostConfig.Annotations \"sandbox_cgroup\"}}",
            &name,
        ],
        60.0,
    )?;
    if annotation.stdout.trim() != old_sandbox {
        bail!(
            "initial annotation is {:?}, expected old sandbox {old_sandbox:?}",
            annotation.stdout.trim()
        );
    }
    let start = command(&binary, &["start".to_string(), name.clone()]);
    let task_id =
        d.submit(TaskRequest::new(format!("{start}\nsleep 600")).device_ids(&[device]))?;
    let new_sandbox = format!("sbx_{}_{}.slice", d.user, task_id);
    let outcome: Result<()> = (|| {
        d.wait_task_running(&task_id, None)?;
        if d.wait_container_registered(&container_id, 60.0)? != new_sandbox {
            bail!("container was not bound to new task sandbox {new_sandbox}");
        }
        if d.container_id_of(&name)? != container_id {
            bail!("rebinding changed container id; writable layer must be preserved");
        }
        let after_annotation = d.docker(
            &[
                "inspect",
                "-f",
                "{{index .HostConfig.Annotations \"sandbox_cgroup\"}}",
                &name,
            ],
            60.0,
        )?;
        if after_annotation.stdout.trim() != old_sandbox {
            bail!("annotation was rewritten during rebind");
        }
        assert_open(
            d,
            &name,
            &node,
            true,
            &format!("after rebind container should open device {device} from {new_sandbox}"),
        )?;
        Ok(())
    })();
    let _ = d.cancel_owned_entry(&task_id);
    let _ = d.wait_task(&task_id, None);
    let _ = d.wait_container_stopped(&name, 90.0);
    let _ = d.wait_sandbox_gone(&new_sandbox, 60.0);
    d.remove_container(&name);
    outcome?;
    wait_device_idle(d, device, 60.0)?;
    pass()
}

fn test_client_docker_status_and_restart(d: &mut Deployment) -> Result<TestOutcome> {
    let Some(binary) = require_client(d)? else {
        return super::pass();
    };
    let Some(image) = require_image(d)? else {
        return super::pass();
    };
    let devices = d.require_idle(2)?;
    let (device_a, device_b) = (devices[0], devices[1]);
    let node_a = d.device_node(device_a)?;
    let node_b = d.device_node(device_b)?;
    let name = format!("neu-box-client-{}", unique_token());
    if !d.created_containers.contains(&name) {
        d.created_containers.push(name.clone());
    }
    let run_args = vec![
        "-d".to_string(),
        "--name".to_string(),
        name.clone(),
        "--device".to_string(),
        node_a.clone(),
        "--device".to_string(),
        node_b.clone(),
        "--entrypoint".to_string(),
        "sh".to_string(),
        image,
        "-c".to_string(),
        "sleep 600".to_string(),
    ];
    let run = command(&binary, &run_args);
    let task_a = d.submit(TaskRequest::new(format!("{run}\nsleep 600")).device_ids(&[device_a]))?;
    let sandbox_a = format!("sbx_{}_{}.slice", d.user, task_a);
    let mut task_b: Option<String> = None;
    let mut sandbox_b: Option<String> = None;
    let outcome: Result<()> = (|| {
        d.wait_task_running(&task_a, None)?;
        let container_id = d.container_id_of(&name)?;
        if d.wait_container_registered(&container_id, 60.0)? != sandbox_a {
            bail!("container did not register to sandbox {sandbox_a}");
        }
        let status_output = neubox_cli_env(
            d,
            &binary,
            &["docker".to_string(), "status".to_string(), name.clone()],
            None,
            120.0,
        )?;
        let status_a = fields(&status_output);
        if sandbox_of(&status_a, "sandbox") != sandbox_a
            || status_a.get("managed").map(String::as_str) != Some("yes")
        {
            bail!("running container status did not report original sandbox: {status_a:?}");
        }
        assert_open(
            d,
            &name,
            &node_a,
            true,
            &format!("sandbox {sandbox_a} should open device {device_a}"),
        )?;
        assert_open(
            d,
            &name,
            &node_b,
            false,
            &format!("sandbox {sandbox_a} should not open device {device_b}"),
        )?;
        let rejected = run_command_full(
            &[
                binary.clone(),
                "docker".to_string(),
                "exec".to_string(),
                name.clone(),
                "sh".to_string(),
            ],
            &super::neubox_env(d),
            None,
            30.0,
            None,
        )?;
        if rejected.returncode == Some(0) || rejected.timed_out {
            bail!(
                "neubox docker exec should be rejected (exit {:?})",
                rejected.returncode
            );
        }
        if !rejected.stderr.contains("docker exec") {
            bail!("rejection did not mention docker exec: {}", rejected.stderr);
        }
        let current = d.sandbox_of_container(&container_id)?.json()?;
        if current.get("sandbox_name").and_then(Value::as_str) != Some(sandbox_a.as_str()) {
            bail!("rejected exec changed container authorization: {current}");
        }
        let restart = command(&binary, &["restart".to_string(), name.clone()]);
        let next_task =
            d.submit(TaskRequest::new(format!("{restart}\nsleep 600")).device_ids(&[device_b]))?;
        let next_sandbox = format!("sbx_{}_{}.slice", d.user, next_task);
        task_b = Some(next_task.clone());
        sandbox_b = Some(next_sandbox.clone());
        d.wait_task_running(&next_task, None)?;
        if d.wait_container_registered(&container_id, 60.0)? != next_sandbox {
            bail!("restart did not bind container to new task sandbox {next_sandbox}");
        }
        if d.container_id_of(&name)? != container_id {
            bail!("restart changed container id");
        }
        let rebound_output = neubox_cli_env(
            d,
            &binary,
            &["docker".to_string(), "status".to_string(), name.clone()],
            None,
            120.0,
        )?;
        let rebound = fields(&rebound_output);
        if rebound.get("container_state").map(String::as_str) != Some("running")
            || sandbox_of(&rebound, "sandbox") != next_sandbox
        {
            bail!("restart status did not report new sandbox: {rebound:?}");
        }
        assert_open(
            d,
            &name,
            &node_a,
            false,
            &format!("after restart to {next_sandbox}, old device {device_a} should be denied"),
        )?;
        assert_open(
            d,
            &name,
            &node_b,
            true,
            &format!("after restart to {next_sandbox}, new device {device_b} should open"),
        )?;
        let _ = d.cancel_owned_entry(&task_a);
        let _ = d.wait_task(&task_a, None);
        d.wait_sandbox_gone(&sandbox_a, 60.0)?;
        let still = d.sandbox_of_container(&container_id)?.json()?;
        if still.get("sandbox_name").and_then(Value::as_str) != Some(next_sandbox.as_str()) {
            bail!("cancelling old task cleared new container registration: {still}");
        }
        assert_open(
            d,
            &name,
            &node_b,
            true,
            "new task sandbox authorization should remain after cancelling old task",
        )?;
        Ok(())
    })();
    for (task_id, sandbox) in [
        (task_b.as_ref(), sandbox_b.as_ref()),
        (Some(&task_a), Some(&sandbox_a)),
    ] {
        if let Some(task_id) = task_id {
            let _ = d.cancel_owned_entry(task_id);
            let _ = d.wait_task(task_id, None);
        }
        if let Some(sandbox) = sandbox {
            let _ = d.wait_sandbox_gone(sandbox, 60.0);
        }
    }
    let _ = d.wait_container_stopped(&name, 90.0);
    d.remove_container(&name);
    outcome?;
    wait_device_idle(d, device_a, 60.0)?;
    wait_device_idle(d, device_b, 60.0)?;
    pass()
}

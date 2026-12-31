use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::bpf;
use crate::context::Context;
use crate::devfs::device_major;
use crate::protection::{self, ReservationLookupFn, ReservationLookupResult};
use crate::system::{self, sanitize_execution_environment};

const SANDBOX_EXECUTABLE_ENV: &str = "NEU_BOX_SANDBOX_EXECUTABLE";
const DEFAULT_SANDBOX_EXECUTABLE: &str = "/usr/libexec/neu-box/neu-box-sandbox";
const NATIVE_TIMEOUT_SECONDS: f64 = 30.0;

fn native_path(ctx: &Context) -> std::path::PathBuf {
    system::config_path(
        ctx.env.as_ref(),
        ctx.fs.as_ref(),
        SANDBOX_EXECUTABLE_ENV,
        DEFAULT_SANDBOX_EXECUTABLE,
    )
}

fn run_native(ctx: &Context, args: &[String]) -> Result<system::CommandOutput, system::RunError> {
    let native = native_path(ctx);
    let mut command_args = Vec::new();
    let object_path = native.parent().map(|parent| parent.join("device_block.o"));
    if let Some(object_path) = object_path
        && let Ok(stat) = ctx.fs.stat(&object_path)
        && stat.is_file()
    {
        command_args.push("--bpf-object".to_string());
        command_args.push(object_path.to_string_lossy().into_owned());
    }
    command_args.extend(args.iter().cloned());
    let environment = sanitize_execution_environment(
        &ctx.env.vars(),
        ctx.env.as_ref(),
        ctx.private_library_dirs.as_deref(),
        ctx.fs.as_ref(),
    );
    ctx.runner.run(
        &native,
        &command_args,
        &environment,
        Duration::from_secs_f64(NATIVE_TIMEOUT_SECONDS),
    )
}

fn protected_tuples(protected: &[String]) -> Result<Vec<(u32, u32)>> {
    let mut result = Vec::new();
    for device in protected {
        let Some((major_text, minor_text)) = device.split_once(':') else {
            bail!("非法保护设备号: {:?}", device);
        };
        let major = major_text
            .parse::<u32>()
            .map_err(|_| anyhow::anyhow!("非法保护设备号: {:?}", device))?;
        let minor = minor_text
            .parse::<u32>()
            .map_err(|_| anyhow::anyhow!("非法保护设备号: {:?}", device))?;
        result.push((major, minor));
    }
    Ok(result)
}

fn policy_arguments_for_major(ctx: &Context, major: Option<u32>) -> Result<Vec<String>> {
    let protected = protection::protected_devices(ctx)?;
    let tuples = protected_tuples(&protected)?;
    bpf::native_arguments(ctx, major, tuples)
}

pub(crate) fn policy_args(ctx: &Context) -> Result<Vec<String>> {
    let major = device_major(ctx)?;
    policy_arguments_for_major(ctx, major)
}

fn reserved_devices_for_owner(
    ctx: &Context,
    name: &str,
    cgroup_id: u64,
) -> Result<HashSet<String>> {
    let args = vec!["status".to_string(), name.to_string()];
    let output = run_native(ctx, &args).map_err(|error| {
        anyhow::anyhow!(
            "执行 native sandbox status 失败: {}",
            display_run_error(&error)
        )
    })?;
    if output.status != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("读取沙盒 {} 的 native 预留失败: {}", name, stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut reserved = HashSet::new();
    let mut in_section = false;
    for raw in stdout.lines() {
        let line = raw.trim();
        if line == "[reserved_devices]" {
            in_section = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_section = false;
            continue;
        }
        if !in_section || !line.contains("-> cgroup ") {
            continue;
        }
        let Some((device_text, owner_text)) = line.split_once("-> cgroup ") else {
            continue;
        };
        let Ok(owner) = owner_text.trim().parse::<i128>() else {
            continue;
        };
        if owner == cgroup_id as i128 {
            reserved.insert(device_text.trim().to_string());
        }
    }
    Ok(reserved)
}

fn display_run_error(error: &system::RunError) -> String {
    match error {
        system::RunError::Io(message) => message.clone(),
        system::RunError::Timeout => "timeout".to_string(),
    }
}

fn reservation_evidence(ctx: &Context, name: &str, cgroup_id: u64) -> ReservationLookupResult {
    reserved_devices_for_owner(ctx, name, cgroup_id).map_err(|error| error.to_string())
}

pub(crate) fn load_bpf(ctx: &Context) -> Result<()> {
    let major = device_major(ctx)?;
    let protected = protection::protected_devices(ctx)?;
    if major.is_none() {
        return Ok(());
    }
    let lookup = |name: &str, cgroup_id: u64| reservation_evidence(ctx, name, cgroup_id);
    let lookup_ref: ReservationLookupFn<'_> = &lookup;
    if !protected.is_empty() {
        protection::verify_protected_pool(ctx, &protected, "加载保护池前", Some(lookup_ref))?;
    }
    let mut args = policy_arguments_for_major(ctx, major)?;
    args.push("load".to_string());
    let output = run_native(ctx, &args).map_err(|error| {
        anyhow::anyhow!(
            "执行 native sandbox load 失败: {}",
            display_run_error(&error)
        )
    })?;
    if output.status != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("加载 sandbox BPF 失败: {}", stderr.trim());
    }
    if !protected.is_empty() {
        protection::verify_protected_pool(ctx, &protected, "保护池生效后", Some(lookup_ref))?;
    }
    Ok(())
}

fn filesystem_sandbox_names(ctx: &Context) -> Vec<String> {
    let mut names = BTreeSet::new();
    let Ok(entries) = ctx.fs.read_dir(&ctx.cfg.cgroup_root) else {
        return Vec::new();
    };
    for entry in entries {
        let path = ctx.cfg.cgroup_root.join(&entry);
        let Ok(stat) = ctx.fs.stat(&path) else {
            continue;
        };
        if !stat.is_dir() {
            continue;
        }
        let Some(candidate) = entry.strip_prefix("sandbox_") else {
            continue;
        };
        if candidate.starts_with("sbx_") && candidate.ends_with(".slice") {
            names.insert(candidate.to_string());
        }
    }
    names.into_iter().collect()
}

fn filesystem_names_direct(ctx: &Context) -> Vec<String> {
    filesystem_sandbox_names(ctx)
}

pub(crate) fn list_sandboxes_via_native(ctx: &Context) -> Vec<String> {
    let mut names: BTreeSet<String> = filesystem_names_direct(ctx).into_iter().collect();
    let args = vec!["list".to_string()];
    let output = match run_native(ctx, &args) {
        Ok(output) => output,
        Err(_) => return names.into_iter().collect(),
    };
    if output.status != 0 {
        return names.into_iter().collect();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if !trimmed.is_empty() {
        for line in trimmed.split('\n') {
            if line.is_empty() || line == "(无)" {
                continue;
            }
            names.insert(line.to_string());
        }
    }
    names.into_iter().collect()
}

pub(crate) fn active_sandbox_count(ctx: &Context) -> i64 {
    list_sandboxes_via_native(ctx).len() as i64
}

pub(crate) fn _unused_path(_: &Path) {}

pub(crate) fn protection_command(
    ctx: &Context,
    change: Option<(&str, bool)>,
) -> Result<Vec<String>> {
    let mut args = if change.is_some() {
        policy_args(ctx)?
    } else {
        Vec::new()
    };
    args.push("protection".into());
    if let Some((id, add)) = change {
        args.push(if add { "add" } else { "remove" }.into());
        args.push(id.to_owned());
    }
    let output = run_native(ctx, &args)
        .map_err(|e| anyhow::anyhow!("保护卡操作失败: {}", display_run_error(&e)))?;
    if output.status != 0 {
        bail!(
            "保护卡操作失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
    Ok(std::str::from_utf8(&output.stdout)?
        .lines()
        .map(String::from)
        .collect())
}

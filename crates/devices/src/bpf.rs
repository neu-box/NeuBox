use std::collections::BTreeSet;

use anyhow::{Result, bail};

use crate::context::Context;
use crate::system::{EnvProvider, strip_env_text};

pub(crate) type PolicyLists = (Vec<u32>, Vec<(u32, u32)>, Vec<(u32, u32)>);
pub(crate) type MajorShared = (Vec<u32>, Vec<(u32, u32)>);

pub(crate) const MAX_MANAGED_MAJORS: usize = 16;
pub(crate) const MAX_SHARED_DEVICES: usize = 16;
pub(crate) const MAX_PROTECTED_DEVICES: usize = 16;

pub(crate) const EXTRA_MAJORS_ENV: &str = "NEU_BOX_BPF_EXTRA_MAJORS";
pub(crate) const SHARED_DEVICES_ENV: &str = "NEU_BOX_BPF_SHARED_DEVICES";
pub(crate) const PROTECTED_DEVICES_ENV: &str = "NEU_BOX_PROTECTED_DEVICES";

const DEFAULT_EXTRA_MAJORS: &str = "195";
const DEFAULT_SHARED_DEVICES: &str = "195:255";

fn configured_text(env: &dyn EnvProvider, name: &str, default: &str) -> String {
    match env.get(name) {
        None => default.to_string(),
        Some(raw) => strip_env_text(&raw),
    }
}

fn tokens(text: &str) -> Vec<String> {
    text.replace(',', " ")
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .map(|token| token.to_string())
        .collect()
}

fn parse_python_decimal(text: &str) -> Option<i128> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (sign, digits) = match trimmed.as_bytes()[0] {
        b'+' => (1i128, &trimmed[1..]),
        b'-' => (-1i128, &trimmed[1..]),
        _ => (1i128, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let bytes = digits.as_bytes();
    let mut cleaned = String::with_capacity(digits.len());
    for (index, byte) in bytes.iter().enumerate() {
        if byte.is_ascii_digit() {
            cleaned.push(*byte as char);
        } else if *byte == b'_' {
            let prev_digit = index > 0 && bytes[index - 1].is_ascii_digit();
            let next_digit = index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit();
            if !prev_digit || !next_digit {
                return None;
            }
        } else {
            return None;
        }
    }
    if cleaned.is_empty() {
        return None;
    }
    let value = cleaned.parse::<i128>().ok()?;
    Some(sign * value)
}

fn parse_uint32(text: &str, description: &str) -> Result<u32> {
    let Some(value) = parse_python_decimal(text) else {
        bail!("非法{description}: {:?}", text);
    };
    if value < 0 || value > u32::MAX as i128 {
        bail!("{description}超出 uint32 范围: {:?}", text);
    }
    Ok(value as u32)
}

pub(crate) fn parse_majors(text: &str) -> Result<Vec<u32>> {
    let mut majors = Vec::new();
    for token in tokens(text) {
        let major = parse_uint32(&token, "受管 major ")?;
        if major == 0 {
            bail!(
                "{EXTRA_MAJORS_ENV} 不接受 0（0 表示没有受管设备）；\
                 关闭额外受管 major 请显式留空"
            );
        }
        majors.push(major);
    }
    Ok(majors)
}

pub(crate) fn parse_shared_devices(text: &str) -> Result<Vec<(u32, u32)>> {
    let mut devices = Vec::new();
    for token in tokens(text) {
        if token.matches(':').count() != 1 {
            bail!("非法共享设备（需要精确 major:minor）: {:?}", token);
        }
        let (major_text, minor_text) = token.split_once(':').unwrap();
        let major = parse_uint32(major_text, "共享设备 major ")?;
        let minor = parse_uint32(minor_text, "共享设备 minor ")?;
        if major == 0 {
            bail!(
                "{SHARED_DEVICES_ENV} 不接受 major 0: {:?}；\
                 关闭共享例外请显式留空",
                token
            );
        }
        devices.push((major, minor));
    }
    Ok(devices)
}

pub(crate) fn normalize(
    majors: Vec<u32>,
    shared: Vec<(u32, u32)>,
    protected: Vec<(u32, u32)>,
) -> Result<PolicyLists> {
    let normalized_majors: Vec<u32> = majors
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let normalized_shared: Vec<(u32, u32)> = shared
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let normalized_protected: Vec<(u32, u32)> = protected
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if normalized_majors.len() > MAX_MANAGED_MAJORS {
        bail!(
            "受管 major 超过上限 {MAX_MANAGED_MAJORS} 项: 实际 {} 项 ({:?})",
            normalized_majors.len(),
            normalized_majors
        );
    }
    if normalized_shared.len() > MAX_SHARED_DEVICES {
        bail!(
            "共享设备超过上限 {MAX_SHARED_DEVICES} 项: 实际 {} 项 ({:?})",
            normalized_shared.len(),
            normalized_shared
        );
    }
    if normalized_protected.len() > MAX_PROTECTED_DEVICES {
        bail!(
            "保护设备超过上限 {MAX_PROTECTED_DEVICES} 项: 实际 {} 项 ({:?})",
            normalized_protected.len(),
            normalized_protected
        );
    }
    let managed: BTreeSet<u32> = normalized_majors.iter().copied().collect();
    let shared_set: BTreeSet<(u32, u32)> = normalized_shared.iter().copied().collect();
    for (major, minor) in &normalized_protected {
        if !managed.contains(major) {
            bail!("保护设备的 major 不在受管清单内，BPF 不会拦截: {major}:{minor}");
        }
        if shared_set.contains(&(*major, *minor)) {
            bail!("保护设备同时被声明为共享设备，保护会被绕过: {major}:{minor}");
        }
    }
    Ok((normalized_majors, normalized_shared, normalized_protected))
}

pub(crate) fn full_policy(
    ctx: &Context,
    discovered_major: Option<u32>,
    protected_devices: Vec<(u32, u32)>,
) -> Result<PolicyLists> {
    let mut majors = parse_majors(&configured_text(
        ctx.env.as_ref(),
        EXTRA_MAJORS_ENV,
        DEFAULT_EXTRA_MAJORS,
    ))?;
    let shared = parse_shared_devices(&configured_text(
        ctx.env.as_ref(),
        SHARED_DEVICES_ENV,
        DEFAULT_SHARED_DEVICES,
    ))?;
    if let Some(major) = discovered_major
        && major != 0
    {
        majors.push(major);
    }
    normalize(majors, shared, protected_devices)
}

pub(crate) fn policy(ctx: &Context, discovered_major: Option<u32>) -> Result<MajorShared> {
    let (majors, shared, _protected) = full_policy(ctx, discovered_major, Vec::new())?;
    Ok((majors, shared))
}

pub(crate) fn native_arguments(
    ctx: &Context,
    discovered_major: Option<u32>,
    protected_devices: Vec<(u32, u32)>,
) -> Result<Vec<String>> {
    let (majors, shared, protected) = full_policy(ctx, discovered_major, protected_devices)?;
    let mut arguments = vec![
        "--managed-majors".to_string(),
        majors
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(","),
        "--shared-devices".to_string(),
        shared
            .iter()
            .map(|(major, minor)| format!("{major}:{minor}"))
            .collect::<Vec<_>>()
            .join(","),
    ];
    if !protected.is_empty() {
        arguments.push("--protected-devices".to_string());
        arguments.push(
            protected
                .iter()
                .map(|(major, minor)| format!("{major}:{minor}"))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    Ok(arguments)
}

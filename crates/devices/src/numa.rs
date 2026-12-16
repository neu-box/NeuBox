use std::collections::HashMap;

use crate::context::Context;

fn is_hex_slice(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn valid_full_bdf(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 12
        && is_hex_slice(&bytes[0..4])
        && bytes[4] == b':'
        && is_hex_slice(&bytes[5..7])
        && bytes[7] == b':'
        && is_hex_slice(&bytes[8..10])
        && bytes[10] == b'.'
        && (b'0'..=b'7').contains(&bytes[11])
}

fn is_short_bdf(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 7
        && is_hex_slice(&bytes[0..2])
        && bytes[2] == b':'
        && is_hex_slice(&bytes[3..5])
        && bytes[5] == b'.'
        && (b'0'..=b'7').contains(&bytes[6])
}

pub(crate) fn normalize_bdf(value: Option<&str>) -> Option<String> {
    let value = value?;
    let mut text = value.trim().to_lowercase();
    while let Some(rest) = text.strip_prefix("00000000:") {
        text = rest.to_string();
    }
    if valid_full_bdf(&text) {
        return Some(text);
    }
    if is_short_bdf(&text) {
        return Some(format!("0000:{text}"));
    }
    None
}

pub(crate) fn bdf_from_sysfs(ctx: &Context, device: &str) -> Option<String> {
    let path = ctx
        .cfg
        .sys_root
        .join("dev")
        .join("char")
        .join(device)
        .join("device");
    let resolved = ctx.fs.canonicalize(&path).ok()?;
    let name = resolved.file_name()?.to_string_lossy();
    if valid_full_bdf(&name) {
        Some(name.into_owned())
    } else {
        None
    }
}

pub(crate) fn numa_node_for_bdf(ctx: &Context, bdf: &str) -> Option<i64> {
    let canonical = normalize_bdf(Some(bdf))?;
    let path = ctx
        .cfg
        .sys_root
        .join("bus")
        .join("pci")
        .join("devices")
        .join(&canonical)
        .join("numa_node");
    let raw = ctx.fs.read(&path).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let text = text.trim();
    let node = text.parse::<i64>().ok()?;
    if node >= 0 { Some(node) } else { None }
}

pub(crate) fn device_numa_node(
    ctx: &Context,
    device: &str,
    vendor_bdf: Option<&str>,
) -> Option<i64> {
    let mut bdfs = Vec::new();
    bdfs.push(bdf_from_sysfs(ctx, device));
    if let Some(bdf) = vendor_bdf
        && !bdf.is_empty()
    {
        bdfs.push(Some(bdf.to_string()));
    }
    for bdf in bdfs.into_iter().flatten() {
        if bdf.is_empty() {
            continue;
        }
        if let Some(node) = numa_node_for_bdf(ctx, &bdf) {
            return Some(node);
        }
    }
    None
}

pub(crate) fn device_numa_nodes(
    ctx: &Context,
    devices: &[String],
    vendor_bdf: &HashMap<String, String>,
) -> HashMap<String, Option<i64>> {
    let mut result = HashMap::new();
    for device in devices {
        if let Some(cached) = ctx.numa_cache.lock().unwrap().get(device).copied() {
            result.insert(device.clone(), Some(cached));
            continue;
        }
        let node = device_numa_node(ctx, device, vendor_bdf.get(device).map(String::as_str));
        if let Some(node) = node {
            ctx.numa_cache.lock().unwrap().insert(device.clone(), node);
        }
        result.insert(device.clone(), node);
    }
    result
}

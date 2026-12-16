use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::context::Context;
use crate::devfs::{discover_nodes, info_script_data};
use crate::numa::normalize_bdf;

const MAX_ID: i64 = 0xFFFF_FFFF;

fn parse_id(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    match value {
        Value::Bool(_) | Value::Null => None,
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                if (0..=MAX_ID).contains(&value) {
                    Some(value)
                } else {
                    None
                }
            } else if let Some(value) = number.as_u64() {
                if value <= MAX_ID as u64 {
                    Some(value as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let value = trimmed.parse::<u64>().ok()?;
            if value <= MAX_ID as u64 {
                Some(value as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn entry_minor(entry: &Value) -> Option<i64> {
    let object = entry.as_object()?;
    if object.get("identity_ambiguous") == Some(&Value::Bool(true)) {
        return None;
    }
    let has_minor = object
        .get("minor")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    let has_npu = object
        .get("npu_id")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    if !has_minor && !has_npu {
        return None;
    }
    let minor = if has_minor {
        parse_id(object.get("minor"))
    } else {
        None
    };
    let npu = if has_npu {
        parse_id(object.get("npu_id"))
    } else {
        None
    };
    if has_minor && minor.is_none() {
        return None;
    }
    if has_npu && npu.is_none() {
        return None;
    }
    if let (Some(minor), Some(npu)) = (minor, npu)
        && minor != npu
    {
        return None;
    }
    if object.get("mapping_certain") == Some(&Value::Bool(false)) {
        return None;
    }
    if let Some(minor) = minor {
        return Some(minor);
    }
    if object.get("mapping_certain") == Some(&Value::Bool(true)) {
        npu
    } else {
        None
    }
}

pub(crate) fn pci_bus_ids(ctx: &Context) -> HashMap<String, String> {
    if let Some(cached) = ctx.vendor_cache.lock().unwrap().clone() {
        return cached;
    }

    let Some(data) = info_script_data(ctx, 10.0, true) else {
        return HashMap::new();
    };
    if !data.is_object() {
        return HashMap::new();
    }
    let entries = match data.get("devices") {
        Some(Value::Array(entries)) if !entries.is_empty() => entries,
        _ => return HashMap::new(),
    };
    let managed = discover_nodes(ctx);

    let mut by_minor: HashMap<String, String> = HashMap::new();
    let mut conflicts: HashSet<String> = HashSet::new();
    let mut bdf_owners: HashMap<String, HashSet<String>> = HashMap::new();
    for entry in entries {
        if !entry.is_object() {
            continue;
        }
        let Some(minor) = entry_minor(entry) else {
            continue;
        };
        let bdf = entry
            .get("pci_bus_id")
            .and_then(Value::as_str)
            .and_then(|value| normalize_bdf(Some(value)));
        let Some(bdf) = bdf else {
            continue;
        };
        let key = minor.to_string();
        if let Some(previous) = by_minor.get(&key) {
            if previous != &bdf {
                conflicts.insert(key.clone());
            }
        } else {
            by_minor.insert(key.clone(), bdf.clone());
        }
        bdf_owners.entry(bdf).or_default().insert(key);
    }
    for owners in bdf_owners.values() {
        if owners.len() > 1 {
            for owner in owners {
                conflicts.insert(owner.clone());
            }
        }
    }

    let mut mapping = HashMap::new();
    for device in &managed {
        let Some((_, minor_text)) = device.split_once(':') else {
            continue;
        };
        let Ok(minor) = minor_text.parse::<i64>() else {
            continue;
        };
        let key = minor.to_string();
        if conflicts.contains(&key) {
            continue;
        }
        if let Some(bdf) = by_minor.get(&key) {
            mapping.insert(device.clone(), bdf.clone());
        }
    }
    if !managed.is_empty() && mapping.len() == managed.len() && conflicts.is_empty() {
        *ctx.vendor_cache.lock().unwrap() = Some(mapping.clone());
    }
    mapping
}

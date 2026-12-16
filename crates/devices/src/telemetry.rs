use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::context::Context;
use crate::db;
use crate::devfs::{self, info_script_data, scan_nodes};
use crate::numa;
use crate::protection;
use crate::system::{env_text, wall_time};

pub(crate) const CACHE_TTL_SECONDS: f64 = 8.0;
pub(crate) const SCRIPT_TIMEOUT_SECONDS: f64 = 3.0;
pub(crate) const SCRIPT_TIMEOUT_ENV: &str = "NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT";
pub(crate) const MIN_SCRIPT_TIMEOUT_SECONDS: f64 = 1.0;
pub(crate) const MAX_SCRIPT_TIMEOUT_SECONDS: f64 = 30.0;
const WAIT_MARGIN_SECONDS: f64 = 2.0;

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct TelemetryConfigError(pub String);

pub(crate) fn configured_script_timeout_seconds(
    ctx: &Context,
) -> std::result::Result<f64, TelemetryConfigError> {
    let default = format!("{SCRIPT_TIMEOUT_SECONDS:?}");
    let raw = env_text(ctx.env.as_ref(), SCRIPT_TIMEOUT_ENV, &default);
    let value = raw.parse::<f64>().map_err(|_| {
        TelemetryConfigError(format!("{SCRIPT_TIMEOUT_ENV} 必须是数字，实际为 {:?}", raw))
    })?;
    if !value.is_finite() {
        return Err(TelemetryConfigError(format!(
            "{SCRIPT_TIMEOUT_ENV} 必须是有限数字，实际为 {:?}",
            raw
        )));
    }
    if !(MIN_SCRIPT_TIMEOUT_SECONDS..=MAX_SCRIPT_TIMEOUT_SECONDS).contains(&value) {
        return Err(TelemetryConfigError(format!(
            "{SCRIPT_TIMEOUT_ENV} 必须在 {}..{} 秒之间，实际为 {:?}",
            MIN_SCRIPT_TIMEOUT_SECONDS, MAX_SCRIPT_TIMEOUT_SECONDS, raw
        )));
    }
    Ok(value)
}

fn wait_limit_seconds(ctx: &Context) -> std::result::Result<f64, TelemetryConfigError> {
    Ok(configured_script_timeout_seconds(ctx)? + WAIT_MARGIN_SECONDS)
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round_ties_even() / 10.0
}

pub(crate) fn round1_public(value: f64) -> f64 {
    round1(value)
}

fn number_from_value(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Bool(_) | Value::Null => return None,
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let upper = trimmed.to_uppercase();
            if matches!(upper.as_str(), "N/A" | "NA" | "UNKNOWN" | "-") {
                return None;
            }
            trimmed.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    Some(number)
}

fn number_to_json(number: f64) -> Value {
    if number.is_finite() && number.fract() == 0.0 && number >= 0.0 && number <= i64::MAX as f64 {
        Value::from(number as i64)
    } else {
        Value::from(number)
    }
}

fn opt_number_to_json(number: Option<f64>) -> Value {
    match number {
        Some(number) => number_to_json(number),
        None => Value::Null,
    }
}

fn integer_value(value: &Value) -> Option<i64> {
    let number = number_from_value(value)?;
    if number.fract() != 0.0 || number > i64::MAX as f64 {
        return None;
    }
    Some(number as i64)
}

fn opt_integer_to_json(value: Option<i64>) -> Value {
    match value {
        Some(number) => Value::from(number),
        None => Value::Null,
    }
}

fn boolean_value(value: &Value) -> Option<bool> {
    value.as_bool()
}

fn percent_value(used: Option<f64>, total: Option<f64>) -> Option<f64> {
    let used = used?;
    let total = total?;
    if total <= 0.0 || used > total {
        return None;
    }
    Some(round1(used / total * 100.0))
}

fn utilization_value(value: &Value) -> Option<Value> {
    let number = number_from_value(value)?;
    if number > 100.0 {
        return None;
    }
    Some(number_to_json(number))
}

fn safe_busy_ids(data: Option<&Value>) -> Option<HashSet<i64>> {
    let data = data?;
    let raw = data.get("busy_ids")?.as_array()?;
    let mut busy = HashSet::new();
    for value in raw {
        if let Some(number) = integer_value(value) {
            busy.insert(number);
        }
    }
    Some(busy)
}

fn vendor_name(data: Option<&Value>, entry: Option<&Value>) -> String {
    if let Some(data) = data
        && let Some(Value::String(name)) = data.get("vendor")
    {
        return name.clone();
    }
    if let Some(Value::Object(entry)) = entry {
        let numberish = |key: &str| {
            entry
                .get(key)
                .map(|value| !value.is_null())
                .unwrap_or(false)
        };
        if numberish("minor") || numberish("uuid") {
            return "nvidia".to_string();
        }
        if numberish("npu_id") {
            return "ascend".to_string();
        }
    }
    "unknown".to_string()
}

type EntryKey = (String, i64);
type EntryIndex<'a> = (HashMap<EntryKey, &'a Value>, HashSet<EntryKey>);

fn entry_index(data: &Value) -> EntryIndex<'_> {
    let mut index = HashMap::new();
    let mut ambiguous = HashSet::new();
    let Some(entries) = data.get("devices").and_then(Value::as_array) else {
        return (index, ambiguous);
    };
    for entry in entries {
        if !entry.is_object() {
            continue;
        }
        let mut keys = Vec::new();
        if let Some(value) = entry.get("minor")
            && let Some(minor) = integer_value(value)
        {
            keys.push(("minor".to_string(), minor));
        }
        if let Some(value) = entry.get("npu_id")
            && let Some(npu) = integer_value(value)
        {
            keys.push(("npu".to_string(), npu));
        }
        for key in keys {
            match index.entry(key) {
                Entry::Occupied(occupied) => {
                    ambiguous.insert(occupied.key().clone());
                }
                Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
            }
        }
    }
    (index, ambiguous)
}

fn device_entry(data: &Value, minor: i64) -> (Option<&Value>, bool) {
    let (index, ambiguous) = entry_index(data);
    for kind in ["minor", "npu"] {
        let key = (kind.to_string(), minor);
        if ambiguous.contains(&key) {
            return (None, true);
        }
        if let Some(entry) = index.get(&key) {
            return (Some(*entry), false);
        }
    }
    (None, false)
}

fn reservation_map(reservations: &[Value]) -> HashMap<i64, Vec<Value>> {
    let mut by_minor: HashMap<i64, Vec<Value>> = HashMap::new();
    for record in reservations {
        let Some(devices) = record.get("devices").and_then(Value::as_array) else {
            continue;
        };
        for device in devices {
            let text = py_str_value(device);
            let Some((_, minor_text)) = text.split_once(':') else {
                continue;
            };
            let Ok(minor) = minor_text.parse::<i64>() else {
                continue;
            };
            by_minor.entry(minor).or_default().push(record.clone());
        }
    }
    by_minor
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn protection_idle(card: &Value) -> Value {
    if card.get("protected") != Some(&Value::Bool(true)) {
        return Value::Null;
    }
    if card
        .get("reservations")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false)
    {
        return Value::Bool(false);
    }
    if card.get("busy") == Some(&Value::Bool(true)) {
        return Value::Bool(false);
    }
    if card.get("busy") == Some(&Value::Bool(false))
        && card.get("reservations_known") != Some(&Value::Bool(false))
    {
        return Value::Bool(true);
    }
    Value::Null
}

fn vendor_processes(entry: &Value, proc_identity: &dyn Fn(i64) -> Value) -> Vec<Value> {
    let Some(raw) = entry.get("processes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut processes = Vec::new();
    for item in raw {
        let Some(item) = item.as_object() else {
            continue;
        };
        let Some(pid) = item.get("pid").and_then(integer_value) else {
            continue;
        };
        if pid <= 0 || !seen.insert(pid) {
            continue;
        }
        let mut identity = match proc_identity(pid) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let memory = item.get("memory_mb").and_then(number_from_value);
        identity.insert("memory_mb".to_string(), opt_number_to_json(memory));
        if let Some(chip_id) = item.get("chip_id").and_then(integer_value) {
            identity.insert("chip_id".to_string(), Value::from(chip_id));
        }
        processes.push(Value::Object(identity));
    }
    processes
}

fn lookup_username(uid: u32) -> Option<String> {
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buffer = vec![0 as libc::c_char; 16384];
        let code = libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        );
        if code != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(pwd.pw_name)
            .to_str()
            .ok()
            .map(|name| name.to_string())
    }
}

fn proc_identity_default(ctx: &Context, pid: i64) -> Value {
    let mut map = Map::new();
    map.insert("pid".to_string(), Value::from(pid));
    map.insert("uid".to_string(), Value::Null);
    map.insert("user".to_string(), Value::Null);
    map.insert("user_available".to_string(), Value::Bool(false));
    map.insert("name".to_string(), Value::Null);
    map.insert("name_available".to_string(), Value::Bool(false));
    map.insert("alive".to_string(), Value::Null);

    let path = ctx.cfg.proc_root.join(pid.to_string()).join("status");
    let raw = match ctx.fs.read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            map.insert("alive".to_string(), Value::Bool(false));
            return Value::Object(map);
        }
        Err(_) => return Value::Object(map),
    };
    let text = String::from_utf8_lossy(&raw);
    let mut uid: Option<i64> = None;
    let mut name: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 2
                && let Ok(value) = fields[1].parse::<i64>()
            {
                uid = Some(value);
            }
            let _ = rest;
        } else if line.starts_with("Name:")
            && name.is_none()
            && let Some((_, rest)) = line.split_once(':')
        {
            let value = rest.trim();
            if !value.is_empty() {
                name = Some(value.to_string());
            }
        }
    }
    map.insert("alive".to_string(), Value::Bool(true));
    if let Some(uid_value) = uid {
        map.insert("uid".to_string(), Value::from(uid_value));
        if uid_value >= 0
            && let Some(user) = lookup_username(uid_value as u32)
        {
            map.insert("user".to_string(), Value::String(user));
            map.insert("user_available".to_string(), Value::Bool(true));
        }
    }
    if let Some(name) = name {
        map.insert("name".to_string(), Value::String(name));
        map.insert("name_available".to_string(), Value::Bool(true));
    }
    Value::Object(map)
}

fn python_total(data: &Value) -> i128 {
    data.get("total").and_then(devfs::python_int).unwrap_or(0)
}

#[allow(dead_code)]
pub(crate) enum CollectError {
    Config,
    Other(String),
}

fn collect_snapshot(
    ctx: &Context,
    script_data_input: Option<Option<Value>>,
    managed_input: Option<Vec<(String, String)>>,
    reservations_input: Option<(Vec<Value>, bool)>,
    proc_identity: Option<&dyn Fn(i64) -> Value>,
    collected_at: Option<f64>,
) -> std::result::Result<Value, CollectError> {
    let data_value: Option<Value> = match script_data_input {
        Some(value) => value,
        None => {
            let timeout =
                configured_script_timeout_seconds(ctx).map_err(|_| CollectError::Config)?;
            info_script_data(ctx, timeout, true)
        }
    };
    let managed = match managed_input {
        Some(managed) => managed,
        None => scan_nodes(ctx),
    };
    let (reservations, reservations_known) = match reservations_input {
        Some((reservations, known)) => (reservations, known),
        None => db::load_reservations(&ctx.db_path).unwrap_or_default(),
    };
    let default_identity = |pid: i64| proc_identity_default(ctx, pid);
    let proc_fn: &dyn Fn(i64) -> Value = match proc_identity {
        Some(identity) => identity,
        None => &default_identity,
    };

    let data: Option<&Value> = data_value.as_ref().filter(|value| value.is_object());
    let mut busy_ids = safe_busy_ids(data);
    let mut available = data.is_some();
    let mut reason: Option<&str> = if data.is_none() {
        Some("vendor_unavailable")
    } else {
        None
    };
    if let Some(data) = data {
        let total = python_total(data);
        if !managed.is_empty() && total <= 0 {
            available = false;
            reason = Some("vendor_unavailable");
        }
    }
    if !available {
        busy_ids = None;
    }

    let by_minor = reservation_map(&reservations);
    let (protected_pool, protected_known) = match protection::protected_devices(ctx) {
        Ok(pool) => {
            let set: HashSet<String> = pool.into_iter().collect();
            (set, true)
        }
        Err(_) => (HashSet::new(), false),
    };

    let mut bdf_map: HashMap<String, String> = HashMap::new();
    for (_path, device) in &managed {
        let Some((_, minor_text)) = device.split_once(':') else {
            continue;
        };
        let Ok(minor) = minor_text.parse::<i64>() else {
            continue;
        };
        let (entry, ambiguous) = match data {
            Some(data) => device_entry(data, minor),
            None => (None, false),
        };
        if !ambiguous
            && let Some(entry) = entry
            && let Some(Value::String(bdf)) = entry.get("pci_bus_id")
            && !bdf.is_empty()
        {
            bdf_map.insert(device.clone(), bdf.clone());
        }
    }
    let device_names: Vec<String> = managed
        .iter()
        .map(|(_path, device)| device.clone())
        .collect();
    let topology = numa::device_numa_nodes(ctx, &device_names, &bdf_map);

    let mut cards = Vec::new();
    for (path, device) in &managed {
        let Some((_, minor_text)) = device.split_once(':') else {
            continue;
        };
        let Ok(minor) = minor_text.parse::<i64>() else {
            continue;
        };
        let (entry, identity_ambiguous) = match data {
            Some(data) => device_entry(data, minor),
            None => (None, false),
        };
        let vendor = vendor_name(data, entry);
        let mut card = Map::new();
        card.insert("minor".to_string(), Value::from(minor));
        card.insert("path".to_string(), Value::String(path.clone()));
        card.insert("device".to_string(), Value::String(device.clone()));
        card.insert("vendor".to_string(), Value::String(vendor));
        card.insert("pci_bus_id".to_string(), Value::Null);
        let numa_node = topology.get(device).copied().flatten();
        card.insert("numa_node".to_string(), opt_integer_to_json(numa_node));
        let protected_value = if protected_known {
            Value::Bool(protected_pool.contains(device))
        } else {
            Value::Null
        };
        card.insert("protected".to_string(), protected_value);
        card.insert("protected_idle".to_string(), Value::Null);
        card.insert("npu_id".to_string(), Value::Null);
        card.insert("chip_id".to_string(), Value::Null);
        card.insert("vendor_visible".to_string(), Value::Null);
        card.insert("busy".to_string(), Value::Null);
        card.insert("scheduler_free".to_string(), Value::Null);
        card.insert("memory_total_mb".to_string(), Value::Null);
        card.insert("memory_used_mb".to_string(), Value::Null);
        card.insert("memory_used_percent".to_string(), Value::Null);
        card.insert("utilization_percent".to_string(), Value::Null);
        card.insert("metrics_available".to_string(), Value::Bool(false));
        card.insert("mapping_certain".to_string(), Value::Null);
        card.insert(
            "identity_ambiguous".to_string(),
            Value::Bool(identity_ambiguous),
        );
        card.insert("processes_known".to_string(), Value::Bool(false));
        card.insert("processes_coverage".to_string(), Value::Null);
        card.insert("processes".to_string(), Value::Array(Vec::new()));
        card.insert("users".to_string(), Value::Array(Vec::new()));
        card.insert(
            "reservations".to_string(),
            Value::Array(by_minor.get(&minor).cloned().unwrap_or_default()),
        );
        card.insert(
            "reservations_known".to_string(),
            Value::Bool(reservations_known),
        );

        if let Some(entry) = entry {
            card.insert(
                "vendor_visible".to_string(),
                match entry.get("visible").and_then(boolean_value) {
                    Some(value) => Value::Bool(value),
                    None => Value::Null,
                },
            );
            for key in ["pci_bus_id", "uuid"] {
                if let Some(Value::String(value)) = entry.get(key)
                    && !value.is_empty()
                {
                    card.insert(key.to_string(), Value::String(value.clone()));
                }
            }
            for key in ["npu_id", "chip_id"] {
                let parsed = entry.get(key).and_then(integer_value);
                card.insert(key.to_string(), opt_integer_to_json(parsed));
            }
            let mapping_certain = entry.get("mapping_certain").and_then(boolean_value);
            card.insert(
                "mapping_certain".to_string(),
                match mapping_certain {
                    Some(value) => Value::Bool(value),
                    None => Value::Null,
                },
            );
            let ambiguous_mapping = mapping_certain == Some(false);
            if !ambiguous_mapping {
                let mut total = entry.get("memory_total_mb").and_then(number_from_value);
                let mut used = entry.get("memory_used_mb").and_then(number_from_value);
                if let (Some(total_value), Some(used_value)) = (total, used)
                    && (total_value <= 0.0 || used_value > total_value)
                {
                    total = None;
                    used = None;
                }
                card.insert("memory_total_mb".to_string(), opt_number_to_json(total));
                card.insert("memory_used_mb".to_string(), opt_number_to_json(used));
                card.insert(
                    "memory_used_percent".to_string(),
                    match percent_value(used, total) {
                        Some(value) => Value::from(value),
                        None => Value::Null,
                    },
                );
                card.insert(
                    "utilization_percent".to_string(),
                    match entry.get("utilization_percent").and_then(utilization_value) {
                        Some(value) => value,
                        None => Value::Null,
                    },
                );
                card.insert(
                    "metrics_available".to_string(),
                    Value::Bool(total.is_some() && used.is_some()),
                );
                let visible = entry.get("visible").and_then(boolean_value);
                let processes_known = entry.get("processes_known") == Some(&Value::Bool(true))
                    && visible != Some(false);
                card.insert("processes_known".to_string(), Value::Bool(processes_known));
                if let Some(Value::String(coverage)) = entry.get("processes_coverage")
                    && !coverage.is_empty()
                {
                    card.insert(
                        "processes_coverage".to_string(),
                        Value::String(coverage.clone()),
                    );
                }
                card.insert(
                    "busy".to_string(),
                    match entry.get("busy").and_then(boolean_value) {
                        Some(value) => Value::Bool(value),
                        None => Value::Null,
                    },
                );
                card.insert(
                    "processes".to_string(),
                    Value::Array(vendor_processes(entry, proc_fn)),
                );
            }
        }
        if entry.is_none()
            && !identity_ambiguous
            && let Some(busy) = &busy_ids
        {
            card.insert("busy".to_string(), Value::Bool(busy.contains(&minor)));
        }
        if identity_ambiguous {
            card.insert("busy".to_string(), Value::Null);
            card.insert("metrics_available".to_string(), Value::Bool(false));
            card.insert("processes_known".to_string(), Value::Bool(false));
            card.insert("processes".to_string(), Value::Array(Vec::new()));
        }

        let mut users = BTreeSet::new();
        if let Some(processes) = card.get("processes").and_then(Value::as_array) {
            for process in processes {
                let user_available = process.get("user_available") == Some(&Value::Bool(true));
                let user = process.get("user").and_then(Value::as_str);
                if user_available
                    && let Some(user) = user
                    && !user.is_empty()
                {
                    users.insert(user.to_string());
                }
            }
        }
        card.insert(
            "users".to_string(),
            Value::Array(users.into_iter().map(Value::String).collect()),
        );

        let has_reservations = card
            .get("reservations")
            .and_then(Value::as_array)
            .map(|items| !items.is_empty())
            .unwrap_or(false);
        let busy = card.get("busy").and_then(Value::as_bool);
        let scheduler_free = if has_reservations {
            Value::Bool(false)
        } else if !reservations_known {
            Value::Null
        } else if busy == Some(true) {
            Value::Bool(false)
        } else if busy == Some(false) {
            Value::Bool(true)
        } else {
            Value::Null
        };
        card.insert("scheduler_free".to_string(), scheduler_free);
        let card_value = Value::Object(card);
        let idle = protection_idle(&card_value);
        if let Value::Object(mut map) = card_value {
            map.insert("protected_idle".to_string(), idle);
            cards.push(Value::Object(map));
        }
    }

    let protected_devices_value = if protected_known {
        let mut minors = Vec::new();
        for device in &protected_pool {
            let Some((_, minor_text)) = device.split_once(':') else {
                return Err(CollectError::Other(format!("非法保护设备号: {device}")));
            };
            let Ok(minor) = minor_text.parse::<i64>() else {
                return Err(CollectError::Other(format!("非法保护设备号: {device}")));
            };
            minors.push(minor);
        }
        minors.sort_unstable();
        Value::Array(minors.into_iter().map(Value::from).collect())
    } else {
        Value::Null
    };
    let vendor_value = match data {
        Some(data) => data.get("vendor").cloned().unwrap_or(Value::Null),
        None => Value::Null,
    };
    let collected_at = collected_at.unwrap_or_else(wall_time);
    let result = serde_json::json!({
        "available": available,
        "reason": match reason { Some(reason) => Value::String(reason.to_string()), None => Value::Null },
        "vendor": vendor_value,
        "collected_at": collected_at,
        "reservations_known": reservations_known,
        "protected_pool_known": protected_known,
        "protected_devices": protected_devices_value,
        "devices": Value::Array(cards),
    });
    Ok(result)
}

fn apply_fresh_reservations(
    mut result: Value,
    reservations: Vec<Value>,
    known: bool,
    stale: bool,
) -> Value {
    let by_minor = reservation_map(&reservations);
    if let Value::Object(map) = &mut result {
        map.insert("reservations_known".to_string(), Value::Bool(known));
        map.insert("reservations_at".to_string(), Value::from(wall_time()));
    }
    let unavailable = !known
        || stale
        || result.get("stale").map(truthy).unwrap_or(false)
        || result.get("available") != Some(&Value::Bool(true));
    if let Some(Value::Array(devices)) = result.get_mut("devices") {
        for card in devices.iter_mut() {
            let Some(map) = card.as_object_mut() else {
                continue;
            };
            let Some(minor) = map.get("minor").and_then(|value| {
                if let Some(number) = value.as_i64() {
                    Some(number)
                } else if let Some(text) = value.as_str() {
                    text.trim().parse::<i64>().ok()
                } else {
                    None
                }
            }) else {
                continue;
            };
            let card_reservations = by_minor.get(&minor).cloned().unwrap_or_default();
            let has_reservations = !card_reservations.is_empty();
            map.insert("reservations".to_string(), Value::Array(card_reservations));
            map.insert("reservations_known".to_string(), Value::Bool(known));
            let busy = map.get("busy").and_then(Value::as_bool);
            let scheduler_free = if has_reservations {
                Value::Bool(false)
            } else if unavailable {
                Value::Null
            } else if busy == Some(true) {
                Value::Bool(false)
            } else if busy == Some(false) {
                Value::Bool(true)
            } else {
                Value::Null
            };
            map.insert("scheduler_free".to_string(), scheduler_free);
        }
    }
    if let Some(Value::Array(devices)) = result.get_mut("devices") {
        for card in devices.iter_mut() {
            if let Some(map) = card.as_object_mut() {
                let card_value = Value::Object(map.clone());
                let idle = protection_idle(&card_value);
                map.insert("protected_idle".to_string(), idle);
            }
        }
    }
    result
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn public_snapshot(snapshot: &Value, age: f64, stale: bool) -> Value {
    let mut public = snapshot.clone();
    if let Value::Object(map) = &mut public {
        map.insert("age_seconds".to_string(), Value::from(round1(age.max(0.0))));
        map.insert("stale".to_string(), Value::Bool(stale));
    }
    public
}

fn fresh_view(ctx: &Context, snapshot: &Value, age: f64, stale: bool) -> Value {
    let public = public_snapshot(snapshot, age, stale);
    let (reservations, known) = match db::load_reservations(&ctx.db_path) {
        Ok((reservations, known)) => (reservations, known),
        Err(_) => (Vec::new(), false),
    };
    apply_fresh_reservations(public, reservations, known, stale)
}

fn unavailable(reason: &str) -> Value {
    serde_json::json!({
        "available": false,
        "reason": reason,
        "vendor": Value::Null,
        "collected_at": wall_time(),
        "reservations_known": false,
        "protected_pool_known": false,
        "protected_devices": Value::Null,
        "devices": Vec::<Value>::new(),
    })
}

fn collect_guarded(ctx: &Context) -> Value {
    match collect_snapshot(ctx, None, None, Some((Vec::new(), true)), None, None) {
        Ok(snapshot) => snapshot,
        Err(CollectError::Config) => unavailable("vendor_config_invalid"),
        Err(CollectError::Other(_)) => unavailable("collection_failed"),
    }
}

fn collect_fresh_view(ctx: &Context) -> (Value, Value) {
    let snapshot = collect_guarded(ctx);
    let view = fresh_view(ctx, &snapshot, 0.0, false);
    (snapshot, view)
}

pub(crate) fn get_utilization_snapshot(ctx: &Context) -> Value {
    if wait_limit_seconds(ctx).is_err() {
        let snapshot = unavailable("vendor_config_invalid");
        return fresh_view(ctx, &snapshot, 0.0, true);
    }
    collect_fresh_view(ctx).1
}

pub(crate) fn get_snapshot(ctx: &Context, force: bool) -> Value {
    let wait_limit = match wait_limit_seconds(ctx) {
        Ok(limit) => limit,
        Err(_) => {
            let snapshot = unavailable("vendor_config_invalid");
            return fresh_view(ctx, &snapshot, 0.0, true);
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(wait_limit);
    let mut waited = false;
    loop {
        let now = std::time::Instant::now();
        {
            let mut state = ctx.telemetry.lock().unwrap();
            if waited && force && !state.collecting && state.snapshot.is_some() {
                let snapshot = state.snapshot.clone().unwrap();
                let age = state
                    .snapshot_at
                    .map(|at| now.duration_since(at).as_secs_f64())
                    .unwrap_or(0.0);
                drop(state);
                return fresh_view(ctx, &snapshot, age, false);
            }
            if let Some(snapshot) = state.snapshot.clone()
                && !force
            {
                let age = state
                    .snapshot_at
                    .map(|at| now.duration_since(at).as_secs_f64())
                    .unwrap_or(0.0);
                if age <= CACHE_TTL_SECONDS {
                    drop(state);
                    return fresh_view(ctx, &snapshot, age, false);
                }
            }
            if !state.collecting {
                state.collecting = true;
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                let result = if let Some(snapshot) = state.snapshot.clone() {
                    let age = state
                        .snapshot_at
                        .map(|at| now.duration_since(at).as_secs_f64())
                        .unwrap_or(0.0);
                    drop(state);
                    fresh_view(ctx, &snapshot, age, true)
                } else {
                    let snapshot = unavailable("collection_in_progress");
                    drop(state);
                    fresh_view(ctx, &snapshot, 0.0, true)
                };
                return result;
            }
            let (guard, _) = ctx.telemetry_cv.wait_timeout(state, remaining).unwrap();
            state = guard;
            waited = true;
            if let Some(snapshot) = state.snapshot.clone()
                && !force
            {
                let age = std::time::Instant::now()
                    .saturating_duration_since(state.snapshot_at.unwrap_or(now))
                    .as_secs_f64();
                if age <= CACHE_TTL_SECONDS {
                    drop(state);
                    return fresh_view(ctx, &snapshot, age, false);
                }
            }
        }
    }

    let (snapshot, view) = collect_fresh_view(ctx);
    {
        let mut state = ctx.telemetry.lock().unwrap();
        state.snapshot = Some(snapshot);
        state.snapshot_at = Some(std::time::Instant::now());
        state.collecting = false;
        ctx.telemetry_cv.notify_all();
    }
    view
}

#[cfg(test)]
pub(crate) fn collect_for_test(
    ctx: &Context,
    script_data: Option<Option<Value>>,
    managed: Option<Vec<(String, String)>>,
    reservations: Option<(Vec<Value>, bool)>,
    proc_identity: Option<&dyn Fn(i64) -> Value>,
    collected_at: Option<f64>,
) -> std::result::Result<Value, CollectError> {
    collect_snapshot(
        ctx,
        script_data,
        managed,
        reservations,
        proc_identity,
        collected_at,
    )
}

#[cfg(test)]
pub(crate) fn fresh_view_for_test(ctx: &Context, snapshot: &Value, age: f64, stale: bool) -> Value {
    fresh_view(ctx, snapshot, age, stale)
}

/// Public topology helper used by `Devices::topology`.
pub(crate) fn topology_map(ctx: &Context, devices: &[String]) -> HashMap<String, i64> {
    let vendor_bdf = crate::vendor::pci_bus_ids(ctx);
    let resolved = numa::device_numa_nodes(ctx, devices, &vendor_bdf);
    let mut result = HashMap::new();
    for device in devices {
        match resolved.get(device).copied().flatten() {
            Some(node) => {
                result.insert(device.clone(), node);
            }
            None => {
                result.insert(device.clone(), -1);
            }
        }
    }
    result
}

use serde::Deserialize;

use crate::api;

use super::App;
use super::options::null_default;
use super::output::{OutputField, format_timestamp};

#[derive(Default, Deserialize)]
struct DeviceTelemetry {
    #[serde(default, deserialize_with = "null_default")]
    available: bool,
    #[serde(default)]
    reason: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    collected_at: Option<f64>,
    #[serde(default)]
    age_seconds: Option<f64>,
    #[serde(default)]
    stale: Option<bool>,
    #[allow(dead_code)]
    #[serde(default)]
    reservations_known: Option<bool>,
    #[serde(default, deserialize_with = "null_default")]
    devices: Vec<DeviceEntry>,
}

#[derive(Default, Deserialize)]
struct DeviceEntry {
    #[serde(default, deserialize_with = "null_default")]
    minor: i64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    pci_bus_id: Option<String>,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(default)]
    numa_node: Option<i64>,
    #[serde(default)]
    protected: Option<bool>,
    #[serde(default)]
    protected_idle: Option<bool>,
    #[serde(default)]
    npu_id: Option<i64>,
    #[serde(default)]
    chip_id: Option<i64>,
    #[allow(dead_code)]
    #[serde(default)]
    vendor_visible: Option<bool>,
    #[allow(dead_code)]
    #[serde(default)]
    busy: Option<bool>,
    #[serde(default)]
    scheduler_free: Option<bool>,
    #[serde(default)]
    memory_total_mb: Option<f64>,
    #[serde(default)]
    memory_used_mb: Option<f64>,
    #[serde(default)]
    memory_used_percent: Option<f64>,
    #[serde(default)]
    utilization_percent: Option<f64>,
    #[allow(dead_code)]
    #[serde(default, deserialize_with = "null_default")]
    metrics_available: bool,
    #[serde(default)]
    mapping_certain: Option<bool>,
    #[serde(default, deserialize_with = "null_default")]
    identity_ambiguous: bool,
    #[serde(default, deserialize_with = "null_default")]
    processes_known: bool,
    #[allow(dead_code)]
    #[serde(default)]
    processes_coverage: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    processes: Vec<DeviceProcess>,
    #[allow(dead_code)]
    #[serde(default, deserialize_with = "null_default")]
    users: Vec<String>,
    #[serde(default, deserialize_with = "null_default")]
    reservations: Vec<DeviceReservation>,
    #[serde(default)]
    reservations_known: Option<bool>,
}

#[derive(Default, Deserialize)]
struct DeviceProcess {
    #[serde(default, deserialize_with = "null_default")]
    pid: i64,
    #[serde(default)]
    uid: Option<i64>,
    #[serde(default)]
    user: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    name: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    alive: Option<bool>,
    #[allow(dead_code)]
    #[serde(default)]
    memory_mb: Option<f64>,
}

#[derive(Default, Deserialize)]
struct DeviceReservation {
    #[allow(dead_code)]
    #[serde(default)]
    sandbox: Option<String>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
}

impl<'a> App<'a> {
    pub(crate) fn run_devices(&mut self, args: &[String]) -> i32 {
        if !args.is_empty() {
            return self.usage_error("用法: neubox devices");
        }
        let query = vec![("refresh".to_string(), "1".to_string())];
        let (status, raw) = match self.worker.request("GET", "/devices", Some(&query), None) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        if self.json_output {
            let _ = self.print_json(&raw);
            return 0;
        }
        let snapshot: DeviceTelemetry = match api::decode_json(&raw) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        self.print_fields(&[OutputField::new(
            "devices",
            &snapshot.devices.len().to_string(),
        )]);
        self.print_fields(&[OutputField::new("status", &telemetry_status(&snapshot))]);
        if let Some(collected_at) = snapshot.collected_at {
            let mut collected = format_timestamp(collected_at);
            if let Some(age) = snapshot.age_seconds {
                collected.push_str(&format!(" ({:.1}s ago)", age));
            }
            self.print_fields(&[OutputField::new("collected", &collected)]);
        }
        if let Some(reason) = &snapshot.reason
            && !reason.is_empty()
        {
            self.print_fields(&[OutputField::new("reason", reason)]);
        }
        for card in &snapshot.devices {
            let _ = std::io::Write::write_all(&mut self.out, b"\n");
            self.print_fields(&[
                OutputField::new("card", &card.minor.to_string()),
                OutputField::new("device", &device_label(card)),
                OutputField::new("identity", &device_identity(card)),
                OutputField::new("memory", &device_memory(card)),
                OutputField::new("utilization", &optional_percent(card.utilization_percent)),
                OutputField::new("users", &device_users(card)),
                OutputField::new("reservations", &device_reservations(card)),
                OutputField::new("state", &device_state(card)),
            ]);
        }
        0
    }
}

fn telemetry_status(snapshot: &DeviceTelemetry) -> String {
    if !snapshot.available {
        return "unknown".to_string();
    }
    if snapshot.stale == Some(true) {
        return "stale".to_string();
    }
    "ok".to_string()
}

fn optional_text(value: &Option<String>) -> String {
    match value {
        Some(value) if !value.trim().is_empty() => value.clone(),
        _ => "unknown".to_string(),
    }
}

fn optional_percent(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{:.1}%", value),
        None => "unknown".to_string(),
    }
}

fn format_device_memory(value: Option<f64>) -> String {
    match value {
        None => "unknown".to_string(),
        Some(value) if value >= 1024.0 => format!("{:.1} GB", value / 1024.0),
        Some(value) => format!("{:.0} MB", value),
    }
}

fn device_label(card: &DeviceEntry) -> String {
    let path = optional_text(&card.path);
    let device = optional_text(&card.device);
    if device == "unknown" {
        return path;
    }
    format!("{} ({})", path, device)
}

fn device_identity(card: &DeviceEntry) -> String {
    let mut parts = vec![optional_text(&card.vendor)];
    if let Some(value) = card.npu_id {
        parts.push(format!("NPU {}", value));
    }
    if let Some(value) = card.chip_id {
        parts.push(format!("chip {}", value));
    }
    if let Some(value) = &card.pci_bus_id
        && !value.is_empty()
    {
        parts.push(format!("PCI {}", value));
    }
    if let Some(value) = card.numa_node {
        parts.push(format!("NUMA {}", value));
    }
    if let Some(value) = &card.uuid
        && !value.is_empty()
    {
        parts.push(value.clone());
    }
    if card.mapping_certain == Some(false) {
        parts.push("mapping unknown".to_string());
    }
    if card.identity_ambiguous {
        parts.push("duplicate/ambiguous id".to_string());
    }
    parts.join(" ")
}

fn device_memory(card: &DeviceEntry) -> String {
    if card.memory_total_mb.is_none() || card.memory_used_mb.is_none() {
        return "unknown".to_string();
    }
    format!(
        "{} / {} ({})",
        format_device_memory(card.memory_used_mb),
        format_device_memory(card.memory_total_mb),
        optional_percent(card.memory_used_percent)
    )
}

fn device_users(card: &DeviceEntry) -> String {
    if !card.processes_known {
        return "unknown".to_string();
    }
    if card.processes.is_empty() {
        return "none".to_string();
    }
    let mut users = Vec::with_capacity(card.processes.len());
    for process in &card.processes {
        let label = format!("pid {}", process.pid);
        let label = if let Some(user) = &process.user {
            if !user.is_empty() {
                format!("{} ({})", user, label)
            } else if let Some(uid) = process.uid {
                format!("uid {} ({})", uid, label)
            } else {
                label
            }
        } else if let Some(uid) = process.uid {
            format!("uid {} ({})", uid, label)
        } else {
            label
        };
        users.push(label);
    }
    users.join(", ")
}

fn device_reservations(card: &DeviceEntry) -> String {
    let known = card.reservations_known.unwrap_or(true);
    if !known {
        return "unknown".to_string();
    }
    if card.reservations.is_empty() {
        return "none".to_string();
    }
    let mut items = Vec::with_capacity(card.reservations.len());
    for reservation in &card.reservations {
        let mut label = optional_text(&reservation.owner);
        if let Some(kind) = &reservation.kind
            && !kind.is_empty()
        {
            label.push('/');
            label.push_str(kind);
        }
        if let Some(task_id) = &reservation.task_id
            && !task_id.is_empty()
        {
            label.push(' ');
            label.push_str(task_id);
        }
        items.push(label);
    }
    items.join(", ")
}

fn device_state(card: &DeviceEntry) -> String {
    if card.protected == Some(true) {
        if !card.reservations.is_empty() {
            return "protected, assigned".to_string();
        }
        if card.protected_idle == Some(true) {
            return "protected, idle".to_string();
        }
        if card.scheduler_free.is_none() {
            return "protected, unknown".to_string();
        }
        if card.scheduler_free == Some(true) {
            return "protected, idle".to_string();
        }
        return "protected, busy".to_string();
    }
    if !card.reservations.is_empty() {
        return "reserved".to_string();
    }
    if card.scheduler_free.is_none() {
        return "unknown".to_string();
    }
    if card.scheduler_free == Some(true) {
        return "free".to_string();
    }
    "busy".to_string()
}

use serde::{Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;

pub const COLLECTOR_VERSION: &str = "1";

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct FieldStatus {
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub timestamp: f64,
}

impl FieldStatus {
    pub fn known(source: &str, timestamp: f64) -> Self {
        Self {
            status: "known".to_string(),
            reason: String::new(),
            source: source.to_string(),
            timestamp,
        }
    }

    pub fn unknown(status: &str, reason: &str, source: &str, timestamp: f64) -> Self {
        let status = if status.is_empty() { "unknown" } else { status };
        Self {
            status: status.to_string(),
            reason: reason.to_string(),
            source: source.to_string(),
            timestamp,
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct MemoryRegion {
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub total_mb: Option<f64>,
    pub used_mb: Option<f64>,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub timestamp: f64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub field_status: BTreeMap<String, FieldStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct Process {
    pub pid: i64,
    pub memory_mb: Option<f64>,
    pub has_memory: bool,
    pub chip_id: Option<i64>,
    pub has_chip: bool,
}

#[derive(Serialize)]
struct ProcessWithMemory {
    pid: i64,
    memory_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chip_id: Option<i64>,
}

#[derive(Serialize)]
struct ProcessNoMemory {
    pid: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    chip_id: Option<i64>,
}

impl Serialize for Process {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let chip_id = if self.has_chip { self.chip_id } else { None };
        if self.has_memory {
            ProcessWithMemory {
                pid: self.pid,
                memory_mb: self.memory_mb,
                chip_id,
            }
            .serialize(serializer)
        } else {
            ProcessNoMemory {
                pid: self.pid,
                chip_id,
            }
            .serialize(serializer)
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct LibraryAttempt {
    pub name: String,
    pub loaded: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct LibraryProvenance {
    pub names: Vec<String>,
    pub loaded: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub selected: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<LibraryAttempt>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub symbols: BTreeMap<String, bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_symbols: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub init: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub init_error: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Provenance {
    pub collector: String,
    pub version: String,
    pub vendor: String,
    pub library: LibraryProvenance,
    pub queried_at: f64,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

#[derive(Serialize, Clone, Debug)]
pub struct Diagnostics {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
    pub device_nodes: i64,
    pub vendor_devices: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub process_buffer_limit: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub process_scope: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub process_count_race_retries: i64,
}

#[derive(Serialize, Clone, Debug)]
pub struct DeviceProvenance {
    pub vendor: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub library: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    pub timestamp: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct NvidiaDevice {
    pub minor: i64,
    pub pci_bus_id: Option<String>,
    pub uuid: Option<String>,
    pub visible: bool,
    pub busy: bool,
    pub mapping_certain: bool,
    pub memory_total_mb: Option<f64>,
    pub memory_used_mb: Option<f64>,
    pub utilization_percent: Option<f64>,
    pub processes_known: bool,
    pub processes_coverage: Option<String>,
    pub processes: Vec<Process>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub identity_ambiguous: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub memory_regions: Vec<MemoryRegion>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub utilization_kind: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub field_status: BTreeMap<String, FieldStatus>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub diagnostics: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DeviceProvenance>,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub timestamp: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct AscendDevice {
    pub npu_id: i64,
    pub minor: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_card_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor_device_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logic_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phy_id: Option<u32>,
    pub chip_id: Option<i64>,
    pub pci_bus_id: Option<String>,
    pub visible: bool,
    pub busy: bool,
    pub mapping_certain: bool,
    pub memory_total_mb: Option<f64>,
    pub memory_used_mb: Option<f64>,
    pub utilization_percent: Option<f64>,
    pub processes_known: bool,
    pub processes_coverage: Option<String>,
    pub processes: Vec<Process>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub identity_ambiguous: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub memory_regions: Vec<MemoryRegion>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub utilization_kind: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub field_status: BTreeMap<String, FieldStatus>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub diagnostics: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<DeviceProvenance>,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub timestamp: f64,
}

#[derive(Serialize)]
pub struct Output<T: Serialize> {
    pub total: i64,
    pub idle: i64,
    pub busy_ids: Vec<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub vendor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<T>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collected_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Diagnostics>,
}

pub enum QueryOutput {
    Nvidia(Output<NvidiaDevice>),
    Ascend(Output<AscendDevice>),
}

impl Serialize for QueryOutput {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            QueryOutput::Nvidia(output) => output.serialize(serializer),
            QueryOutput::Ascend(output) => output.serialize(serializer),
        }
    }
}

pub fn bytes_to_mb(value: u64) -> f64 {
    const MIB: u64 = 1024 * 1024;
    if value.is_multiple_of(MIB) {
        return (value / MIB) as f64;
    }
    let rounded = value as f64 / MIB as f64;
    (rounded * 1000.0 + 0.5) as i64 as f64 / 1000.0
}

pub fn is_na64(value: u64) -> bool {
    value == u64::MAX || value == u64::from(u32::MAX)
}

pub fn is_na32(value: u32) -> bool {
    value == u32::MAX
}

pub fn nvml_return_name(code: i32) -> String {
    match code {
        0 => "NVML_SUCCESS".to_string(),
        1 => "NVML_ERROR_UNINITIALIZED".to_string(),
        2 => "NVML_ERROR_INVALID_ARGUMENT".to_string(),
        3 => "NVML_ERROR_NOT_SUPPORTED".to_string(),
        4 => "NVML_ERROR_NO_PERMISSION".to_string(),
        5 => "NVML_ERROR_ALREADY_INITIALIZED".to_string(),
        6 => "NVML_ERROR_NOT_FOUND".to_string(),
        7 => "NVML_ERROR_INSUFFICIENT_SIZE".to_string(),
        8 => "NVML_ERROR_INSUFFICIENT_POWER".to_string(),
        9 => "NVML_ERROR_DRIVER_NOT_LOADED".to_string(),
        10 => "NVML_ERROR_TIMEOUT".to_string(),
        11 => "NVML_ERROR_IRQ_ISSUE".to_string(),
        12 => "NVML_ERROR_LIBRARY_NOT_FOUND".to_string(),
        13 => "NVML_ERROR_FUNCTION_NOT_FOUND".to_string(),
        14 => "NVML_ERROR_CORRUPTED_INFOROM".to_string(),
        15 => "NVML_ERROR_GPU_IS_LOST".to_string(),
        16 => "NVML_ERROR_RESET_REQUIRED".to_string(),
        17 => "NVML_ERROR_OPERATING_SYSTEM".to_string(),
        18 => "NVML_ERROR_LIB_RM_VERSION_MISMATCH".to_string(),
        19 => "NVML_ERROR_IN_USE".to_string(),
        20 => "NVML_ERROR_MEMORY".to_string(),
        21 => "NVML_ERROR_NO_DATA".to_string(),
        999 => "NVML_ERROR_UNKNOWN".to_string(),
        other => format!("NVML_ERROR_{other}"),
    }
}

pub fn status_for_return(vendor: &str, code: i32) -> (&'static str, String) {
    if vendor == "nvidia" {
        match code {
            3 => ("unsupported", nvml_return_name(code)),
            4 => ("permission_denied", nvml_return_name(code)),
            6 => ("not_found", nvml_return_name(code)),
            9 | 12 => ("unavailable", nvml_return_name(code)),
            15 => ("device_lost", nvml_return_name(code)),
            _ => ("error", nvml_return_name(code)),
        }
    } else {
        match code {
            0 => ("known", String::new()),
            1 => (
                "permission_denied",
                "dcmi_permission_or_driver_error_1".to_string(),
            ),
            _ => ("error", format!("dcmi_status_{code}")),
        }
    }
}

pub fn format_go_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if !value.is_finite() {
        if value.is_nan() {
            return "NaN".to_string();
        }
        return if value.is_sign_negative() {
            "-Inf".to_string()
        } else {
            "+Inf".to_string()
        };
    }
    let negative = value.is_sign_negative();
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent_text) = scientific
        .split_once('e')
        .expect("scientific notation contains exponent");
    let exponent: i32 = exponent_text.parse().expect("valid exponent");
    let mut digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let sign = if negative { "-" } else { "" };
    if !(-4..6).contains(&exponent) {
        let mantissa_out = if digits.len() == 1 {
            digits
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        let exponent_sign = if exponent >= 0 { "+" } else { "-" };
        let absolute_exponent = exponent.unsigned_abs();
        let exponent_out = if absolute_exponent < 10 {
            format!("0{absolute_exponent}")
        } else {
            absolute_exponent.to_string()
        };
        return format!("{sign}{mantissa_out}e{exponent_sign}{exponent_out}");
    }
    let decimal_position = exponent + 1;
    let mut out = String::new();
    out.push_str(sign);
    if decimal_position <= 0 {
        out.push_str("0.");
        for _ in 0..(-decimal_position) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decimal_position as usize >= digits.len() {
        out.push_str(&digits);
        for _ in 0..(decimal_position as usize - digits.len()) {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..decimal_position as usize]);
        out.push('.');
        out.push_str(&digits[decimal_position as usize..]);
    }
    out
}

pub fn go_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{07}' => out.push_str("\\a"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\u{0b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

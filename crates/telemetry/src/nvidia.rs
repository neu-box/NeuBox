use crate::dynamic::DynamicLibrary;
use crate::model::{
    COLLECTOR_VERSION, DeviceProvenance, Diagnostics, FieldStatus, MemoryRegion, NvidiaDevice,
    Output, Process, Provenance, bytes_to_mb, format_go_g, is_na32, status_for_return,
};
use crate::system::{
    env_or, idle_memory_threshold_mb, normalize_bdf, scan_device_nodes, scan_nvidia_procfs,
};
use libc::c_void;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

struct NvidiaCard {
    minor: i64,
    bdf: String,
    uuid: String,
    handle: *mut c_void,
    visible: bool,
    has_procfs: bool,
    procfs_bdf: String,
    procfs_uuid: String,
    procfs_path: String,
    from_nvml_index: bool,
    from_nvml_pci: bool,
    from_device_node: bool,
    mapping_certain: bool,
    identity_ambiguous: bool,
    conflict_reasons: Vec<String>,
    minor_source: String,
    pci_source: String,
    uuid_source: String,
    handle_error: String,
    pci_error: String,
    minor_error: String,
    uuid_error: String,
}

impl NvidiaCard {
    fn new(minor: i64) -> Self {
        Self {
            minor,
            bdf: String::new(),
            uuid: String::new(),
            handle: ptr::null_mut(),
            visible: false,
            has_procfs: false,
            procfs_bdf: String::new(),
            procfs_uuid: String::new(),
            procfs_path: String::new(),
            from_nvml_index: false,
            from_nvml_pci: false,
            from_device_node: false,
            mapping_certain: false,
            identity_ambiguous: false,
            conflict_reasons: Vec::new(),
            minor_source: String::new(),
            pci_source: String::new(),
            uuid_source: String::new(),
            handle_error: String::new(),
            pci_error: String::new(),
            minor_error: String::new(),
            uuid_error: String::new(),
        }
    }
}

fn add_conflict(card: &mut NvidiaCard, reason: &str) {
    card.identity_ambiguous = true;
    card.mapping_certain = false;
    if card
        .conflict_reasons
        .iter()
        .any(|existing| existing == reason)
    {
        return;
    }
    card.conflict_reasons.push(reason.to_string());
}

fn ensure_card(cards: &mut BTreeMap<i64, NvidiaCard>, minor: i64) -> &mut NvidiaCard {
    cards.entry(minor).or_insert_with(|| NvidiaCard::new(minor))
}

fn now_seconds() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as f64 + f64::from(duration.subsec_nanos()) / 1e9,
        Err(error) => {
            let duration = error.duration();
            -(duration.as_secs() as f64 + f64::from(duration.subsec_nanos()) / 1e9)
        }
    }
}

fn value_string_list(values: &[String]) -> Value {
    Value::Array(
        values
            .iter()
            .map(|item| Value::String(item.clone()))
            .collect(),
    )
}

pub fn query_nvidia(details: bool) -> Output<NvidiaDevice> {
    let ts = now_seconds();
    let vendor = "nvidia";
    let mut messages: Vec<String> = Vec::new();
    let mut lib = DynamicLibrary::open(
        vendor,
        &["libnvidia-ml.so.1", "libnvidia-ml.so"],
        &[
            "NEU_BOX_TELEMETRY_NVML_LIB",
            "NEU_BOX_NVML_LIB",
            "NEU_BOX_NVML_LIBRARY",
        ],
    );
    let library_selected = lib.selected().to_string();
    if !lib.is_loaded() {
        messages.push("nvml_library_unavailable".to_string());
    }
    let mut init_name = String::new();
    let mut init_detail = String::new();
    let mut init_ok = false;
    if lib.is_loaded() {
        let (name, code, detail) = lib.call_init();
        init_name = name;
        init_detail = detail;
        if code == 0 {
            init_ok = true;
        } else {
            if init_detail.is_empty() {
                let (status, reason) = status_for_return(vendor, code);
                init_detail = format!("{status}: {reason}: {}", lib.nvml_error_string(code));
            }
            messages.push(format!("nvml_init_failed:{init_detail}"));
        }
    }

    let mut cards: BTreeMap<i64, NvidiaCard> = BTreeMap::new();

    // 1) NVML enumeration by index. The index is only used to obtain a handle;
    // the physical minor always comes from nvmlDeviceGetMinorNumber.
    if init_ok {
        let (mut count, code, symbol) = lib.nvml_count();
        if code != 0 || symbol.is_empty() {
            let (status, reason) = status_for_return(vendor, code);
            let mut detail = reason;
            if code != 0 {
                detail = format!("{status}: {detail}: {}", lib.nvml_error_string(code));
            }
            messages.push(format!("nvml_count_unavailable:{detail}"));
        } else {
            const MAX_ENUMERATED: u32 = 1024;
            if count > MAX_ENUMERATED {
                messages.push(format!("nvml_count_exceeds_cap:{count}>{MAX_ENUMERATED}"));
                count = MAX_ENUMERATED;
            }
            for index in 0..count {
                let (handle, hcode, hsymbol) = lib.nvml_handle_by_index(index);
                if hcode != 0 || handle.is_null() {
                    let mut detail = format!("index={index} symbol={hsymbol} code={hcode}");
                    if hcode != 0 {
                        detail.push(' ');
                        detail.push_str(&lib.nvml_error_string(hcode));
                    }
                    messages.push(format!("nvml_handle_by_index_failed:{detail}"));
                    continue;
                }
                let (minor, mcode, msymbol) = lib.nvml_minor(handle);
                if mcode != 0 || is_na32(minor) || minor > (1 << 20) {
                    let mut detail = format!("index={index} symbol={msymbol} code={mcode}");
                    if mcode != 0 {
                        detail.push(' ');
                        detail.push_str(&lib.nvml_error_string(mcode));
                    }
                    messages.push(format!("nvml_minor_unavailable:{detail}"));
                    continue;
                }
                let minor_id = i64::from(minor);
                {
                    let card = ensure_card(&mut cards, minor_id);
                    if !card.handle.is_null() && card.handle != handle {
                        add_conflict(card, "duplicate_minor_from_nvml_index");
                    }
                    card.handle = handle;
                    card.visible = true;
                    card.from_nvml_index = true;
                    card.minor_source = format!("nvml:{msymbol}");
                }
                let (info, pcode, psymbol) = lib.nvml_pci_info(handle);
                if pcode != 0 {
                    let error = lib.nvml_error_string(pcode);
                    cards.get_mut(&minor_id).unwrap().pci_error = error;
                } else {
                    let mut bdf = normalize_bdf(&info.bus_id);
                    if bdf.is_empty() {
                        bdf = normalize_bdf(&info.bus_id_legacy);
                    }
                    let card = cards.get_mut(&minor_id).unwrap();
                    if bdf.is_empty() {
                        card.pci_error = "nvml_empty_pci_bus_id".to_string();
                    } else {
                        card.bdf = bdf;
                        card.pci_source = format!("nvml:{psymbol}");
                    }
                }
                let (uuid, ucode, usymbol) = lib.nvml_uuid(handle);
                if ucode != 0 {
                    let error = lib.nvml_error_string(ucode);
                    cards.get_mut(&minor_id).unwrap().uuid_error = error;
                } else {
                    let trimmed = uuid.trim();
                    if !trimmed.is_empty() {
                        let card = cards.get_mut(&minor_id).unwrap();
                        card.uuid = trimmed.to_string();
                        card.uuid_source = format!("nvml:{usymbol}");
                    }
                }
            }
        }
    }

    // 2) NVIDIA driver procfs inventory: complete physical card list even when
    // a card is hidden from NVML by eBPF/cgroup isolation.
    let proc_root = env_or("NVIDIA_PROC_ROOT", "/proc/driver/nvidia/gpus");
    let proc_records = scan_nvidia_procfs(&proc_root);
    for pg in &proc_records {
        let need_handle = {
            let card = ensure_card(&mut cards, pg.minor);
            card.has_procfs = true;
            if !card.procfs_path.is_empty() && card.procfs_path != pg.path {
                add_conflict(card, "duplicate_minor_in_procfs");
            }
            card.procfs_path = pg.path.clone();
            if !card.procfs_bdf.is_empty() && !pg.bdf.is_empty() && card.procfs_bdf != pg.bdf {
                add_conflict(card, "procfs_bdf_conflict_for_minor");
            }
            if !pg.bdf.is_empty() {
                card.procfs_bdf = pg.bdf.clone();
            }
            if !pg.uuid.is_empty() {
                card.procfs_uuid = pg.uuid.clone();
            }
            if card.minor_source.is_empty() {
                card.minor_source = "procfs:Device Minor".to_string();
            }
            if card.bdf.is_empty() && !pg.bdf.is_empty() {
                card.bdf = pg.bdf.clone();
                card.pci_source = "procfs:gpus/<pci>/information".to_string();
            } else if !card.bdf.is_empty() && !pg.bdf.is_empty() && card.bdf != pg.bdf {
                add_conflict(card, "nvml_procfs_bdf_conflict");
            }
            if card.uuid.is_empty() && !pg.uuid.is_empty() {
                card.uuid = pg.uuid.clone();
                card.uuid_source = "procfs:GPU UUID".to_string();
            } else if !card.uuid.is_empty() && !pg.uuid.is_empty() && card.uuid != pg.uuid {
                add_conflict(card, "nvml_procfs_uuid_conflict");
            }
            card.handle.is_null() && init_ok && !pg.bdf.is_empty()
        };
        if need_handle {
            let (handle, code, symbol) = lib.nvml_handle_by_pci(&pg.bdf);
            if code == 0 && !handle.is_null() {
                {
                    let card = cards.get_mut(&pg.minor).unwrap();
                    card.handle = handle;
                    card.visible = true;
                    card.from_nvml_pci = true;
                }
                let (minor, mcode, msymbol) = lib.nvml_minor(handle);
                if mcode == 0 && !is_na32(minor) && i64::from(minor) != pg.minor {
                    let reason = format!("procfs_minor_{}_nvml_minor_{minor}", pg.minor);
                    {
                        let card = cards.get_mut(&pg.minor).unwrap();
                        add_conflict(card, &reason);
                    }
                    let other_minor = i64::from(minor);
                    if other_minor != pg.minor
                        && let Some(other) = cards.get_mut(&other_minor)
                    {
                        let reason = format!("nvml_minor_{minor}_procfs_minor_{}", pg.minor);
                        add_conflict(other, &reason);
                    }
                    messages.push(format!("nvml_procfs_minor_conflict:{}!={minor}", pg.minor));
                } else if mcode == 0 && !is_na32(minor) {
                    let empty_source = cards
                        .get(&pg.minor)
                        .map(|card| card.minor_source.is_empty())
                        .unwrap_or(false);
                    if empty_source {
                        let card = cards.get_mut(&pg.minor).unwrap();
                        card.minor_source = format!("nvml:{msymbol}");
                    }
                } else if mcode != 0 {
                    let error = lib.nvml_error_string(mcode);
                    cards.get_mut(&pg.minor).unwrap().minor_error = error;
                }
                let (info, pcode, psymbol) = lib.nvml_pci_info(handle);
                if pcode == 0 {
                    let mut bdf = normalize_bdf(&info.bus_id);
                    if bdf.is_empty() {
                        bdf = normalize_bdf(&info.bus_id_legacy);
                    }
                    let card = cards.get_mut(&pg.minor).unwrap();
                    if !bdf.is_empty() && !card.bdf.is_empty() && bdf != card.bdf {
                        add_conflict(card, "nvml_handle_pci_conflict");
                    } else if !bdf.is_empty() {
                        if card.bdf.is_empty() {
                            card.bdf = bdf;
                        }
                        if card.pci_source.is_empty() {
                            card.pci_source = format!("nvml:{psymbol}");
                        }
                    }
                } else {
                    let error = lib.nvml_error_string(pcode);
                    cards.get_mut(&pg.minor).unwrap().pci_error = error;
                }
                let (uuid, ucode, usymbol) = lib.nvml_uuid(handle);
                let trimmed = uuid.trim();
                if ucode == 0 && !trimmed.is_empty() {
                    let card = cards.get_mut(&pg.minor).unwrap();
                    if !card.uuid.is_empty() && card.uuid != trimmed {
                        add_conflict(card, "nvml_uuid_conflict");
                    } else if card.uuid.is_empty() {
                        card.uuid = trimmed.to_string();
                        card.uuid_source = format!("nvml:{usymbol}");
                    }
                }
            } else {
                let mut detail = format!("{symbol} code={code}");
                if code != 0 {
                    detail.push(' ');
                    detail.push_str(&lib.nvml_error_string(code));
                }
                cards.get_mut(&pg.minor).unwrap().handle_error = detail;
            }
        }
    }

    // 3) Device nodes are inventory evidence too; without procfs/NVML mapping
    // they fail closed (unknown identity, busy).
    let dev_root = env_or("NVIDIA_DEVICE_ROOT", "/dev");
    let dev_nodes = scan_device_nodes(&dev_root, "nvidia");
    for node in &dev_nodes {
        let card = ensure_card(&mut cards, node.minor);
        card.from_device_node = true;
        if card.minor_source.is_empty() {
            card.minor_source = format!("device_node:{}", node.path);
        }
    }

    // Cross-card BDF uniqueness: two physical minors claiming one PCI function
    // is ambiguous and must fail closed for both.
    let mut bdf_owners: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for (&minor, card) in &cards {
        if !card.bdf.is_empty() {
            bdf_owners.entry(card.bdf.clone()).or_default().push(minor);
        }
    }
    for (bdf, mut owners) in bdf_owners {
        if owners.len() > 1 {
            owners.sort_unstable();
            let reason = format!("duplicate_pci_bdf:{bdf}");
            for minor in &owners {
                add_conflict(cards.get_mut(minor).unwrap(), &reason);
            }
            let rendered = owners
                .iter()
                .map(|minor| minor.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            messages.push(format!("duplicate_pci_bdf:{bdf} minors=[{rendered}]"));
        }
    }
    for card in cards.values_mut() {
        if card.bdf.is_empty() {
            add_conflict(card, "pci_bdf_unknown");
        }
        if card.minor_source.is_empty() {
            add_conflict(card, "physical_minor_unknown");
        }
        if card.identity_ambiguous {
            card.mapping_certain = false;
            card.visible = card.visible && !card.handle.is_null();
        } else {
            card.mapping_certain =
                !card.bdf.is_empty() && !card.minor_source.is_empty() && card.minor >= 0;
        }
    }

    let minors: Vec<i64> = cards.keys().copied().collect();
    let mut devices: Vec<NvidiaDevice> = Vec::with_capacity(minors.len());
    let mut busy_ids: Vec<i64> = Vec::new();
    let mut idle: i64 = 0;
    let threshold = idle_memory_threshold_mb();
    let coverage_compute = "compute".to_string();

    for minor in minors {
        let card = cards.get(&minor).unwrap();
        let mut dev = NvidiaDevice {
            minor,
            pci_bus_id: None,
            uuid: None,
            visible: card.visible && !card.handle.is_null(),
            busy: false,
            mapping_certain: card.mapping_certain,
            memory_total_mb: None,
            memory_used_mb: None,
            utilization_percent: None,
            processes_known: false,
            processes_coverage: None,
            processes: Vec::new(),
            identity_ambiguous: card.identity_ambiguous,
            memory_regions: Vec::new(),
            utilization_kind: "gpu_compute".to_string(),
            field_status: BTreeMap::new(),
            diagnostics: BTreeMap::new(),
            provenance: None,
            timestamp: ts,
        };
        let mut field_sources: BTreeMap<String, String> = BTreeMap::new();
        if !card.bdf.is_empty() {
            dev.pci_bus_id = Some(card.bdf.clone());
            dev.field_status.insert(
                "pci_bus_id".to_string(),
                FieldStatus::known(&card.pci_source, ts),
            );
            field_sources.insert("pci_bus_id".to_string(), card.pci_source.clone());
        } else {
            let reason = if !card.pci_error.is_empty() {
                card.pci_error.clone()
            } else {
                "pci_bus_id_unavailable".to_string()
            };
            dev.field_status.insert(
                "pci_bus_id".to_string(),
                FieldStatus::unknown("unknown", &reason, &card.pci_source, ts),
            );
        }
        if !card.uuid.is_empty() {
            dev.uuid = Some(card.uuid.clone());
            dev.field_status.insert(
                "uuid".to_string(),
                FieldStatus::known(&card.uuid_source, ts),
            );
            field_sources.insert("uuid".to_string(), card.uuid_source.clone());
        } else {
            let reason = if !card.uuid_error.is_empty() {
                card.uuid_error.clone()
            } else {
                "uuid_unavailable".to_string()
            };
            dev.field_status.insert(
                "uuid".to_string(),
                FieldStatus::unknown("unknown", &reason, &card.uuid_source, ts),
            );
        }
        if !card.handle.is_null() && card.visible {
            dev.field_status.insert(
                "visible".to_string(),
                FieldStatus {
                    status: "known".to_string(),
                    reason: "nvml_handle_present".to_string(),
                    source: String::new(),
                    timestamp: ts,
                },
            );
        } else {
            let reason = if !card.handle_error.is_empty() {
                card.handle_error.clone()
            } else {
                "nvml_handle_unavailable".to_string()
            };
            dev.field_status.insert(
                "visible".to_string(),
                FieldStatus::unknown("unknown", &reason, "nvml", ts),
            );
        }
        if card.mapping_certain {
            dev.field_status.insert(
                "mapping".to_string(),
                FieldStatus::known(&card.minor_source, ts),
            );
        } else {
            let reasons = if card.conflict_reasons.is_empty() {
                vec!["mapping_uncertain".to_string()]
            } else {
                card.conflict_reasons.clone()
            };
            dev.field_status.insert(
                "mapping".to_string(),
                FieldStatus::unknown("unknown", &reasons.join(","), &card.minor_source, ts),
            );
        }

        dev.diagnostics.insert(
            "minor_source".to_string(),
            Value::String(card.minor_source.clone()),
        );
        if !card.conflict_reasons.is_empty() {
            dev.diagnostics.insert(
                "conflicts".to_string(),
                value_string_list(&card.conflict_reasons),
            );
        }
        if !card.handle_error.is_empty() {
            dev.diagnostics.insert(
                "handle_error".to_string(),
                Value::String(card.handle_error.clone()),
            );
        }
        if !card.pci_error.is_empty() {
            dev.diagnostics.insert(
                "pci_error".to_string(),
                Value::String(card.pci_error.clone()),
            );
        }
        if !card.minor_error.is_empty() {
            dev.diagnostics.insert(
                "minor_error".to_string(),
                Value::String(card.minor_error.clone()),
            );
        }
        if card.has_procfs {
            dev.diagnostics.insert(
                "procfs".to_string(),
                Value::String(card.procfs_path.clone()),
            );
        }
        if card.from_nvml_index {
            dev.diagnostics
                .insert("nvml_index".to_string(), Value::Bool(true));
        }
        if card.from_nvml_pci {
            dev.diagnostics
                .insert("nvml_pci_lookup".to_string(), Value::Bool(true));
        }
        if card.from_device_node {
            dev.diagnostics
                .insert("device_node".to_string(), Value::Bool(true));
        }

        // A mapping conflict/hidden card never contributes trusted metrics.
        if !dev.visible || !card.mapping_certain {
            let mut status = "unknown";
            let mut reason = "vendor_hidden".to_string();
            if !card.mapping_certain {
                status = "ambiguous";
                reason = "mapping_uncertain".to_string();
            } else if !card.handle_error.is_empty() {
                reason = card.handle_error.clone();
            }
            let unknown = FieldStatus::unknown(status, &reason, "nvml", ts);
            dev.field_status
                .insert("memory_total_mb".to_string(), unknown.clone());
            dev.field_status
                .insert("memory_used_mb".to_string(), unknown.clone());
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown(status, &reason, "nvml", ts),
            );
            dev.field_status.insert(
                "processes".to_string(),
                FieldStatus::unknown(status, &reason, "nvml", ts),
            );
            let total_fs = dev.field_status.get("memory_total_mb").unwrap().clone();
            let used_fs = dev.field_status.get("memory_used_mb").unwrap().clone();
            let mut region_fields = BTreeMap::new();
            region_fields.insert("total_mb".to_string(), total_fs);
            region_fields.insert("used_mb".to_string(), used_fs);
            dev.memory_regions.push(MemoryRegion {
                kind: "device_memory".to_string(),
                name: "device_memory".to_string(),
                total_mb: None,
                used_mb: None,
                status: status.to_string(),
                reason,
                source: "nvml".to_string(),
                timestamp: ts,
                field_status: region_fields,
            });
            dev.busy = true;
            dev.processes_known = false;
            dev.processes_coverage = None;
            dev.processes = Vec::new();
            dev.provenance = Some(DeviceProvenance {
                vendor: vendor.to_string(),
                library: library_selected.clone(),
                fields: field_sources,
                timestamp: ts,
            });
            busy_ids.push(minor);
            devices.push(dev);
            continue;
        }

        // Memory
        let (mem, mut total_status, mut used_status, free_status) =
            lib.nvml_memory(card.handle, ts);
        let mut total_mb: Option<f64> = None;
        let mut used_mb: Option<f64> = None;
        if total_status.status == "known" {
            total_mb = Some(bytes_to_mb(mem.total));
        } else {
            dev.field_status
                .insert("memory_total_mb".to_string(), total_status.clone());
        }
        if used_status.status == "known" {
            used_mb = Some(bytes_to_mb(mem.used));
        } else {
            dev.field_status
                .insert("memory_used_mb".to_string(), used_status.clone());
        }
        let mut invalid_memory = false;
        if let (Some(total_value), Some(used_value)) = (total_mb, used_mb)
            && (total_value <= 0.0 || used_value > total_value || used_value < 0.0)
        {
            invalid_memory = true;
            let reason = format!(
                "invalid_memory_total={}_used={}",
                format_go_g(total_value),
                format_go_g(used_value)
            );
            total_status = FieldStatus::unknown("error", &reason, &mem.source, ts);
            used_status = FieldStatus::unknown("error", &reason, &mem.source, ts);
            dev.field_status
                .insert("memory_total_mb".to_string(), total_status.clone());
            dev.field_status
                .insert("memory_used_mb".to_string(), used_status.clone());
            total_mb = None;
            used_mb = None;
        }
        if total_status.status == "known" && !invalid_memory {
            dev.memory_total_mb = total_mb;
            if !dev.field_status.contains_key("memory_total_mb") {
                dev.field_status
                    .insert("memory_total_mb".to_string(), total_status.clone());
            }
            field_sources.insert("memory_total_mb".to_string(), mem.source.clone());
        } else {
            dev.memory_total_mb = None;
            if !dev.field_status.contains_key("memory_total_mb") {
                dev.field_status
                    .insert("memory_total_mb".to_string(), total_status.clone());
            }
        }
        if used_status.status == "known" && !invalid_memory {
            dev.memory_used_mb = used_mb;
            if !dev.field_status.contains_key("memory_used_mb") {
                dev.field_status
                    .insert("memory_used_mb".to_string(), used_status.clone());
            }
            field_sources.insert("memory_used_mb".to_string(), mem.source.clone());
        } else {
            dev.memory_used_mb = None;
            if !dev.field_status.contains_key("memory_used_mb") {
                dev.field_status
                    .insert("memory_used_mb".to_string(), used_status.clone());
            }
        }
        let mut region_status = "known";
        let mut region_reason = String::new();
        if dev.memory_total_mb.is_none() || dev.memory_used_mb.is_none() {
            region_status = "unknown";
            region_reason = "partial_or_unknown_memory_fields".to_string();
        }
        let total_fs = dev.field_status.get("memory_total_mb").unwrap().clone();
        let used_fs = dev.field_status.get("memory_used_mb").unwrap().clone();
        let mut region_fields = BTreeMap::new();
        region_fields.insert("total_mb".to_string(), total_fs);
        region_fields.insert("used_mb".to_string(), used_fs);
        dev.memory_regions.push(MemoryRegion {
            kind: "device_memory".to_string(),
            name: "device_memory".to_string(),
            total_mb: dev.memory_total_mb,
            used_mb: dev.memory_used_mb,
            status: region_status.to_string(),
            reason: region_reason,
            source: mem.source.clone(),
            timestamp: ts,
            field_status: region_fields,
        });
        dev.diagnostics.insert(
            "memory_free_mb".to_string(),
            if free_status.status == "known" {
                json!(bytes_to_mb(mem.free))
            } else {
                Value::Null
            },
        );

        // Utilization: never substitute memory utilization or N/A zero.
        let (gpu_util, _mem_util, util_code, util_symbol) = lib.nvml_utilization(card.handle);
        let util_source = format!("nvml:{util_symbol}");
        if util_code != 0 || is_na32(gpu_util) {
            let mut status = "unknown";
            let mut reason = "nvml_value_not_available".to_string();
            if util_code != 0 {
                let (returned_status, returned_reason) = status_for_return(vendor, util_code);
                status = returned_status;
                reason = returned_reason;
                let detail = lib.nvml_error_string(util_code);
                if !detail.is_empty() {
                    reason = format!("{reason}: {detail}");
                }
            }
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown(status, &reason, &util_source, ts),
            );
            dev.utilization_percent = None;
        } else if gpu_util > 100 {
            let reason = format!("utilization_out_of_range={gpu_util}");
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown("error", &reason, &util_source, ts),
            );
            dev.utilization_percent = None;
        } else {
            dev.utilization_percent = Some(f64::from(gpu_util));
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::known(&util_source, ts),
            );
            field_sources.insert("utilization_percent".to_string(), util_source);
        }

        // Compute process coverage (details only; minimal mode stays cheap and
        // matches the legacy no-arg protocol).
        if details {
            let (processes, known, status, reason, _attempts) =
                lib.nvml_compute_processes(card.handle);
            if known {
                dev.processes_known = true;
                dev.processes_coverage = Some(coverage_compute.clone());
                dev.field_status.insert(
                    "processes".to_string(),
                    FieldStatus::known("nvml:compute", ts),
                );
                field_sources.insert("processes".to_string(), "nvml:compute".to_string());
                for process in processes {
                    let memory_mb = if !process.used_na {
                        Some(bytes_to_mb(process.used_bytes))
                    } else {
                        None
                    };
                    dev.processes.push(Process {
                        pid: process.pid,
                        memory_mb,
                        has_memory: true,
                        chip_id: None,
                        has_chip: false,
                    });
                }
            } else {
                dev.processes_known = false;
                dev.processes_coverage = None;
                let status_value = if status == "missing_symbol" {
                    "unsupported"
                } else {
                    status.as_str()
                };
                dev.field_status.insert(
                    "processes".to_string(),
                    FieldStatus::unknown(status_value, &reason, "nvml:compute", ts),
                );
                dev.processes = Vec::new();
            }
        } else {
            dev.processes_known = false;
            dev.processes_coverage = None;
            dev.field_status.insert(
                "processes".to_string(),
                FieldStatus::unknown("unknown", "details_not_requested", "nvml:compute", ts),
            );
            dev.processes = Vec::new();
        }

        let mut busy = true;
        if dev.visible
            && card.mapping_certain
            && matches!(dev.utilization_percent, Some(value) if value == 0.0)
            && dev.memory_total_mb.is_some_and(|value| value > 0.0)
            && dev.memory_used_mb.is_some_and(|value| value <= threshold)
        {
            busy = false;
            if details && dev.processes_known && !dev.processes.is_empty() {
                busy = true;
            }
        }
        dev.busy = busy;
        if busy {
            busy_ids.push(minor);
        } else {
            idle += 1;
        }
        dev.provenance = Some(DeviceProvenance {
            vendor: vendor.to_string(),
            library: library_selected.clone(),
            fields: field_sources,
            timestamp: ts,
        });
        devices.push(dev);
    }

    let device_count = devices.len() as i64;
    let node_count = dev_nodes.len() as i64;
    let out = if details {
        Output {
            total: device_count,
            idle,
            busy_ids,
            vendor: vendor.to_string(),
            devices: Some(devices),
            collected_at: Some(ts),
            provenance: Some(Provenance {
                collector: "neu-box-telemetry".to_string(),
                version: COLLECTOR_VERSION.to_string(),
                vendor: vendor.to_string(),
                library: lib.provenance(&init_name, &init_detail),
                queried_at: ts,
            }),
            diagnostics: Some(Diagnostics {
                messages,
                device_nodes: node_count,
                vendor_devices: device_count,
                process_buffer_limit: 0,
                process_scope: String::new(),
                process_count_race_retries: 0,
            }),
        }
    } else {
        Output {
            total: device_count,
            idle,
            busy_ids,
            vendor: String::new(),
            devices: None,
            collected_at: None,
            provenance: None,
            diagnostics: None,
        }
    };
    if init_ok {
        lib.call_nvml_shutdown();
    }
    lib.close();
    out
}

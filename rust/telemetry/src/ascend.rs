use crate::dynamic::{
    DCMI_PROCESS_CAPACITY, DcmiPciInfoResult, DynamicLibrary, MISSING_SYMBOL_CODE,
};
use crate::model::{
    AscendDevice, COLLECTOR_VERSION, DeviceProvenance, Diagnostics, FieldStatus, MemoryRegion,
    Output, Process, Provenance, is_na32, is_na64, status_for_return,
};
use crate::system::{DeviceNode, env_or, normalize_bdf, scan_device_nodes, sysfs_bdf_for_node};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

struct AscendChip {
    card_id: i64,
    device_id: i64,
    bdf: String,
    pci_error: String,
    pci_source: String,
    logic_id: i64,
    has_logic_id: bool,
    logic_error: String,
    phy_id: u32,
    has_phy_id: bool,
    phy_error: String,
    device_node: Option<usize>,
    mapping_source: String,
    conflicts: Vec<String>,
}

impl AscendChip {
    fn new(card_id: i64, device_id: i64) -> Self {
        Self {
            card_id,
            device_id,
            bdf: String::new(),
            pci_error: String::new(),
            pci_source: String::new(),
            logic_id: 0,
            has_logic_id: false,
            logic_error: String::new(),
            phy_id: 0,
            has_phy_id: false,
            phy_error: String::new(),
            device_node: None,
            mapping_source: String::new(),
            conflicts: Vec::new(),
        }
    }
}

struct AscendCard {
    node: Option<DeviceNode>,
    chips: Vec<usize>,
    visible: bool,
    mapping_certain: bool,
    identity_ambiguous: bool,
    conflicts: Vec<String>,
}

impl AscendCard {
    fn new(_minor: i64) -> Self {
        Self {
            node: None,
            chips: Vec::new(),
            visible: false,
            mapping_certain: false,
            identity_ambiguous: false,
            conflicts: Vec::new(),
        }
    }
}

fn add_ascend_conflict(card: &mut AscendCard, reason: &str) {
    card.identity_ambiguous = true;
    card.mapping_certain = false;
    if card.conflicts.iter().any(|existing| existing == reason) {
        return;
    }
    card.conflicts.push(reason.to_string());
}

fn ensure_physical(
    physical: &mut BTreeMap<i64, AscendCard>,
    minor: i64,
    node: Option<DeviceNode>,
) -> &mut AscendCard {
    let card = physical
        .entry(minor)
        .or_insert_with(|| AscendCard::new(minor));
    if card.node.is_none() && node.is_some() {
        card.node = node;
    }
    card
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

fn dcmi_pci_string(info: &DcmiPciInfoResult) -> String {
    normalize_bdf(&format!(
        "{:04x}:{:02x}:{:02x}.{:x}",
        info.domain, info.bus, info.device, info.function
    ))
}

fn value_string_list(values: &[String]) -> Value {
    Value::Array(
        values
            .iter()
            .map(|item| Value::String(item.clone()))
            .collect(),
    )
}

fn rendered_minors(owners: &[i64]) -> String {
    owners
        .iter()
        .map(|minor| minor.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn query_ascend(details: bool) -> Output<AscendDevice> {
    let ts = now_seconds();
    let vendor = "ascend";
    let mut messages: Vec<String> = Vec::new();
    let mut lib = DynamicLibrary::open(
        vendor,
        &[
            "libdcmi.so",
            "libdcmi.so.0",
            "libdcmi.so.1",
            "libdrvdcmi.so",
        ],
        &[
            "NEU_BOX_TELEMETRY_DCMI_LIB",
            "NEU_BOX_DCMI_LIB",
            "NEU_BOX_DCMI_LIBRARY",
        ],
    );
    let library_selected = lib.selected().to_string();
    if !lib.is_loaded() {
        messages.push("dcmi_library_unavailable".to_string());
    }
    let mut init_name = String::new();
    let mut init_detail = String::new();
    let mut init_ok = false;
    if lib.is_loaded() {
        let (name, code, detail) = lib.dcmi_init();
        init_name = name;
        init_detail = detail;
        if code == 0 {
            init_ok = true;
        } else {
            if init_detail.is_empty() {
                let (status, reason) = status_for_return(vendor, code);
                init_detail = format!("{status}: {reason}");
            }
            messages.push(format!("dcmi_init_failed:{init_detail}"));
        }
    }

    let dev_root = env_or("NPU_DEVICE_ROOT", "/dev");
    let dev_nodes = scan_device_nodes(&dev_root, "davinci");
    let mut nodes_by_id: HashMap<i64, usize> = HashMap::new();
    let mut nodes_by_minor: HashMap<i64, usize> = HashMap::new();
    for (index, node) in dev_nodes.iter().enumerate() {
        if nodes_by_id.contains_key(&node.id) {
            messages.push(format!("duplicate_device_node_id:{}", node.id));
        }
        nodes_by_id.insert(node.id, index);
        if nodes_by_minor.contains_key(&node.minor) {
            messages.push(format!("duplicate_device_minor:{}", node.minor));
        }
        nodes_by_minor.insert(node.minor, index);
    }

    let mut chips: Vec<AscendChip> = Vec::new();
    if init_ok {
        let (cards_option, code, symbol, reason) = lib.dcmi_card_list();
        if code != 0 || symbol.is_empty() {
            let detail = if !reason.is_empty() {
                reason
            } else {
                format!("{symbol} code={code}")
            };
            messages.push(format!("dcmi_card_list_unavailable:{detail}"));
        } else {
            if let Some(mut cards) = cards_option {
                const MAX_DCMI_CARDS: usize = 64;
                if cards.len() > MAX_DCMI_CARDS {
                    messages.push(format!(
                        "dcmi_card_list_exceeds_cap:{}>{MAX_DCMI_CARDS}",
                        cards.len()
                    ));
                    cards.truncate(MAX_DCMI_CARDS);
                }
                for card_id in cards {
                    let (max_chips, _mcu_id, _cpu_id, dcode, dsymbol, dreason) =
                        lib.dcmi_device_id_in_card(card_id);
                    if dcode != 0 {
                        let detail = if !dreason.is_empty() {
                            dreason
                        } else {
                            format!("{dsymbol} code={dcode}")
                        };
                        messages.push(format!(
                            "dcmi_device_id_in_card_failed:card={card_id}:{detail}"
                        ));
                        continue;
                    }
                    if !(0..=256).contains(&max_chips) {
                        messages.push(format!(
                            "dcmi_device_id_in_card_invalid:card={card_id}:max={max_chips}"
                        ));
                        continue;
                    }
                    for chip_id in 0..max_chips {
                        let mut chip = AscendChip::new(card_id, chip_id);
                        let (pci, pcode, psymbol) = lib.dcmi_pci_info(card_id, chip_id);
                        if pcode == MISSING_SYMBOL_CODE {
                            chip.pci_error = format!("missing_symbol:{psymbol}");
                        } else if pcode != 0 {
                            chip.pci_error = format!("{psymbol} code={pcode}");
                        } else {
                            let bdf = dcmi_pci_string(&pci);
                            if bdf.is_empty() {
                                chip.pci_error = "dcmi_empty_pci_bdf".to_string();
                            } else {
                                chip.bdf = bdf;
                                chip.pci_source = format!("dcmi:{psymbol}");
                            }
                        }
                        let (logic, lcode, lsymbol) = lib.dcmi_logic_id(card_id, chip_id);
                        if lcode == 0 && logic >= 0 {
                            chip.logic_id = logic;
                            chip.has_logic_id = true;
                        } else if lcode == MISSING_SYMBOL_CODE {
                            chip.logic_error = format!("missing_symbol:{lsymbol}");
                        } else if lcode != 0 {
                            chip.logic_error = format!("{lsymbol} code={lcode}");
                        } else {
                            chip.logic_error = format!("{lsymbol} logic_id_invalid={logic}");
                        }
                        if chip.has_logic_id {
                            let (phy, pcode, psymbol) =
                                lib.dcmi_phyid_from_logicid(chip.logic_id as u32);
                            if pcode == 0 && !is_na32(phy) {
                                chip.phy_id = phy;
                                chip.has_phy_id = true;
                            } else if pcode == MISSING_SYMBOL_CODE {
                                chip.phy_error = format!("missing_symbol:{psymbol}");
                            } else if pcode != 0 {
                                chip.phy_error = format!("{psymbol} code={pcode}");
                            } else {
                                chip.phy_error = "dcmi_phy_id_not_available".to_string();
                            }
                        }
                        // Explicit mapping candidates. Per dcmi_115 the
                        // /dev/davinciN suffix is the physical ID returned by
                        // dcmi_get_device_phyid_from_logicid; logic id is only a
                        // fallback when the physical-id API is unavailable.
                        let mut candidate: Option<usize> = None;
                        if chip.has_phy_id {
                            candidate = nodes_by_id.get(&i64::from(chip.phy_id)).copied();
                            if candidate.is_some() {
                                chip.mapping_source =
                                    format!("dcmi_phy_id:/dev/davinci{}", chip.phy_id);
                            }
                        }
                        if !chip.bdf.is_empty() {
                            let mut sysfs_candidate: Option<usize> = None;
                            let mut sysfs_count = 0usize;
                            for (index, node) in dev_nodes.iter().enumerate() {
                                if sysfs_bdf_for_node(node) == chip.bdf {
                                    sysfs_candidate = Some(index);
                                    sysfs_count += 1;
                                }
                            }
                            if sysfs_count == 1 {
                                if candidate.is_some() && candidate != sysfs_candidate {
                                    chip.conflicts
                                        .push("logic_id_sysfs_mapping_conflict".to_string());
                                } else if candidate.is_none() {
                                    candidate = sysfs_candidate;
                                    chip.mapping_source = format!("sysfs_bdf:{}", chip.bdf);
                                }
                            } else if sysfs_count > 1 {
                                chip.conflicts
                                    .push("ambiguous_sysfs_bdf_mapping".to_string());
                            }
                        }
                        if candidate.is_some() {
                            chip.device_node = candidate;
                        }
                        chips.push(chip);
                    }
                }
            }
        }
    }

    let mut physical: BTreeMap<i64, AscendCard> = BTreeMap::new();
    for node in &dev_nodes {
        ensure_physical(&mut physical, node.minor, Some(node.clone()));
    }
    let mut unmapped_chips = 0usize;
    for (chip_index, chip) in chips.iter().enumerate() {
        if chip.device_node.is_none() {
            unmapped_chips += 1;
            let fallback_id = if chip.has_phy_id {
                i64::from(chip.phy_id)
            } else if chip.has_logic_id {
                chip.logic_id
            } else {
                -1
            };
            if dev_nodes.is_empty() && fallback_id >= 0 {
                let card = ensure_physical(&mut physical, fallback_id, None);
                card.chips.push(chip_index);
                add_ascend_conflict(card, "device_node_missing");
            }
            continue;
        }
        let node_index = chip.device_node.unwrap();
        let node = &dev_nodes[node_index];
        let card = ensure_physical(&mut physical, node.minor, Some(node.clone()));
        card.chips.push(chip_index);
    }
    if unmapped_chips > 0 {
        messages.push(format!("dcmi_unmapped_chips:{unmapped_chips}"));
    }

    let minor_list: Vec<i64> = physical.keys().copied().collect();
    let mut bdf_owners: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut phy_owners: BTreeMap<u32, Vec<i64>> = BTreeMap::new();
    for &minor in &minor_list {
        let card = physical.get_mut(&minor).unwrap();
        if card.chips.is_empty() {
            add_ascend_conflict(card, "dcmi_device_not_visible");
            card.visible = false;
            continue;
        }
        if card.chips.len() > 1 {
            add_ascend_conflict(card, "multiple_chips_claim_same_device_node");
        }
        let chip = &chips[card.chips[0]];
        for reason in &chip.conflicts {
            add_ascend_conflict(card, reason);
        }
        card.visible = true;
        if !chip.bdf.is_empty() {
            bdf_owners.entry(chip.bdf.clone()).or_default().push(minor);
        } else {
            add_ascend_conflict(card, "pci_bdf_unknown");
        }
        if card.node.is_none() {
            add_ascend_conflict(card, "device_node_missing");
        } else if chip.has_phy_id {
            let mismatch = card
                .node
                .as_ref()
                .is_some_and(|node| i64::from(chip.phy_id) != node.id);
            if mismatch {
                add_ascend_conflict(card, "phy_id_device_node_mismatch");
            }
        } else if chip.has_logic_id {
            let mismatch = card
                .node
                .as_ref()
                .is_some_and(|node| chip.logic_id != node.id);
            if mismatch {
                add_ascend_conflict(card, "logic_id_device_node_mismatch");
            }
        }
        if chip.has_phy_id {
            phy_owners.entry(chip.phy_id).or_default().push(minor);
        }
        if !chip.has_logic_id
            && !chip.has_phy_id
            && card.node.is_some()
            && chip.mapping_source.is_empty()
        {
            add_ascend_conflict(card, "logic_id_unavailable");
        }
    }
    for (bdf, mut owners) in bdf_owners {
        if owners.len() > 1 {
            owners.sort_unstable();
            let reason = format!("duplicate_pci_bdf:{bdf}");
            for minor in &owners {
                add_ascend_conflict(physical.get_mut(minor).unwrap(), &reason);
            }
            messages.push(format!(
                "duplicate_pci_bdf:{bdf} minors=[{}]",
                rendered_minors(&owners)
            ));
        }
    }
    for (phy, mut owners) in phy_owners {
        if owners.len() > 1 {
            owners.sort_unstable();
            let reason = format!("duplicate_phy_id:{phy}");
            for minor in &owners {
                add_ascend_conflict(physical.get_mut(minor).unwrap(), &reason);
            }
            messages.push(format!(
                "duplicate_phy_id:{phy} minors=[{}]",
                rendered_minors(&owners)
            ));
        }
    }
    for &minor in &minor_list {
        let card = physical.get_mut(&minor).unwrap();
        if !card.chips.is_empty() && !card.identity_ambiguous {
            let chip = &chips[card.chips[0]];
            card.mapping_certain = !chip.bdf.is_empty()
                && card.node.is_some()
                && !chip.mapping_source.is_empty()
                && !card.identity_ambiguous;
        } else {
            card.mapping_certain = false;
        }
    }

    let mut devices: Vec<AscendDevice> = Vec::with_capacity(minor_list.len());
    let mut busy_ids: Vec<i64> = Vec::new();
    let mut idle: i64 = 0;
    let coverage_svm = "svm".to_string();

    for &minor in &minor_list {
        let card = physical.get(&minor).unwrap();
        let mut dev = AscendDevice {
            npu_id: minor,
            minor,
            vendor_card_id: None,
            vendor_device_id: None,
            logic_id: None,
            phy_id: None,
            chip_id: None,
            pci_bus_id: None,
            visible: card.visible,
            busy: true,
            mapping_certain: card.mapping_certain,
            memory_total_mb: None,
            memory_used_mb: None,
            utilization_percent: None,
            processes_known: false,
            processes_coverage: None,
            processes: Vec::new(),
            identity_ambiguous: card.identity_ambiguous,
            memory_regions: Vec::new(),
            utilization_kind: "ai_core".to_string(),
            field_status: BTreeMap::new(),
            diagnostics: BTreeMap::new(),
            provenance: None,
            timestamp: ts,
        };
        let mut field_sources: BTreeMap<String, String> = BTreeMap::new();
        let chip: Option<&AscendChip> = if card.chips.is_empty() {
            None
        } else {
            Some(&chips[card.chips[0]])
        };
        if let Some(chip) = chip {
            dev.vendor_card_id = Some(chip.card_id);
            dev.vendor_device_id = Some(chip.device_id);
            if chip.has_logic_id {
                dev.logic_id = Some(chip.logic_id);
            }
            if chip.has_phy_id {
                dev.phy_id = Some(chip.phy_id);
            }
            if !chip.bdf.is_empty() {
                dev.pci_bus_id = Some(chip.bdf.clone());
                dev.field_status.insert(
                    "pci_bus_id".to_string(),
                    FieldStatus::known(&chip.pci_source, ts),
                );
                field_sources.insert("pci_bus_id".to_string(), chip.pci_source.clone());
            } else {
                let reason = if !chip.pci_error.is_empty() {
                    chip.pci_error.clone()
                } else {
                    "pci_bus_id_unavailable".to_string()
                };
                dev.field_status.insert(
                    "pci_bus_id".to_string(),
                    FieldStatus::unknown("unknown", &reason, &chip.pci_source, ts),
                );
            }
            if dev.mapping_certain {
                dev.chip_id = Some(chip.device_id);
                dev.field_status.insert(
                    "mapping".to_string(),
                    FieldStatus::known(&chip.mapping_source, ts),
                );
            } else {
                dev.field_status.insert(
                    "mapping".to_string(),
                    FieldStatus::unknown(
                        "ambiguous",
                        &card.conflicts.join(","),
                        &chip.mapping_source,
                        ts,
                    ),
                );
            }
            dev.diagnostics.insert(
                "mapping_source".to_string(),
                Value::String(chip.mapping_source.clone()),
            );
            dev.diagnostics
                .insert("card_id".to_string(), json!(chip.card_id));
            dev.diagnostics
                .insert("device_id".to_string(), json!(chip.device_id));
            if chip.has_logic_id {
                dev.diagnostics
                    .insert("logic_id".to_string(), json!(chip.logic_id));
            }
            if !chip.logic_error.is_empty() {
                dev.diagnostics.insert(
                    "logic_error".to_string(),
                    Value::String(chip.logic_error.clone()),
                );
            }
            if !chip.pci_error.is_empty() {
                dev.diagnostics.insert(
                    "pci_error".to_string(),
                    Value::String(chip.pci_error.clone()),
                );
            }
            if !chip.phy_error.is_empty() {
                dev.diagnostics.insert(
                    "phy_error".to_string(),
                    Value::String(chip.phy_error.clone()),
                );
            }
            if !chip.conflicts.is_empty() {
                dev.diagnostics.insert(
                    "chip_conflicts".to_string(),
                    value_string_list(&chip.conflicts),
                );
            }
        } else {
            dev.pci_bus_id = None;
            dev.field_status.insert(
                "pci_bus_id".to_string(),
                FieldStatus::unknown("unknown", "dcmi_device_not_visible", "dcmi", ts),
            );
            dev.field_status.insert(
                "mapping".to_string(),
                FieldStatus::unknown("ambiguous", "dcmi_device_not_visible", "", ts),
            );
        }
        if !card.conflicts.is_empty() {
            dev.diagnostics
                .insert("conflicts".to_string(), value_string_list(&card.conflicts));
        }
        if let Some(node) = &card.node {
            dev.diagnostics
                .insert("device_node".to_string(), Value::String(node.path.clone()));
        }

        if !card.visible || !card.mapping_certain || chip.is_none() {
            let mut status = "ambiguous";
            let mut reason = "mapping_uncertain".to_string();
            if !card.visible {
                status = "unknown";
                reason = "dcmi_device_not_visible".to_string();
            } else if !card.mapping_certain && !card.conflicts.is_empty() {
                reason = card.conflicts.join(",");
            }
            dev.field_status.insert(
                "memory_total_mb".to_string(),
                FieldStatus::unknown(status, &reason, "dcmi", ts),
            );
            dev.field_status.insert(
                "memory_used_mb".to_string(),
                FieldStatus::unknown(status, &reason, "dcmi", ts),
            );
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown(status, &reason, "dcmi", ts),
            );
            dev.field_status.insert(
                "processes".to_string(),
                FieldStatus::unknown(status, &reason, "dcmi", ts),
            );
            let total_fs = dev.field_status.get("memory_total_mb").unwrap().clone();
            let used_fs = dev.field_status.get("memory_used_mb").unwrap().clone();
            let mut region_fields = BTreeMap::new();
            region_fields.insert("total_mb".to_string(), total_fs);
            region_fields.insert("used_mb".to_string(), used_fs);
            dev.memory_regions.push(MemoryRegion {
                kind: "hbm".to_string(),
                name: "hbm".to_string(),
                total_mb: None,
                used_mb: None,
                status: status.to_string(),
                reason,
                source: "dcmi".to_string(),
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
        let chip = chip.unwrap();

        // HBM is the only Ascend memory provider returned here.
        let (hbm, hcode, hsymbol) = lib.dcmi_hbm_info(chip.card_id, chip.device_id);
        let hbm_source = format!("dcmi:{hsymbol}");
        let mut hbm_total: Option<f64> = None;
        let mut hbm_used: Option<f64> = None;
        let mut hbm_status = FieldStatus::known(&hbm_source, ts);
        if hcode == MISSING_SYMBOL_CODE {
            hbm_status = FieldStatus::unknown(
                "unsupported",
                &format!("missing_symbol:{hsymbol}"),
                &hbm_source,
                ts,
            );
        } else if hcode != 0 {
            let (status, reason) = status_for_return("ascend", hcode);
            hbm_status = FieldStatus::unknown(status, &reason, &hbm_source, ts);
        } else {
            let mut total_known = !is_na64(hbm.size_mb);
            let mut used_known = !is_na64(hbm.usage_mb);
            if total_known && used_known && (hbm.size_mb == 0 || hbm.usage_mb > hbm.size_mb) {
                let reason = format!("invalid_hbm_size={}_usage={}", hbm.size_mb, hbm.usage_mb);
                hbm_status = FieldStatus::unknown("error", &reason, &hbm_source, ts);
                total_known = false;
                used_known = false;
            }
            let total_field = if total_known {
                hbm_status.clone()
            } else {
                FieldStatus::unknown("unknown", "nvml_value_not_available", &hbm_source, ts)
            };
            let used_field = if used_known {
                hbm_status.clone()
            } else {
                FieldStatus::unknown("unknown", "nvml_value_not_available", &hbm_source, ts)
            };
            if total_known {
                hbm_total = Some(hbm.size_mb as f64);
                dev.field_status.insert(
                    "memory_total_mb".to_string(),
                    FieldStatus::known(&hbm_source, ts),
                );
                field_sources.insert("memory_total_mb".to_string(), hbm_source.clone());
            } else {
                dev.field_status
                    .insert("memory_total_mb".to_string(), total_field);
            }
            if used_known {
                hbm_used = Some(hbm.usage_mb as f64);
                dev.field_status.insert(
                    "memory_used_mb".to_string(),
                    FieldStatus::known(&hbm_source, ts),
                );
                field_sources.insert("memory_used_mb".to_string(), hbm_source.clone());
            } else {
                dev.field_status
                    .insert("memory_used_mb".to_string(), used_field);
            }
            dev.memory_total_mb = hbm_total;
            dev.memory_used_mb = hbm_used;
        }
        if hcode != 0 {
            dev.field_status
                .insert("memory_total_mb".to_string(), hbm_status.clone());
            dev.field_status
                .insert("memory_used_mb".to_string(), hbm_status.clone());
        }
        let mut hbm_region_status = hbm_status.status.clone();
        let mut hbm_reason = hbm_status.reason.clone();
        if hbm_region_status == "known" && (hbm_total.is_none() || hbm_used.is_none()) {
            hbm_region_status = "unknown".to_string();
            hbm_reason = "partial_hbm_fields".to_string();
        }
        let total_fs = dev.field_status.get("memory_total_mb").unwrap().clone();
        let used_fs = dev.field_status.get("memory_used_mb").unwrap().clone();
        let mut region_fields = BTreeMap::new();
        region_fields.insert("total_mb".to_string(), total_fs);
        region_fields.insert("used_mb".to_string(), used_fs);
        dev.memory_regions.push(MemoryRegion {
            kind: "hbm".to_string(),
            name: "hbm".to_string(),
            total_mb: hbm_total,
            used_mb: hbm_used,
            status: hbm_region_status,
            reason: hbm_reason,
            source: hbm_source.clone(),
            timestamp: ts,
            field_status: region_fields,
        });

        // AI core utilization kind=2. Never substitute kind=13 overall.
        let (rate, ucode, usymbol) = lib.dcmi_utilization(chip.card_id, chip.device_id, 2);
        let util_source = format!("dcmi:{usymbol}:kind=2:ai_core");
        if ucode == MISSING_SYMBOL_CODE {
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown(
                    "unsupported",
                    &format!("missing_symbol:{usymbol}"),
                    &util_source,
                    ts,
                ),
            );
            dev.utilization_percent = None;
        } else if ucode != 0 {
            let (status, reason) = status_for_return("ascend", ucode);
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown(status, &reason, &util_source, ts),
            );
            dev.utilization_percent = None;
        } else if !(0..=100).contains(&rate) {
            let reason = format!("utilization_out_of_range={rate}");
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::unknown("error", &reason, &util_source, ts),
            );
            dev.utilization_percent = None;
        } else {
            dev.utilization_percent = Some(f64::from(rate));
            dev.field_status.insert(
                "utilization_percent".to_string(),
                FieldStatus::known(&util_source, ts),
            );
            field_sources.insert("utilization_percent".to_string(), util_source);
        }

        // DCMI resource_info: SVM business-process scope, host PIDs, max 32.
        let (processes, known, pstatus, preason, capacity) =
            lib.dcmi_resource_info(chip.card_id, chip.device_id);
        dev.diagnostics
            .insert("process_capacity".to_string(), json!(capacity));
        if known {
            dev.processes_known = true;
            dev.processes_coverage = Some(coverage_svm.clone());
            dev.field_status.insert(
                "processes".to_string(),
                FieldStatus {
                    status: "known".to_string(),
                    reason: "svm_business_processes_max32".to_string(),
                    source: "dcmi:dcmi_get_device_resource_info".to_string(),
                    timestamp: ts,
                },
            );
            field_sources.insert(
                "processes".to_string(),
                "dcmi:dcmi_get_device_resource_info".to_string(),
            );
            for process in processes {
                dev.processes.push(Process {
                    pid: process.pid,
                    memory_mb: None,
                    has_memory: false,
                    chip_id: Some(chip.device_id),
                    has_chip: true,
                });
            }
        } else {
            dev.processes_known = false;
            dev.processes_coverage = None;
            let pstatus_value = if pstatus == "missing_symbol" {
                "unsupported"
            } else {
                pstatus.as_str()
            };
            dev.field_status.insert(
                "processes".to_string(),
                FieldStatus::unknown(
                    pstatus_value,
                    &preason,
                    "dcmi:dcmi_get_device_resource_info",
                    ts,
                ),
            );
            dev.processes = Vec::new();
        }

        let mut busy = true;
        if dev.visible
            && card.mapping_certain
            && dev.processes_known
            && dev.processes.is_empty()
            && matches!(dev.utilization_percent, Some(value) if value == 0.0)
            && dev.memory_total_mb.is_some()
            && dev.memory_used_mb.is_some()
        {
            busy = false;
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
    let vendor_devices = chips.len() as i64;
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
                vendor_devices,
                process_buffer_limit: DCMI_PROCESS_CAPACITY,
                process_scope: "svm_business_processes_host_pids_max32_not_open_fd_coverage"
                    .to_string(),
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
    lib.close();
    out
}

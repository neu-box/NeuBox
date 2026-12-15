package main

import (
	"fmt"
	"sort"
	"strings"
	"time"
)

type ascendChip struct {
	CardID        int
	DeviceID      int
	BDF           string
	PCIError      string
	PCISource     string
	LogicID       int
	HasLogicID    bool
	LogicError    string
	LogicSource   string
	PhyID         uint32
	HasPhyID      bool
	PhyError      string
	PhySource     string
	DeviceNode    *DeviceNode
	MappingSource string
	Conflict      []string
}

type ascendCard struct {
	Minor             int
	Node              *DeviceNode
	Chip              *ascendChip
	Chips             []*ascendChip
	Visible           bool
	MappingCertain    bool
	IdentityAmbiguous bool
	Conflicts         []string
	Unmatched         bool
}

func ascendLibraryNames() []string {
	return []string{"libdcmi.so", "libdcmi.so.0", "libdcmi.so.1", "libdrvdcmi.so"}
}

func ascendEnvKeys() []string {
	return []string{"NEU_BOX_TELEMETRY_DCMI_LIB", "NEU_BOX_DCMI_LIB", "NEU_BOX_DCMI_LIBRARY"}
}

func addAscendConflict(card *ascendCard, reason string) {
	card.IdentityAmbiguous = true
	card.MappingCertain = false
	for _, existing := range card.Conflicts {
		if existing == reason {
			return
		}
	}
	card.Conflicts = append(card.Conflicts, reason)
}

func dcmiPCIString(info dcmiPCIInfo) string {
	return normalizeBDF(fmt.Sprintf("%04x:%02x:%02x.%x",
		info.Domain, info.Bus, info.Device, info.Function))
}

func queryAscend(details bool) Output {
	ts := float64(time.Now().UnixNano()) / 1e9
	vendor := "ascend"
	messages := make([]string, 0)
	lib := openDynamicLibrary(vendor, ascendLibraryNames(), ascendEnvKeys())
	if lib.Handle == nil {
		messages = append(messages, "dcmi_library_unavailable")
	}
	initName := ""
	initDetail := ""
	initOK := false
	if lib.Handle != nil {
		var code int
		initName, code, initDetail = lib.dcmiInit()
		if code == 0 {
			initOK = true
		} else {
			if initDetail == "" {
				status, reason := statusForReturn(vendor, code)
				initDetail = status + ": " + reason
			}
			messages = append(messages, "dcmi_init_failed:"+initDetail)
		}
	}
	defer lib.Close()

	devRoot := envOr("NPU_DEVICE_ROOT", "/dev")
	devNodes := scanDeviceNodes(devRoot, "davinci")
	nodesByID := make(map[int]*DeviceNode)
	nodesByMinor := make(map[int]*DeviceNode)
	for i := range devNodes {
		node := &devNodes[i]
		if existing := nodesByID[node.ID]; existing != nil {
			messages = append(messages, fmt.Sprintf("duplicate_device_node_id:%d", node.ID))
		}
		nodesByID[node.ID] = node
		if existing := nodesByMinor[node.Minor]; existing != nil {
			messages = append(messages, fmt.Sprintf("duplicate_device_minor:%d", node.Minor))
		}
		nodesByMinor[node.Minor] = node
	}

	chips := make([]*ascendChip, 0)
	if initOK {
		cards, code, symbol, reason := lib.dcmiCardList()
		if code != 0 || symbol == "" {
			detail := reason
			if detail == "" {
				detail = fmt.Sprintf("%s code=%d", symbol, code)
			}
			messages = append(messages, "dcmi_card_list_unavailable:"+detail)
		} else {
			const maxDCMICards = 64
			if len(cards) > maxDCMICards {
				messages = append(messages, fmt.Sprintf("dcmi_card_list_exceeds_cap:%d>%d", len(cards), maxDCMICards))
				cards = cards[:maxDCMICards]
			}
			for _, cardID := range cards {
				maxChips, mcuID, cpuID, dcode, dsymbol, dreason := lib.dcmiDeviceIDInCard(cardID)
				_ = mcuID
				_ = cpuID
				if dcode != 0 {
					detail := dreason
					if detail == "" {
						detail = fmt.Sprintf("%s code=%d", dsymbol, dcode)
					}
					messages = append(messages, fmt.Sprintf("dcmi_device_id_in_card_failed:card=%d:%s", cardID, detail))
					continue
				}
				if maxChips < 0 || maxChips > 256 {
					messages = append(messages, fmt.Sprintf("dcmi_device_id_in_card_invalid:card=%d:max=%d", cardID, maxChips))
					continue
				}
				for chipID := 0; chipID < maxChips; chipID++ {
					chip := &ascendChip{CardID: cardID, DeviceID: chipID}
					pci, pcode, psymbol := lib.dcmiPCIInfo(cardID, chipID)
					if pcode == missingSymbolCode {
						chip.PCIError = "missing_symbol:" + psymbol
					} else if pcode != 0 {
						chip.PCIError = fmt.Sprintf("%s code=%d", psymbol, pcode)
					} else {
						bdf := dcmiPCIString(pci)
						if bdf == "" {
							chip.PCIError = "dcmi_empty_pci_bdf"
						} else {
							chip.BDF = bdf
							chip.PCISource = "dcmi:" + psymbol
						}
					}
					logic, lcode, lsymbol := lib.dcmiLogicID(cardID, chipID)
					if lcode == 0 && logic >= 0 {
						chip.LogicID = logic
						chip.HasLogicID = true
						chip.LogicSource = "dcmi:" + lsymbol
					} else if lcode == missingSymbolCode {
						chip.LogicError = "missing_symbol:" + lsymbol
					} else if lcode != 0 {
						chip.LogicError = fmt.Sprintf("%s code=%d", lsymbol, lcode)
					} else {
						chip.LogicError = fmt.Sprintf("%s logic_id_invalid=%d", lsymbol, logic)
					}
					if chip.HasLogicID {
						phy, pcode, psymbol := lib.dcmiPhyIDFromLogicID(uint32(chip.LogicID))
						if pcode == 0 && !isNA32(phy) {
							chip.PhyID = phy
							chip.HasPhyID = true
							chip.PhySource = "dcmi:" + psymbol
						} else if pcode == missingSymbolCode {
							chip.PhyError = "missing_symbol:" + psymbol
						} else if pcode != 0 {
							chip.PhyError = fmt.Sprintf("%s code=%d", psymbol, pcode)
						} else {
							chip.PhyError = "dcmi_phy_id_not_available"
						}
					}
					// Explicit mapping candidates. Per dcmi_115 the /dev/davinciN
					// suffix is the physical ID returned by
					// dcmi_get_device_phyid_from_logicid; logic id is only a
					// fallback when the physical-id API is unavailable. Never
					// map DCMI card/device index or enumeration order to a minor.
					var candidate *DeviceNode
					if chip.HasPhyID {
						// dcmi_115 defines the /dev/davinciN suffix as the
						// physical ID returned by phyid_from_logicid. Logic ID
						// alone is never treated as the device-node number.
						candidate = nodesByID[int(chip.PhyID)]
						if candidate != nil {
							chip.MappingSource = fmt.Sprintf("dcmi_phy_id:/dev/davinci%d", chip.PhyID)
						}
					}
					if chip.BDF != "" {
						var sysfsCandidate *DeviceNode
						sysfsCount := 0
						for i := range devNodes {
							node := &devNodes[i]
							if sysfsBDFForNode(*node) == chip.BDF {
								sysfsCandidate = node
								sysfsCount++
							}
						}
						if sysfsCount == 1 {
							if candidate != nil && candidate != sysfsCandidate {
								chip.Conflict = append(chip.Conflict, "logic_id_sysfs_mapping_conflict")
							} else if candidate == nil {
								candidate = sysfsCandidate
								chip.MappingSource = "sysfs_bdf:" + chip.BDF
							}
						} else if sysfsCount > 1 {
							chip.Conflict = append(chip.Conflict, "ambiguous_sysfs_bdf_mapping")
						}
					}
					if candidate != nil {
						nodeCopy := *candidate
						chip.DeviceNode = &nodeCopy
					}
					chips = append(chips, chip)
				}
			}
		}
	}

	physical := make(map[int]*ascendCard)
	ensurePhysical := func(minor int, node *DeviceNode) *ascendCard {
		card := physical[minor]
		if card == nil {
			card = &ascendCard{Minor: minor, Node: node, Unmatched: true}
			physical[minor] = card
		} else if card.Node == nil && node != nil {
			card.Node = node
		}
		return card
	}
	for i := range devNodes {
		node := &devNodes[i]
		ensurePhysical(node.Minor, node)
	}

	unmappedChips := 0
	for _, chip := range chips {
		if chip.DeviceNode == nil {
			unmappedChips++
			fallbackID := -1
			if chip.HasPhyID {
				fallbackID = int(chip.PhyID)
			} else if chip.HasLogicID {
				fallbackID = chip.LogicID
			}
			if len(devNodes) == 0 && fallbackID >= 0 {
				// No physical /dev node exists at all. Expose the driver's
				// explicit ID only as an uncertain gap, never as a certain
				// physical minor or idle card.
				card := ensurePhysical(fallbackID, nil)
				card.Chips = append(card.Chips, chip)
				addAscendConflict(card, "device_node_missing")
			}
			continue
		}
		card := ensurePhysical(chip.DeviceNode.Minor, chip.DeviceNode)
		card.Chips = append(card.Chips, chip)
		card.Unmatched = false
	}
	if unmappedChips > 0 {
		messages = append(messages, fmt.Sprintf("dcmi_unmapped_chips:%d", unmappedChips))
	}

	minorList := make([]int, 0, len(physical))
	for minor := range physical {
		minorList = append(minorList, minor)
	}
	sort.Ints(minorList)

	// Resolve per-card mapping evidence and conflicts.
	bdfOwners := make(map[string][]int)
	phyOwners := make(map[uint32][]int)
	for _, minor := range minorList {
		card := physical[minor]
		if len(card.Chips) == 0 {
			addAscendConflict(card, "dcmi_device_not_visible")
			card.Visible = false
			continue
		}
		if len(card.Chips) > 1 {
			addAscendConflict(card, "multiple_chips_claim_same_device_node")
		}
		chip := card.Chips[0]
		for _, reason := range chip.Conflict {
			addAscendConflict(card, reason)
		}
		card.Visible = true
		if chip.BDF != "" {
			bdfOwners[chip.BDF] = append(bdfOwners[chip.BDF], minor)
		} else {
			addAscendConflict(card, "pci_bdf_unknown")
		}
		if card.Node == nil {
			addAscendConflict(card, "device_node_missing")
		}
		if chip.HasPhyID && card.Node != nil && int(chip.PhyID) != card.Node.ID {
			addAscendConflict(card, "phy_id_device_node_mismatch")
		} else if !chip.HasPhyID && chip.HasLogicID && card.Node != nil && chip.LogicID != card.Node.ID {
			addAscendConflict(card, "logic_id_device_node_mismatch")
		}
		if chip.HasPhyID {
			phyOwners[chip.PhyID] = append(phyOwners[chip.PhyID], minor)
		}
		if !chip.HasLogicID && !chip.HasPhyID && card.Node != nil && chip.MappingSource == "" {
			addAscendConflict(card, "logic_id_unavailable")
		}
	}
	for bdf, owners := range bdfOwners {
		if len(owners) > 1 {
			sort.Ints(owners)
			for _, minor := range owners {
				addAscendConflict(physical[minor], "duplicate_pci_bdf:"+bdf)
			}
			messages = append(messages, fmt.Sprintf("duplicate_pci_bdf:%s minors=%v", bdf, owners))
		}
	}
	for phy, owners := range phyOwners {
		if len(owners) > 1 {
			sort.Ints(owners)
			for _, minor := range owners {
				addAscendConflict(physical[minor], fmt.Sprintf("duplicate_phy_id:%d", phy))
			}
			messages = append(messages, fmt.Sprintf("duplicate_phy_id:%d minors=%v", phy, owners))
		}
	}
	for _, minor := range minorList {
		card := physical[minor]
		if len(card.Chips) > 0 && !card.IdentityAmbiguous {
			chip := card.Chips[0]
			card.MappingCertain = chip.BDF != "" && card.Node != nil && chip.MappingSource != "" && !card.IdentityAmbiguous
		} else {
			card.MappingCertain = false
		}
	}

	devices := make([]AscendDevice, 0, len(minorList))
	busyIDs := make([]int, 0)
	idle := 0
	coverageSVM := "svm"
	for _, minor := range minorList {
		card := physical[minor]
		dev := AscendDevice{
			NpuID:             minor,
			Minor:             minor,
			ChipID:            nil,
			Visible:           card.Visible,
			Busy:              true,
			MappingCertain:    card.MappingCertain,
			IdentityAmbiguous: card.IdentityAmbiguous,
			Processes:         make([]Process, 0),
			FieldStatus:       make(map[string]FieldStatus),
			Diagnostics:       make(map[string]any),
			Timestamp:         ts,
			UtilizationKind:   "ai_core",
			MemoryRegions:     make([]MemoryRegion, 0),
		}
		fieldSources := make(map[string]string)
		chip := (*ascendChip)(nil)
		if len(card.Chips) > 0 {
			chip = card.Chips[0]
			dev.VendorCardID = ptrInt(chip.CardID)
			dev.VendorDeviceID = ptrInt(chip.DeviceID)
			if chip.HasLogicID {
				dev.LogicID = ptrInt(chip.LogicID)
			}
			if chip.HasPhyID {
				phy := chip.PhyID
				dev.PhyID = &phy
			}
			if chip.BDF != "" {
				dev.PCIBusID = ptrString(chip.BDF)
				dev.FieldStatus["pci_bus_id"] = knownField(chip.PCISource, ts)
				fieldSources["pci_bus_id"] = chip.PCISource
			} else {
				reason := chip.PCIError
				if reason == "" {
					reason = "pci_bus_id_unavailable"
				}
				dev.FieldStatus["pci_bus_id"] = unknownField("unknown", reason, chip.PCISource, ts)
			}
			if dev.MappingCertain {
				// Keep chip_id only for a certain, unambiguous physical chip.
				chipID := chip.DeviceID
				dev.ChipID = &chipID
				dev.FieldStatus["mapping"] = knownField(chip.MappingSource, ts)
			} else {
				dev.FieldStatus["mapping"] = unknownField("ambiguous",
					strings.Join(card.Conflicts, ","), chip.MappingSource, ts)
			}
			dev.Diagnostics["mapping_source"] = chip.MappingSource
			dev.Diagnostics["card_id"] = chip.CardID
			dev.Diagnostics["device_id"] = chip.DeviceID
			if chip.HasLogicID {
				dev.Diagnostics["logic_id"] = chip.LogicID
			}
			if chip.LogicError != "" {
				dev.Diagnostics["logic_error"] = chip.LogicError
			}
			if chip.PCIError != "" {
				dev.Diagnostics["pci_error"] = chip.PCIError
			}
			if chip.PhyError != "" {
				dev.Diagnostics["phy_error"] = chip.PhyError
			}
			if len(chip.Conflict) > 0 {
				dev.Diagnostics["chip_conflicts"] = append([]string(nil), chip.Conflict...)
			}
		} else {
			dev.PCIBusID = nil
			dev.FieldStatus["pci_bus_id"] = unknownField("unknown", "dcmi_device_not_visible", "dcmi", ts)
			dev.FieldStatus["mapping"] = unknownField("ambiguous", "dcmi_device_not_visible", "", ts)
		}
		if len(card.Conflicts) > 0 {
			dev.Diagnostics["conflicts"] = append([]string(nil), card.Conflicts...)
		}
		if card.Node != nil {
			dev.Diagnostics["device_node"] = card.Node.Path
		}

		unknownDeviceField := func(field string, status, reason, source string) FieldStatus {
			fs := unknownField(status, reason, source, ts)
			dev.FieldStatus[field] = fs
			return fs
		}

		if !card.Visible || !card.MappingCertain || chip == nil {
			status := "ambiguous"
			reason := "mapping_uncertain"
			if !card.Visible {
				status = "unknown"
				reason = "dcmi_device_not_visible"
			} else if !card.MappingCertain && len(card.Conflicts) > 0 {
				reason = strings.Join(card.Conflicts, ",")
			}
			unknownDeviceField("memory_total_mb", status, reason, "dcmi")
			unknownDeviceField("memory_used_mb", status, reason, "dcmi")
			unknownDeviceField("utilization_percent", status, reason, "dcmi")
			unknownDeviceField("processes", status, reason, "dcmi")
			dev.MemoryRegions = append(dev.MemoryRegions,
				MemoryRegion{Kind: "hbm", Name: "hbm", TotalMB: nil, UsedMB: nil,
					Status: status, Reason: reason, Source: "dcmi", Timestamp: ts,
					FieldStatus: map[string]FieldStatus{"total_mb": dev.FieldStatus["memory_total_mb"], "used_mb": dev.FieldStatus["memory_used_mb"]}},
			)
			dev.Busy = true
			dev.ProcessesKnown = false
			dev.ProcessesCoverage = nil
			dev.Processes = make([]Process, 0)
			dev.Provenance = &DeviceProvenance{Vendor: vendor, Library: lib.Selected, Fields: fieldSources, Timestamp: ts}
			busyIDs = append(busyIDs, minor)
			devices = append(devices, dev)
			continue
		}

		// HBM is the only Ascend memory provider returned here.
		hbm, hcode, hsymbol := lib.dcmiHBMInfo(chip.CardID, chip.DeviceID)
		hbmSource := "dcmi:" + hsymbol
		var hbmTotal, hbmUsed *float64
		hbmStatus := knownField(hbmSource, ts)
		if hcode == missingSymbolCode {
			hbmStatus = unknownField("unsupported", "missing_symbol:"+hsymbol, hbmSource, ts)
		} else if hcode != 0 {
			status, reason := statusForReturn("ascend", hcode)
			hbmStatus = unknownField(status, reason, hbmSource, ts)
		} else {
			totalKnown := !isNA64(hbm.SizeMB)
			usedKnown := !isNA64(hbm.UsageMB)
			if totalKnown && usedKnown && (hbm.SizeMB == 0 || hbm.UsageMB > hbm.SizeMB) {
				hbmStatus = unknownField("error",
					fmt.Sprintf("invalid_hbm_size=%d_usage=%d", hbm.SizeMB, hbm.UsageMB), hbmSource, ts)
				totalKnown = false
				usedKnown = false
			}
			totalField := hbmStatus
			usedField := hbmStatus
			if !totalKnown {
				totalField = unknownField("unknown", "nvml_value_not_available", hbmSource, ts)
			}
			if !usedKnown {
				usedField = unknownField("unknown", "nvml_value_not_available", hbmSource, ts)
			}
			if totalKnown {
				hbmTotal = ptrFloat(float64(hbm.SizeMB))
				dev.FieldStatus["memory_total_mb"] = knownField(hbmSource, ts)
				fieldSources["memory_total_mb"] = hbmSource
			} else {
				dev.FieldStatus["memory_total_mb"] = totalField
			}
			if usedKnown {
				hbmUsed = ptrFloat(float64(hbm.UsageMB))
				dev.FieldStatus["memory_used_mb"] = knownField(hbmSource, ts)
				fieldSources["memory_used_mb"] = hbmSource
			} else {
				dev.FieldStatus["memory_used_mb"] = usedField
			}
			dev.MemoryTotalMB = hbmTotal
			dev.MemoryUsedMB = hbmUsed
		}
		if hcode != 0 {
			dev.FieldStatus["memory_total_mb"] = hbmStatus
			dev.FieldStatus["memory_used_mb"] = hbmStatus
		}
		hbmRegionStatus := hbmStatus.Status
		hbmReason := hbmStatus.Reason
		if hbmRegionStatus == "known" && (hbmTotal == nil || hbmUsed == nil) {
			hbmRegionStatus = "unknown"
			hbmReason = "partial_hbm_fields"
		}
		dev.MemoryRegions = append(dev.MemoryRegions, MemoryRegion{
			Kind: "hbm", Name: "hbm", TotalMB: hbmTotal, UsedMB: hbmUsed,
			Status: hbmRegionStatus, Reason: hbmReason, Source: hbmSource, Timestamp: ts,
			FieldStatus: map[string]FieldStatus{
				"total_mb": dev.FieldStatus["memory_total_mb"],
				"used_mb":  dev.FieldStatus["memory_used_mb"],
			},
		})
		// AI core utilization kind=2. Never substitute kind=13 overall.
		rate, ucode, usymbol := lib.dcmiUtilization(chip.CardID, chip.DeviceID, 2)
		utilSource := "dcmi:" + usymbol + ":kind=2:ai_core"
		if ucode == missingSymbolCode {
			dev.FieldStatus["utilization_percent"] = unknownField(
				"unsupported", "missing_symbol:"+usymbol, utilSource, ts)
			dev.UtilizationPercent = nil
		} else if ucode != 0 {
			status, reason := statusForReturn("ascend", ucode)
			dev.FieldStatus["utilization_percent"] = unknownField(status, reason, utilSource, ts)
			dev.UtilizationPercent = nil
		} else if rate < 0 || rate > 100 {
			dev.FieldStatus["utilization_percent"] = unknownField("error",
				fmt.Sprintf("utilization_out_of_range=%d", rate), utilSource, ts)
			dev.UtilizationPercent = nil
		} else {
			value := float64(rate)
			dev.UtilizationPercent = &value
			dev.FieldStatus["utilization_percent"] = knownField(utilSource, ts)
			fieldSources["utilization_percent"] = utilSource
		}

		// DCMI resource_info: SVM business-process scope, host PIDs, max 32.
		processes, known, pstatus, preason, _, capacity := lib.dcmiResourceInfo(chip.CardID, chip.DeviceID)
		dev.Diagnostics["process_capacity"] = capacity
		if known {
			dev.ProcessesKnown = true
			dev.ProcessesCoverage = &coverageSVM
			dev.FieldStatus["processes"] = FieldStatus{
				Status: "known", Reason: "svm_business_processes_max32",
				Source: "dcmi:dcmi_get_device_resource_info", Timestamp: ts,
			}
			fieldSources["processes"] = "dcmi:dcmi_get_device_resource_info"
			for _, p := range processes {
				// Preserve the old NPU process fields (PID + chip_id) only.
				// DCMI resource_info proc_mem_usage is SVM bytes, not pure HBM
				// process memory, so it is intentionally not emitted.
				item := Process{PID: p.PID, hasChip: true}
				chipID := chip.DeviceID
				item.ChipID = &chipID
				dev.Processes = append(dev.Processes, item)
			}
		} else {
			dev.ProcessesKnown = false
			dev.ProcessesCoverage = nil
			if pstatus == "missing_symbol" {
				pstatus = "unsupported"
			}
			dev.FieldStatus["processes"] = unknownField(pstatus, preason, "dcmi:dcmi_get_device_resource_info", ts)
			dev.Processes = make([]Process, 0)
		}

		busy := true
		if dev.Visible && card.MappingCertain && dev.ProcessesKnown &&
			len(dev.Processes) == 0 && dev.UtilizationPercent != nil &&
			*dev.UtilizationPercent == 0 &&
			dev.MemoryTotalMB != nil && dev.MemoryUsedMB != nil {
			// HBM must be known (not necessarily zero: a compute-idle task may
			// hold memory); no secondary memory domain substitutes for it.
			busy = false
		}
		dev.Busy = busy
		if busy {
			busyIDs = append(busyIDs, minor)
		} else {
			idle++
		}
		dev.Provenance = &DeviceProvenance{
			Vendor: vendor, Library: lib.Selected, Fields: fieldSources, Timestamp: ts,
		}
		devices = append(devices, dev)
	}

	if busyIDs == nil {
		busyIDs = make([]int, 0)
	}
	out := Output{Total: len(devices), Idle: idle, BusyIDs: busyIDs}
	if details {
		out.Vendor = vendor
		out.Devices = devices
		out.CollectedAt = ptrFloat(ts)
		out.Provenance = &Provenance{
			Collector: "neu-box-telemetry",
			Version:   collectorVersion,
			Vendor:    vendor,
			Library:   lib.provenance(initName, initDetail),
			QueriedAt: ts,
		}
		out.Diagnostics = &Diagnostics{
			Messages:                messages,
			DeviceNodes:             len(devNodes),
			VendorDevices:           len(chips),
			ProcessBufferLimit:      dcmiProcessCapacity,
			ProcessScope:            "svm_business_processes_host_pids_max32_not_open_fd_coverage",
			ProcessCountRaceRetries: 0,
		}
	} else {
		out.Vendor = ""
		out.Devices = nil
		out.CollectedAt = nil
		out.Provenance = nil
		out.Diagnostics = nil
	}
	return out
}

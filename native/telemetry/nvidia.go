package main

import (
	"fmt"
	"os"
	"sort"
	"strings"
	"time"
	"unsafe"
)

type nvidiaCard struct {
	Minor             int
	BDF               string
	UUID              string
	Handle            unsafe.Pointer
	Visible           bool
	HasProcfs         bool
	ProcfsBDF         string
	ProcfsUUID        string
	ProcfsPath        string
	FromNVMLIndex     bool
	FromNVMLPCI       bool
	FromDeviceNode    bool
	MappingCertain    bool
	IdentityAmbiguous bool
	ConflictReasons   []string
	MinorSource       string
	PCISource         string
	UUIDSource        string
	HandleError       string
	PCIError          string
	MinorError        string
	UUIDError         string
}

func addConflict(card *nvidiaCard, reason string) {
	card.IdentityAmbiguous = true
	card.MappingCertain = false
	for _, existing := range card.ConflictReasons {
		if existing == reason {
			return
		}
	}
	card.ConflictReasons = append(card.ConflictReasons, reason)
}

func nvidiaLibraryNames() []string {
	return []string{"libnvidia-ml.so.1", "libnvidia-ml.so"}
}

func nvidiaEnvKeys() []string {
	return []string{"NEU_BOX_TELEMETRY_NVML_LIB", "NEU_BOX_NVML_LIB", "NEU_BOX_NVML_LIBRARY"}
}

func queryNvidia(details bool) Output {
	ts := float64(time.Now().UnixNano()) / 1e9
	vendor := "nvidia"
	messages := make([]string, 0)
	lib := openDynamicLibrary(vendor, nvidiaLibraryNames(), nvidiaEnvKeys())
	if lib.Handle == nil {
		messages = append(messages, "nvml_library_unavailable")
	}
	initName := ""
	initDetail := ""
	initOK := false
	if lib.Handle != nil {
		var code int
		initName, code, initDetail = lib.callInit()
		if code == 0 {
			initOK = true
		} else {
			if initDetail == "" {
				status, reason := statusForReturn(vendor, code)
				initDetail = status + ": " + reason + ": " + lib.nvmlErrorString(code)
			}
			messages = append(messages, "nvml_init_failed:"+initDetail)
		}
	}
	defer func() {
		if initOK {
			lib.callNVMLShutdown()
		}
		lib.Close()
	}()

	cards := make(map[int]*nvidiaCard)
	ensureCard := func(minor int) *nvidiaCard {
		card := cards[minor]
		if card == nil {
			card = &nvidiaCard{Minor: minor}
			cards[minor] = card
		}
		return card
	}

	// 1) NVML enumeration by index. The index is only used to obtain a handle;
	// the physical minor always comes from nvmlDeviceGetMinorNumber.
	if initOK {
		count, code, symbol := lib.nvmlCount()
		if code != 0 || symbol == "" {
			status, reason := statusForReturn(vendor, code)
			detail := reason
			if code != 0 {
				detail = status + ": " + reason + ": " + lib.nvmlErrorString(code)
			}
			messages = append(messages, "nvml_count_unavailable:"+detail)
		} else {
			const maxEnumerated = 1024
			if count > maxEnumerated {
				messages = append(messages, fmt.Sprintf("nvml_count_exceeds_cap:%d>%d", count, maxEnumerated))
				count = maxEnumerated
			}
			for index := uint32(0); index < count; index++ {
				handle, hcode, hsymbol := lib.nvmlHandleByIndex(index)
				if hcode != 0 || handle == nil {
					detail := fmt.Sprintf("index=%d symbol=%s code=%d", index, hsymbol, hcode)
					if hcode != 0 {
						detail += " " + lib.nvmlErrorString(hcode)
					}
					messages = append(messages, "nvml_handle_by_index_failed:"+detail)
					continue
				}
				minor, mcode, msymbol := lib.nvmlMinor(handle)
				if mcode != 0 || isNA32(minor) || minor > 1<<20 {
					detail := fmt.Sprintf("index=%d symbol=%s code=%d", index, msymbol, mcode)
					if mcode != 0 {
						detail += " " + lib.nvmlErrorString(mcode)
					}
					messages = append(messages, "nvml_minor_unavailable:"+detail)
					continue
				}
				card := ensureCard(int(minor))
				if card.Handle != nil && card.Handle != handle {
					addConflict(card, "duplicate_minor_from_nvml_index")
				}
				card.Handle = handle
				card.Visible = true
				card.FromNVMLIndex = true
				card.MinorSource = "nvml:" + msymbol
				info, pcode, psymbol := lib.nvmlPCIInfo(handle)
				if pcode != 0 {
					card.PCIError = lib.nvmlErrorString(pcode)
				} else {
					bdf := normalizeBDF(info.BusID)
					if bdf == "" {
						bdf = normalizeBDF(info.BusIDLegacy)
					}
					if bdf == "" {
						card.PCIError = "nvml_empty_pci_bus_id"
					} else {
						card.BDF = bdf
						card.PCISource = "nvml:" + psymbol
					}
				}
				uuid, ucode, usymbol := lib.nvmlUUID(handle)
				if ucode != 0 {
					card.UUIDError = lib.nvmlErrorString(ucode)
				} else if strings.TrimSpace(uuid) != "" {
					card.UUID = strings.TrimSpace(uuid)
					card.UUIDSource = "nvml:" + usymbol
				}
			}
		}
	}

	// 2) NVIDIA driver procfs inventory: complete physical card list even when
	// a card is hidden from NVML by eBPF/cgroup isolation.
	procRoot := envOr("NVIDIA_PROC_ROOT", "/proc/driver/nvidia/gpus")
	procRecords := scanNvidiaProcfs(procRoot)
	procByMinorCount := make(map[int]int)
	for _, pg := range procRecords {
		procByMinorCount[pg.Minor]++
	}
	for _, pg := range procRecords {
		card := ensureCard(pg.Minor)
		card.HasProcfs = true
		if card.ProcfsPath != "" && card.ProcfsPath != pg.Path {
			addConflict(card, "duplicate_minor_in_procfs")
		}
		card.ProcfsPath = pg.Path
		if card.ProcfsBDF != "" && pg.BDF != "" && card.ProcfsBDF != pg.BDF {
			addConflict(card, "procfs_bdf_conflict_for_minor")
		}
		if pg.BDF != "" {
			card.ProcfsBDF = pg.BDF
		}
		if pg.UUID != "" {
			card.ProcfsUUID = pg.UUID
		}
		if card.MinorSource == "" {
			card.MinorSource = "procfs:Device Minor"
		}
		if card.BDF == "" && pg.BDF != "" {
			card.BDF = pg.BDF
			card.PCISource = "procfs:gpus/<pci>/information"
		} else if card.BDF != "" && pg.BDF != "" && card.BDF != pg.BDF {
			addConflict(card, "nvml_procfs_bdf_conflict")
		}
		if card.UUID == "" && pg.UUID != "" {
			card.UUID = pg.UUID
			card.UUIDSource = "procfs:GPU UUID"
		} else if card.UUID != "" && pg.UUID != "" && card.UUID != pg.UUID {
			addConflict(card, "nvml_procfs_uuid_conflict")
		}
		if card.Handle == nil && initOK && pg.BDF != "" {
			handle, code, symbol := lib.nvmlHandleByPCI(pg.BDF)
			if code == 0 && handle != nil {
				card.Handle = handle
				card.Visible = true
				card.FromNVMLPCI = true
				minor, mcode, msymbol := lib.nvmlMinor(handle)
				if mcode == 0 && !isNA32(minor) && int(minor) != pg.Minor {
					addConflict(card, fmt.Sprintf("procfs_minor_%d_nvml_minor_%d", pg.Minor, int(minor)))
					if other := cards[int(minor)]; other != nil && other != card {
						addConflict(other, fmt.Sprintf("nvml_minor_%d_procfs_minor_%d", int(minor), pg.Minor))
					}
					messages = append(messages, fmt.Sprintf("nvml_procfs_minor_conflict:%d!=%d", pg.Minor, int(minor)))
				} else if mcode == 0 && !isNA32(minor) && card.MinorSource == "" {
					card.MinorSource = "nvml:" + msymbol
				} else if mcode != 0 {
					card.MinorError = lib.nvmlErrorString(mcode)
				}
				info, pcode, psymbol := lib.nvmlPCIInfo(handle)
				if pcode == 0 {
					bdf := normalizeBDF(info.BusID)
					if bdf == "" {
						bdf = normalizeBDF(info.BusIDLegacy)
					}
					if bdf != "" && card.BDF != "" && bdf != card.BDF {
						addConflict(card, "nvml_handle_pci_conflict")
					} else if bdf != "" {
						if card.BDF == "" {
							card.BDF = bdf
						}
						if card.PCISource == "" {
							card.PCISource = "nvml:" + psymbol
						}
					}
				} else {
					card.PCIError = lib.nvmlErrorString(pcode)
				}
				uuid, ucode, usymbol := lib.nvmlUUID(handle)
				if ucode == 0 && strings.TrimSpace(uuid) != "" {
					if card.UUID != "" && card.UUID != strings.TrimSpace(uuid) {
						addConflict(card, "nvml_uuid_conflict")
					} else if card.UUID == "" {
						card.UUID = strings.TrimSpace(uuid)
						card.UUIDSource = "nvml:" + usymbol
					}
				}
			} else {
				card.HandleError = fmt.Sprintf("%s code=%d", symbol, code)
				if code != 0 {
					card.HandleError += " " + lib.nvmlErrorString(code)
				}
			}
		}
	}

	// 3) Device nodes are inventory evidence too; without procfs/NVML mapping
	// they fail closed (unknown identity, busy).
	devRoot := envOr("NVIDIA_DEVICE_ROOT", "/dev")
	devNodes := scanDeviceNodes(devRoot, "nvidia")
	for _, node := range devNodes {
		card := ensureCard(node.Minor)
		card.FromDeviceNode = true
		if card.MinorSource == "" {
			card.MinorSource = "device_node:" + node.Path
		}
	}

	// Cross-card BDF uniqueness: two physical minors claiming one PCI function
	// is ambiguous and must fail closed for both.
	bdfOwners := make(map[string][]int)
	for minor, card := range cards {
		if card.BDF != "" {
			bdfOwners[card.BDF] = append(bdfOwners[card.BDF], minor)
		}
	}
	for bdf, owners := range bdfOwners {
		if len(owners) > 1 {
			sort.Ints(owners)
			for _, minor := range owners {
				addConflict(cards[minor], "duplicate_pci_bdf:"+bdf)
			}
			messages = append(messages, fmt.Sprintf("duplicate_pci_bdf:%s minors=%v", bdf, owners))
		}
	}
	for _, card := range cards {
		if card.BDF == "" {
			addConflict(card, "pci_bdf_unknown")
		}
		if card.MinorSource == "" {
			addConflict(card, "physical_minor_unknown")
		}
		if card.IdentityAmbiguous {
			card.MappingCertain = false
			card.Visible = card.Visible && card.Handle != nil
		} else {
			card.MappingCertain = card.BDF != "" && card.MinorSource != "" && card.Minor >= 0
		}
	}

	minors := make([]int, 0, len(cards))
	for minor := range cards {
		minors = append(minors, minor)
	}
	sort.Ints(minors)

	devices := make([]NvidiaDevice, 0, len(minors))
	busyIDs := make([]int, 0)
	idle := 0
	threshold := idleMemoryThresholdMB()
	coverageCompute := "compute"
	for _, minor := range minors {
		card := cards[minor]
		dev := NvidiaDevice{
			Minor:             minor,
			Visible:           card.Visible && card.Handle != nil,
			MappingCertain:    card.MappingCertain,
			IdentityAmbiguous: card.IdentityAmbiguous,
			Processes:         make([]Process, 0),
			FieldStatus:       make(map[string]FieldStatus),
			Diagnostics:       make(map[string]any),
			Timestamp:         ts,
			UtilizationKind:   "gpu_compute",
			MemoryRegions:     make([]MemoryRegion, 0),
		}
		if card.BDF != "" {
			dev.PCIBusID = ptrString(card.BDF)
		} else {
			dev.PCIBusID = nil
		}
		if card.UUID != "" {
			dev.UUID = ptrString(card.UUID)
		} else {
			dev.UUID = nil
		}
		fieldSources := make(map[string]string)
		if card.BDF != "" {
			dev.FieldStatus["pci_bus_id"] = knownField(card.PCISource, ts)
			fieldSources["pci_bus_id"] = card.PCISource
		} else {
			reason := card.PCIError
			if reason == "" {
				reason = "pci_bus_id_unavailable"
			}
			dev.FieldStatus["pci_bus_id"] = unknownField("unknown", reason, card.PCISource, ts)
		}
		if card.UUID != "" {
			dev.FieldStatus["uuid"] = knownField(card.UUIDSource, ts)
			fieldSources["uuid"] = card.UUIDSource
		} else {
			reason := card.UUIDError
			if reason == "" {
				reason = "uuid_unavailable"
			}
			dev.FieldStatus["uuid"] = unknownField("unknown", reason, card.UUIDSource, ts)
		}
		if card.Handle != nil && card.Visible {
			dev.FieldStatus["visible"] = FieldStatus{Status: "known", Reason: "nvml_handle_present", Timestamp: ts}
		} else {
			reason := card.HandleError
			if reason == "" {
				reason = "nvml_handle_unavailable"
			}
			dev.FieldStatus["visible"] = unknownField("unknown", reason, "nvml", ts)
		}
		if card.MappingCertain {
			dev.FieldStatus["mapping"] = knownField(card.MinorSource, ts)
		} else {
			reasons := append([]string(nil), card.ConflictReasons...)
			if len(reasons) == 0 {
				reasons = append(reasons, "mapping_uncertain")
			}
			dev.FieldStatus["mapping"] = unknownField("unknown", strings.Join(reasons, ","), card.MinorSource, ts)
		}

		dev.Diagnostics["minor_source"] = card.MinorSource
		if len(card.ConflictReasons) > 0 {
			dev.Diagnostics["conflicts"] = append([]string(nil), card.ConflictReasons...)
		}
		if card.HandleError != "" {
			dev.Diagnostics["handle_error"] = card.HandleError
		}
		if card.PCIError != "" {
			dev.Diagnostics["pci_error"] = card.PCIError
		}
		if card.MinorError != "" {
			dev.Diagnostics["minor_error"] = card.MinorError
		}
		if card.HasProcfs {
			dev.Diagnostics["procfs"] = card.ProcfsPath
		}
		if card.FromNVMLIndex {
			dev.Diagnostics["nvml_index"] = true
		}
		if card.FromNVMLPCI {
			dev.Diagnostics["nvml_pci_lookup"] = true
		}
		if card.FromDeviceNode {
			dev.Diagnostics["device_node"] = true
		}

		// A mapping conflict/hidden card never contributes trusted metrics.
		if !dev.Visible || !card.MappingCertain {
			status := "unknown"
			reason := "vendor_hidden"
			if !card.MappingCertain {
				status = "ambiguous"
				reason = "mapping_uncertain"
			} else if card.HandleError != "" {
				reason = card.HandleError
			}
			unknown := unknownField(status, reason, "nvml", ts)
			dev.FieldStatus["memory_total_mb"] = unknown
			dev.FieldStatus["memory_used_mb"] = unknown
			dev.FieldStatus["utilization_percent"] = unknownField(status, reason, "nvml", ts)
			dev.FieldStatus["processes"] = unknownField(status, reason, "nvml", ts)
			dev.MemoryRegions = append(dev.MemoryRegions, MemoryRegion{
				Kind: "device_memory", Name: "device_memory", TotalMB: nil, UsedMB: nil,
				Status: status, Reason: reason, Source: "nvml", Timestamp: ts,
				FieldStatus: map[string]FieldStatus{"total_mb": dev.FieldStatus["memory_total_mb"], "used_mb": dev.FieldStatus["memory_used_mb"]},
			})
			dev.Busy = true
			dev.ProcessesKnown = false
			dev.ProcessesCoverage = nil
			dev.Processes = make([]Process, 0)
			dev.Provenance = &DeviceProvenance{Vendor: vendor, Library: lib.Selected, Fields: fieldSources, Timestamp: ts}
			if dev.Busy {
				busyIDs = append(busyIDs, minor)
			}
			devices = append(devices, dev)
			continue
		}

		// Memory
		mem, totalStatus, usedStatus, freeStatus := lib.nvmlMemory(card.Handle, ts)
		var totalMB, usedMB *float64
		if totalStatus.Status == "known" {
			totalMB = bytesToMB(mem.Total)
		} else {
			dev.FieldStatus["memory_total_mb"] = totalStatus
		}
		if usedStatus.Status == "known" {
			usedMB = bytesToMB(mem.Used)
		} else {
			dev.FieldStatus["memory_used_mb"] = usedStatus
		}
		invalidMemory := false
		if totalMB != nil && usedMB != nil {
			if *totalMB <= 0 || *usedMB > *totalMB || *usedMB < 0 {
				invalidMemory = true
				reason := fmt.Sprintf("invalid_memory_total=%g_used=%g", *totalMB, *usedMB)
				totalStatus = unknownField("error", reason, mem.Source, ts)
				usedStatus = unknownField("error", reason, mem.Source, ts)
				dev.FieldStatus["memory_total_mb"] = totalStatus
				dev.FieldStatus["memory_used_mb"] = usedStatus
				totalMB = nil
				usedMB = nil
			}
		}
		if totalStatus.Status == "known" && !invalidMemory {
			dev.MemoryTotalMB = totalMB
			if _, ok := dev.FieldStatus["memory_total_mb"]; !ok {
				dev.FieldStatus["memory_total_mb"] = totalStatus
			}
			fieldSources["memory_total_mb"] = mem.Source
		} else {
			dev.MemoryTotalMB = nil
			if _, ok := dev.FieldStatus["memory_total_mb"]; !ok {
				dev.FieldStatus["memory_total_mb"] = totalStatus
			}
		}
		if usedStatus.Status == "known" && !invalidMemory {
			dev.MemoryUsedMB = usedMB
			if _, ok := dev.FieldStatus["memory_used_mb"]; !ok {
				dev.FieldStatus["memory_used_mb"] = usedStatus
			}
			fieldSources["memory_used_mb"] = mem.Source
		} else {
			dev.MemoryUsedMB = nil
			if _, ok := dev.FieldStatus["memory_used_mb"]; !ok {
				dev.FieldStatus["memory_used_mb"] = usedStatus
			}
		}
		regionStatus := "known"
		regionReason := ""
		if dev.MemoryTotalMB == nil || dev.MemoryUsedMB == nil {
			regionStatus = "unknown"
			regionReason = "partial_or_unknown_memory_fields"
		}
		regionFields := map[string]FieldStatus{
			"total_mb": dev.FieldStatus["memory_total_mb"],
			"used_mb":  dev.FieldStatus["memory_used_mb"],
		}
		dev.MemoryRegions = append(dev.MemoryRegions, MemoryRegion{
			Kind: "device_memory", Name: "device_memory", TotalMB: dev.MemoryTotalMB,
			UsedMB: dev.MemoryUsedMB, Status: regionStatus, Reason: regionReason,
			Source: mem.Source, Timestamp: ts, FieldStatus: regionFields,
		})
		dev.Diagnostics["memory_free_mb"] = func() *float64 {
			if freeStatus.Status != "known" {
				return nil
			}
			return bytesToMB(mem.Free)
		}()

		// Utilization: never substitute memory utilization or N/A zero.
		gpuUtil, memUtil, utilCode, utilSymbol := lib.nvmlUtilization(card.Handle)
		_ = memUtil
		utilSource := "nvml:" + utilSymbol
		var utilPercent *float64
		if utilCode != 0 || isNA32(gpuUtil) {
			status := "unknown"
			reason := "nvml_value_not_available"
			if utilCode != 0 {
				status, reason = statusForReturn(vendor, utilCode)
				if detail := lib.nvmlErrorString(utilCode); detail != "" {
					reason = reason + ": " + detail
				}
			}
			dev.FieldStatus["utilization_percent"] = unknownField(status, reason, utilSource, ts)
			dev.UtilizationPercent = nil
		} else if gpuUtil > 100 {
			dev.FieldStatus["utilization_percent"] = unknownField("error", fmt.Sprintf("utilization_out_of_range=%d", gpuUtil), utilSource, ts)
			dev.UtilizationPercent = nil
		} else {
			utilPercent = ptrFloat(float64(gpuUtil))
			dev.FieldStatus["utilization_percent"] = knownField(utilSource, ts)
			fieldSources["utilization_percent"] = utilSource
			dev.UtilizationPercent = utilPercent
		}

		// Compute process coverage (details only; minimal mode stays cheap and
		// matches the legacy no-arg protocol).
		if details {
			processes, known, status, reason, _ := lib.nvmlComputeProcesses(card.Handle)
			if known {
				dev.ProcessesKnown = true
				dev.ProcessesCoverage = &coverageCompute
				dev.FieldStatus["processes"] = knownField("nvml:compute", ts)
				fieldSources["processes"] = "nvml:compute"
				for _, p := range processes {
					item := Process{PID: p.PID, hasMemory: true}
					if !p.UsedNA {
						item.MemoryMB = bytesToMB(p.UsedBytes)
					}
					dev.Processes = append(dev.Processes, item)
				}
			} else {
				dev.ProcessesKnown = false
				dev.ProcessesCoverage = nil
				if status == "missing_symbol" {
					status = "unsupported"
				}
				dev.FieldStatus["processes"] = unknownField(status, reason, "nvml:compute", ts)
				dev.Processes = make([]Process, 0)
			}
		} else {
			dev.ProcessesKnown = false
			dev.ProcessesCoverage = nil
			dev.FieldStatus["processes"] = unknownField("unknown", "details_not_requested", "nvml:compute", ts)
			dev.Processes = make([]Process, 0)
		}

		busy := true
		if dev.Visible && card.MappingCertain && dev.UtilizationPercent != nil &&
			*dev.UtilizationPercent == 0 &&
			dev.MemoryTotalMB != nil && *dev.MemoryTotalMB > 0 &&
			dev.MemoryUsedMB != nil && *dev.MemoryUsedMB <= threshold {
			busy = false
			if details && dev.ProcessesKnown && len(dev.Processes) > 0 {
				busy = true
			}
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

	busyIDs = append([]int(nil), busyIDs...)
	if busyIDs == nil {
		busyIDs = make([]int, 0)
	}
	out := Output{Total: len(devices), Idle: idle, BusyIDs: busyIDs}
	if details {
		out.Vendor = vendor
		out.Devices = devices
		out.CollectedAt = ptrFloat(ts)
		prov := &Provenance{
			Collector: "neu-box-telemetry",
			Version:   collectorVersion,
			Vendor:    vendor,
			Library:   lib.provenance(initName, initDetail),
			QueriedAt: ts,
		}
		out.Provenance = prov
		diag := &Diagnostics{
			Messages:      messages,
			DeviceNodes:   len(devNodes),
			VendorDevices: len(devices),
		}
		out.Diagnostics = diag
	}
	// Keep deterministic top-level key omission in minimal mode.
	out.Vendor = func() string {
		if details {
			return vendor
		}
		return ""
	}()
	if !details {
		out.Devices = nil
		out.CollectedAt = nil
		out.Provenance = nil
		out.Diagnostics = nil
	}
	// Note: lib.Close already ran? It is deferred above; provenance copied
	// before return while handle still valid, so this is safe.
	_ = os.Getenv
	return out
}

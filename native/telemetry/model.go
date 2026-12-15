package main

import (
	"encoding/json"
	"fmt"
)

const collectorVersion = "1"

type FieldStatus struct {
	Status    string  `json:"status"`
	Reason    string  `json:"reason,omitempty"`
	Source    string  `json:"source,omitempty"`
	Timestamp float64 `json:"timestamp"`
}

type MemoryRegion struct {
	Kind        string                 `json:"kind"`
	Name        string                 `json:"name,omitempty"`
	TotalMB     *float64               `json:"total_mb"`
	UsedMB      *float64               `json:"used_mb"`
	Status      string                 `json:"status"`
	Reason      string                 `json:"reason,omitempty"`
	Source      string                 `json:"source,omitempty"`
	Timestamp   float64                `json:"timestamp"`
	FieldStatus map[string]FieldStatus `json:"field_status,omitempty"`
}

type Process struct {
	PID       int      `json:"pid"`
	MemoryMB  *float64 `json:"memory_mb,omitempty"`
	ChipID    *int     `json:"chip_id,omitempty"`
	hasMemory bool
	hasChip   bool
}

func (p Process) MarshalJSON() ([]byte, error) {
	type processJSON struct {
		PID      int      `json:"pid"`
		MemoryMB *float64 `json:"memory_mb,omitempty"`
		ChipID   *int     `json:"chip_id,omitempty"`
	}
	out := processJSON{PID: p.PID}
	if p.hasMemory {
		// Explicitly encode null when memory is unknown, never 0.
		if p.MemoryMB == nil {
			raw := struct {
				PID      int      `json:"pid"`
				MemoryMB *float64 `json:"memory_mb"`
				ChipID   *int     `json:"chip_id,omitempty"`
			}{PID: p.PID, MemoryMB: nil}
			if p.hasChip {
				raw.ChipID = p.ChipID
			}
			return json.Marshal(raw)
		}
		out.MemoryMB = p.MemoryMB
	}
	if p.hasChip {
		out.ChipID = p.ChipID
	}
	return json.Marshal(out)
}

type LibraryAttempt struct {
	Name   string `json:"name"`
	Loaded bool   `json:"loaded"`
	Error  string `json:"error,omitempty"`
}

type LibraryProvenance struct {
	Names          []string         `json:"names"`
	Loaded         bool             `json:"loaded"`
	Selected       string           `json:"selected,omitempty"`
	Attempts       []LibraryAttempt `json:"attempts,omitempty"`
	Symbols        map[string]bool  `json:"symbols,omitempty"`
	MissingSymbols []string         `json:"missing_symbols,omitempty"`
	Init           string           `json:"init,omitempty"`
	InitError      string           `json:"init_error,omitempty"`
}

type Provenance struct {
	Collector string            `json:"collector"`
	Version   string            `json:"version"`
	Vendor    string            `json:"vendor"`
	Library   LibraryProvenance `json:"library"`
	QueriedAt float64           `json:"queried_at"`
}

type Diagnostics struct {
	Messages                []string `json:"messages,omitempty"`
	DeviceNodes             int      `json:"device_nodes"`
	VendorDevices           int      `json:"vendor_devices"`
	ProcessBufferLimit      int      `json:"process_buffer_limit,omitempty"`
	ProcessScope            string   `json:"process_scope,omitempty"`
	ProcessCountRaceRetries int      `json:"process_count_race_retries,omitempty"`
}

type DeviceProvenance struct {
	Vendor    string            `json:"vendor"`
	Library   string            `json:"library,omitempty"`
	Fields    map[string]string `json:"fields,omitempty"`
	Timestamp float64           `json:"timestamp"`
}

type NvidiaDevice struct {
	Minor              int                    `json:"minor"`
	PCIBusID           *string                `json:"pci_bus_id"`
	UUID               *string                `json:"uuid"`
	Visible            bool                   `json:"visible"`
	Busy               bool                   `json:"busy"`
	MappingCertain     bool                   `json:"mapping_certain"`
	MemoryTotalMB      *float64               `json:"memory_total_mb"`
	MemoryUsedMB       *float64               `json:"memory_used_mb"`
	UtilizationPercent *float64               `json:"utilization_percent"`
	ProcessesKnown     bool                   `json:"processes_known"`
	ProcessesCoverage  *string                `json:"processes_coverage"`
	Processes          []Process              `json:"processes"`
	IdentityAmbiguous  bool                   `json:"identity_ambiguous,omitempty"`
	MemoryRegions      []MemoryRegion         `json:"memory_regions,omitempty"`
	UtilizationKind    string                 `json:"utilization_kind,omitempty"`
	FieldStatus        map[string]FieldStatus `json:"field_status,omitempty"`
	Diagnostics        map[string]any         `json:"diagnostics,omitempty"`
	Provenance         *DeviceProvenance      `json:"provenance,omitempty"`
	Timestamp          float64                `json:"timestamp,omitempty"`
}

type AscendDevice struct {
	NpuID              int                    `json:"npu_id"`
	Minor              int                    `json:"minor"`
	VendorCardID       *int                   `json:"vendor_card_id,omitempty"`
	VendorDeviceID     *int                   `json:"vendor_device_id,omitempty"`
	LogicID            *int                   `json:"logic_id,omitempty"`
	PhyID              *uint32                `json:"phy_id,omitempty"`
	ChipID             *int                   `json:"chip_id"`
	PCIBusID           *string                `json:"pci_bus_id"`
	Visible            bool                   `json:"visible"`
	Busy               bool                   `json:"busy"`
	MappingCertain     bool                   `json:"mapping_certain"`
	MemoryTotalMB      *float64               `json:"memory_total_mb"`
	MemoryUsedMB       *float64               `json:"memory_used_mb"`
	UtilizationPercent *float64               `json:"utilization_percent"`
	ProcessesKnown     bool                   `json:"processes_known"`
	ProcessesCoverage  *string                `json:"processes_coverage"`
	Processes          []Process              `json:"processes"`
	IdentityAmbiguous  bool                   `json:"identity_ambiguous,omitempty"`
	MemoryRegions      []MemoryRegion         `json:"memory_regions,omitempty"`
	UtilizationKind    string                 `json:"utilization_kind,omitempty"`
	FieldStatus        map[string]FieldStatus `json:"field_status,omitempty"`
	Diagnostics        map[string]any         `json:"diagnostics,omitempty"`
	Provenance         *DeviceProvenance      `json:"provenance,omitempty"`
	Timestamp          float64                `json:"timestamp,omitempty"`
}

type Output struct {
	Total       int          `json:"total"`
	Idle        int          `json:"idle"`
	BusyIDs     []int        `json:"busy_ids"`
	Vendor      string       `json:"vendor,omitempty"`
	Devices     any          `json:"devices,omitempty"`
	CollectedAt *float64     `json:"collected_at,omitempty"`
	Provenance  *Provenance  `json:"provenance,omitempty"`
	Diagnostics *Diagnostics `json:"diagnostics,omitempty"`
}

func ptrFloat(v float64) *float64 { return &v }
func ptrInt(v int) *int           { return &v }
func ptrString(v string) *string  { return &v }

func knownField(source string, ts float64) FieldStatus {
	return FieldStatus{Status: "known", Source: source, Timestamp: ts}
}

func unknownField(status, reason, source string, ts float64) FieldStatus {
	if status == "" {
		status = "unknown"
	}
	return FieldStatus{Status: status, Reason: reason, Source: source, Timestamp: ts}
}

func sanitizeFloat(v float64) *float64 {
	// JSON cannot encode NaN/Inf; callers should validate before this point.
	if v != v || v > 1.7976931348623157e308 || v < -1.7976931348623157e308 {
		return nil
	}
	return &v
}

func bytesToMB(value uint64) *float64 {
	const mib = 1024 * 1024
	if value%mib == 0 {
		return ptrFloat(float64(value / mib))
	}
	rounded := float64(value) / float64(mib)
	// Keep three decimal fractional MB for partial data without inventing bytes.
	rounded = float64(int64(rounded*1000+0.5)) / 1000.0
	return &rounded
}

func isNA64(v uint64) bool {
	return v == ^uint64(0) || v == uint64(0xffffffff)
}

func isNA32(v uint32) bool {
	return v == ^uint32(0)
}

func errorSummary(vendor, fn string, code int, detail string) string {
	if detail != "" {
		return detail
	}
	if vendor == "nvidia" {
		return fmt.Sprintf("%s failed with nvmlReturn_t=%d", fn, code)
	}
	return fmt.Sprintf("%s failed with dcmi status=%d", fn, code)
}

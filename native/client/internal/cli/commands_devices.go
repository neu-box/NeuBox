package cli

import (
	"fmt"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/neu-box/NeuBox/native/client/internal/api"
)

// deviceTelemetry 是 Worker GET /devices 的展示协议。
// 所有可能缺失的数值都用指针：null 必须显示 unknown，不能变成 0。
type deviceTelemetry struct {
	Available         bool          `json:"available"`
	Reason            *string       `json:"reason"`
	Vendor            *string       `json:"vendor"`
	CollectedAt       *float64      `json:"collected_at"`
	AgeSeconds        *float64      `json:"age_seconds"`
	Stale             *bool         `json:"stale"`
	ReservationsKnown *bool         `json:"reservations_known"`
	Devices           []deviceEntry `json:"devices"`
}

type deviceEntry struct {
	Minor             int                 `json:"minor"`
	Path              *string             `json:"path"`
	Device            *string             `json:"device"`
	Vendor            *string             `json:"vendor"`
	PCIBusID          *string             `json:"pci_bus_id"`
	UUID              *string             `json:"uuid"`
	NUMANode          *int                `json:"numa_node"`
	Protected         *bool               `json:"protected"`
	ProtectedIdle     *bool               `json:"protected_idle"`
	NPUID             *int                `json:"npu_id"`
	ChipID            *int                `json:"chip_id"`
	VendorVisible     *bool               `json:"vendor_visible"`
	Busy              *bool               `json:"busy"`
	SchedulerFree     *bool               `json:"scheduler_free"`
	MemoryTotalMB     *float64            `json:"memory_total_mb"`
	MemoryUsedMB      *float64            `json:"memory_used_mb"`
	MemoryUsedPercent *float64            `json:"memory_used_percent"`
	Utilization       *float64            `json:"utilization_percent"`
	MetricsAvailable  bool                `json:"metrics_available"`
	MappingCertain    *bool               `json:"mapping_certain"`
	IdentityAmbiguous bool                `json:"identity_ambiguous"`
	ProcessesKnown    bool                `json:"processes_known"`
	ProcessesCoverage *string             `json:"processes_coverage"`
	Processes         []deviceProcess     `json:"processes"`
	Users             []string            `json:"users"`
	Reservations      []deviceReservation `json:"reservations"`
	ReservationsKnown *bool               `json:"reservations_known"`
}

type deviceProcess struct {
	PID      int      `json:"pid"`
	UID      *int     `json:"uid"`
	User     *string  `json:"user"`
	Name     *string  `json:"name"`
	Alive    *bool    `json:"alive"`
	MemoryMB *float64 `json:"memory_mb"`
}

type deviceReservation struct {
	Sandbox *string `json:"sandbox"`
	Owner   *string `json:"owner"`
	Kind    *string `json:"kind"`
	TaskID  *string `json:"task_id"`
}

func (a *app) runDevices(args []string) int {
	if len(args) != 0 {
		return a.usageError("用法: neubox devices")
	}
	// CLI 是显式管理操作：允许同步刷新一次（Worker 内部有 3s 上限），
	// WebUI 的轮询仍然只读缓存。
	query := url.Values{"refresh": []string{"1"}}
	status, raw, err := a.worker.Request(http.MethodGet, "/devices", query, nil)
	if err != nil {
		return a.requestError(err)
	}
	if err := api.ResponseError(status, raw); err != nil {
		return a.workerFailure(status, raw)
	}
	if a.jsonOutput {
		_ = printJSON(a.out, raw)
		return 0
	}
	var snapshot deviceTelemetry
	if err := api.DecodeJSON(raw, &snapshot); err != nil {
		return a.internalError("invalid_worker_response", err)
	}
	printFields(a.out, outputField{"devices", strconv.Itoa(len(snapshot.Devices))})
	printFields(a.out, outputField{"status", telemetryStatus(snapshot)})
	if snapshot.CollectedAt != nil {
		collected := formatTimestamp(*snapshot.CollectedAt)
		if snapshot.AgeSeconds != nil {
			collected += fmt.Sprintf(" (%.1fs ago)", *snapshot.AgeSeconds)
		}
		printFields(a.out, outputField{"collected", collected})
	}
	if snapshot.Reason != nil && *snapshot.Reason != "" {
		printFields(a.out, outputField{"reason", *snapshot.Reason})
	}
	for _, card := range snapshot.Devices {
		fmt.Fprintln(a.out)
		printFields(a.out,
			outputField{"card", strconv.Itoa(card.Minor)},
			outputField{"device", deviceLabel(card)},
			outputField{"identity", deviceIdentity(card)},
			outputField{"memory", deviceMemory(card)},
			outputField{"utilization", optionalPercent(card.Utilization)},
			outputField{"users", deviceUsers(card)},
			outputField{"reservations", deviceReservations(card)},
			outputField{"state", deviceState(card)},
		)
	}
	return 0
}

func telemetryStatus(snapshot deviceTelemetry) string {
	if !snapshot.Available {
		return "unknown"
	}
	if snapshot.Stale != nil && *snapshot.Stale {
		return "stale"
	}
	return "ok"
}

func optionalText(value *string) string {
	if value == nil || strings.TrimSpace(*value) == "" {
		return "unknown"
	}
	return *value
}

func optionalPercent(value *float64) string {
	if value == nil {
		return "unknown"
	}
	return fmt.Sprintf("%.1f%%", *value)
}

func formatDeviceMemory(mb *float64) string {
	if mb == nil {
		return "unknown"
	}
	if *mb >= 1024 {
		return fmt.Sprintf("%.1f GB", *mb/1024)
	}
	return fmt.Sprintf("%.0f MB", *mb)
}

func deviceLabel(card deviceEntry) string {
	path := optionalText(card.Path)
	device := optionalText(card.Device)
	if device == "unknown" {
		return path
	}
	return fmt.Sprintf("%s (%s)", path, device)
}

func deviceIdentity(card deviceEntry) string {
	parts := []string{optionalText(card.Vendor)}
	if card.NPUID != nil {
		parts = append(parts, fmt.Sprintf("NPU %d", *card.NPUID))
	}
	if card.ChipID != nil {
		parts = append(parts, fmt.Sprintf("chip %d", *card.ChipID))
	}
	if card.PCIBusID != nil && *card.PCIBusID != "" {
		parts = append(parts, "PCI "+*card.PCIBusID)
	}
	if card.NUMANode != nil {
		parts = append(parts, fmt.Sprintf("NUMA %d", *card.NUMANode))
	}
	if card.UUID != nil && *card.UUID != "" {
		parts = append(parts, *card.UUID)
	}
	if card.MappingCertain != nil && !*card.MappingCertain {
		parts = append(parts, "mapping unknown")
	}
	if card.IdentityAmbiguous {
		parts = append(parts, "duplicate/ambiguous id")
	}
	return strings.Join(parts, " ")
}

func deviceMemory(card deviceEntry) string {
	if card.MemoryTotalMB == nil || card.MemoryUsedMB == nil {
		return "unknown"
	}
	percent := optionalPercent(card.MemoryUsedPercent)
	return fmt.Sprintf("%s / %s (%s)",
		formatDeviceMemory(card.MemoryUsedMB),
		formatDeviceMemory(card.MemoryTotalMB), percent)
}

func deviceUsers(card deviceEntry) string {
	if !card.ProcessesKnown {
		return "unknown"
	}
	if len(card.Processes) == 0 {
		return "none"
	}
	users := make([]string, 0, len(card.Processes))
	for _, process := range card.Processes {
		label := fmt.Sprintf("pid %d", process.PID)
		if process.User != nil && *process.User != "" {
			label = fmt.Sprintf("%s (%s)", *process.User, label)
		} else if process.UID != nil {
			label = fmt.Sprintf("uid %d (%s)", *process.UID, label)
		}
		users = append(users, label)
	}
	return strings.Join(users, ", ")
}

func deviceReservations(card deviceEntry) string {
	known := card.ReservationsKnown
	if known == nil {
		known = boolPointer(true)
	}
	if !*known {
		return "unknown"
	}
	if len(card.Reservations) == 0 {
		return "none"
	}
	items := make([]string, 0, len(card.Reservations))
	for _, reservation := range card.Reservations {
		label := optionalText(reservation.Owner)
		if reservation.Kind != nil && *reservation.Kind != "" {
			label += "/" + *reservation.Kind
		}
		if reservation.TaskID != nil && *reservation.TaskID != "" {
			label += " " + *reservation.TaskID
		}
		items = append(items, label)
	}
	return strings.Join(items, ", ")
}

func deviceState(card deviceEntry) string {
	if card.Protected != nil && *card.Protected {
		if len(card.Reservations) > 0 {
			return "protected, assigned"
		}
		if card.ProtectedIdle != nil && *card.ProtectedIdle {
			return "protected, idle"
		}
		if card.SchedulerFree == nil {
			return "protected, unknown"
		}
		if *card.SchedulerFree {
			return "protected, idle"
		}
		return "protected, busy"
	}
	if len(card.Reservations) > 0 {
		return "reserved"
	}
	if card.SchedulerFree == nil {
		return "unknown"
	}
	if *card.SchedulerFree {
		return "free"
	}
	return "busy"
}

func boolPointer(value bool) *bool {
	return &value
}

func formatTimestamp(seconds float64) string {
	return time.Unix(int64(seconds), 0).Format("2006-01-02 15:04:05")
}

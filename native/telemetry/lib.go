package main

/*
#cgo LDFLAGS: -ldl
#include <dlfcn.h>
#include <stdlib.h>
#include "bridge.h"
*/
import "C"

import (
	"fmt"
	"os"
	"strings"
	"sync"
	"unsafe"
)

const missingSymbolCode = -1000001

type DynamicLibrary struct {
	Vendor     string
	Names      []string
	EnvKeys    []string
	Handle     unsafe.Pointer
	Selected   string
	Attempts   []LibraryAttempt
	symbols    map[string]unsafe.Pointer
	missing    []string
	missingSet map[string]bool
	mu         sync.Mutex
}

func firstEnv(keys []string) string {
	for _, key := range keys {
		if value := strings.TrimSpace(os.Getenv(key)); value != "" {
			return value
		}
	}
	return ""
}

func openDynamicLibrary(vendor string, names, envKeys []string) *DynamicLibrary {
	lib := &DynamicLibrary{
		Vendor:     vendor,
		Names:      append([]string(nil), names...),
		EnvKeys:    append([]string(nil), envKeys...),
		symbols:    make(map[string]unsafe.Pointer),
		missingSet: make(map[string]bool),
	}
	candidates := make([]string, 0, len(names)+1)
	if override := firstEnv(envKeys); override != "" {
		candidates = append(candidates, override)
	} else {
		candidates = append(candidates, names...)
	}
	for _, candidate := range candidates {
		cname := C.CString(candidate)
		var errBuf [512]C.char
		handle := C.nb_dlopen_capture(
			cname,
			C.int(C.RTLD_NOW|C.RTLD_LOCAL),
			&errBuf[0],
			C.size_t(len(errBuf)),
		)
		C.free(unsafe.Pointer(cname))
		if handle != nil {
			lib.Handle = handle
			lib.Selected = candidate
			lib.Attempts = append(lib.Attempts, LibraryAttempt{Name: candidate, Loaded: true})
			return lib
		}
		detail := C.GoString(&errBuf[0])
		if detail == "" {
			detail = "dlopen failed"
		}
		if len(detail) > 511 {
			detail = detail[:511]
		}
		lib.Attempts = append(lib.Attempts, LibraryAttempt{
			Name: candidate, Loaded: false, Error: detail,
		})
	}
	return lib
}

func (l *DynamicLibrary) Close() {
	if l == nil {
		return
	}
	if l.Handle != nil {
		C.dlclose(l.Handle)
		l.Handle = nil
	}
}

func (l *DynamicLibrary) lookup(name string) unsafe.Pointer {
	l.mu.Lock()
	defer l.mu.Unlock()
	if ptr, ok := l.symbols[name]; ok {
		return ptr
	}
	if l.Handle == nil {
		if !l.missingSet[name] {
			l.missingSet[name] = true
			l.missing = append(l.missing, name)
		}
		return nil
	}
	cname := C.CString(name)
	ptr := C.dlsym(l.Handle, cname)
	C.free(unsafe.Pointer(cname))
	if ptr == nil {
		if !l.missingSet[name] {
			l.missingSet[name] = true
			l.missing = append(l.missing, name)
		}
		return nil
	}
	l.symbols[name] = ptr
	return ptr
}

func (l *DynamicLibrary) resolveAny(names ...string) (string, unsafe.Pointer) {
	firstMissing := ""
	for _, name := range names {
		if ptr := l.lookup(name); ptr != nil {
			return name, ptr
		}
		if firstMissing == "" {
			firstMissing = name
		}
	}
	return firstMissing, nil
}

func (l *DynamicLibrary) resolvePreferred(names ...string) (string, unsafe.Pointer) {
	// resolveAny records every missing attempt, which is useful diagnostics.
	return l.resolveAny(names...)
}

func (l *DynamicLibrary) provenance(initName, initDetail string) LibraryProvenance {
	l.mu.Lock()
	missing := append([]string(nil), l.missing...)
	symbolNames := make([]string, 0, len(l.symbols))
	for name := range l.symbols {
		symbolNames = append(symbolNames, name)
	}
	l.mu.Unlock()
	loadedSymbols := make(map[string]bool, len(symbolNames))
	// Include optional/looked-up names deterministically in diagnostics.
	for _, name := range orderedSymbolNames {
		if _, ok := l.symbols[name]; ok {
			loadedSymbols[name] = true
		}
	}
	for _, name := range symbolNames {
		loadedSymbols[name] = true
	}
	return LibraryProvenance{
		Names:          append([]string(nil), l.Names...),
		Loaded:         l.Handle != nil,
		Selected:       l.Selected,
		Attempts:       append([]LibraryAttempt(nil), l.Attempts...),
		Symbols:        loadedSymbols,
		MissingSymbols: missing,
		Init:           initName,
		InitError:      initDetail,
	}
}

var orderedSymbolNames = []string{
	"nvmlInit_v2", "nvmlInit",
	"nvmlShutdown",
	"nvmlErrorString",
	"nvmlDeviceGetCount_v2", "nvmlDeviceGetCount",
	"nvmlDeviceGetHandleByIndex_v2", "nvmlDeviceGetHandleByIndex",
	"nvmlDeviceGetHandleByPciBusId_v2", "nvmlDeviceGetHandleByPciBusId",
	"nvmlDeviceGetMinorNumber",
	"nvmlDeviceGetPciInfo_v3", "nvmlDeviceGetPciInfo_v2", "nvmlDeviceGetPciInfo",
	"nvmlDeviceGetMemoryInfo_v2", "nvmlDeviceGetMemoryInfo",
	"nvmlDeviceGetUtilizationRates",
	"nvmlDeviceGetUUID",
	"nvmlDeviceGetComputeRunningProcesses_v3",
	"nvmlDeviceGetComputeRunningProcesses_v2",
	"nvmlDeviceGetComputeRunningProcesses",
	"dcmi_init",
	"dcmi_get_card_list",
	"dcmi_get_device_id_in_card",
	"dcmi_get_device_pcie_info_v2",
	"dcmi_get_device_hbm_info",
	"dcmi_get_device_utilization_rate",
	"dcmi_get_device_resource_info",
	"dcmi_get_device_logic_id",
	"dcmi_get_device_phyid_from_logicid",
}

func (l *DynamicLibrary) callInit() (string, int, string) {
	name, ptr := l.resolvePreferred("nvmlInit_v2", "nvmlInit")
	if ptr == nil {
		return name, -1, "missing_init_symbol"
	}
	code := int(C.nb_nvml_init(ptr))
	if code != 0 {
		return name, code, ""
	}
	return name, 0, ""
}

func (l *DynamicLibrary) callNVMLShutdown() {
	if _, ptr := l.resolvePreferred("nvmlShutdown"); ptr != nil {
		_ = int(C.nb_nvml_shutdown(ptr))
	}
}

func (l *DynamicLibrary) nvmlErrorString(code int) string {
	if code == 0 {
		return ""
	}
	_, ptr := l.resolvePreferred("nvmlErrorString")
	if ptr != nil {
		if msg := C.nb_nvml_error_string(ptr, C.int(code)); msg != nil {
			return C.GoString(msg)
		}
	}
	return nvmlReturnName(code)
}

func nvmlReturnName(code int) string {
	switch code {
	case 0:
		return "NVML_SUCCESS"
	case 1:
		return "NVML_ERROR_UNINITIALIZED"
	case 2:
		return "NVML_ERROR_INVALID_ARGUMENT"
	case 3:
		return "NVML_ERROR_NOT_SUPPORTED"
	case 4:
		return "NVML_ERROR_NO_PERMISSION"
	case 5:
		return "NVML_ERROR_ALREADY_INITIALIZED"
	case 6:
		return "NVML_ERROR_NOT_FOUND"
	case 7:
		return "NVML_ERROR_INSUFFICIENT_SIZE"
	case 8:
		return "NVML_ERROR_INSUFFICIENT_POWER"
	case 9:
		return "NVML_ERROR_DRIVER_NOT_LOADED"
	case 10:
		return "NVML_ERROR_TIMEOUT"
	case 11:
		return "NVML_ERROR_IRQ_ISSUE"
	case 12:
		return "NVML_ERROR_LIBRARY_NOT_FOUND"
	case 13:
		return "NVML_ERROR_FUNCTION_NOT_FOUND"
	case 14:
		return "NVML_ERROR_CORRUPTED_INFOROM"
	case 15:
		return "NVML_ERROR_GPU_IS_LOST"
	case 16:
		return "NVML_ERROR_RESET_REQUIRED"
	case 17:
		return "NVML_ERROR_OPERATING_SYSTEM"
	case 18:
		return "NVML_ERROR_LIB_RM_VERSION_MISMATCH"
	case 19:
		return "NVML_ERROR_IN_USE"
	case 20:
		return "NVML_ERROR_MEMORY"
	case 21:
		return "NVML_ERROR_NO_DATA"
	case 999:
		return "NVML_ERROR_UNKNOWN"
	default:
		return fmt.Sprintf("NVML_ERROR_%d", code)
	}
}

func statusForReturn(vendor string, code int) (string, string) {
	if vendor == "nvidia" {
		name := nvmlReturnName(code)
		switch code {
		case 3:
			return "unsupported", name
		case 4:
			return "permission_denied", name
		case 6:
			return "not_found", name
		case 9, 12:
			return "unavailable", name
		case 15:
			return "device_lost", name
		default:
			return "error", name
		}
	}
	switch code {
	case 0:
		return "known", ""
	case 1:
		return "permission_denied", "dcmi_permission_or_driver_error_1"
	default:
		return "error", fmt.Sprintf("dcmi_status_%d", code)
	}
}

func (l *DynamicLibrary) nvmlCount() (uint32, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetCount_v2", "nvmlDeviceGetCount")
	if ptr == nil {
		return 0, -1, name
	}
	var count C.uint
	code := int(C.nb_nvml_count(ptr, &count))
	return uint32(count), code, name
}

func (l *DynamicLibrary) nvmlHandleByIndex(index uint32) (unsafe.Pointer, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetHandleByIndex_v2", "nvmlDeviceGetHandleByIndex")
	if ptr == nil {
		return nil, -1, name
	}
	var device unsafe.Pointer
	code := int(C.nb_nvml_handle_by_index(ptr, C.uint(index), &device))
	return device, code, name
}

func (l *DynamicLibrary) nvmlHandleByPCI(bdf string) (unsafe.Pointer, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetHandleByPciBusId_v2", "nvmlDeviceGetHandleByPciBusId")
	if ptr == nil {
		return nil, -1, name
	}
	cbdf := C.CString(bdf)
	defer C.free(unsafe.Pointer(cbdf))
	var device unsafe.Pointer
	code := int(C.nb_nvml_handle_by_pci(ptr, cbdf, &device))
	return device, code, name
}

type nvmlPCIInfo struct {
	BusIDLegacy string
	BusID       string
	Domain      uint32
	Bus         uint32
	Device      uint32
}

func cChars(ptr *C.char, max int) string {
	if ptr == nil || max <= 0 {
		return ""
	}
	raw := unsafe.Slice((*byte)(unsafe.Pointer(ptr)), max)
	n := 0
	for n < len(raw) && raw[n] != 0 {
		n++
	}
	return string(raw[:n])
}

func (l *DynamicLibrary) nvmlPCIInfo(device unsafe.Pointer) (nvmlPCIInfo, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetPciInfo_v3", "nvmlDeviceGetPciInfo_v2", "nvmlDeviceGetPciInfo")
	if ptr == nil {
		return nvmlPCIInfo{}, -1, name
	}
	var info C.nb_nvml_pci_info_t
	code := int(C.nb_nvml_pci_info(ptr, device, &info))
	if code != 0 {
		return nvmlPCIInfo{}, code, name
	}
	return nvmlPCIInfo{
		BusIDLegacy: cChars(&info.busIdLegacy[0], len(info.busIdLegacy)),
		BusID:       cChars(&info.busId[0], len(info.busId)),
		Domain:      uint32(info.domain),
		Bus:         uint32(info.bus),
		Device:      uint32(info.device),
	}, 0, name
}

func (l *DynamicLibrary) nvmlMinor(device unsafe.Pointer) (uint32, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetMinorNumber")
	if ptr == nil {
		return 0, -1, name
	}
	var minor C.uint
	code := int(C.nb_nvml_minor(ptr, device, &minor))
	return uint32(minor), code, name
}

type nvmlMemory struct {
	Total  uint64
	Free   uint64
	Used   uint64
	Source string
}

func (l *DynamicLibrary) nvmlMemory(device unsafe.Pointer, ts float64) (nvmlMemory, FieldStatus, FieldStatus, FieldStatus) {
	v2name, v2ptr := l.resolvePreferred("nvmlDeviceGetMemoryInfo_v2")
	var v2code int
	var v2src string
	haveV2 := false
	if v2ptr != nil {
		haveV2 = true
		v2src = "nvml:" + v2name
		var info C.nb_nvml_memory_v2_t
		// Official NVML_STRUCT_VERSION(Memory, 2) = 0x02000028.
		info.version = C.uint(0x02000028)
		v2code = int(C.nb_nvml_memory_v2(v2ptr, device, &info))
		if v2code == 0 {
			totalStatus := knownField(v2src, ts)
			usedStatus := knownField(v2src, ts)
			total, used := uint64(info.total), uint64(info.used)
			if isNA64(total) {
				totalStatus = unknownField("unknown", "nvml_value_not_available", v2src, ts)
			}
			if isNA64(used) {
				usedStatus = unknownField("unknown", "nvml_value_not_available", v2src, ts)
			}
			return nvmlMemory{Total: total, Free: uint64(info.free), Used: used, Source: v2src}, totalStatus, usedStatus, knownField(v2src, ts)
		}
		if v2code != 2 && v2code != 3 {
			// Preserve permission/device errors from the current symbol instead
			// of masking them with a missing legacy symbol.
			status, reason := statusForReturn("nvidia", v2code)
			reason = reason + ": " + l.nvmlErrorString(v2code)
			unknown := unknownField(status, reason, v2src, ts)
			return nvmlMemory{}, unknown, unknown, unknown
		}
	}
	v1name, v1ptr := l.resolvePreferred("nvmlDeviceGetMemoryInfo")
	if v1ptr == nil {
		if haveV2 {
			status, reason := statusForReturn("nvidia", v2code)
			reason = reason + ": " + l.nvmlErrorString(v2code)
			unknown := unknownField(status, reason, v2src, ts)
			return nvmlMemory{}, unknown, unknown, unknown
		}
		status, reason := statusForReturn("nvidia", -1)
		return nvmlMemory{}, unknownField(status, reason+":missing_symbol", "nvml", ts), unknownField(status, reason+":missing_symbol", "nvml", ts), unknownField(status, reason+":missing_symbol", "nvml", ts)
	}
	var info C.nb_nvml_memory_t
	code := int(C.nb_nvml_memory_v1(v1ptr, device, &info))
	src := "nvml:" + v1name
	if code != 0 {
		status, reason := statusForReturn("nvidia", code)
		reason = reason + ": " + l.nvmlErrorString(code)
		unknown := unknownField(status, reason, src, ts)
		return nvmlMemory{}, unknown, unknown, unknown
	}
	totalStatus := knownField(src, ts)
	usedStatus := knownField(src, ts)
	total, used := uint64(info.total), uint64(info.used)
	if isNA64(total) {
		totalStatus = unknownField("unknown", "nvml_value_not_available", src, ts)
	}
	if isNA64(used) {
		usedStatus = unknownField("unknown", "nvml_value_not_available", src, ts)
	}
	return nvmlMemory{Total: total, Free: uint64(info.free), Used: used, Source: src}, totalStatus, usedStatus, knownField(src, ts)
}

func (l *DynamicLibrary) nvmlUtilization(device unsafe.Pointer) (uint32, uint32, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetUtilizationRates")
	if ptr == nil {
		return 0, 0, -1, name
	}
	var util C.nb_nvml_utilization_t
	code := int(C.nb_nvml_utilization(ptr, device, &util))
	return uint32(util.gpu), uint32(util.memory), code, name
}

func (l *DynamicLibrary) nvmlUUID(device unsafe.Pointer) (string, int, string) {
	name, ptr := l.resolvePreferred("nvmlDeviceGetUUID")
	if ptr == nil {
		return "", -1, name
	}
	const uuidBuffer = 96
	buffer := (*C.char)(C.calloc(uuidBuffer, 1))
	defer C.free(unsafe.Pointer(buffer))
	code := int(C.nb_nvml_uuid(ptr, device, buffer, C.uint(uuidBuffer)))
	if code != 0 {
		return "", code, name
	}
	return cChars(buffer, uuidBuffer), 0, name
}

type nvmlProcess struct {
	PID             int
	UsedBytes       uint64
	UsedNA          bool
	GPUInstance     uint32
	ComputeInstance uint32
}

const maxNVMLProcesses = 1024
const maxNVMLProcessAttempts = 5

func (l *DynamicLibrary) nvmlComputeProcesses(device unsafe.Pointer) ([]nvmlProcess, bool, string, string, int) {
	// Prefer current v3, then v2 (24-byte documented struct), then legacy v1.
	_, ptr := l.resolvePreferred(
		"nvmlDeviceGetComputeRunningProcesses_v3",
		"nvmlDeviceGetComputeRunningProcesses_v2",
	)
	legacy := false
	if ptr == nil {
		_, ptr = l.resolvePreferred("nvmlDeviceGetComputeRunningProcesses")
		legacy = true
	}
	if ptr == nil {
		return nil, false, "missing_symbol", "nvml compute process symbol unavailable", 0
	}

	attempts := 0
	capacity := uint32(0)
	for attempts < maxNVMLProcessAttempts {
		attempts++
		var count C.uint = C.uint(capacity)
		var infos unsafe.Pointer
		if capacity > 0 {
			if legacy {
				infos = C.calloc(C.size_t(capacity), C.size_t(unsafe.Sizeof(C.nb_nvml_process_v1_t{})))
			} else {
				infos = C.calloc(C.size_t(capacity), C.size_t(unsafe.Sizeof(C.nb_nvml_process_t{})))
			}
			if infos == nil {
				return nil, false, "allocation_failed", "process buffer allocation failed", attempts
			}
		}
		var code int
		if legacy {
			code = int(C.nb_nvml_compute_processes_v1(ptr, device, &count, (*C.nb_nvml_process_v1_t)(infos)))
		} else {
			code = int(C.nb_nvml_compute_processes_v2(ptr, device, &count, (*C.nb_nvml_process_t)(infos)))
		}
		if code == 0 {
			requested := int(count)
			if infos == nil && requested > 0 {
				// Some implementations return the required count on a
				// null/zero probe with SUCCESS instead of INSUFFICIENT_SIZE.
				if requested > maxNVMLProcesses {
					return nil, false, "process_count_exceeds_cap", fmt.Sprintf("required=%d cap=%d", requested, maxNVMLProcesses), attempts
				}
				capacity = uint32(requested)
				continue
			}
			if requested < 0 || requested > int(capacity) {
				if infos != nil {
					C.free(infos)
				}
				return nil, false, "invalid_count", "process query returned count beyond buffer", attempts
			}
			processes := make([]nvmlProcess, 0, requested)
			valid := true
			if legacy {
				slice := unsafe.Slice((*C.nb_nvml_process_v1_t)(infos), requested)
				for i := 0; i < requested; i++ {
					item := slice[i]
					pid := int(item.pid)
					if pid <= 0 {
						valid = false
						continue
					}
					used := uint64(item.usedGpuMemory)
					processes = append(processes, nvmlProcess{PID: pid, UsedBytes: used, UsedNA: isNA64(used) || used == uint64(0xffffffff)})
				}
			} else {
				slice := unsafe.Slice((*C.nb_nvml_process_t)(infos), requested)
				for i := 0; i < requested; i++ {
					item := slice[i]
					pid := int(item.pid)
					if pid <= 0 {
						valid = false
						continue
					}
					used := uint64(item.usedGpuMemory)
					processes = append(processes, nvmlProcess{
						PID: pid, UsedBytes: used, UsedNA: isNA64(used) || used == uint64(0xffffffff),
						GPUInstance: uint32(item.gpuInstanceId), ComputeInstance: uint32(item.computeInstanceId),
					})
				}
			}
			if infos != nil {
				C.free(infos)
			}
			if !valid {
				return processes, false, "invalid_pid", "process list contained an invalid PID", attempts
			}
			return processes, true, "", "", attempts
		}
		if infos != nil {
			C.free(infos)
		}
		if code == 7 { // NVML_ERROR_INSUFFICIENT_SIZE
			requested := int(count)
			if requested == 0 && capacity == 0 {
				// A zero-entry probe reporting insufficient size with count 0
				// is an explicit empty process list, not an unknown error.
				return []nvmlProcess{}, true, "", "", attempts
			}
			if requested <= 0 || requested > maxNVMLProcesses {
				return nil, false, "process_count_exceeds_cap", fmt.Sprintf("required=%d cap=%d", requested, maxNVMLProcesses), attempts
			}
			// Grow to the required count (bounded) and retry. Some drivers
			// return the count needed on the race; retries stay bounded.
			if uint32(requested) <= capacity {
				return nil, false, "process_count_race", "process count did not grow after insufficient-size", attempts
			}
			capacity = uint32(requested)
			continue
		}
		// Some implementations reject a null/zero-sized probe. Retry once with
		// a fixed bounded buffer before reporting an error.
		if capacity == 0 && (code == 2 || code == 7) && attempts == 1 {
			capacity = 128
			continue
		}
		status, reason := statusForReturn("nvidia", code)
		if detail := l.nvmlErrorString(code); detail != "" {
			reason = reason + ": " + detail
		}
		return nil, false, status, reason, attempts
	}
	return nil, false, "process_count_race", "process count race retry bound exceeded", attempts
}

// ── DCMI ────────────────────────────────────────────────────────────

func (l *DynamicLibrary) dcmiInit() (string, int, string) {
	name, ptr := l.resolvePreferred("dcmi_init")
	if ptr == nil {
		return name, -1, "missing_init_symbol"
	}
	code := int(C.nb_dcmi_init(ptr))
	if code != 0 {
		status, reason := statusForReturn("ascend", code)
		return name, code, status + ": " + reason
	}
	return name, 0, ""
}

func (l *DynamicLibrary) dcmiCardList() ([]int, int, string, string) {
	name, ptr := l.resolvePreferred("dcmi_get_card_list")
	if ptr == nil {
		return nil, -1, "missing_symbol", "dcmi_get_card_list symbol unavailable"
	}
	const capacity = 64
	var cards [capacity]C.int
	var count C.int
	code := int(C.nb_dcmi_card_list(ptr, &count, &cards[0], C.int(capacity)))
	if code != 0 {
		status, reason := statusForReturn("ascend", code)
		return nil, code, status, reason
	}
	n := int(count)
	if n < 0 || n > capacity {
		return nil, 0, "invalid_count", fmt.Sprintf("card count %d exceeds capacity %d", n, capacity)
	}
	result := make([]int, 0, n)
	for i := 0; i < n; i++ {
		result = append(result, int(cards[i]))
	}
	return result, 0, name, ""
}

func (l *DynamicLibrary) dcmiDeviceIDInCard(card int) (int, int, int, int, string, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_id_in_card")
	if ptr == nil {
		return 0, 0, 0, -1, "missing_symbol", "dcmi_get_device_id_in_card symbol unavailable"
	}
	var deviceMax, mcuID, cpuID C.int
	code := int(C.nb_dcmi_device_id_in_card(ptr, C.int(card), &deviceMax, &mcuID, &cpuID))
	if code != 0 {
		status, reason := statusForReturn("ascend", code)
		return 0, 0, 0, code, status, reason
	}
	return int(deviceMax), int(mcuID), int(cpuID), 0, name, ""
}

type dcmiPCIInfo struct {
	Domain   uint32
	Bus      uint32
	Device   uint32
	Function uint32
	VendorID uint32
	DeviceID uint32
}

func (l *DynamicLibrary) dcmiPCIInfo(card, chip int) (dcmiPCIInfo, int, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_pcie_info_v2")
	if ptr == nil {
		return dcmiPCIInfo{}, missingSymbolCode, name
	}
	var info C.nb_dcmi_pcie_info_all_t
	code := int(C.nb_dcmi_pcie_info_v2(ptr, C.int(card), C.int(chip), &info))
	if code != 0 {
		return dcmiPCIInfo{}, code, name
	}
	return dcmiPCIInfo{
		Domain: uint32(info.domain), Bus: uint32(info.bus), Device: uint32(info.device),
		Function: uint32(info.function), VendorID: uint32(info.vendor_id), DeviceID: uint32(info.device_id),
	}, 0, name
}

type dcmiHBMInfo struct {
	SizeMB    uint64
	Frequency uint32
	UsageMB   uint64
	Temp      int32
	Bandwidth uint32
}

func (l *DynamicLibrary) dcmiHBMInfo(card, chip int) (dcmiHBMInfo, int, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_hbm_info")
	if ptr == nil {
		return dcmiHBMInfo{}, missingSymbolCode, name
	}
	var info C.nb_dcmi_hbm_info_t
	code := int(C.nb_dcmi_hbm_info(ptr, C.int(card), C.int(chip), &info))
	if code != 0 {
		return dcmiHBMInfo{}, code, name
	}
	return dcmiHBMInfo{
		SizeMB: uint64(info.size), Frequency: uint32(info.freq), UsageMB: uint64(info.usage),
		Temp: int32(info.temp), Bandwidth: uint32(info.bandwidth),
	}, 0, name
}

func (l *DynamicLibrary) dcmiUtilization(card, chip, kind int) (int, int, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_utilization_rate")
	if ptr == nil {
		return 0, missingSymbolCode, name
	}
	var rate C.int
	code := int(C.nb_dcmi_utilization_rate(ptr, C.int(card), C.int(chip), C.int(kind), &rate))
	return int(rate), code, name
}

const dcmiProcessCapacity = 32

type dcmiProcess struct {
	PID int
}

func (l *DynamicLibrary) dcmiResourceInfo(card, chip int) ([]dcmiProcess, bool, string, string, int, int) {
	_, ptr := l.resolvePreferred("dcmi_get_device_resource_info")
	if ptr == nil {
		return nil, false, "missing_symbol", "dcmi_get_device_resource_info symbol unavailable", 0, dcmiProcessCapacity
	}
	size := C.size_t(dcmiProcessCapacity) * C.size_t(unsafe.Sizeof(C.nb_dcmi_proc_mem_info_t{}))
	buffer := C.calloc(C.size_t(dcmiProcessCapacity), C.size_t(unsafe.Sizeof(C.nb_dcmi_proc_mem_info_t{})))
	if buffer == nil {
		return nil, false, "allocation_failed", "process buffer allocation failed", 0, dcmiProcessCapacity
	}
	defer C.free(buffer)
	_ = size
	count := C.int(dcmiProcessCapacity)
	code := int(C.nb_dcmi_resource_info(ptr, C.int(card), C.int(chip), (*C.nb_dcmi_proc_mem_info_t)(buffer), &count))
	if code != 0 {
		status, reason := statusForReturn("ascend", code)
		return nil, false, status, reason, 0, dcmiProcessCapacity
	}
	n := int(count)
	if n < 0 || n > dcmiProcessCapacity {
		return nil, false, "capacity_exceeded", fmt.Sprintf("returned process count %d exceeds buffer capacity %d", n, dcmiProcessCapacity), 0, dcmiProcessCapacity
	}
	slice := unsafe.Slice((*C.nb_dcmi_proc_mem_info_t)(buffer), n)
	processes := make([]dcmiProcess, 0, n)
	valid := true
	for i := 0; i < n; i++ {
		pid := int(slice[i].proc_id)
		if pid <= 0 {
			valid = false
			continue
		}
		// proc_mem_usage is SVM bytes, not pure HBM/device process memory;
		// preserve only the legacy PID/chip process fields.
		processes = append(processes, dcmiProcess{PID: pid})
	}
	if !valid {
		return processes, false, "invalid_pid", "resource_info contained an invalid PID", n, dcmiProcessCapacity
	}
	return processes, true, "", "", n, dcmiProcessCapacity
}

func (l *DynamicLibrary) dcmiLogicID(card, chip int) (int, int, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_logic_id")
	if ptr == nil {
		return 0, missingSymbolCode, name
	}
	var logic C.int
	code := int(C.nb_dcmi_logic_id(ptr, &logic, C.int(card), C.int(chip)))
	return int(logic), code, name
}

func (l *DynamicLibrary) dcmiPhyIDFromLogicID(logic uint32) (uint32, int, string) {
	name, ptr := l.resolvePreferred("dcmi_get_device_phyid_from_logicid")
	if ptr == nil {
		return 0, missingSymbolCode, name
	}
	var phy C.uint
	code := int(C.nb_dcmi_phyid_from_logicid(ptr, C.uint(logic), &phy))
	return uint32(phy), code, name
}

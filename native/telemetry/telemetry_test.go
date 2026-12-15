package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

func compileFake(t *testing.T, filename, source string, extra ...string) string {
	t.Helper()
	if _, err := exec.LookPath("gcc"); err != nil {
		t.Skip("gcc is required for ABI integration tests")
	}
	dir := t.TempDir()
	cpath := filepath.Join(dir, filename+".c")
	if err := os.WriteFile(cpath, []byte(source), 0644); err != nil {
		t.Fatal(err)
	}
	output := filepath.Join(dir, filename)
	args := []string{"-shared", "-fPIC", "-O2", "-o", output, cpath}
	args = append(args, extra...)
	cmd := exec.Command("gcc", args...)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("compile fake library: %v\n%s", err, out)
	}
	return output
}

func decodeOutput(t *testing.T, out Output) map[string]any {
	t.Helper()
	raw, err := json.Marshal(out)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatal(err)
	}
	return decoded
}

const fakeNVMLSource = `
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

typedef struct {
    unsigned int pid;
    unsigned long long usedGpuMemory;
} process_v1_t;

typedef struct {
    int pid;
    unsigned int pad;
    unsigned long long usedGpuMemory;
    unsigned int gpuInstanceId;
    unsigned int computeInstanceId;
} process_v3_t;

typedef struct { unsigned long long total, free, used; } memory_v1_t;
typedef struct {
    unsigned int version;
    unsigned long long total, reserved, free, used;
} memory_v2_t;
typedef struct {
    char busIdLegacy[16];
    unsigned int domain, bus, device, pciDeviceId, pciSubSystemId;
    char busId[32];
} pci_info_t;
typedef struct { unsigned int gpu, memory; } utilization_t;

static int env_int(const char *name, int def) {
    const char *v = getenv(name);
    if (!v || !*v) return def;
    return atoi(v);
}
static int mode(const char *name) {
    const char *v = getenv("FAKE_NVML_MODE");
    return v && strcmp(v, name) == 0;
}
static int count(void) { return env_int("FAKE_NVML_COUNT", 2); }
static void noise(const char *tag) {
    const char *v = getenv("FAKE_NVML_NOISE");
    if (v && strcmp(v, "1") == 0) {
        printf("FAKE_NVML_STDOUT_NOISE_%s\n", tag);
        fflush(stdout);
    }
}
static int idx(void *h) { return (int)(intptr_t)h - 1; }
static void note_call(const char *tag) {
    const char *path = getenv("FAKE_NVML_CALLS");
    if (!path || !*path) return;
    FILE *f = fopen(path, "a");
    if (f) { fprintf(f, "%s\n", tag); fclose(f); }
}

int nvmlInit_v2(void) {
    note_call("init");
    noise("INIT");
    if (mode("init_fail")) return 4;
    return 0;
}
int nvmlShutdown(void) { return 0; }
const char *nvmlErrorString(int code) {
    switch (code) {
    case 3: return "not supported";
    case 4: return "no permission";
    case 7: return "insufficient size";
    default: return "error";
    }
}
int nvmlDeviceGetCount_v2(unsigned int *n) {
    *n = (unsigned int)count();
    return 0;
}
int nvmlDeviceGetHandleByIndex_v2(unsigned int i, void **dev) {
    if ((int)i >= count()) return 6;
    *dev = (void *)(intptr_t)(i + 1);
    return 0;
}
int nvmlDeviceGetHandleByPciBusId_v2(const char *bdf, void **dev) {
    int n = count();
    for (int i = 0; i < n; i++) {
        char expected[64];
        snprintf(expected, sizeof(expected), "00000000:%02X:00.0", 0x3b + i);
        if (strcasecmp(bdf, expected) == 0) {
            *dev = (void *)(intptr_t)(i + 1);
            return 0;
        }
    }
    return 6;
}
int nvmlDeviceGetMinorNumber(void *dev, unsigned int *minor) {
    int i = idx(dev);
    if (mode("minor_na")) { *minor = 0xffffffffu; return 0; }
    /* Deliberately reverse index and minor to prove no index==minor assumption. */
    if (mode("procfs_order")) {
        *minor = (unsigned int)(count() - 1 - i);
    } else {
        *minor = (unsigned int)(count() - 1 - i);
    }
    return 0;
}
int nvmlDeviceGetPciInfo_v3(void *dev, pci_info_t *info) {
    int i = idx(dev);
    if (mode("pci_fail")) return 3;
    memset(info, 0, sizeof(*info));
    info->domain = 0;
    info->bus = (unsigned int)(0x3b + i);
    snprintf(info->busId, sizeof(info->busId), "00000000:%02X:00.0", 0x3b + i);
    if (mode("bdf_conflict")) {
        snprintf(info->busId, sizeof(info->busId), "00000000:3B:00.0");
    }
    return 0;
}
int nvmlDeviceGetUUID(void *dev, char *buf, unsigned int len) {
    int i = idx(dev);
    if (mode("uuid_fail")) return 3;
    snprintf(buf, len, "GPU-fake-%d", i);
    return 0;
}
int nvmlDeviceGetMemoryInfo_v2(void *dev, memory_v2_t *mem) {
    int i = idx(dev);
    noise("MEMORY");
    if (mode("permission")) return 4;
    if (mode("mem_fail")) return 3;
    memset(mem, 0, sizeof(*mem));
    if (mode("na")) {
        mem->total = UINT64_MAX;
        mem->free = UINT64_MAX;
        mem->used = UINT64_MAX;
        return 0;
    }
    if (mode("partial")) {
        mem->total = 8192ULL * 1024 * 1024;
        mem->used = UINT64_MAX;
        return 0;
    }
    if (mode("total_na")) {
        mem->total = UINT64_MAX;
        mem->free = 0;
        mem->used = 0;
        return 0;
    }
    if (mode("total_zero")) {
        mem->total = 0;
        mem->free = 0;
        mem->used = 0;
        return 0;
    }
    if (i == 0) {
        mem->total = 24576ULL * 1024 * 1024;
        mem->free = (24576ULL - 1024ULL) * 1024 * 1024;
        mem->used = 1024ULL * 1024 * 1024;
    } else {
        mem->total = 8192ULL * 1024 * 1024;
        mem->free = 8192ULL * 1024 * 1024;
        mem->used = 0;
    }
    return 0;
}
int nvmlDeviceGetUtilizationRates(void *dev, utilization_t *u) {
    int i = idx(dev);
    if (mode("permission")) return 4;
    if (mode("util_fail")) return 3;
    if (mode("na")) { u->gpu = 0xffffffffu; u->memory = 0xffffffffu; return 0; }
    if (mode("total_na") || mode("total_zero")) { u->gpu = 0; u->memory = 0; return 0; }
    if (i == 0) { u->gpu = 37; u->memory = 10; }
    else { u->gpu = 0; u->memory = 0; }
    return 0;
}
int nvmlDeviceGetComputeRunningProcesses_v3(void *dev, unsigned int *count_out, process_v3_t *infos) {
    note_call("processes");
    int i = idx(dev);
    if (mode("proc_unsupported")) return 3;
    if (mode("proc_permission")) return 4;
    if (mode("proc_race")) {
        *count_out = *count_out + 1;
        return 7;
    }
    if (mode("proc_overflow")) {
        *count_out = 1000000;
        return 7;
    }
    int n = i == 0 ? 2 : 0;
    if (mode("no_procs")) n = 0;
    if (infos == NULL || *count_out < (unsigned int)n) {
        *count_out = (unsigned int)n;
        return 7;
    }
    *count_out = (unsigned int)n;
    if (n > 0) {
        infos[0].pid = 41001;
        infos[0].usedGpuMemory = 512ULL * 1024 * 1024;
        infos[0].gpuInstanceId = 0;
        infos[0].computeInstanceId = 0;
        infos[1].pid = 41002;
        infos[1].usedGpuMemory = mode("proc_na") ? UINT64_MAX : 256ULL * 1024 * 1024;
        infos[1].gpuInstanceId = 0;
        infos[1].computeInstanceId = 0;
    }
    return 0;
}
`

const fakeDCMISource = `
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    unsigned int vendor_id, sub_vendor_id, device_id, sub_device_id;
    int domain;
    unsigned int bus, device, function;
    unsigned char reserve[32];
} pcie_info_all_t;

typedef struct {
    uint64_t size;
    uint32_t freq;
    uint32_t pad;
    uint64_t usage;
    int32_t temp;
    uint32_t bandwidth;
} hbm_info_t;

typedef struct {
    int proc_id;
    int pad;
    unsigned long proc_mem_usage;
} proc_mem_info_t;



static int env_int(const char *name, int def) {
    const char *v = getenv(name);
    if (!v || !*v) return def;
    return atoi(v);
}
static int mode(const char *name) {
    const char *v = getenv("FAKE_DCMI_MODE");
    return v && strcmp(v, name) == 0;
}
static int cards(void) { return env_int("FAKE_DCMI_CARDS", 2); }
static int card_base(void) { return env_int("FAKE_DCMI_CARD_BASE", 7); }

static void noise(const char *tag) {
    const char *v = getenv("FAKE_DCMI_NOISE");
    if (v && strcmp(v, "1") == 0) {
        printf("FAKE_DCMI_STDOUT_NOISE_%s\n", tag);
        fflush(stdout);
    }
}
int dcmi_init(void) { noise("INIT"); return 0; }
int dcmi_get_card_list(int *num, int *list, int cap) {
    int n = cards();
    if (n > cap) n = cap;
    *num = n;
    for (int i = 0; i < n; i++) list[i] = card_base() + i;
    return 0;
}
int dcmi_get_device_id_in_card(int card, int *max, int *mcu, int *cpu) {
    (void)card;
    *max = env_int("FAKE_DCMI_CHIPS", 1);
    *mcu = 0;
    *cpu = 0;
    return 0;
}
int dcmi_get_device_pcie_info_v2(int card, int chip, pcie_info_all_t *info) {
    (void)chip;
    if (mode("pci_fail")) return -1;
    memset(info, 0, sizeof(*info));
    int i = card - card_base();
    info->vendor_id = 0x19e5;
    info->domain = 0;
    info->bus = (unsigned int)(0xc1 + i);
    if (mode("multi_chip")) info->bus = 0xc1;
    info->device = 0;
    info->function = 0;
    return 0;
}
#ifndef FAKE_OMIT_HBM
int dcmi_get_device_hbm_info(int card, int chip, hbm_info_t *info) {
    (void)chip;
    noise("HBM");
    if (mode("hbm_error")) return -8255;
    if (mode("hbm_fail")) return -1;
    if (mode("hbm_unsupported")) return -8255;
    memset(info, 0, sizeof(*info));
    info->size = 32768;
    info->usage = 0ULL;
    if (mode("hbm_na")) info->usage = UINT64_MAX;
    return 0;
}
#endif
#ifndef FAKE_OMIT_UTIL
int dcmi_get_device_utilization_rate(int card, int chip, int kind, int *rate) {
    (void)chip;
    if (kind != 2) { *rate = 99; return 0; }
    if (mode("util_error")) return -8255;
    if (mode("util_unsupported")) return -1;
    *rate = (card == card_base()) ? 25 : 0;
    if (mode("util_na")) { *rate = 0; return -1; }
    return 0;
}
#endif
#ifndef FAKE_OMIT_RESOURCE
int dcmi_get_device_resource_info(int card, int chip, proc_mem_info_t *infos, int *count) {
    (void)chip;
    if (mode("proc_fail")) return -1;
    if (mode("proc_overflow")) { *count = 33; return 0; }
    int n = (card == card_base()) ? 1 : 0;
    if (mode("proc32")) n = 32;
    if (mode("no_procs")) n = 0;
    if (n > 32) n = 32;
    *count = n;
    for (int i = 0; i < n; i++) {
        infos[i].proc_id = 51000 + i;
        infos[i].proc_mem_usage = (unsigned long)(100 + i);
    }
    return 0;
}
#endif
#ifndef FAKE_OMIT_LOGIC
int dcmi_get_device_logic_id(int *logic_id, int card, int chip) {
    if (mode("logic_fail")) return -1;
    int i = card - card_base();
    (void)chip;
    *logic_id = i;
    return 0;
}
int dcmi_get_device_phyid_from_logicid(unsigned int logic_id, unsigned int *phy_id) {
    if (mode("phy_gap")) *phy_id = logic_id + 5;
    else *phy_id = logic_id;
    return 0;
}
#endif
`

func setupEmptyRoots(t *testing.T) (string, string) {
	t.Helper()
	proc := t.TempDir()
	dev := t.TempDir()
	t.Setenv("NVIDIA_PROC_ROOT", proc)
	t.Setenv("NVIDIA_DEVICE_ROOT", dev)
	t.Setenv("NPU_DEVICE_ROOT", dev)
	t.Setenv("NEU_BOX_SYSFS_ROOT", t.TempDir())
	return proc, dev
}

func TestNvidiaNormalMappingNAAndProcesses(t *testing.T) {
	lib := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	proc, _ := setupEmptyRoots(t)
	_ = proc
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)
	t.Setenv("FAKE_NVML_MODE", "")

	out := queryNvidia(true)
	if out.Total != 2 || out.Idle != 1 {
		t.Fatalf("normal: total=%d idle=%d busy=%v", out.Total, out.Idle, out.BusyIDs)
	}
	decoded := decodeOutput(t, out)
	devices := decoded["devices"].([]any)
	byMinor := map[int]map[string]any{}
	for _, raw := range devices {
		d := raw.(map[string]any)
		byMinor[int(d["minor"].(float64))] = d
	}
	// Index 0 had minor 1; index 1 had minor 0: API minor is authoritative.
	d0 := byMinor[0]
	if d0["memory_total_mb"].(float64) != 8192 || d0["memory_used_mb"].(float64) != 0 {
		t.Fatalf("minor 0 memory not from NVML index 1: %#v", d0)
	}
	if d0["utilization_percent"].(float64) != 0 || d0["busy"] != false {
		t.Fatalf("minor 0 should be idle: %#v", d0)
	}
	if d0["processes_known"] != true || d0["processes_coverage"] != "compute" {
		t.Fatalf("minor 0 processes: %#v", d0)
	}
	d1 := byMinor[1]
	if d1["memory_total_mb"].(float64) != 24576 || d1["memory_used_mb"].(float64) != 1024 {
		t.Fatalf("minor 1 memory: %#v", d1)
	}
	if d1["utilization_percent"].(float64) != 37 || d1["busy"] != true {
		t.Fatalf("minor 1 should be busy: %#v", d1)
	}
	procs := d1["processes"].([]any)
	if len(procs) != 2 || procs[0].(map[string]any)["pid"].(float64) != 41001 {
		t.Fatalf("minor 1 processes: %#v", procs)
	}
	if procs[0].(map[string]any)["memory_mb"].(float64) != 512 {
		t.Fatalf("process memory conversion: %#v", procs[0])
	}
	if d1["provenance"] == nil || d1["field_status"] == nil {
		t.Fatalf("missing provenance/field_status: %#v", d1)
	}
	if _, ok := d1["memory_regions"].([]any); !ok {
		t.Fatalf("missing memory_regions: %#v", d1)
	}

	// N/A sentinels must not become 0 or idle, and process usedGpuMemory N/A
	// remains explicit null.
	t.Setenv("FAKE_NVML_MODE", "na")
	outNA := queryNvidia(true)
	if outNA.Total != 2 || outNA.Idle != 0 {
		t.Fatalf("NA should be busy/unknown: %#v", outNA)
	}
	devList := outNA.Devices.([]NvidiaDevice)
	for _, d := range devList {
		if d.MemoryTotalMB != nil || d.MemoryUsedMB != nil || d.UtilizationPercent != nil {
			t.Fatalf("N/A fields must be nil: %#v", d)
		}
		if !d.Busy || d.ProcessesKnown != true {
			t.Fatalf("N/A card must stay busy: %#v", d)
		}
		if d.IdentityAmbiguous || !d.MappingCertain {
			t.Fatalf("mapping should remain certain for N/A metrics: %#v", d)
		}
	}

	t.Setenv("FAKE_NVML_MODE", "proc_na")
	outProcNA := queryNvidia(true)
	for _, d := range outProcNA.Devices.([]NvidiaDevice) {
		if d.Minor == 1 {
			if len(d.Processes) != 2 || d.Processes[0].MemoryMB == nil || *d.Processes[0].MemoryMB != 512 {
				t.Fatalf("first process memory: %#v", d.Processes)
			}
			if d.Processes[1].MemoryMB != nil {
				t.Fatalf("N/A process memory must be null: %#v", d.Processes[1])
			}
		}
	}

	// Permission/unsupported on metrics become explicit unknown, not zero.
	t.Setenv("FAKE_NVML_MODE", "permission")
	outPerm := queryNvidia(true)
	for _, d := range outPerm.Devices.([]NvidiaDevice) {
		if d.MemoryTotalMB != nil || d.MemoryUsedMB != nil || d.UtilizationPercent != nil || !d.Busy {
			t.Fatalf("permission must be unknown/busy: %#v", d)
		}
		if d.FieldStatus["memory_total_mb"].Status != "permission_denied" {
			t.Fatalf("expected permission diagnostic: %#v", d.FieldStatus)
		}
	}

	// Partial memory (known total, N/A used) stays partial/unknown.
	t.Setenv("FAKE_NVML_MODE", "partial")
	outPartial := queryNvidia(true)
	for _, d := range outPartial.Devices.([]NvidiaDevice) {
		if d.MemoryTotalMB == nil || d.MemoryUsedMB != nil || !d.Busy {
			t.Fatalf("partial memory must keep total and unknown used: %#v", d)
		}
		if d.MemoryRegions[0].Status != "unknown" {
			t.Fatalf("partial region status: %#v", d.MemoryRegions[0])
		}
	}
}

func TestNvidiaProcessCountRaceBoundedAndMissingSymbols(t *testing.T) {
	lib := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)
	calls := filepath.Join(t.TempDir(), "calls.txt")
	t.Setenv("FAKE_NVML_CALLS", calls)

	t.Setenv("FAKE_NVML_MODE", "proc_race")
	out := queryNvidia(true)
	for _, d := range out.Devices.([]NvidiaDevice) {
		if d.ProcessesKnown || len(d.Processes) != 0 {
			t.Fatalf("count race must fail closed: %#v", d)
		}
		if d.FieldStatus["processes"].Reason == "" {
			t.Fatalf("race diagnostics missing: %#v", d.FieldStatus["processes"])
		}
	}
	raw, err := os.ReadFile(calls)
	if err != nil {
		t.Fatal(err)
	}
	// Two cards, at most maxNVMLProcessAttempts calls each (bounded, no loop).
	count := 0
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line == "processes" {
			count++
		}
	}
	if count > 2*maxNVMLProcessAttempts || count == 0 {
		t.Fatalf("process retry calls not bounded: %d", count)
	}

	t.Setenv("FAKE_NVML_MODE", "proc_overflow")
	outOverflow := queryNvidia(true)
	for _, d := range outOverflow.Devices.([]NvidiaDevice) {
		if d.ProcessesKnown || d.FieldStatus["processes"].Reason == "" {
			t.Fatalf("overflow must be bounded unknown: %#v", d)
		}
	}

	// Missing process symbol: build a variant without that symbol.
	missingProcSource := strings.Replace(fakeNVMLSource,
		"int nvmlDeviceGetComputeRunningProcesses_v3", "static int unused_compute_procs", 1)
	// Rename helper and remove its body conflict by instead using preprocessor.
	_ = missingProcSource
	libNoProc := compileFake(t, "libnvidia-ml-noproc.so.1",
		"#define nvmlDeviceGetComputeRunningProcesses_v3 nvmlDeviceGetComputeRunningProcesses_v3_omitted\n"+fakeNVMLSource)
	// The macro renames the symbol, so the exported name is absent.
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", libNoProc)
	t.Setenv("FAKE_NVML_MODE", "")
	outNoProc := queryNvidia(true)
	for _, d := range outNoProc.Devices.([]NvidiaDevice) {
		if d.ProcessesKnown || len(d.Processes) != 0 {
			t.Fatalf("missing process symbol must be unknown: %#v", d)
		}
	}

	// Missing library: explicit diagnostics, fail-closed busy, no SMI fallback.
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", filepath.Join(t.TempDir(), "missing.so"))
	outMissing := queryNvidia(true)
	if outMissing.Total != 0 || outMissing.Idle != 0 {
		t.Fatalf("missing lib with empty roots should report no devices: %#v", outMissing)
	}
	prov := outMissing.Provenance
	if prov == nil || prov.Library.Loaded || len(prov.Library.Attempts) == 0 {
		t.Fatalf("missing library diagnostics: %#v", prov)
	}
	attempt := prov.Library.Attempts[0]
	if attempt.Error == "" || len(attempt.Error) > 511 ||
		(!strings.Contains(attempt.Error, "missing.so") && !strings.Contains(strings.ToLower(attempt.Error), "no such file")) {
		t.Fatalf("dlopen error diagnostic lost or unbounded: %#v", attempt)
	}
}

func TestNvidiaPhysicalMappingConflictsAndProcfsInventory(t *testing.T) {
	lib := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	proc, _ := setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)

	// Procfs has a hidden physical card not returned by NVML; total includes
	// it and it stays busy/unknown.
	dir := filepath.Join(proc, "0000:3C:00.0")
	if err := os.MkdirAll(dir, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "information"),
		[]byte("Device Minor: 0\nGPU UUID: GPU-hidden\n"), 0644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAKE_NVML_COUNT", "1")
	t.Setenv("FAKE_NVML_MODE", "")
	// Fake NVML index 0 has minor 0 and BDF 3b:00.0, conflicting with procfs
	// card minor 0 at 3c:00.0 -> fail closed.
	out := queryNvidia(true)
	for _, d := range out.Devices.([]NvidiaDevice) {
		if d.Minor == 0 {
			if d.MappingCertain || !d.IdentityAmbiguous || !d.Busy ||
				d.MemoryTotalMB != nil || d.ProcessesKnown {
				t.Fatalf("procfs/NVML BDF conflict must fail closed: %#v", d)
			}
		}
	}

	// Duplicate BDF across two physical minors fails closed for both.
	setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)
	t.Setenv("FAKE_NVML_COUNT", "2")
	t.Setenv("FAKE_NVML_MODE", "bdf_conflict")
	outDup := queryNvidia(true)
	for _, d := range outDup.Devices.([]NvidiaDevice) {
		if d.MappingCertain || !d.IdentityAmbiguous || !d.Busy {
			t.Fatalf("duplicate BDF must fail closed: %#v", d)
		}
	}

	// Hidden procfs card with valid NVML handle by PCI stays visible; another
	// procfs card without a handle remains visible=false busy=true.
	proc2, _ := setupEmptyRoots(t)
	for _, spec := range []struct{ dir, minor, uuid string }{
		{"0000:3B:00.0", "1", "GPU-fake-0"},
		{"0000:C9:00.0", "9", "GPU-hidden-9"},
	} {
		p := filepath.Join(proc2, spec.dir)
		if err := os.MkdirAll(p, 0755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(p, "information"),
			[]byte("Device Minor: "+spec.minor+"\nGPU UUID: "+spec.uuid+"\n"), 0644); err != nil {
			t.Fatal(err)
		}
	}
	// count 1 -> minor 0 at BDF 3b; procfs says BDF 3b is minor 1; conflict
	// plus hidden minor 9. We only require hidden card stays fail-closed.
	t.Setenv("FAKE_NVML_COUNT", "1")
	t.Setenv("FAKE_NVML_MODE", "")
	outHidden := queryNvidia(true)
	seenHidden := false
	for _, d := range outHidden.Devices.([]NvidiaDevice) {
		if d.Minor == 9 {
			seenHidden = true
			if d.Visible || !d.Busy || !d.MappingCertain || d.ProcessesKnown || d.MemoryTotalMB != nil {
				t.Fatalf("unmatched procfs card must be hidden/busy/unknown-metrics: %#v", d)
			}
		}
	}
	if !seenHidden {
		t.Fatalf("hidden procfs card missing from total: %#v", outHidden.Devices)
	}
}

func writeDavinciNodes(t *testing.T, ids ...int) string {
	t.Helper()
	dir := t.TempDir()
	for _, id := range ids {
		if err := os.WriteFile(filepath.Join(dir, "davinci"+strconv.Itoa(id)), []byte("x"), 0644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}

func TestAscendDCMIMappingRegionsProcessesCapacity(t *testing.T) {
	lib := compileFake(t, "libdcmi.so", fakeDCMISource)
	setupEmptyRoots(t)
	devRoot := writeDavinciNodes(t, 0, 1)
	t.Setenv("NPU_DEVICE_ROOT", devRoot)
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", lib)
	t.Setenv("FAKE_DCMI_MODE", "")
	t.Setenv("FAKE_DCMI_CARDS", "2")
	t.Setenv("FAKE_DCMI_CARD_BASE", "7")

	out := queryAscend(true)
	if out.Total != 2 || out.Idle != 1 {
		t.Fatalf("DCMI normal total=%d idle=%d busy=%v", out.Total, out.Idle, out.BusyIDs)
	}
	decoded := decodeOutput(t, out)
	devices := decoded["devices"].([]any)
	byMinor := map[int]map[string]any{}
	for _, raw := range devices {
		d := raw.(map[string]any)
		byMinor[int(d["minor"].(float64))] = d
	}
	card0 := byMinor[0]
	card1 := byMinor[1]
	// DCMI card IDs 7/8 differ from physical minors 0/1; minor is authoritative
	// and vendor_card_id is separate, npu_id must not conflict.
	if card0["minor"].(float64) != 0 || card0["npu_id"].(float64) != 0 {
		t.Fatalf("minor/npu_id authority: %#v", card0)
	}
	if card0["vendor_card_id"].(float64) != 7 || card1["vendor_card_id"].(float64) != 8 {
		t.Fatalf("vendor_card_id missing/wrong: %#v %#v", card0, card1)
	}
	if card0["memory_total_mb"].(float64) != 32768 || card0["memory_used_mb"].(float64) != 0 {
		t.Fatalf("HBM fields: %#v", card0)
	}
	if card0["utilization_percent"].(float64) != 25 || card0["utilization_kind"] != "ai_core" {
		t.Fatalf("AI core util: %#v", card0)
	}
	regions := card0["memory_regions"].([]any)
	if len(regions) != 1 {
		t.Fatalf("expected only the HBM memory region: %#v", regions)
	}
	hbm := regions[0].(map[string]any)
	if hbm["kind"] != "hbm" || hbm["status"] != "known" ||
		hbm["total_mb"].(float64) != 32768 || hbm["used_mb"].(float64) != 0 {
		t.Fatalf("HBM region: %#v", hbm)
	}
	if card0["processes_known"] != true || card0["processes_coverage"] != "svm" {
		t.Fatalf("process coverage must be SVM scoped: %#v", card0)
	}
	procs := card0["processes"].([]any)
	if len(procs) != 1 || procs[0].(map[string]any)["pid"].(float64) != 51000 ||
		procs[0].(map[string]any)["chip_id"].(float64) != 0 {
		t.Fatalf("SVM process host pid/chip: %#v", procs)
	}
	if _, hasMemory := procs[0].(map[string]any)["memory_mb"]; hasMemory {
		t.Fatalf("DCMI SVM bytes must not be emitted as process memory_mb: %#v", procs[0])
	}
	if card0["busy"] != true {
		t.Fatalf("card with process must be busy")
	}
	if card1["busy"] != false || card1["processes_known"] != true {
		t.Fatalf("idle card 1: %#v", card1)
	}

	// DCMI 32-entry capacity: all 32 succeed; overflow is explicit unknown.
	t.Setenv("FAKE_DCMI_MODE", "proc32")
	out32 := queryAscend(true)
	for _, d := range out32.Devices.([]AscendDevice) {
		if d.Minor == 0 {
			if !d.ProcessesKnown || len(d.Processes) != 32 {
				t.Fatalf("expected 32 processes preserved: known=%v n=%d", d.ProcessesKnown, len(d.Processes))
			}
			if d.Processes[31].PID != 51031 {
				t.Fatalf("last process: %#v", d.Processes[31])
			}
		}
	}
	t.Setenv("FAKE_DCMI_MODE", "proc_overflow")
	outOverflow := queryAscend(true)
	for _, d := range outOverflow.Devices.([]AscendDevice) {
		if d.ProcessesKnown || len(d.Processes) != 0 || !d.Busy {
			t.Fatalf("overflow must fail closed: %#v", d)
		}
		if d.FieldStatus["processes"].Status != "capacity_exceeded" {
			t.Fatalf("overflow diagnostic: %#v", d.FieldStatus["processes"])
		}
	}

	// Partial/unsupported HBM and utilization become unknown.
	t.Setenv("FAKE_DCMI_MODE", "hbm_na")
	outNA := queryAscend(true)
	for _, d := range outNA.Devices.([]AscendDevice) {
		if d.MemoryUsedMB != nil || d.MemoryTotalMB == nil {
			t.Fatalf("HBM NA used should stay null with known total: %#v", d)
		}
		if d.Busy != true {
			t.Fatalf("partial HBM must keep card busy: %#v", d)
		}
	}
	t.Setenv("FAKE_DCMI_MODE", "util_unsupported")
	outUtil := queryAscend(true)
	for _, d := range outUtil.Devices.([]AscendDevice) {
		if d.UtilizationPercent != nil || !d.Busy {
			t.Fatalf("unsupported utilization must be unknown/busy: %#v", d)
		}
	}
	t.Setenv("FAKE_DCMI_MODE", "hbm_error")
	outHBMError := queryAscend(true)
	for _, d := range outHBMError.Devices.([]AscendDevice) {
		fs := d.FieldStatus["memory_total_mb"]
		if fs.Status == "unsupported" || strings.Contains(fs.Reason, "missing_symbol") ||
			!strings.Contains(fs.Reason, "dcmi_status_-8255") || d.MemoryTotalMB != nil || !d.Busy {
			t.Fatalf("vendor HBM failure must retain rc, not look like missing symbol: %#v", fs)
		}
	}
	t.Setenv("FAKE_DCMI_MODE", "util_error")
	outUtilError := queryAscend(true)
	for _, d := range outUtilError.Devices.([]AscendDevice) {
		fs := d.FieldStatus["utilization_percent"]
		if fs.Status == "unsupported" || strings.Contains(fs.Reason, "missing_symbol") ||
			!strings.Contains(fs.Reason, "dcmi_status_-8255") || d.UtilizationPercent != nil || !d.Busy {
			t.Fatalf("vendor utilization failure must retain rc, not look like missing symbol: %#v", fs)
		}
	}
	t.Setenv("FAKE_DCMI_MODE", "proc_fail")
	outProc := queryAscend(true)
	for _, d := range outProc.Devices.([]AscendDevice) {
		if d.ProcessesKnown || d.ProcessesCoverage != nil || !d.Busy {
			t.Fatalf("failed resource_info must be unknown/busy: %#v", d)
		}
	}
}

func TestAscendMappingGapsMultichipAndMissingSymbols(t *testing.T) {
	lib := compileFake(t, "libdcmi.so", fakeDCMISource)
	setupEmptyRoots(t)
	devRoot := writeDavinciNodes(t, 0, 1)
	t.Setenv("NPU_DEVICE_ROOT", devRoot)
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", lib)

	// Multichip: two physical minors share one PCI BDF -> mapping uncertain.
	t.Setenv("FAKE_DCMI_MODE", "multi_chip")
	outMulti := queryAscend(true)
	if outMulti.Idle != 0 {
		t.Fatalf("multichip must not report idle: %#v", outMulti)
	}
	for _, d := range outMulti.Devices.([]AscendDevice) {
		if d.MappingCertain || d.ChipID != nil || d.MemoryTotalMB != nil ||
			d.ProcessesKnown || !d.Busy {
			t.Fatalf("multichip fail closed: %#v", d)
		}
	}

	// Mapping gap: driver physical IDs point beyond existing /dev nodes; the
	// physical nodes remain visible=false/busy=true/mapping_uncertain.
	t.Setenv("FAKE_DCMI_MODE", "phy_gap")
	outGap := queryAscend(true)
	if outGap.Total != 2 || outGap.Idle != 0 {
		t.Fatalf("mapping gap total/idle: %#v", outGap)
	}
	for _, d := range outGap.Devices.([]AscendDevice) {
		if d.Visible || d.MappingCertain || !d.Busy || d.MemoryTotalMB != nil {
			t.Fatalf("mapping gap fail closed: %#v", d)
		}
	}

	// Missing logic/phy symbols: no physical mapping is guessed from card
	// index/order; nodes stay busy/unknown.
	libNoLogic := compileFake(t, "libdcmi-nologic.so", fakeDCMISource, "-DFAKE_OMIT_LOGIC")
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", libNoLogic)
	t.Setenv("FAKE_DCMI_MODE", "")
	outNoLogic := queryAscend(true)
	if outNoLogic.Total != 2 || outNoLogic.Idle != 0 {
		t.Fatalf("missing logic mapping: %#v", outNoLogic)
	}
	for _, d := range outNoLogic.Devices.([]AscendDevice) {
		if d.MappingCertain || !d.Busy || d.MemoryTotalMB != nil {
			t.Fatalf("missing mapping symbol must fail closed: %#v", d)
		}
	}

	// Missing HBM and utilization symbols are distinct from vendor error rc.
	libNoHBM := compileFake(t, "libdcmi-nohbm.so", fakeDCMISource, "-DFAKE_OMIT_HBM", "-DFAKE_OMIT_UTIL")
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", libNoHBM)
	t.Setenv("FAKE_DCMI_MODE", "")
	outNoHBM := queryAscend(true)
	if outNoHBM.Total != 2 || outNoHBM.Idle != 0 {
		t.Fatalf("missing HBM/util symbols total/idle: %#v", outNoHBM)
	}
	for _, d := range outNoHBM.Devices.([]AscendDevice) {
		hbmFS := d.FieldStatus["memory_total_mb"]
		utilFS := d.FieldStatus["utilization_percent"]
		if hbmFS.Status != "unsupported" || !strings.Contains(hbmFS.Reason, "missing_symbol") {
			t.Fatalf("missing HBM symbol diagnostic: %#v", hbmFS)
		}
		if utilFS.Status != "unsupported" || !strings.Contains(utilFS.Reason, "missing_symbol") {
			t.Fatalf("missing utilization symbol diagnostic: %#v", utilFS)
		}
		if d.MemoryTotalMB != nil || d.UtilizationPercent != nil || !d.Busy {
			t.Fatalf("missing symbol must remain unknown/busy: %#v", d)
		}
	}

	// Missing resource_info symbol: processes stay explicitly unknown/busy.
	libNoProc := compileFake(t, "libdcmi-noproc.so", fakeDCMISource, "-DFAKE_OMIT_RESOURCE")
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", libNoProc)
	t.Setenv("FAKE_DCMI_MODE", "")
	outNoProc := queryAscend(true)
	if outNoProc.Idle != 0 {
		t.Fatalf("missing resource_info symbol must not report idle: %#v", outNoProc)
	}
	for _, d := range outNoProc.Devices.([]AscendDevice) {
		if d.ProcessesKnown || d.ProcessesCoverage != nil || !d.Busy {
			t.Fatalf("missing resource_info symbol: %#v", d)
		}
		if d.FieldStatus["processes"].Status != "unsupported" {
			t.Fatalf("missing resource_info diagnostic: %#v", d.FieldStatus["processes"])
		}
	}

	// Missing library: explicit diagnostics and no devices when roots empty.
	setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", filepath.Join(t.TempDir(), "missing.so"))
	outMissing := queryAscend(true)
	if outMissing.Total != 0 || outMissing.Provenance == nil ||
		outMissing.Provenance.Library.Loaded {
		t.Fatalf("missing DCMI library diagnostics: %#v", outMissing)
	}
}

func TestNvidiaUnknownOrZeroTotalMemoryStaysBusyWithZeroUsedUtil(t *testing.T) {
	lib := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)

	for _, mode := range []string{"total_na", "total_zero"} {
		t.Setenv("FAKE_NVML_MODE", mode)
		out := queryNvidia(false)
		if out.Total != 2 || out.Idle != 0 || len(out.BusyIDs) != 2 {
			t.Fatalf("%s minimal admission must stay busy: %#v", mode, out)
		}
		details := queryNvidia(true)
		if details.Idle != 0 {
			t.Fatalf("%s details must stay busy: %#v", mode, details)
		}
		for _, d := range details.Devices.([]NvidiaDevice) {
			if !d.Busy || d.UtilizationPercent == nil || *d.UtilizationPercent != 0 {
				t.Fatalf("%s expected util=0 and busy=true: %#v", mode, d)
			}
			if mode == "total_na" {
				if d.MemoryTotalMB != nil || d.MemoryUsedMB == nil || *d.MemoryUsedMB != 0 {
					t.Fatalf("total_na expected total unknown/used=0: %#v", d)
				}
			} else if d.MemoryTotalMB != nil || d.MemoryUsedMB != nil {
				t.Fatalf("total_zero expected invalid/unknown memory: %#v", d)
			}
			if d.FieldStatus["memory_total_mb"].Status == "known" {
				t.Fatalf("%s total status must not be known: %#v", mode, d.FieldStatus)
			}
		}
	}
}

func buildCollectorForTest(t *testing.T) string {
	t.Helper()
	binary := filepath.Join(t.TempDir(), "neu-box-telemetry")
	cmd := exec.Command("go", "build", "-trimpath", "-buildvcs=false", "-o", binary, ".")
	cmd.Env = append(os.Environ(), "CGO_ENABLED=1", "GOTOOLCHAIN=local")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("build collector: %v\n%s", err, out)
	}
	return binary
}

func TestVendorLibraryStdoutCannotContaminateJSONProtocol(t *testing.T) {
	binary := buildCollectorForTest(t)
	nvml := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	dcmi := compileFake(t, "libdcmi.so", fakeDCMISource)
	procRoot := t.TempDir()
	devRoot := t.TempDir()
	sysRoot := t.TempDir()
	ascendDev := writeDavinciNodes(t, 0)

	run := func(vendor string, env []string) (string, string) {
		cmd := exec.Command(binary, vendor)
		cmd.Env = append(os.Environ(), env...)
		var stdout, stderr strings.Builder
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("%s collector failed: %v stderr=%s", vendor, err, stderr.String())
		}
		return stdout.String(), stderr.String()
	}

	stdout, stderr := run("nvidia", []string{
		"NEU_BOX_TELEMETRY_NVML_LIB=" + nvml,
		"NVIDIA_PROC_ROOT=" + procRoot,
		"NVIDIA_DEVICE_ROOT=" + devRoot,
		"NEU_BOX_SYSFS_ROOT=" + sysRoot,
		"FAKE_NVML_NOISE=1",
		"NEU_BOX_DEVICE_INFO_DETAILS=1",
	})
	if strings.Contains(stdout, "NOISE") {
		t.Fatalf("NVML stdout noise contaminated JSON stdout: %q", stdout)
	}
	if !strings.Contains(stderr, "FAKE_NVML_STDOUT_NOISE") {
		t.Fatalf("NVML stdout noise should be redirected to stderr: %q", stderr)
	}
	var decoded map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &decoded); err != nil {
		t.Fatalf("NVML stdout is not one JSON document: %v %q", err, stdout)
	}
	if decoded["vendor"] != "nvidia" || decoded["total"].(float64) != 2 {
		t.Fatalf("NVML JSON details wrong: %#v", decoded)
	}

	stdoutA, stderrA := run("ascend", []string{
		"NEU_BOX_TELEMETRY_DCMI_LIB=" + dcmi,
		"NPU_DEVICE_ROOT=" + ascendDev,
		"NEU_BOX_SYSFS_ROOT=" + sysRoot,
		"FAKE_DCMI_CARDS=1",
		"FAKE_DCMI_CARD_BASE=0",
		"FAKE_DCMI_NOISE=1",
		"NEU_BOX_DEVICE_INFO_DETAILS=1",
	})
	if strings.Contains(stdoutA, "NOISE") {
		t.Fatalf("DCMI stdout noise contaminated JSON stdout: %q", stdoutA)
	}
	if !strings.Contains(stderrA, "FAKE_DCMI_STDOUT_NOISE") {
		t.Fatalf("DCMI stdout noise should be redirected to stderr: %q", stderrA)
	}
	var decodedA map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(stdoutA)), &decodedA); err != nil {
		t.Fatalf("DCMI stdout is not one JSON document: %v %q", err, stdoutA)
	}
	if decodedA["vendor"] != "ascend" {
		t.Fatalf("DCMI JSON details wrong: %#v", decodedA)
	}
}

func TestMinimalProtocolHasOnlyLegacyKeys(t *testing.T) {
	lib := compileFake(t, "libnvidia-ml.so.1", fakeNVMLSource)
	setupEmptyRoots(t)
	t.Setenv("NEU_BOX_TELEMETRY_NVML_LIB", lib)
	out := queryNvidia(false)
	raw, err := json.Marshal(out)
	if err != nil {
		t.Fatal(err)
	}
	var decoded map[string]any
	if err := json.Unmarshal(raw, &decoded); err != nil {
		t.Fatal(err)
	}
	if len(decoded) != 3 {
		t.Fatalf("minimal protocol must contain exactly total/idle/busy_ids: %s", raw)
	}
	for _, key := range []string{"total", "idle", "busy_ids"} {
		if _, ok := decoded[key]; !ok {
			t.Fatalf("minimal protocol missing %s: %s", key, raw)
		}
	}

	libA := compileFake(t, "libdcmi.so", fakeDCMISource)
	devRoot := writeDavinciNodes(t, 0, 1)
	t.Setenv("NPU_DEVICE_ROOT", devRoot)
	t.Setenv("NEU_BOX_TELEMETRY_DCMI_LIB", libA)
	outA := queryAscend(false)
	rawA, err := json.Marshal(outA)
	if err != nil {
		t.Fatal(err)
	}
	var decodedA map[string]any
	if err := json.Unmarshal(rawA, &decodedA); err != nil {
		t.Fatal(err)
	}
	if len(decodedA) != 3 {
		t.Fatalf("ascend minimal protocol extra keys: %s", rawA)
	}
}

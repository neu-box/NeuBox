use serde_json::Value;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_neu-box-telemetry");

const FAKE_NVML_SOURCE: &str = r##"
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
    *minor = (unsigned int)(count() - 1 - i);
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
"##;

const FAKE_DCMI_SOURCE: &str = r##"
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
"##;

fn compiler() -> Option<&'static str> {
    ["gcc", "cc"].into_iter().find(|candidate| {
        Command::new(candidate)
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    })
}

fn compile_fake(dir: &Path, filename: &str, source: &str, extra: &[&str]) -> Option<PathBuf> {
    let compiler = compiler()?;
    let source_path = dir.join(format!("{filename}.c"));
    fs::write(&source_path, source).expect("write fake source");
    let output = dir.join(filename);
    let mut command = Command::new(compiler);
    command.args(["-shared", "-fPIC", "-O2", "-o"]);
    command.arg(&output);
    command.arg(&source_path);
    command.args(extra);
    let result = command.output().expect("compile fake library");
    assert!(
        result.status.success(),
        "compile fake library failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Some(output)
}

struct TestEnv {
    dir: TempDir,
    proc_root: PathBuf,
    nvidia_dev: PathBuf,
    npu_dev: PathBuf,
    sys_root: PathBuf,
    extras: Vec<(String, String)>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let nvidia_dev = dir.path().join("nvidia-dev");
        let npu_dev = dir.path().join("npu-dev");
        let sys_root = dir.path().join("sys");
        for path in [&proc_root, &nvidia_dev, &npu_dev, &sys_root] {
            fs::create_dir_all(path).expect("create dir");
        }
        Self {
            dir,
            proc_root,
            nvidia_dev,
            npu_dev,
            sys_root,
            extras: Vec::new(),
        }
    }

    fn with(&mut self, key: &str, value: impl Into<String>) -> &mut Self {
        self.set(key, value);
        self
    }

    fn set(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        if let Some(entry) = self.extras.iter_mut().find(|entry| entry.0 == key) {
            entry.1 = value;
        } else {
            self.extras.push((key.to_string(), value));
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args);
        command.env("NVIDIA_PROC_ROOT", &self.proc_root);
        command.env("NVIDIA_DEVICE_ROOT", &self.nvidia_dev);
        command.env("NPU_DEVICE_ROOT", &self.npu_dev);
        command.env("NEU_BOX_SYSFS_ROOT", &self.sys_root);
        for key in [
            "NEU_BOX_TELEMETRY_NVML_LIB",
            "NEU_BOX_NVML_LIB",
            "NEU_BOX_NVML_LIBRARY",
            "NEU_BOX_TELEMETRY_DCMI_LIB",
            "NEU_BOX_DCMI_LIB",
            "NEU_BOX_DCMI_LIBRARY",
            "NEU_BOX_TELEMETRY_VENDOR",
            "NEU_BOX_DEVICE_INFO_DETAILS",
            "IDLE_MEM_MB",
            "FAKE_NVML_MODE",
            "FAKE_NVML_COUNT",
            "FAKE_NVML_NOISE",
            "FAKE_NVML_CALLS",
            "FAKE_DCMI_MODE",
            "FAKE_DCMI_CARDS",
            "FAKE_DCMI_CARD_BASE",
            "FAKE_DCMI_CHIPS",
            "FAKE_DCMI_NOISE",
        ] {
            command.env_remove(key);
        }
        for (key, value) in &self.extras {
            command.env(key, value);
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run collector")
    }

    fn details(&self, vendor: &str) -> Value {
        let output = self.run(&[vendor, "--details"]);
        assert!(
            output.status.success(),
            "collector failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("decode collector json")
    }

    fn minimal(&self, vendor: &str) -> Value {
        let output = self.run(&[vendor]);
        assert!(
            output.status.success(),
            "collector failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("decode collector json")
    }

    fn temp_path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write_davinci_nodes(&self, ids: &[i32]) {
        for id in ids {
            fs::write(self.npu_dev.join(format!("davinci{id}")), b"x").expect("write davinci node");
        }
    }
}

fn device_by_minor(details: &Value, minor: i64) -> &Value {
    details["devices"]
        .as_array()
        .expect("devices array")
        .iter()
        .find(|device| device["minor"].as_i64() == Some(minor))
        .expect("device by minor")
}

#[test]
fn cli_modes_and_legacy_protocol() {
    let mut env = TestEnv::new();
    let version = env.run(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        "neu-box-telemetry 1\n"
    );

    let help = env.run(&["--help"]);
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("Usage: neu-box-telemetry [nvidia|ascend]"));
    assert!(help_text.contains("Read-only direct NVML/DCMI collector"));

    let self_check = env.run(&["--self-check"]);
    assert!(self_check.status.success());
    assert_eq!(
        String::from_utf8_lossy(&self_check.stdout),
        "neu-box-telemetry 1 self-check ok\n"
    );

    let unsupported = env.run(&["--vendor=other"]);
    assert_eq!(unsupported.status.code(), Some(2));
    assert!(unsupported.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&unsupported.stderr)
            .contains("neu-box-telemetry: unsupported vendor \"other\"")
    );

    let missing = env.temp_path("missing.so");
    let minimal = env
        .with("NEU_BOX_TELEMETRY_NVML_LIB", missing.to_string_lossy())
        .minimal("nvidia");
    assert_eq!(
        minimal,
        serde_json::json!({"total": 0, "idle": 0, "busy_ids": []})
    );
    let minimal_ascend = env
        .with("NEU_BOX_TELEMETRY_DCMI_LIB", missing.to_string_lossy())
        .minimal("ascend");
    assert_eq!(
        minimal_ascend,
        serde_json::json!({"total": 0, "idle": 0, "busy_ids": []})
    );

    let details = env
        .with("NEU_BOX_TELEMETRY_NVML_LIB", missing.to_string_lossy())
        .with("NEU_BOX_DEVICE_INFO_DETAILS", "1")
        .details("nvidia");
    assert_eq!(details["vendor"], "nvidia");
    assert_eq!(details["devices"], serde_json::json!([]));
    assert_eq!(details["provenance"]["library"]["loaded"], false);
    let attempts = details["provenance"]["library"]["attempts"]
        .as_array()
        .expect("attempts");
    assert!(!attempts.is_empty());
    let error = attempts[0]["error"].as_str().expect("attempt error");
    assert!(!error.is_empty());
    assert!(error.len() <= 511);
    assert!(
        !details["diagnostics"]["messages"]
            .as_array()
            .expect("messages")
            .is_empty()
    );
}

#[test]
fn nvidia_normal_na_permission_partial_and_processes() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(lib) = compile_fake(
        compile_dir.path(),
        "libnvidia-ml.so.1",
        FAKE_NVML_SOURCE,
        &[],
    ) else {
        return;
    };
    let mut env = TestEnv::new();
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib.to_string_lossy());

    let out = env.details("nvidia");
    assert_eq!(out["total"], 2);
    assert_eq!(out["idle"], 1);
    assert_eq!(out["busy_ids"], serde_json::json!([1]));
    let d0 = device_by_minor(&out, 0);
    assert_eq!(d0["memory_total_mb"], 8192.0);
    assert_eq!(d0["memory_used_mb"], 0.0);
    assert_eq!(d0["utilization_percent"], 0.0);
    assert_eq!(d0["busy"], false);
    assert_eq!(d0["processes_known"], true);
    assert_eq!(d0["processes_coverage"], "compute");
    let d1 = device_by_minor(&out, 1);
    assert_eq!(d1["memory_total_mb"], 24576.0);
    assert_eq!(d1["memory_used_mb"], 1024.0);
    assert_eq!(d1["utilization_percent"], 37.0);
    assert_eq!(d1["busy"], true);
    assert_eq!(d1["processes"][0]["pid"], 41001);
    assert_eq!(d1["processes"][0]["memory_mb"], 512.0);
    assert_eq!(d1["memory_regions"][0]["kind"], "device_memory");
    assert_eq!(d1["memory_regions"][0]["status"], "known");

    env.set("FAKE_NVML_MODE", "na");
    let na = env.details("nvidia");
    assert_eq!(na["total"], 2);
    assert_eq!(na["idle"], 0);
    for device in na["devices"].as_array().unwrap() {
        assert!(device["memory_total_mb"].is_null());
        assert!(device["memory_used_mb"].is_null());
        assert!(device["utilization_percent"].is_null());
        assert_eq!(device["busy"], true);
        assert_eq!(device["processes_known"], true);
        assert_eq!(device["mapping_certain"], true);
        assert!(device.get("identity_ambiguous").is_none());
    }

    env.set("FAKE_NVML_MODE", "proc_na");
    let proc_na = env.details("nvidia");
    let na_d1 = device_by_minor(&proc_na, 1);
    assert_eq!(na_d1["processes"][0]["memory_mb"], 512.0);
    let second = &na_d1["processes"][1];
    assert!(second.as_object().unwrap().contains_key("memory_mb"));
    assert!(second["memory_mb"].is_null());

    env.set("FAKE_NVML_MODE", "permission");
    let permission = env.details("nvidia");
    for device in permission["devices"].as_array().unwrap() {
        assert!(device["memory_total_mb"].is_null());
        assert!(device["memory_used_mb"].is_null());
        assert!(device["utilization_percent"].is_null());
        assert_eq!(device["busy"], true);
        assert_eq!(
            device["field_status"]["memory_total_mb"]["status"],
            "permission_denied"
        );
    }

    env.set("FAKE_NVML_MODE", "partial");
    let partial = env.details("nvidia");
    for device in partial["devices"].as_array().unwrap() {
        assert!(device["memory_total_mb"].is_number());
        assert!(device["memory_used_mb"].is_null());
        assert_eq!(device["busy"], true);
        assert_eq!(device["memory_regions"][0]["status"], "unknown");
    }

    for mode in ["total_na", "total_zero"] {
        env.set("FAKE_NVML_MODE", mode);
        let minimal = env.minimal("nvidia");
        assert_eq!(minimal["total"], 2);
        assert_eq!(minimal["idle"], 0);
        assert_eq!(minimal["busy_ids"], serde_json::json!([0, 1]));
        let details = env.details("nvidia");
        for device in details["devices"].as_array().unwrap() {
            assert_eq!(device["busy"], true);
            assert_eq!(device["utilization_percent"], 0.0);
            assert_ne!(device["field_status"]["memory_total_mb"]["status"], "known");
            if mode == "total_na" {
                assert!(device["memory_total_mb"].is_null());
                assert_eq!(device["memory_used_mb"], 0.0);
            } else {
                assert!(device["memory_total_mb"].is_null());
                assert!(device["memory_used_mb"].is_null());
            }
        }
    }
}

#[test]
fn nvidia_process_retries_missing_symbols_and_missing_library() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(lib) = compile_fake(
        compile_dir.path(),
        "libnvidia-ml.so.1",
        FAKE_NVML_SOURCE,
        &[],
    ) else {
        return;
    };
    let mut env = TestEnv::new();
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib.to_string_lossy());
    let calls = env.temp_path("calls.txt");
    env.set("FAKE_NVML_CALLS", calls.to_string_lossy());

    env.set("FAKE_NVML_MODE", "proc_race");
    let race = env.details("nvidia");
    for device in race["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert_eq!(device["processes"], serde_json::json!([]));
        assert!(
            !device["field_status"]["processes"]["reason"]
                .as_str()
                .unwrap()
                .is_empty()
        );
    }
    let call_data = fs::read_to_string(&calls).unwrap_or_default();
    let process_calls = call_data
        .lines()
        .filter(|line| *line == "processes")
        .count();
    assert!(process_calls > 0 && process_calls <= 10);

    env.set("FAKE_NVML_MODE", "proc_overflow");
    let overflow = env.details("nvidia");
    for device in overflow["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert!(
            !device["field_status"]["processes"]["reason"]
                .as_str()
                .unwrap()
                .is_empty()
        );
    }

    let missing_proc = format!(
        "#define nvmlDeviceGetComputeRunningProcesses_v3 nvmlDeviceGetComputeRunningProcesses_v3_omitted\n{FAKE_NVML_SOURCE}"
    );
    let lib_no_proc = compile_fake(
        compile_dir.path(),
        "libnvidia-ml-noproc.so.1",
        &missing_proc,
        &[],
    )
    .unwrap();
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib_no_proc.to_string_lossy());
    env.set("FAKE_NVML_MODE", "");
    let no_proc = env.details("nvidia");
    for device in no_proc["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert_eq!(device["processes"], serde_json::json!([]));
    }

    let missing = env.temp_path("missing.so");
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", missing.to_string_lossy());
    let missing_out = env.details("nvidia");
    assert_eq!(missing_out["total"], 0);
    assert_eq!(missing_out["idle"], 0);
    assert_eq!(missing_out["provenance"]["library"]["loaded"], false);
    let attempts = missing_out["provenance"]["library"]["attempts"]
        .as_array()
        .unwrap();
    assert!(!attempts.is_empty());
    let error = attempts[0]["error"].as_str().unwrap();
    assert!(!error.is_empty());
    assert!(error.len() <= 511);
    assert!(error.contains("missing.so") || error.to_lowercase().contains("no such file"));
}

#[test]
fn nvidia_mapping_conflicts_procfs_and_hidden_cards() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(lib) = compile_fake(
        compile_dir.path(),
        "libnvidia-ml.so.1",
        FAKE_NVML_SOURCE,
        &[],
    ) else {
        return;
    };
    let mut env = TestEnv::new();
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib.to_string_lossy());

    let dir = env.proc_root.join("0000:3C:00.0");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("information"),
        "Device Minor: 0\nGPU UUID: GPU-hidden\n",
    )
    .unwrap();
    env.set("FAKE_NVML_COUNT", "1");
    env.set("FAKE_NVML_MODE", "");
    let conflict = env.details("nvidia");
    let d0 = device_by_minor(&conflict, 0);
    assert_eq!(d0["mapping_certain"], false);
    assert_eq!(d0["identity_ambiguous"], true);
    assert_eq!(d0["busy"], true);
    assert!(d0["memory_total_mb"].is_null());
    assert_eq!(d0["processes_known"], false);

    let mut duplicate_env = TestEnv::new();
    duplicate_env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib.to_string_lossy());
    duplicate_env.set("FAKE_NVML_COUNT", "2");
    duplicate_env.set("FAKE_NVML_MODE", "bdf_conflict");
    let duplicate = duplicate_env.details("nvidia");
    for device in duplicate["devices"].as_array().unwrap() {
        assert_eq!(device["mapping_certain"], false);
        assert_eq!(device["identity_ambiguous"], true);
        assert_eq!(device["busy"], true);
    }

    let mut hidden_env = TestEnv::new();
    hidden_env.set("NEU_BOX_TELEMETRY_NVML_LIB", lib.to_string_lossy());
    for (name, minor, uuid) in [
        ("0000:3B:00.0", "1", "GPU-fake-0"),
        ("0000:C9:00.0", "9", "GPU-hidden-9"),
    ] {
        let path = hidden_env.proc_root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("information"),
            format!("Device Minor: {minor}\nGPU UUID: {uuid}\n"),
        )
        .unwrap();
    }
    hidden_env.set("FAKE_NVML_COUNT", "1");
    hidden_env.set("FAKE_NVML_MODE", "");
    let hidden = hidden_env.details("nvidia");
    let d9 = device_by_minor(&hidden, 9);
    assert_eq!(d9["visible"], false);
    assert_eq!(d9["busy"], true);
    assert_eq!(d9["mapping_certain"], true);
    assert_eq!(d9["processes_known"], false);
    assert!(d9["memory_total_mb"].is_null());
}

#[test]
fn ascend_mapping_regions_processes_and_capacity() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(lib) = compile_fake(compile_dir.path(), "libdcmi.so", FAKE_DCMI_SOURCE, &[]) else {
        return;
    };
    let mut env = TestEnv::new();
    env.write_davinci_nodes(&[0, 1]);
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib.to_string_lossy());
    env.set("FAKE_DCMI_MODE", "");
    env.set("FAKE_DCMI_CARDS", "2");
    env.set("FAKE_DCMI_CARD_BASE", "7");

    let out = env.details("ascend");
    assert_eq!(out["total"], 2);
    assert_eq!(out["idle"], 1);
    assert_eq!(out["busy_ids"], serde_json::json!([0]));
    let card0 = device_by_minor(&out, 0);
    let card1 = device_by_minor(&out, 1);
    assert_eq!(card0["minor"], 0);
    assert_eq!(card0["npu_id"], 0);
    assert_eq!(card0["vendor_card_id"], 7);
    assert_eq!(card1["vendor_card_id"], 8);
    assert_eq!(card0["memory_total_mb"], 32768.0);
    assert_eq!(card0["memory_used_mb"], 0.0);
    assert_eq!(card0["utilization_percent"], 25.0);
    assert_eq!(card0["utilization_kind"], "ai_core");
    let regions = card0["memory_regions"].as_array().unwrap();
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0]["kind"], "hbm");
    assert_eq!(regions[0]["status"], "known");
    assert_eq!(regions[0]["total_mb"], 32768.0);
    assert_eq!(regions[0]["used_mb"], 0.0);
    assert_eq!(card0["processes_known"], true);
    assert_eq!(card0["processes_coverage"], "svm");
    let processes = card0["processes"].as_array().unwrap();
    assert_eq!(processes.len(), 1);
    assert_eq!(processes[0]["pid"], 51000);
    assert_eq!(processes[0]["chip_id"], 0);
    assert!(!processes[0].as_object().unwrap().contains_key("memory_mb"));
    assert_eq!(card0["busy"], true);
    assert_eq!(card1["busy"], false);
    assert_eq!(card1["processes_known"], true);

    env.set("FAKE_DCMI_MODE", "proc32");
    let out32 = env.details("ascend");
    let c0 = device_by_minor(&out32, 0);
    assert_eq!(c0["processes_known"], true);
    let procs = c0["processes"].as_array().unwrap();
    assert_eq!(procs.len(), 32);
    assert_eq!(procs[31]["pid"], 51031);

    env.set("FAKE_DCMI_MODE", "proc_overflow");
    let overflow = env.details("ascend");
    for device in overflow["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert_eq!(device["processes"], serde_json::json!([]));
        assert_eq!(device["busy"], true);
        assert_eq!(
            device["field_status"]["processes"]["status"],
            "capacity_exceeded"
        );
    }

    env.set("FAKE_DCMI_MODE", "hbm_na");
    let hbm_na = env.details("ascend");
    for device in hbm_na["devices"].as_array().unwrap() {
        assert!(device["memory_used_mb"].is_null());
        assert!(device["memory_total_mb"].is_number());
        assert_eq!(device["busy"], true);
    }

    env.set("FAKE_DCMI_MODE", "util_unsupported");
    let util_unsupported = env.details("ascend");
    for device in util_unsupported["devices"].as_array().unwrap() {
        assert!(device["utilization_percent"].is_null());
        assert_eq!(device["busy"], true);
    }

    for (mode, field) in [
        ("hbm_error", "memory_total_mb"),
        ("util_error", "utilization_percent"),
    ] {
        env.set("FAKE_DCMI_MODE", mode);
        let result = env.details("ascend");
        for device in result["devices"].as_array().unwrap() {
            let status = &device["field_status"][field];
            assert_ne!(status["status"], "unsupported");
            let reason = status["reason"].as_str().unwrap();
            assert!(!reason.contains("missing_symbol"));
            assert!(reason.contains("dcmi_status_-8255"));
            if field == "memory_total_mb" {
                assert!(device["memory_total_mb"].is_null());
            } else {
                assert!(device["utilization_percent"].is_null());
            }
            assert_eq!(device["busy"], true);
        }
    }

    env.set("FAKE_DCMI_MODE", "proc_fail");
    let proc_fail = env.details("ascend");
    for device in proc_fail["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert!(device["processes_coverage"].is_null());
        assert_eq!(device["busy"], true);
    }
}

#[test]
fn ascend_mapping_gaps_and_missing_symbols() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(lib) = compile_fake(compile_dir.path(), "libdcmi.so", FAKE_DCMI_SOURCE, &[]) else {
        return;
    };
    let mut env = TestEnv::new();
    env.write_davinci_nodes(&[0, 1]);
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib.to_string_lossy());

    env.set("FAKE_DCMI_MODE", "multi_chip");
    let multi = env.details("ascend");
    assert_eq!(multi["idle"], 0);
    for device in multi["devices"].as_array().unwrap() {
        assert_eq!(device["mapping_certain"], false);
        assert!(device["chip_id"].is_null());
        assert!(device["memory_total_mb"].is_null());
        assert_eq!(device["processes_known"], false);
        assert_eq!(device["busy"], true);
    }

    env.set("FAKE_DCMI_MODE", "phy_gap");
    let gap = env.details("ascend");
    assert_eq!(gap["total"], 2);
    assert_eq!(gap["idle"], 0);
    for device in gap["devices"].as_array().unwrap() {
        assert_eq!(device["visible"], false);
        assert_eq!(device["mapping_certain"], false);
        assert_eq!(device["busy"], true);
        assert!(device["memory_total_mb"].is_null());
    }

    let lib_no_logic = compile_fake(
        compile_dir.path(),
        "libdcmi-nologic.so",
        FAKE_DCMI_SOURCE,
        &["-DFAKE_OMIT_LOGIC"],
    )
    .unwrap();
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib_no_logic.to_string_lossy());
    env.set("FAKE_DCMI_MODE", "");
    let no_logic = env.details("ascend");
    assert_eq!(no_logic["total"], 2);
    assert_eq!(no_logic["idle"], 0);
    for device in no_logic["devices"].as_array().unwrap() {
        assert_eq!(device["mapping_certain"], false);
        assert_eq!(device["busy"], true);
        assert!(device["memory_total_mb"].is_null());
    }

    let lib_no_hbm = compile_fake(
        compile_dir.path(),
        "libdcmi-nohbm.so",
        FAKE_DCMI_SOURCE,
        &["-DFAKE_OMIT_HBM", "-DFAKE_OMIT_UTIL"],
    )
    .unwrap();
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib_no_hbm.to_string_lossy());
    env.set("FAKE_DCMI_MODE", "");
    let no_hbm = env.details("ascend");
    assert_eq!(no_hbm["total"], 2);
    assert_eq!(no_hbm["idle"], 0);
    for device in no_hbm["devices"].as_array().unwrap() {
        let hbm_fs = &device["field_status"]["memory_total_mb"];
        let util_fs = &device["field_status"]["utilization_percent"];
        assert_eq!(hbm_fs["status"], "unsupported");
        assert!(
            hbm_fs["reason"]
                .as_str()
                .unwrap()
                .contains("missing_symbol")
        );
        assert_eq!(util_fs["status"], "unsupported");
        assert!(
            util_fs["reason"]
                .as_str()
                .unwrap()
                .contains("missing_symbol")
        );
        assert!(device["memory_total_mb"].is_null());
        assert!(device["utilization_percent"].is_null());
        assert_eq!(device["busy"], true);
    }

    let lib_no_proc = compile_fake(
        compile_dir.path(),
        "libdcmi-noproc.so",
        FAKE_DCMI_SOURCE,
        &["-DFAKE_OMIT_RESOURCE"],
    )
    .unwrap();
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib_no_proc.to_string_lossy());
    env.set("FAKE_DCMI_MODE", "");
    let no_proc = env.details("ascend");
    assert_eq!(no_proc["idle"], 0);
    for device in no_proc["devices"].as_array().unwrap() {
        assert_eq!(device["processes_known"], false);
        assert!(device["processes_coverage"].is_null());
        assert_eq!(device["busy"], true);
        assert_eq!(device["field_status"]["processes"]["status"], "unsupported");
    }

    let mut missing_env = TestEnv::new();
    let missing = missing_env.temp_path("missing.so");
    missing_env.set("NEU_BOX_TELEMETRY_DCMI_LIB", missing.to_string_lossy());
    let missing_out = missing_env.details("ascend");
    assert_eq!(missing_out["total"], 0);
    assert_eq!(missing_out["idle"], 0);
    assert_eq!(missing_out["vendor"], "ascend");
    assert_eq!(missing_out["devices"], serde_json::json!([]));
    assert_eq!(missing_out["provenance"]["library"]["loaded"], false);
}

#[test]
fn vendor_stdout_noise_is_redirected_and_protocol_stays_minimal() {
    let compile_dir = tempfile::tempdir().unwrap();
    let Some(nvml) = compile_fake(
        compile_dir.path(),
        "libnvidia-ml.so.1",
        FAKE_NVML_SOURCE,
        &[],
    ) else {
        return;
    };
    let dcmi = compile_fake(compile_dir.path(), "libdcmi.so", FAKE_DCMI_SOURCE, &[]).unwrap();

    let mut env = TestEnv::new();
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", nvml.to_string_lossy());
    env.set("FAKE_NVML_NOISE", "1");
    env.set("NEU_BOX_DEVICE_INFO_DETAILS", "1");
    let output = env.run(&["nvidia"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("NOISE"));
    assert!(stderr.contains("FAKE_NVML_STDOUT_NOISE"));
    let decoded: Value = serde_json::from_str(stdout.trim()).expect("one json document");
    assert_eq!(decoded["vendor"], "nvidia");
    assert_eq!(decoded["total"], 2);

    let mut ascend_env = TestEnv::new();
    ascend_env.write_davinci_nodes(&[0]);
    ascend_env.set("NEU_BOX_TELEMETRY_DCMI_LIB", dcmi.to_string_lossy());
    ascend_env.set("FAKE_DCMI_NOISE", "1");
    ascend_env.set("FAKE_DCMI_CARDS", "1");
    ascend_env.set("FAKE_DCMI_CARD_BASE", "0");
    ascend_env.set("NEU_BOX_DEVICE_INFO_DETAILS", "1");
    let output_a = ascend_env.run(&["ascend"]);
    assert!(output_a.status.success());
    let stdout_a = String::from_utf8_lossy(&output_a.stdout);
    let stderr_a = String::from_utf8_lossy(&output_a.stderr);
    assert!(!stdout_a.contains("NOISE"));
    assert!(stderr_a.contains("FAKE_DCMI_STDOUT_NOISE"));
    let decoded_a: Value = serde_json::from_str(stdout_a.trim()).expect("one json document");
    assert_eq!(decoded_a["vendor"], "ascend");

    let minimal_nvml = env
        .with("NEU_BOX_DEVICE_INFO_DETAILS", "0")
        .minimal("nvidia");
    assert_eq!(minimal_nvml.as_object().unwrap().len(), 3);
    for key in ["total", "idle", "busy_ids"] {
        assert!(minimal_nvml.get(key).is_some());
    }
    let minimal_ascend = ascend_env
        .with("NEU_BOX_DEVICE_INFO_DETAILS", "0")
        .minimal("ascend");
    assert_eq!(minimal_ascend.as_object().unwrap().len(), 3);
    for key in ["total", "idle", "busy_ids"] {
        assert!(minimal_ascend.get(key).is_some());
    }
}

#[test]
fn ascend_uses_sysfs_bdf_when_phyid_api_is_missing() {
    let compile_dir = tempfile::tempdir().unwrap();
    let source = format!(
        "#define dcmi_get_device_phyid_from_logicid dcmi_get_device_phyid_from_logicid_omitted\n{FAKE_DCMI_SOURCE}"
    );
    let Some(lib) = compile_fake(compile_dir.path(), "libdcmi-sysfs.so", &source, &[]) else {
        return;
    };
    let mut env = TestEnv::new();
    env.write_davinci_nodes(&[0, 1]);
    let target = env
        .sys_root
        .join("devices/pci0000:00/0000:00:01.0/0000:c1:00.0");
    fs::create_dir_all(&target).unwrap();
    let class_dir = env.sys_root.join("class/davinci/davinci0");
    fs::create_dir_all(&class_dir).unwrap();
    symlink(&target, class_dir.join("device")).unwrap();
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", lib.to_string_lossy());
    env.set("FAKE_DCMI_MODE", "");

    let out = env.details("ascend");
    assert_eq!(out["total"], 2);
    assert_eq!(out["idle"], 0);
    let card0 = device_by_minor(&out, 0);
    assert_eq!(card0["visible"], true);
    assert_eq!(card0["mapping_certain"], true);
    assert_eq!(card0["pci_bus_id"], "c1:00.0");
    assert_eq!(card0["chip_id"], 0);
    assert_eq!(card0["vendor_card_id"], 7);
    assert_eq!(card0["logic_id"], 0);
    assert!(card0.get("phy_id").is_none());
    assert_eq!(card0["field_status"]["mapping"]["status"], "known");
    assert_eq!(
        card0["field_status"]["mapping"]["source"],
        "sysfs_bdf:c1:00.0"
    );
    assert_eq!(card0["diagnostics"]["mapping_source"], "sysfs_bdf:c1:00.0");
    assert!(
        card0["diagnostics"]["phy_error"]
            .as_str()
            .unwrap()
            .contains("missing_symbol")
    );
    let card1 = device_by_minor(&out, 1);
    assert_eq!(card1["visible"], false);
    assert_eq!(card1["mapping_certain"], false);
    assert_eq!(card1["busy"], true);
}

#[test]
fn cli_vendor_aliases_env_details_and_unknown_flags() {
    let mut env = TestEnv::new();
    let missing = env.temp_path("missing.so");
    env.set("NEU_BOX_TELEMETRY_NVML_LIB", missing.to_string_lossy());
    env.set("NEU_BOX_TELEMETRY_DCMI_LIB", missing.to_string_lossy());

    for args in [
        vec!["--vendor", "gpu", "--unknown-flag", "--details"],
        vec!["--vendor=NVML", "--details"],
        vec!["nvidia", "--details"],
    ] {
        let output = env.run(&args);
        assert!(output.status.success());
        let decoded: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(decoded["vendor"], "nvidia");
        assert_eq!(decoded["devices"], serde_json::json!([]));
    }
    for args in [
        vec!["npu", "--details"],
        vec!["--vendor", "DCMI", "--details"],
    ] {
        let output = env.run(&args);
        assert!(output.status.success());
        let decoded: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(decoded["vendor"], "ascend");
        assert_eq!(decoded["devices"], serde_json::json!([]));
    }

    env.set("NEU_BOX_TELEMETRY_VENDOR", "ascend");
    env.set("NEU_BOX_DEVICE_INFO_DETAILS", "1");
    let output = env.run(&["ignored-positional"]);
    assert!(output.status.success());
    let decoded: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(decoded["vendor"], "ascend");
    assert_eq!(decoded["devices"], serde_json::json!([]));
}

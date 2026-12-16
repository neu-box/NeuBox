use crate::bridge::{
    self, DcmiHbmInfo, DcmiPcieInfoAll, DcmiProcMemInfo, NvmlMemory, NvmlMemoryV2, NvmlPciInfo,
    NvmlProcess, NvmlProcessV1, NvmlUtilization,
};
use crate::model::{
    FieldStatus, LibraryAttempt, LibraryProvenance, is_na64, nvml_return_name, status_for_return,
};
use libc::{c_char, c_int, c_uint, c_void};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::ptr;

pub const MISSING_SYMBOL_CODE: i32 = -1_000_001;
const MAX_NVML_PROCESSES: i64 = 1024;
const MAX_NVML_PROCESS_ATTEMPTS: i32 = 5;
pub const DCMI_PROCESS_CAPACITY: i64 = 32;

const ORDERED_SYMBOL_NAMES: &[&str] = &[
    "nvmlInit_v2",
    "nvmlInit",
    "nvmlShutdown",
    "nvmlErrorString",
    "nvmlDeviceGetCount_v2",
    "nvmlDeviceGetCount",
    "nvmlDeviceGetHandleByIndex_v2",
    "nvmlDeviceGetHandleByIndex",
    "nvmlDeviceGetHandleByPciBusId_v2",
    "nvmlDeviceGetHandleByPciBusId",
    "nvmlDeviceGetMinorNumber",
    "nvmlDeviceGetPciInfo_v3",
    "nvmlDeviceGetPciInfo_v2",
    "nvmlDeviceGetPciInfo",
    "nvmlDeviceGetMemoryInfo_v2",
    "nvmlDeviceGetMemoryInfo",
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
];

fn first_env(keys: &[&str]) -> String {
    for key in keys {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn c_string(value: &str) -> CString {
    let prefix = value.split('\0').next().unwrap_or("");
    CString::new(prefix).unwrap_or_else(|_| CString::new("").expect("empty CString"))
}

fn c_chars(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .map(|&ch| ch.to_ne_bytes()[0])
        .take_while(|&byte| byte != 0)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn zeroed<T>() -> T {
    let value = MaybeUninit::<T>::zeroed();
    unsafe { value.assume_init() }
}

pub struct DynamicLibrary {
    names: Vec<String>,
    handle: *mut c_void,
    selected: String,
    attempts: Vec<LibraryAttempt>,
    symbols: HashMap<String, *mut c_void>,
    missing: Vec<String>,
    missing_set: HashSet<String>,
}

impl DynamicLibrary {
    pub fn open(vendor: &str, names: &[&str], env_keys: &[&str]) -> Self {
        let _ = vendor;
        let mut library = Self {
            names: names.iter().map(|name| (*name).to_string()).collect(),
            handle: ptr::null_mut(),
            selected: String::new(),
            attempts: Vec::new(),
            symbols: HashMap::new(),
            missing: Vec::new(),
            missing_set: HashSet::new(),
        };
        let candidates: Vec<String> = {
            let override_path = first_env(env_keys);
            if !override_path.is_empty() {
                vec![override_path]
            } else {
                names.iter().map(|name| (*name).to_string()).collect()
            }
        };
        for candidate in candidates {
            let cname = c_string(&candidate);
            let mut error_buf = [0 as c_char; 512];
            let handle = unsafe {
                bridge::nb_dlopen_capture(
                    cname.as_ptr(),
                    libc::RTLD_NOW | libc::RTLD_LOCAL,
                    error_buf.as_mut_ptr(),
                    error_buf.len(),
                )
            };
            if !handle.is_null() {
                library.handle = handle;
                library.selected = candidate.clone();
                library.attempts.push(LibraryAttempt {
                    name: candidate,
                    loaded: true,
                    error: String::new(),
                });
                return library;
            }
            let raw = unsafe { CStr::from_ptr(error_buf.as_ptr()) };
            let mut detail = raw.to_string_lossy().into_owned();
            if detail.is_empty() {
                detail = "dlopen failed".to_string();
            }
            while detail.len() > 511 {
                detail.pop();
            }
            library.attempts.push(LibraryAttempt {
                name: candidate,
                loaded: false,
                error: detail,
            });
        }
        library
    }

    pub fn close(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                libc::dlclose(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }

    pub fn selected(&self) -> &str {
        &self.selected
    }

    pub fn is_loaded(&self) -> bool {
        !self.handle.is_null()
    }

    fn lookup(&mut self, name: &str) -> *mut c_void {
        if let Some(pointer) = self.symbols.get(name) {
            return *pointer;
        }
        if self.handle.is_null() {
            if self.missing_set.insert(name.to_string()) {
                self.missing.push(name.to_string());
            }
            return ptr::null_mut();
        }
        let cname = c_string(name);
        let pointer = unsafe { libc::dlsym(self.handle, cname.as_ptr()) };
        if pointer.is_null() {
            if self.missing_set.insert(name.to_string()) {
                self.missing.push(name.to_string());
            }
            return ptr::null_mut();
        }
        self.symbols.insert(name.to_string(), pointer);
        pointer
    }

    fn resolve_any(&mut self, names: &[&str]) -> (String, *mut c_void) {
        let mut first_missing = String::new();
        for name in names {
            let pointer = self.lookup(name);
            if !pointer.is_null() {
                return ((*name).to_string(), pointer);
            }
            if first_missing.is_empty() {
                first_missing = (*name).to_string();
            }
        }
        (first_missing, ptr::null_mut())
    }

    fn resolve_preferred(&mut self, names: &[&str]) -> (String, *mut c_void) {
        self.resolve_any(names)
    }

    pub fn provenance(&self, init_name: &str, init_detail: &str) -> LibraryProvenance {
        let mut loaded_symbols = BTreeMap::new();
        for name in ORDERED_SYMBOL_NAMES {
            if self.symbols.contains_key(*name) {
                loaded_symbols.insert((*name).to_string(), true);
            }
        }
        for name in self.symbols.keys() {
            loaded_symbols.insert(name.clone(), true);
        }
        LibraryProvenance {
            names: self.names.clone(),
            loaded: !self.handle.is_null(),
            selected: self.selected.clone(),
            attempts: self.attempts.clone(),
            symbols: loaded_symbols,
            missing_symbols: self.missing.clone(),
            init: init_name.to_string(),
            init_error: init_detail.to_string(),
        }
    }

    pub fn call_init(&mut self) -> (String, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["nvmlInit_v2", "nvmlInit"]);
        if pointer.is_null() {
            return (name, -1, "missing_init_symbol".to_string());
        }
        let code = unsafe { bridge::nb_nvml_init(pointer) };
        if code != 0 {
            return (name, code, String::new());
        }
        (name, 0, String::new())
    }

    pub fn call_nvml_shutdown(&mut self) {
        let (_name, pointer) = self.resolve_preferred(&["nvmlShutdown"]);
        if !pointer.is_null() {
            unsafe {
                let _ = bridge::nb_nvml_shutdown(pointer);
            }
        }
    }

    pub fn nvml_error_string(&mut self, code: i32) -> String {
        if code == 0 {
            return String::new();
        }
        let (_name, pointer) = self.resolve_preferred(&["nvmlErrorString"]);
        if !pointer.is_null() {
            let message = unsafe { bridge::nb_nvml_error_string(pointer, code) };
            if !message.is_null() {
                let bytes = unsafe { CStr::from_ptr(message).to_bytes() };
                return String::from_utf8_lossy(bytes).into_owned();
            }
        }
        nvml_return_name(code)
    }

    pub fn nvml_count(&mut self) -> (u32, i32, String) {
        let (name, pointer) =
            self.resolve_preferred(&["nvmlDeviceGetCount_v2", "nvmlDeviceGetCount"]);
        if pointer.is_null() {
            return (0, -1, name);
        }
        let mut count: c_uint = 0;
        let code = unsafe { bridge::nb_nvml_count(pointer, &mut count) };
        (count as u32, code, name)
    }

    pub fn nvml_handle_by_index(&mut self, index: u32) -> (*mut c_void, i32, String) {
        let (name, pointer) = self.resolve_preferred(&[
            "nvmlDeviceGetHandleByIndex_v2",
            "nvmlDeviceGetHandleByIndex",
        ]);
        if pointer.is_null() {
            return (ptr::null_mut(), -1, name);
        }
        let mut device: *mut c_void = ptr::null_mut();
        let code =
            unsafe { bridge::nb_nvml_handle_by_index(pointer, index as c_uint, &mut device) };
        (device, code, name)
    }

    pub fn nvml_handle_by_pci(&mut self, bdf: &str) -> (*mut c_void, i32, String) {
        let (name, pointer) = self.resolve_preferred(&[
            "nvmlDeviceGetHandleByPciBusId_v2",
            "nvmlDeviceGetHandleByPciBusId",
        ]);
        if pointer.is_null() {
            return (ptr::null_mut(), -1, name);
        }
        let cbdf = c_string(bdf);
        let mut device: *mut c_void = ptr::null_mut();
        let code = unsafe { bridge::nb_nvml_handle_by_pci(pointer, cbdf.as_ptr(), &mut device) };
        (device, code, name)
    }

    pub fn nvml_pci_info(&mut self, device: *mut c_void) -> (NvmlPciInfoResult, i32, String) {
        let (name, pointer) = self.resolve_preferred(&[
            "nvmlDeviceGetPciInfo_v3",
            "nvmlDeviceGetPciInfo_v2",
            "nvmlDeviceGetPciInfo",
        ]);
        if pointer.is_null() {
            return (NvmlPciInfoResult::default(), -1, name);
        }
        let mut info: NvmlPciInfo = zeroed();
        let code = unsafe { bridge::nb_nvml_pci_info(pointer, device, &mut info) };
        if code != 0 {
            return (NvmlPciInfoResult::default(), code, name);
        }
        (
            NvmlPciInfoResult {
                bus_id_legacy: c_chars(&info.bus_id_legacy),
                bus_id: c_chars(&info.bus_id),
            },
            0,
            name,
        )
    }

    pub fn nvml_minor(&mut self, device: *mut c_void) -> (u32, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["nvmlDeviceGetMinorNumber"]);
        if pointer.is_null() {
            return (0, -1, name);
        }
        let mut minor: c_uint = 0;
        let code = unsafe { bridge::nb_nvml_minor(pointer, device, &mut minor) };
        (minor as u32, code, name)
    }

    pub fn nvml_memory(
        &mut self,
        device: *mut c_void,
        ts: f64,
    ) -> (NvmlMemoryInfo, FieldStatus, FieldStatus, FieldStatus) {
        let (v2name, v2ptr) = self.resolve_preferred(&["nvmlDeviceGetMemoryInfo_v2"]);
        let mut v2code: i32 = 0;
        let mut v2src = String::new();
        let mut have_v2 = false;
        if !v2ptr.is_null() {
            have_v2 = true;
            v2src = format!("nvml:{v2name}");
            let mut info: NvmlMemoryV2 = zeroed();
            // Official NVML_STRUCT_VERSION(Memory, 2) = 0x02000028.
            info.version = 0x0200_0028;
            v2code = unsafe { bridge::nb_nvml_memory_v2(v2ptr, device, &mut info) };
            if v2code == 0 {
                let mut total_status = FieldStatus::known(&v2src, ts);
                let mut used_status = FieldStatus::known(&v2src, ts);
                let total = info.total;
                let used = info.used;
                if is_na64(total) {
                    total_status =
                        FieldStatus::unknown("unknown", "nvml_value_not_available", &v2src, ts);
                }
                if is_na64(used) {
                    used_status =
                        FieldStatus::unknown("unknown", "nvml_value_not_available", &v2src, ts);
                }
                return (
                    NvmlMemoryInfo {
                        total,
                        free: info.free,
                        used,
                        source: v2src.clone(),
                    },
                    total_status,
                    used_status,
                    FieldStatus::known(&v2src, ts),
                );
            }
            if v2code != 2 && v2code != 3 {
                let (status, base_reason) = status_for_return("nvidia", v2code);
                let reason = format!("{base_reason}: {}", self.nvml_error_string(v2code));
                let unknown = FieldStatus::unknown(status, &reason, &v2src, ts);
                return (
                    NvmlMemoryInfo::default(),
                    unknown.clone(),
                    unknown.clone(),
                    unknown,
                );
            }
        }
        let (v1name, v1ptr) = self.resolve_preferred(&["nvmlDeviceGetMemoryInfo"]);
        if v1ptr.is_null() {
            if have_v2 {
                let (status, base_reason) = status_for_return("nvidia", v2code);
                let reason = format!("{base_reason}: {}", self.nvml_error_string(v2code));
                let unknown = FieldStatus::unknown(status, &reason, &v2src, ts);
                return (
                    NvmlMemoryInfo::default(),
                    unknown.clone(),
                    unknown.clone(),
                    unknown,
                );
            }
            let (status, reason) = status_for_return("nvidia", -1);
            let reason = format!("{reason}:missing_symbol");
            let unknown = FieldStatus::unknown(status, &reason, "nvml", ts);
            return (
                NvmlMemoryInfo::default(),
                unknown.clone(),
                unknown.clone(),
                unknown,
            );
        }
        let mut info: NvmlMemory = zeroed();
        let code = unsafe { bridge::nb_nvml_memory_v1(v1ptr, device, &mut info) };
        let src = format!("nvml:{v1name}");
        if code != 0 {
            let (status, base_reason) = status_for_return("nvidia", code);
            let reason = format!("{base_reason}: {}", self.nvml_error_string(code));
            let unknown = FieldStatus::unknown(status, &reason, &src, ts);
            return (
                NvmlMemoryInfo::default(),
                unknown.clone(),
                unknown.clone(),
                unknown,
            );
        }
        let mut total_status = FieldStatus::known(&src, ts);
        let mut used_status = FieldStatus::known(&src, ts);
        let total = info.total;
        let used = info.used;
        if is_na64(total) {
            total_status = FieldStatus::unknown("unknown", "nvml_value_not_available", &src, ts);
        }
        if is_na64(used) {
            used_status = FieldStatus::unknown("unknown", "nvml_value_not_available", &src, ts);
        }
        (
            NvmlMemoryInfo {
                total,
                free: info.free,
                used,
                source: src.clone(),
            },
            total_status,
            used_status,
            FieldStatus::known(&src, ts),
        )
    }

    pub fn nvml_utilization(&mut self, device: *mut c_void) -> (u32, u32, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["nvmlDeviceGetUtilizationRates"]);
        if pointer.is_null() {
            return (0, 0, -1, name);
        }
        let mut utilization: NvmlUtilization = zeroed();
        let code = unsafe { bridge::nb_nvml_utilization(pointer, device, &mut utilization) };
        (utilization.gpu, utilization.memory, code, name)
    }

    pub fn nvml_uuid(&mut self, device: *mut c_void) -> (String, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["nvmlDeviceGetUUID"]);
        if pointer.is_null() {
            return (String::new(), -1, name);
        }
        const UUID_BUFFER: usize = 96;
        let mut buffer = [0 as c_char; UUID_BUFFER];
        let code = unsafe {
            bridge::nb_nvml_uuid(pointer, device, buffer.as_mut_ptr(), UUID_BUFFER as c_uint)
        };
        if code != 0 {
            return (String::new(), code, name);
        }
        (c_chars(&buffer), 0, name)
    }

    pub fn nvml_compute_processes(
        &mut self,
        device: *mut c_void,
    ) -> (Vec<NvmlProcessInfo>, bool, String, String, i32) {
        let (_v3name, mut pointer) = self.resolve_preferred(&[
            "nvmlDeviceGetComputeRunningProcesses_v3",
            "nvmlDeviceGetComputeRunningProcesses_v2",
        ]);
        let mut legacy = false;
        if pointer.is_null() {
            let (_legacy_name, legacy_pointer) =
                self.resolve_preferred(&["nvmlDeviceGetComputeRunningProcesses"]);
            pointer = legacy_pointer;
            legacy = true;
        }
        if pointer.is_null() {
            return (
                Vec::new(),
                false,
                "missing_symbol".to_string(),
                "nvml compute process symbol unavailable".to_string(),
                0,
            );
        }

        enum Allocation {
            None,
            Legacy(Vec<NvmlProcessV1>),
            Modern(Vec<NvmlProcess>),
        }

        let mut attempts = 0;
        let mut capacity: u32 = 0;
        while attempts < MAX_NVML_PROCESS_ATTEMPTS {
            attempts += 1;
            let mut count: c_uint = capacity;
            let mut allocation = if capacity == 0 {
                Allocation::None
            } else if legacy {
                let item: NvmlProcessV1 = zeroed();
                Allocation::Legacy(vec![item; capacity as usize])
            } else {
                let item: NvmlProcess = zeroed();
                Allocation::Modern(vec![item; capacity as usize])
            };
            let code = match &mut allocation {
                Allocation::None => {
                    if legacy {
                        unsafe {
                            bridge::nb_nvml_compute_processes_v1(
                                pointer,
                                device,
                                &mut count,
                                ptr::null_mut(),
                            )
                        }
                    } else {
                        unsafe {
                            bridge::nb_nvml_compute_processes_v2(
                                pointer,
                                device,
                                &mut count,
                                ptr::null_mut(),
                            )
                        }
                    }
                }
                Allocation::Legacy(buffer) => unsafe {
                    bridge::nb_nvml_compute_processes_v1(
                        pointer,
                        device,
                        &mut count,
                        buffer.as_mut_ptr(),
                    )
                },
                Allocation::Modern(buffer) => unsafe {
                    bridge::nb_nvml_compute_processes_v2(
                        pointer,
                        device,
                        &mut count,
                        buffer.as_mut_ptr(),
                    )
                },
            };

            if code == 0 {
                let requested = count as i64;
                if matches!(&allocation, Allocation::None) && requested > 0 {
                    if requested > MAX_NVML_PROCESSES {
                        return (
                            Vec::new(),
                            false,
                            "process_count_exceeds_cap".to_string(),
                            format!("required={requested} cap={MAX_NVML_PROCESSES}"),
                            attempts,
                        );
                    }
                    capacity = requested as u32;
                    continue;
                }
                if requested < 0 || requested > capacity as i64 {
                    return (
                        Vec::new(),
                        false,
                        "invalid_count".to_string(),
                        "process query returned count beyond buffer".to_string(),
                        attempts,
                    );
                }
                let mut processes = Vec::new();
                let mut valid = true;
                match allocation {
                    Allocation::None => {}
                    Allocation::Legacy(buffer) => {
                        for item in buffer.iter().take(requested as usize) {
                            let pid = item.pid as i64;
                            if pid <= 0 {
                                valid = false;
                                continue;
                            }
                            let used = item.used_gpu_memory;
                            let used_na = is_na64(used) || used == u64::from(u32::MAX);
                            processes.push(NvmlProcessInfo {
                                pid,
                                used_bytes: used,
                                used_na,
                            });
                        }
                    }
                    Allocation::Modern(buffer) => {
                        for item in buffer.iter().take(requested as usize) {
                            let pid = item.pid as i64;
                            if pid <= 0 {
                                valid = false;
                                continue;
                            }
                            let used = item.used_gpu_memory;
                            let used_na = is_na64(used) || used == u64::from(u32::MAX);
                            processes.push(NvmlProcessInfo {
                                pid,
                                used_bytes: used,
                                used_na,
                            });
                        }
                    }
                }
                if !valid {
                    return (
                        processes,
                        false,
                        "invalid_pid".to_string(),
                        "process list contained an invalid PID".to_string(),
                        attempts,
                    );
                }
                return (processes, true, String::new(), String::new(), attempts);
            }

            if code == 7 {
                let requested = count as i64;
                if requested == 0 && capacity == 0 {
                    return (Vec::new(), true, String::new(), String::new(), attempts);
                }
                if requested <= 0 || requested > MAX_NVML_PROCESSES {
                    return (
                        Vec::new(),
                        false,
                        "process_count_exceeds_cap".to_string(),
                        format!("required={requested} cap={MAX_NVML_PROCESSES}"),
                        attempts,
                    );
                }
                if requested as u32 <= capacity {
                    return (
                        Vec::new(),
                        false,
                        "process_count_race".to_string(),
                        "process count did not grow after insufficient-size".to_string(),
                        attempts,
                    );
                }
                capacity = requested as u32;
                continue;
            }

            if capacity == 0 && (code == 2 || code == 7) && attempts == 1 {
                capacity = 128;
                continue;
            }
            let (status, base_reason) = status_for_return("nvidia", code);
            let mut reason = base_reason;
            let detail = self.nvml_error_string(code);
            if !detail.is_empty() {
                reason = format!("{reason}: {detail}");
            }
            return (Vec::new(), false, status.to_string(), reason, attempts);
        }
        (
            Vec::new(),
            false,
            "process_count_race".to_string(),
            "process count race retry bound exceeded".to_string(),
            attempts,
        )
    }

    // ── DCMI ──────────────────────────────────────────────────────────

    pub fn dcmi_init(&mut self) -> (String, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_init"]);
        if pointer.is_null() {
            return (name, -1, "missing_init_symbol".to_string());
        }
        let code = unsafe { bridge::nb_dcmi_init(pointer) };
        if code != 0 {
            let (status, reason) = status_for_return("ascend", code);
            return (name, code, format!("{status}: {reason}"));
        }
        (name, 0, String::new())
    }

    pub fn dcmi_card_list(&mut self) -> (Option<Vec<i64>>, i32, String, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_card_list"]);
        if pointer.is_null() {
            return (
                None,
                -1,
                "missing_symbol".to_string(),
                "dcmi_get_card_list symbol unavailable".to_string(),
            );
        }
        const CAPACITY: usize = 64;
        let mut cards = [0 as c_int; CAPACITY];
        let mut count: c_int = 0;
        let code = unsafe {
            bridge::nb_dcmi_card_list(pointer, &mut count, cards.as_mut_ptr(), CAPACITY as c_int)
        };
        if code != 0 {
            let (status, reason) = status_for_return("ascend", code);
            return (None, code, status.to_string(), reason);
        }
        let n = count as i64;
        if n < 0 || n > CAPACITY as i64 {
            return (
                None,
                0,
                "invalid_count".to_string(),
                format!("card count {n} exceeds capacity {CAPACITY}"),
            );
        }
        let result = cards[..n as usize]
            .iter()
            .map(|&value| value as i64)
            .collect();
        (Some(result), 0, name, String::new())
    }

    pub fn dcmi_device_id_in_card(&mut self, card: i64) -> (i64, i64, i64, i32, String, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_id_in_card"]);
        if pointer.is_null() {
            return (
                0,
                0,
                0,
                -1,
                "missing_symbol".to_string(),
                "dcmi_get_device_id_in_card symbol unavailable".to_string(),
            );
        }
        let mut device_max: c_int = 0;
        let mut mcu_id: c_int = 0;
        let mut cpu_id: c_int = 0;
        let code = unsafe {
            bridge::nb_dcmi_device_id_in_card(
                pointer,
                card as c_int,
                &mut device_max,
                &mut mcu_id,
                &mut cpu_id,
            )
        };
        if code != 0 {
            let (status, reason) = status_for_return("ascend", code);
            return (0, 0, 0, code, status.to_string(), reason);
        }
        (
            device_max as i64,
            mcu_id as i64,
            cpu_id as i64,
            0,
            name,
            String::new(),
        )
    }

    pub fn dcmi_pci_info(&mut self, card: i64, chip: i64) -> (DcmiPciInfoResult, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_pcie_info_v2"]);
        if pointer.is_null() {
            return (DcmiPciInfoResult::default(), MISSING_SYMBOL_CODE, name);
        }
        let mut info: DcmiPcieInfoAll = zeroed();
        let code = unsafe {
            bridge::nb_dcmi_pcie_info_v2(pointer, card as c_int, chip as c_int, &mut info)
        };
        if code != 0 {
            return (DcmiPciInfoResult::default(), code, name);
        }
        (
            DcmiPciInfoResult {
                domain: info.domain as u32,
                bus: info.bus,
                device: info.device,
                function: info.function,
            },
            0,
            name,
        )
    }

    pub fn dcmi_hbm_info(&mut self, card: i64, chip: i64) -> (DcmiHbmInfoResult, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_hbm_info"]);
        if pointer.is_null() {
            return (DcmiHbmInfoResult::default(), MISSING_SYMBOL_CODE, name);
        }
        let mut info: DcmiHbmInfo = zeroed();
        let code =
            unsafe { bridge::nb_dcmi_hbm_info(pointer, card as c_int, chip as c_int, &mut info) };
        if code != 0 {
            return (DcmiHbmInfoResult::default(), code, name);
        }
        (
            DcmiHbmInfoResult {
                size_mb: info.size,
                usage_mb: info.usage,
            },
            0,
            name,
        )
    }

    pub fn dcmi_utilization(&mut self, card: i64, chip: i64, kind: i32) -> (i32, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_utilization_rate"]);
        if pointer.is_null() {
            return (0, MISSING_SYMBOL_CODE, name);
        }
        let mut rate: c_int = 0;
        let code = unsafe {
            bridge::nb_dcmi_utilization_rate(
                pointer,
                card as c_int,
                chip as c_int,
                kind as c_int,
                &mut rate,
            )
        };
        (rate as i32, code, name)
    }

    pub fn dcmi_resource_info(
        &mut self,
        card: i64,
        chip: i64,
    ) -> (Vec<DcmiProcess>, bool, String, String, i64) {
        let (_name, pointer) = self.resolve_preferred(&["dcmi_get_device_resource_info"]);
        if pointer.is_null() {
            return (
                Vec::new(),
                false,
                "missing_symbol".to_string(),
                "dcmi_get_device_resource_info symbol unavailable".to_string(),
                DCMI_PROCESS_CAPACITY,
            );
        }
        let item: DcmiProcMemInfo = zeroed();
        let mut buffer = vec![item; DCMI_PROCESS_CAPACITY as usize];
        let mut count: c_int = DCMI_PROCESS_CAPACITY as c_int;
        let code = unsafe {
            bridge::nb_dcmi_resource_info(
                pointer,
                card as c_int,
                chip as c_int,
                buffer.as_mut_ptr(),
                &mut count,
            )
        };
        if code != 0 {
            let (status, reason) = status_for_return("ascend", code);
            return (
                Vec::new(),
                false,
                status.to_string(),
                reason,
                DCMI_PROCESS_CAPACITY,
            );
        }
        let n = count as i64;
        if !(0..=DCMI_PROCESS_CAPACITY).contains(&n) {
            return (
                Vec::new(),
                false,
                "capacity_exceeded".to_string(),
                format!(
                    "returned process count {n} exceeds buffer capacity {DCMI_PROCESS_CAPACITY}"
                ),
                DCMI_PROCESS_CAPACITY,
            );
        }
        let mut processes = Vec::new();
        let mut valid = true;
        for item in buffer.iter().take(n as usize) {
            let pid = item.proc_id as i64;
            if pid <= 0 {
                valid = false;
                continue;
            }
            processes.push(DcmiProcess { pid });
        }
        if !valid {
            return (
                processes,
                false,
                "invalid_pid".to_string(),
                "resource_info contained an invalid PID".to_string(),
                DCMI_PROCESS_CAPACITY,
            );
        }
        (
            processes,
            true,
            String::new(),
            String::new(),
            DCMI_PROCESS_CAPACITY,
        )
    }

    pub fn dcmi_logic_id(&mut self, card: i64, chip: i64) -> (i64, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_logic_id"]);
        if pointer.is_null() {
            return (0, MISSING_SYMBOL_CODE, name);
        }
        let mut logic: c_int = 0;
        let code =
            unsafe { bridge::nb_dcmi_logic_id(pointer, &mut logic, card as c_int, chip as c_int) };
        (logic as i64, code, name)
    }

    pub fn dcmi_phyid_from_logicid(&mut self, logic: u32) -> (u32, i32, String) {
        let (name, pointer) = self.resolve_preferred(&["dcmi_get_device_phyid_from_logicid"]);
        if pointer.is_null() {
            return (0, MISSING_SYMBOL_CODE, name);
        }
        let mut phy: c_uint = 0;
        let code =
            unsafe { bridge::nb_dcmi_phyid_from_logicid(pointer, logic as c_uint, &mut phy) };
        (phy as u32, code, name)
    }
}

impl Drop for DynamicLibrary {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Default)]
pub struct NvmlPciInfoResult {
    pub bus_id_legacy: String,
    pub bus_id: String,
}

#[derive(Default)]
pub struct NvmlMemoryInfo {
    pub total: u64,
    pub free: u64,
    pub used: u64,
    pub source: String,
}

pub struct NvmlProcessInfo {
    pub pid: i64,
    pub used_bytes: u64,
    pub used_na: bool,
}

#[derive(Default)]
pub struct DcmiPciInfoResult {
    pub domain: u32,
    pub bus: u32,
    pub device: u32,
    pub function: u32,
}

#[derive(Default)]
pub struct DcmiHbmInfoResult {
    pub size_mb: u64,
    pub usage_mb: u64,
}

pub struct DcmiProcess {
    pub pid: i64,
}

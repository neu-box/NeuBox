use libc::{c_char, c_int, c_uint, c_ulong, c_void};
use std::ffi::CStr;
use std::mem;

/* Official NVML ABI layouts (only fields read by this collector). */
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlProcessV1 {
    pub pid: c_uint,
    pub used_gpu_memory: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlProcess {
    pub pid: c_uint,
    pub used_gpu_memory: u64,
    pub gpu_instance_id: c_uint,
    pub compute_instance_id: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlMemory {
    pub total: u64,
    pub free: u64,
    pub used: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlMemoryV2 {
    pub version: c_uint,
    pub total: u64,
    pub reserved: u64,
    pub free: u64,
    pub used: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlPciInfo {
    pub bus_id_legacy: [c_char; 16],
    pub domain: c_uint,
    pub bus: c_uint,
    pub device: c_uint,
    pub pci_device_id: c_uint,
    pub pci_subsystem_id: c_uint,
    pub bus_id: [c_char; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NvmlUtilization {
    pub gpu: c_uint,
    pub memory: c_uint,
}

/* Official DCMI ABI layouts. */
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DcmiPcieInfoAll {
    pub vendor_id: c_uint,
    pub sub_vendor_id: c_uint,
    pub device_id: c_uint,
    pub sub_device_id: c_uint,
    pub domain: c_int,
    pub bus: c_uint,
    pub device: c_uint,
    pub function: c_uint,
    pub reserve: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DcmiHbmInfo {
    pub size: u64,
    pub freq: u32,
    pub reserved_padding: u32,
    pub usage: u64,
    pub temp: i32,
    pub bandwidth: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DcmiProcMemInfo {
    pub proc_id: c_int,
    pub reserved_padding: c_int,
    pub proc_mem_usage: c_ulong,
}

pub type NvmlInitFn = unsafe extern "C" fn() -> c_int;
pub type NvmlShutdownFn = unsafe extern "C" fn() -> c_int;
pub type NvmlErrorStringFn = unsafe extern "C" fn(c_int) -> *const c_char;
pub type NvmlCountFn = unsafe extern "C" fn(*mut c_uint) -> c_int;
pub type NvmlHandleByIndexFn = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
pub type NvmlHandleByPciFn = unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int;
pub type NvmlPciInfoFn = unsafe extern "C" fn(*mut c_void, *mut NvmlPciInfo) -> c_int;
pub type NvmlMinorFn = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;
pub type NvmlMemoryV1Fn = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_int;
pub type NvmlMemoryV2Fn = unsafe extern "C" fn(*mut c_void, *mut NvmlMemoryV2) -> c_int;
pub type NvmlUtilizationFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int;
pub type NvmlUuidFn = unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int;
pub type NvmlComputeProcessesV1Fn =
    unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcessV1) -> c_int;
pub type NvmlComputeProcessesFn =
    unsafe extern "C" fn(*mut c_void, *mut c_uint, *mut NvmlProcess) -> c_int;

pub type DcmiInitFn = unsafe extern "C" fn() -> c_int;
pub type DcmiCardListFn = unsafe extern "C" fn(*mut c_int, *mut c_int, c_int) -> c_int;
pub type DcmiDeviceIdInCardFn =
    unsafe extern "C" fn(c_int, *mut c_int, *mut c_int, *mut c_int) -> c_int;
pub type DcmiPcieInfoV2Fn = unsafe extern "C" fn(c_int, c_int, *mut DcmiPcieInfoAll) -> c_int;
pub type DcmiHbmInfoFn = unsafe extern "C" fn(c_int, c_int, *mut DcmiHbmInfo) -> c_int;
pub type DcmiUtilizationRateFn = unsafe extern "C" fn(c_int, c_int, c_int, *mut c_int) -> c_int;
pub type DcmiResourceInfoFn =
    unsafe extern "C" fn(c_int, c_int, *mut DcmiProcMemInfo, *mut c_int) -> c_int;
pub type DcmiLogicIdFn = unsafe extern "C" fn(*mut c_int, c_int, c_int) -> c_int;
pub type DcmiPhyIdFromLogicFn = unsafe extern "C" fn(c_uint, *mut c_uint) -> c_int;

fn fn_ptr<T>(pointer: *mut c_void) -> T {
    unsafe { mem::transmute_copy(&pointer) }
}

/* dlopen + immediate dlerror capture on the same OS thread (dlerror is TLS). */
pub unsafe fn nb_dlopen_capture(
    path: *const c_char,
    flags: c_int,
    error_buf: *mut c_char,
    error_len: usize,
) -> *mut c_void {
    if !error_buf.is_null() && error_len > 0 {
        unsafe {
            *error_buf = 0;
        }
    }
    unsafe {
        libc::dlerror();
    }
    let handle = unsafe { libc::dlopen(path, flags) };
    if handle.is_null() {
        let message_ptr = unsafe { libc::dlerror() };
        let message: &[u8] = if message_ptr.is_null() {
            b"dlopen failed"
        } else {
            let bytes = unsafe { CStr::from_ptr(message_ptr).to_bytes() };
            if bytes.is_empty() {
                b"dlopen failed"
            } else {
                bytes
            }
        };
        if !error_buf.is_null() && error_len > 0 {
            let mut limit = error_len - 1;
            if limit > 511 {
                limit = 511;
            }
            let out = message.len().min(limit);
            unsafe {
                for (index, &raw) in message.iter().take(out).enumerate() {
                    let ch = if raw < 0x20 || raw == 0x7f { b' ' } else { raw };
                    *error_buf.add(index) = ch as c_char;
                }
                *error_buf.add(out) = 0;
            }
        }
    }
    handle
}

pub unsafe fn nb_nvml_init(pointer: *mut c_void) -> c_int {
    let func: NvmlInitFn = fn_ptr(pointer);
    unsafe { func() }
}

pub unsafe fn nb_nvml_shutdown(pointer: *mut c_void) -> c_int {
    let func: NvmlShutdownFn = fn_ptr(pointer);
    unsafe { func() }
}

pub unsafe fn nb_nvml_error_string(pointer: *mut c_void, code: c_int) -> *const c_char {
    let func: NvmlErrorStringFn = fn_ptr(pointer);
    unsafe { func(code) }
}

pub unsafe fn nb_nvml_count(pointer: *mut c_void, count: *mut c_uint) -> c_int {
    let func: NvmlCountFn = fn_ptr(pointer);
    unsafe { func(count) }
}

pub unsafe fn nb_nvml_handle_by_index(
    pointer: *mut c_void,
    index: c_uint,
    device: *mut *mut c_void,
) -> c_int {
    let func: NvmlHandleByIndexFn = fn_ptr(pointer);
    unsafe { func(index, device) }
}

pub unsafe fn nb_nvml_handle_by_pci(
    pointer: *mut c_void,
    bdf: *const c_char,
    device: *mut *mut c_void,
) -> c_int {
    let func: NvmlHandleByPciFn = fn_ptr(pointer);
    unsafe { func(bdf, device) }
}

pub unsafe fn nb_nvml_pci_info(
    pointer: *mut c_void,
    device: *mut c_void,
    info: *mut NvmlPciInfo,
) -> c_int {
    let func: NvmlPciInfoFn = fn_ptr(pointer);
    unsafe { func(device, info) }
}

pub unsafe fn nb_nvml_minor(
    pointer: *mut c_void,
    device: *mut c_void,
    minor: *mut c_uint,
) -> c_int {
    let func: NvmlMinorFn = fn_ptr(pointer);
    unsafe { func(device, minor) }
}

pub unsafe fn nb_nvml_memory_v1(
    pointer: *mut c_void,
    device: *mut c_void,
    memory: *mut NvmlMemory,
) -> c_int {
    let func: NvmlMemoryV1Fn = fn_ptr(pointer);
    unsafe { func(device, memory) }
}

pub unsafe fn nb_nvml_memory_v2(
    pointer: *mut c_void,
    device: *mut c_void,
    memory: *mut NvmlMemoryV2,
) -> c_int {
    let func: NvmlMemoryV2Fn = fn_ptr(pointer);
    unsafe { func(device, memory) }
}

pub unsafe fn nb_nvml_utilization(
    pointer: *mut c_void,
    device: *mut c_void,
    utilization: *mut NvmlUtilization,
) -> c_int {
    let func: NvmlUtilizationFn = fn_ptr(pointer);
    unsafe { func(device, utilization) }
}

pub unsafe fn nb_nvml_uuid(
    pointer: *mut c_void,
    device: *mut c_void,
    buffer: *mut c_char,
    length: c_uint,
) -> c_int {
    let func: NvmlUuidFn = fn_ptr(pointer);
    unsafe { func(device, buffer, length) }
}

pub unsafe fn nb_nvml_compute_processes_v1(
    pointer: *mut c_void,
    device: *mut c_void,
    count: *mut c_uint,
    infos: *mut NvmlProcessV1,
) -> c_int {
    let func: NvmlComputeProcessesV1Fn = fn_ptr(pointer);
    unsafe { func(device, count, infos) }
}

pub unsafe fn nb_nvml_compute_processes_v2(
    pointer: *mut c_void,
    device: *mut c_void,
    count: *mut c_uint,
    infos: *mut NvmlProcess,
) -> c_int {
    let func: NvmlComputeProcessesFn = fn_ptr(pointer);
    unsafe { func(device, count, infos) }
}

pub unsafe fn nb_dcmi_init(pointer: *mut c_void) -> c_int {
    let func: DcmiInitFn = fn_ptr(pointer);
    unsafe { func() }
}

pub unsafe fn nb_dcmi_card_list(
    pointer: *mut c_void,
    card_num: *mut c_int,
    cards: *mut c_int,
    capacity: c_int,
) -> c_int {
    let func: DcmiCardListFn = fn_ptr(pointer);
    unsafe { func(card_num, cards, capacity) }
}

pub unsafe fn nb_dcmi_device_id_in_card(
    pointer: *mut c_void,
    card: c_int,
    device_id_max: *mut c_int,
    mcu_id: *mut c_int,
    cpu_id: *mut c_int,
) -> c_int {
    let func: DcmiDeviceIdInCardFn = fn_ptr(pointer);
    unsafe { func(card, device_id_max, mcu_id, cpu_id) }
}

pub unsafe fn nb_dcmi_pcie_info_v2(
    pointer: *mut c_void,
    card: c_int,
    device: c_int,
    info: *mut DcmiPcieInfoAll,
) -> c_int {
    let func: DcmiPcieInfoV2Fn = fn_ptr(pointer);
    unsafe { func(card, device, info) }
}

pub unsafe fn nb_dcmi_hbm_info(
    pointer: *mut c_void,
    card: c_int,
    device: c_int,
    info: *mut DcmiHbmInfo,
) -> c_int {
    let func: DcmiHbmInfoFn = fn_ptr(pointer);
    unsafe { func(card, device, info) }
}

pub unsafe fn nb_dcmi_utilization_rate(
    pointer: *mut c_void,
    card: c_int,
    device: c_int,
    kind: c_int,
    rate: *mut c_int,
) -> c_int {
    let func: DcmiUtilizationRateFn = fn_ptr(pointer);
    unsafe { func(card, device, kind, rate) }
}

pub unsafe fn nb_dcmi_resource_info(
    pointer: *mut c_void,
    card: c_int,
    chip: c_int,
    infos: *mut DcmiProcMemInfo,
    count: *mut c_int,
) -> c_int {
    let func: DcmiResourceInfoFn = fn_ptr(pointer);
    unsafe { func(card, chip, infos, count) }
}

pub unsafe fn nb_dcmi_logic_id(
    pointer: *mut c_void,
    logic_id: *mut c_int,
    card: c_int,
    device: c_int,
) -> c_int {
    let func: DcmiLogicIdFn = fn_ptr(pointer);
    unsafe { func(logic_id, card, device) }
}

pub unsafe fn nb_dcmi_phyid_from_logicid(
    pointer: *mut c_void,
    logic_id: c_uint,
    phy_id: *mut c_uint,
) -> c_int {
    let func: DcmiPhyIdFromLogicFn = fn_ptr(pointer);
    unsafe { func(logic_id, phy_id) }
}

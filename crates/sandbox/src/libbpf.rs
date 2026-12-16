use std::ffi::{CString, c_int, c_void};
use std::mem::size_of;
use std::path::Path;
use std::ptr;

use crate::constants::K_CGROUP_ROOT;
use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::ffi::{
    BpfMap, BpfMapInfo, BpfObject, BpfProgInfo, bpf_map__name, bpf_map__pin,
    bpf_map__set_initial_value, bpf_map__value_size, bpf_obj_get, bpf_obj_get_info_by_fd,
    bpf_object__close, bpf_object__find_map_by_name, bpf_object__find_program_by_name,
    bpf_object__load, bpf_object__next_map, bpf_object__open_file, bpf_program__fd,
    bpf_program__pin, libbpf_get_error,
};
use crate::fsutil::cstring_path;
use crate::sys;

pub struct Fd {
    descriptor: c_int,
}

impl Fd {
    pub fn new(descriptor: c_int) -> Self {
        Self { descriptor }
    }

    pub fn get(&self) -> c_int {
        self.descriptor
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        let _ = unsafe { sys::close(self.descriptor) };
    }
}

pub struct BpfObjectGuard {
    pointer: *mut BpfObject,
}

impl BpfObjectGuard {
    pub fn get(&self) -> *mut BpfObject {
        self.pointer
    }
}

impl Drop for BpfObjectGuard {
    fn drop(&mut self) {
        unsafe { bpf_object__close(self.pointer) };
    }
}

pub fn check_libbpf(result: c_int, operation: &str) -> Result<(), SandboxError> {
    if result != 0 {
        let code = if result < 0 { -result } else { result };
        return Err(SandboxError::system(code, operation.to_string()));
    }
    Ok(())
}

pub fn open_object(object_path: &Path) -> Result<BpfObjectGuard, SandboxError> {
    if !object_path.is_file() {
        return Err(SandboxError::runtime(format!(
            "缺少 BPF object: {}",
            object_path.display()
        )));
    }
    let path = cstring_path(object_path)?;
    let raw = unsafe { bpf_object__open_file(path.as_ptr(), ptr::null()) };
    let error = unsafe { libbpf_get_error(raw.cast::<c_void>()) };
    if error != 0 {
        let result = error as c_int;
        let code = if result < 0 { -result } else { result };
        return Err(SandboxError::system(code, "打开 BPF object".to_string()));
    }
    if raw.is_null() {
        return Err(SandboxError::runtime("打开 BPF object"));
    }
    Ok(BpfObjectGuard { pointer: raw })
}

pub fn open_pin(pin: &str) -> Result<Fd, SandboxError> {
    let path = CString::new(pin.as_bytes()).map_err(|_| SandboxError::runtime("路径包含空字节"))?;
    let descriptor = unsafe { bpf_obj_get(path.as_ptr()) };
    if descriptor < 0 {
        let errno = errno_now();
        return Err(system_from_errno(
            errno,
            format!("打开 pinned BPF 对象 {pin}"),
        ));
    }
    Ok(Fd::new(descriptor))
}

pub fn open_root_cgroup() -> Result<Fd, SandboxError> {
    let path = CString::new(K_CGROUP_ROOT.as_bytes())
        .map_err(|_| SandboxError::runtime("路径包含空字节"))?;
    let descriptor = unsafe { sys::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if descriptor < 0 {
        let errno = errno_now();
        return Err(system_from_errno(errno, "打开 root cgroup"));
    }
    Ok(Fd::new(descriptor))
}

pub fn program_info(descriptor: c_int) -> Result<BpfProgInfo, SandboxError> {
    let mut info = BpfProgInfo::default();
    let mut size = size_of::<BpfProgInfo>() as u32;
    if unsafe {
        bpf_obj_get_info_by_fd(
            descriptor,
            (&mut info as *mut BpfProgInfo).cast::<c_void>(),
            &mut size,
        )
    } != 0
    {
        let errno = errno_now();
        return Err(system_from_errno(errno, "读取 BPF program 信息"));
    }
    Ok(info)
}

pub fn program_id(descriptor: c_int) -> Result<u32, SandboxError> {
    Ok(program_info(descriptor)?.id)
}

pub fn map_info(descriptor: c_int) -> Result<BpfMapInfo, SandboxError> {
    let mut info = BpfMapInfo::default();
    let mut size = size_of::<BpfMapInfo>() as u32;
    if unsafe {
        bpf_obj_get_info_by_fd(
            descriptor,
            (&mut info as *mut BpfMapInfo).cast::<c_void>(),
            &mut size,
        )
    } != 0
    {
        let errno = errno_now();
        return Err(system_from_errno(errno, "读取 BPF map 信息"));
    }
    Ok(info)
}

pub fn pin_exists(pin: &str) -> bool {
    Path::new(pin).exists()
}

pub fn map_name(map: *mut BpfMap) -> String {
    let pointer = unsafe { bpf_map__name(map) };
    if pointer.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

pub fn next_map(object: *const BpfObject, map: *const BpfMap) -> *mut BpfMap {
    unsafe { bpf_object__next_map(object, map) }
}

pub fn map_value_size(map: *const BpfMap) -> u32 {
    unsafe { bpf_map__value_size(map) }
}

pub fn set_initial_value(map: *mut BpfMap, values: &[u8]) -> Result<(), SandboxError> {
    check_libbpf(
        unsafe { bpf_map__set_initial_value(map, values.as_ptr().cast::<c_void>(), values.len()) },
        "设置 BPF 运行期配置",
    )
}

pub fn find_program_by_name(object: *const BpfObject, name: &str) -> *mut crate::ffi::BpfProgram {
    let value = CString::new(name.as_bytes()).expect("static BPF name");
    unsafe { bpf_object__find_program_by_name(object, value.as_ptr()) }
}

pub fn find_map_by_name(object: *const BpfObject, name: &str) -> *mut BpfMap {
    let value = CString::new(name.as_bytes()).expect("static BPF map name");
    unsafe { bpf_object__find_map_by_name(object, value.as_ptr()) }
}

pub fn load_object(object: *mut BpfObject) -> Result<(), SandboxError> {
    load_object_with_operation(object, "加载 BPF object")
}

pub fn load_object_with_operation(
    object: *mut BpfObject,
    operation: &str,
) -> Result<(), SandboxError> {
    check_libbpf(unsafe { bpf_object__load(object) }, operation)
}

pub fn program_fd(program: *const crate::ffi::BpfProgram) -> c_int {
    unsafe { bpf_program__fd(program) }
}

pub fn pin_map(map: *mut BpfMap, name: &str, path: &str) -> Result<(), SandboxError> {
    let path_c =
        CString::new(path.as_bytes()).map_err(|_| SandboxError::runtime("路径包含空字节"))?;
    check_libbpf(
        unsafe { bpf_map__pin(map, path_c.as_ptr()) },
        &format!("pin BPF map {name}"),
    )
}

pub fn pin_program(program: *mut crate::ffi::BpfProgram, path: &str) -> Result<(), SandboxError> {
    let path_c =
        CString::new(path.as_bytes()).map_err(|_| SandboxError::runtime("路径包含空字节"))?;
    check_libbpf(
        unsafe { bpf_program__pin(program, path_c.as_ptr()) },
        "pin BPF program",
    )
}

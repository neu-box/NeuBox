use std::ffi::c_void;
use std::mem::size_of;

use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::ffi::{
    BPF_F_RDONLY_PROG, BPF_MAP_TYPE_ARRAY, BpfMapInfo, BpfProgInfo, bpf_map_get_fd_by_id,
    bpf_map_lookup_elem, bpf_obj_get_info_by_fd,
};
use crate::policy::BpfConfig;

pub trait BpfInspection {
    fn map_ids(&self, program_fd: i32) -> Result<Vec<u32>, SandboxError>;
    fn open_map(&self, id: u32) -> Result<i32, SandboxError>;
    fn close_map(&self, map_fd: i32);
    fn map_info(&self, map_fd: i32) -> Result<BpfMapInfo, SandboxError>;
    fn read_value(&self, map_fd: i32, key: &[u8], value: &mut [u8]) -> Result<(), SandboxError>;
}

struct MapFd<'a> {
    inspection: &'a dyn BpfInspection,
    descriptor: i32,
}

impl<'a> MapFd<'a> {
    fn new(inspection: &'a dyn BpfInspection, descriptor: i32) -> Self {
        Self {
            inspection,
            descriptor,
        }
    }

    fn get(&self) -> i32 {
        self.descriptor
    }
}

impl Drop for MapFd<'_> {
    fn drop(&mut self) {
        self.inspection.close_map(self.descriptor);
    }
}

pub fn checked_map_id_count(allocated: usize, reported: usize) -> Result<usize, SandboxError> {
    if reported > allocated {
        return Err(SandboxError::runtime(format!(
            "BPF program 关联 map 清单在读取期间增长: {reported} > {allocated}"
        )));
    }
    Ok(reported)
}

pub fn is_rodata_map_name(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    let actual = name
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(name.len());
    if actual < 7 {
        return false;
    }
    &name[actual - 7..actual] == b".rodata"
}

pub fn read_associated_rodata_config_in(
    inspection: &dyn BpfInspection,
    program_fd: i32,
) -> Result<BpfConfig, SandboxError> {
    let ids = match inspection.map_ids(program_fd) {
        Ok(ids) => ids,
        Err(error) => {
            return Err(SandboxError::reload_required(format!(
                "无法读取 pinned BPF program 的关联 map 清单: {error}"
            )));
        }
    };
    if ids.is_empty() {
        return Err(SandboxError::reload_required(
            "pinned BPF program 没有关联任何 map",
        ));
    }

    struct Candidate<'a> {
        #[allow(dead_code)]
        id: u32,
        info: BpfMapInfo,
        #[allow(dead_code)]
        fd: MapFd<'a>,
    }

    let mut candidates = Vec::new();
    for id in ids {
        let descriptor = match inspection.open_map(id) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                return Err(SandboxError::reload_required(format!(
                    "无法打开 pinned BPF program 关联的 map ID {id}: {error}"
                )));
            }
        };
        let owned = MapFd::new(inspection, descriptor);
        let info = match inspection.map_info(owned.get()) {
            Ok(info) => info,
            Err(error) => {
                return Err(SandboxError::reload_required(format!(
                    "无法读取关联 map ID {id} 的元数据: {error}"
                )));
            }
        };
        if info.id != id {
            return Err(SandboxError::reload_required(format!(
                "关联 map ID {id} 的元数据报告了不同的 ID: {}",
                info.id
            )));
        }
        if is_rodata_map_name(&info.name) {
            candidates.push(Candidate {
                id,
                info,
                fd: owned,
            });
        }
    }
    if candidates.is_empty() {
        return Err(SandboxError::reload_required(
            "pinned BPF program 关联的 map 中没有 .rodata",
        ));
    }
    if candidates.len() > 1 {
        return Err(SandboxError::reload_required(
            "pinned BPF program 关联了多个 .rodata map，无法确定配置来源",
        ));
    }

    let candidate = &candidates[0];
    let info = &candidate.info;
    if info.ty != BPF_MAP_TYPE_ARRAY {
        return Err(SandboxError::reload_required(
            "BPF .rodata map 类型不是 ARRAY",
        ));
    }
    if info.key_size != size_of::<u32>() as u32 {
        return Err(SandboxError::reload_required(format!(
            "BPF .rodata key 尺寸异常: {} != {}",
            info.key_size,
            size_of::<u32>()
        )));
    }
    if info.max_entries != 1 {
        return Err(SandboxError::reload_required(format!(
            "BPF .rodata max_entries 异常: {} != 1",
            info.max_entries
        )));
    }
    if info.value_size != size_of::<BpfConfig>() as u32 {
        return Err(SandboxError::reload_required(format!(
            "BPF .rodata 布局与当前 native CLI 不一致: {} != {}",
            info.value_size,
            size_of::<BpfConfig>()
        )));
    }
    if info.map_flags & BPF_F_RDONLY_PROG == 0 {
        return Err(SandboxError::reload_required(
            "BPF .rodata map 缺少只读属性",
        ));
    }

    let key = 0_u32.to_ne_bytes();
    let mut values = BpfConfig::default();
    let value_bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&mut values as *mut BpfConfig).cast::<u8>(),
            size_of::<BpfConfig>(),
        )
    };
    if let Err(error) = inspection.read_value(candidate.fd.get(), &key, value_bytes) {
        return Err(SandboxError::reload_required(format!(
            "读取 pinned BPF .rodata 配置失败: {error}"
        )));
    }
    Ok(values)
}

struct KernelInspection;

impl BpfInspection for KernelInspection {
    fn map_ids(&self, program_fd: i32) -> Result<Vec<u32>, SandboxError> {
        let mut first = BpfProgInfo::default();
        let mut size = size_of::<BpfProgInfo>() as u32;
        if unsafe {
            bpf_obj_get_info_by_fd(
                program_fd,
                (&mut first as *mut BpfProgInfo).cast::<c_void>(),
                &mut size,
            )
        } != 0
        {
            let errno = errno_now();
            return Err(system_from_errno(errno, "读取 BPF program 信息"));
        }
        if first.nr_map_ids == 0 {
            return Ok(Vec::new());
        }
        let mut ids = vec![0_u32; first.nr_map_ids as usize];
        let mut request = BpfProgInfo {
            nr_map_ids: ids.len() as u32,
            map_ids: ids.as_mut_ptr() as u64,
            ..BpfProgInfo::default()
        };
        let mut request_size = size_of::<BpfProgInfo>() as u32;
        if unsafe {
            bpf_obj_get_info_by_fd(
                program_fd,
                (&mut request as *mut BpfProgInfo).cast::<c_void>(),
                &mut request_size,
            )
        } != 0
        {
            let errno = errno_now();
            return Err(system_from_errno(errno, "读取 BPF program 关联的 map ID"));
        }
        let kept = checked_map_id_count(ids.len(), request.nr_map_ids as usize)?;
        ids.truncate(kept);
        Ok(ids)
    }

    fn open_map(&self, id: u32) -> Result<i32, SandboxError> {
        let descriptor = unsafe { bpf_map_get_fd_by_id(id) };
        if descriptor < 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, format!("打开 BPF map ID {id}")));
        }
        Ok(descriptor)
    }

    fn close_map(&self, map_fd: i32) {
        let _ = unsafe { crate::sys::close(map_fd) };
    }

    fn map_info(&self, map_fd: i32) -> Result<BpfMapInfo, SandboxError> {
        let mut info = BpfMapInfo::default();
        let mut size = size_of::<BpfMapInfo>() as u32;
        if unsafe {
            bpf_obj_get_info_by_fd(
                map_fd,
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

    fn read_value(&self, map_fd: i32, key: &[u8], value: &mut [u8]) -> Result<(), SandboxError> {
        if unsafe {
            bpf_map_lookup_elem(
                map_fd,
                key.as_ptr().cast::<c_void>(),
                value.as_mut_ptr().cast::<c_void>(),
            )
        } != 0
        {
            let errno = errno_now();
            return Err(system_from_errno(errno, "读取 BPF map 内容"));
        }
        Ok(())
    }
}

static KERNEL_INSPECTION: KernelInspection = KernelInspection;

pub fn kernel_inspection() -> &'static dyn BpfInspection {
    &KERNEL_INSPECTION
}

pub fn read_associated_rodata_config(program_fd: i32) -> Result<BpfConfig, SandboxError> {
    read_associated_rodata_config_in(kernel_inspection(), program_fd)
}

pub fn program_map_ids(program_fd: i32) -> Result<Vec<u32>, SandboxError> {
    kernel_inspection().map_ids(program_fd)
}

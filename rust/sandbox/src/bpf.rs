use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::ptr;

use crate::cgroup::{cgroup_names, mount_namespace_of, user_namespace_of};
use crate::constants::{
    K_BPF_MAP_DIRECTORY, K_BPF_PROGRAM_PIN, K_CONTAINER_OWNER_PIN, K_PROTECTED_DEVICES_PIN,
    K_RESERVED_DEVICES_PIN, K_RESERVED_MAJORS_PIN,
};
use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::ffi::{
    BPF_CGROUP_DEVICE, BPF_F_ALLOW_MULTI, BPF_MAP_TYPE_HASH, BpfMap, bpf_obj_get_info_by_fd,
    bpf_prog_attach, bpf_prog_detach2, bpf_prog_query,
};
use crate::fsutil::remove_path_if_exists;
use crate::libbpf::{
    check_libbpf, find_map_by_name, find_program_by_name, load_object, load_object_with_operation,
    map_info, map_name, map_value_size, next_map, open_object, open_pin, open_root_cgroup,
    pin_exists, pin_map, pin_program, program_fd, program_id, program_info, set_initial_value,
};
use crate::maps::{populate_protected_devices, validate_pinned_protected_devices};
use crate::pinned::{program_map_ids, read_associated_rodata_config};
use crate::policy::{
    BpfConfig, BpfPolicy, CgroupMajorKey, DeviceId, config_from_policy, describe_config_mismatch,
};
use crate::sys;

struct MapPin {
    name: &'static str,
    path: &'static str,
    ty: u32,
    key_size: u32,
    value_size: u32,
}

const MAP_PINS: [MapPin; 4] = [
    MapPin {
        name: "reserved_devices",
        path: K_RESERVED_DEVICES_PIN,
        ty: BPF_MAP_TYPE_HASH,
        key_size: size_of::<DeviceId>() as u32,
        value_size: size_of::<u64>() as u32,
    },
    MapPin {
        name: "reserved_majors",
        path: K_RESERVED_MAJORS_PIN,
        ty: BPF_MAP_TYPE_HASH,
        key_size: size_of::<CgroupMajorKey>() as u32,
        value_size: size_of::<u8>() as u32,
    },
    MapPin {
        name: "container_owner",
        path: K_CONTAINER_OWNER_PIN,
        ty: BPF_MAP_TYPE_HASH,
        key_size: size_of::<u64>() as u32,
        value_size: size_of::<u64>() as u32,
    },
    MapPin {
        name: "protected_devices",
        path: K_PROTECTED_DEVICES_PIN,
        ty: BPF_MAP_TYPE_HASH,
        key_size: size_of::<DeviceId>() as u32,
        value_size: size_of::<u8>() as u32,
    },
];

fn current_pid() -> i32 {
    unsafe { sys::getpid() }
}

fn maps_ready() -> bool {
    MAP_PINS.iter().all(|map| pin_exists(map.path))
}

fn pins_ready() -> bool {
    pin_exists(K_BPF_PROGRAM_PIN) && maps_ready()
}

fn any_pin_exists() -> bool {
    if pin_exists(K_BPF_PROGRAM_PIN) {
        return true;
    }
    MAP_PINS.iter().any(|map| pin_exists(map.path))
}

fn remove_pins() -> Result<(), SandboxError> {
    remove_path_if_exists(Path::new(K_BPF_PROGRAM_PIN), "删除 pinned BPF 对象")?;
    for map in &MAP_PINS {
        remove_path_if_exists(Path::new(map.path), "删除 pinned BPF 对象")?;
    }
    remove_path_if_exists(Path::new(K_BPF_MAP_DIRECTORY), "删除 pinned BPF 目录")?;
    Ok(())
}

fn expected_program_tag(
    object_path: &Path,
) -> Result<[u8; crate::ffi::BPF_TAG_SIZE], SandboxError> {
    let object = open_object(object_path)?;
    let program = find_program_by_name(object.get(), "device_reserve");
    if program.is_null() {
        return Err(SandboxError::runtime("BPF object 中没有 device_reserve"));
    }
    load_object_with_operation(object.get(), "加载 BPF object 以读取 tag")?;
    let mut information = crate::ffi::BpfProgInfo::default();
    let mut size = size_of::<crate::ffi::BpfProgInfo>() as u32;
    let result = unsafe {
        bpf_obj_get_info_by_fd(
            program_fd(program),
            (&mut information as *mut crate::ffi::BpfProgInfo).cast::<c_void>(),
            &mut size,
        )
    };
    check_libbpf(result, "读取 BPF program 信息")?;
    let mut tag = [0_u8; crate::ffi::BPF_TAG_SIZE];
    tag.copy_from_slice(&information.tag);
    Ok(tag)
}

fn validate_pinned_program_identity(
    descriptor: i32,
    object_path: &Path,
) -> Result<(), SandboxError> {
    let information = program_info(descriptor)?;
    let pinned_tag = information.tag;
    let expected_tag = expected_program_tag(object_path)?;
    if pinned_tag != expected_tag {
        return Err(SandboxError::reload_required(
            "pinned BPF program 与 RPM 中的 object 不匹配",
        ));
    }
    Ok(())
}

fn validate_pinned_maps(program_descriptor: i32) -> Result<(), SandboxError> {
    let ids = program_map_ids(program_descriptor)?;
    if ids.is_empty() {
        return Err(SandboxError::reload_required(
            "无法从 pinned BPF program 读取关联的 map 清单",
        ));
    }
    let associated: HashSet<u32> = ids.into_iter().collect();
    for expected in &MAP_PINS {
        let map = open_pin(expected.path)?;
        let info = map_info(map.get())?;
        if !associated.contains(&info.id) {
            return Err(SandboxError::reload_required(format!(
                "pinned map {} 不属于 pinned BPF program",
                expected.name
            )));
        }
        if info.ty != expected.ty
            || info.key_size != expected.key_size
            || info.value_size != expected.value_size
        {
            return Err(SandboxError::reload_required(format!(
                "pinned map {} 形状不匹配",
                expected.name
            )));
        }
    }
    Ok(())
}

fn validate_pinned_policy(
    program_descriptor: i32,
    policy: &BpfPolicy,
    host_mnt_ns: u64,
    host_user_ns: u64,
) -> Result<(), SandboxError> {
    let actual = read_associated_rodata_config(program_descriptor)?;
    let mismatch = describe_config_mismatch(&actual, policy, host_mnt_ns, host_user_ns);
    if !mismatch.is_empty() {
        return Err(SandboxError::reload_required(format!(
            "pinned BPF 策略与当前配置不一致: {mismatch}"
        )));
    }
    Ok(())
}

fn attached_program_ids(cgroup: i32) -> Result<Vec<u32>, SandboxError> {
    let mut ids = vec![0_u32; 16];
    loop {
        let mut count = ids.len() as u32;
        let mut flags = 0_u32;
        let result = unsafe {
            bpf_prog_query(
                cgroup,
                BPF_CGROUP_DEVICE,
                0,
                &mut flags,
                ids.as_mut_ptr(),
                &mut count,
            )
        };
        if result == 0 {
            ids.resize(count as usize, 0);
            return Ok(ids);
        }
        let errno = errno_now();
        if errno == libc::ENOENT {
            return Ok(Vec::new());
        }
        if errno != libc::ENOSPC {
            return Err(system_from_errno(errno, "查询 cgroup device BPF 程序"));
        }
        ids.resize(count as usize, 0);
    }
}

fn is_attached(cgroup: i32, program: i32) -> Result<bool, SandboxError> {
    let ids = attached_program_ids(cgroup)?;
    let id = program_id(program)?;
    Ok(ids.contains(&id))
}

fn validate_device_reserve_attachments(
    cgroup: i32,
    expected_program_id: Option<u32>,
) -> Result<bool, SandboxError> {
    let mut ids = vec![0_u32; 16];
    let mut flags = 0_u32;
    let count = ids.len() as u32;
    let mut count = count;
    let result = unsafe {
        bpf_prog_query(
            cgroup,
            BPF_CGROUP_DEVICE,
            0,
            &mut flags,
            ids.as_mut_ptr(),
            &mut count,
        )
    };
    if result != 0 {
        let errno = errno_now();
        if errno == libc::ENOENT {
            return Ok(false);
        }
        return Err(system_from_errno(errno, "查询 cgroup device BPF 附着"));
    }
    ids.resize(count as usize, 0);
    if flags != BPF_F_ALLOW_MULTI {
        return Err(SandboxError::runtime("cgroup device BPF 附着模式不安全"));
    }
    match expected_program_id {
        None => Ok(!ids.is_empty()),
        Some(expected) => Ok(ids.contains(&expected)),
    }
}

fn configure_device_block_object(
    object: *mut crate::ffi::BpfObject,
    values: &BpfConfig,
) -> Result<(), SandboxError> {
    let mut rodata: *mut BpfMap = ptr::null_mut();
    let mut current: *mut BpfMap = ptr::null_mut();
    loop {
        current = next_map(object, current);
        if current.is_null() {
            break;
        }
        let name = map_name(current);
        if name.len() >= 7 && &name[name.len() - 7..] == ".rodata" {
            rodata = current;
            break;
        }
    }
    if rodata.is_null() {
        return Err(SandboxError::runtime("BPF object 中没有 .rodata"));
    }
    let size = map_value_size(rodata);
    if size != size_of::<BpfConfig>() as u32 {
        return Err(SandboxError::runtime(format!(
            "BPF .rodata 布局与 native CLI 不一致: {size} != {}",
            size_of::<BpfConfig>()
        )));
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (values as *const BpfConfig).cast::<u8>(),
            size_of::<BpfConfig>(),
        )
    };
    set_initial_value(rodata, bytes)
}

fn load_fresh_object(object_path: &Path, policy: &BpfPolicy) -> Result<(), SandboxError> {
    let object = open_object(object_path)?;
    let pid = current_pid();
    let host_mnt_ns = mount_namespace_of(pid)?;
    let host_user_ns = user_namespace_of(pid)?;
    if host_mnt_ns == 0 || host_user_ns == 0 {
        return Err(SandboxError::runtime(
            "无法读取宿主 mount/user namespace，拒绝加载 BPF",
        ));
    }
    let values = config_from_policy(policy, host_mnt_ns, host_user_ns)?;
    configure_device_block_object(object.get(), &values)?;

    let program = find_program_by_name(object.get(), "device_reserve");
    if program.is_null() {
        return Err(SandboxError::runtime("BPF object 中没有 device_reserve"));
    }
    for expected in &MAP_PINS {
        if find_map_by_name(object.get(), expected.name).is_null() {
            return Err(SandboxError::runtime(format!(
                "BPF object 中没有 map: {}",
                expected.name
            )));
        }
    }

    load_object(object.get())?;
    let mut attached = false;
    let rollout = (|| -> Result<(), SandboxError> {
        fs::create_dir_all(K_BPF_MAP_DIRECTORY)
            .map_err(|error| SandboxError::from_io("创建 BPF map 目录", error))?;
        for expected in &MAP_PINS {
            let map = find_map_by_name(object.get(), expected.name);
            if map.is_null() {
                return Err(SandboxError::runtime(format!(
                    "BPF object 中没有 map: {}",
                    expected.name
                )));
            }
            pin_map(map, expected.name, expected.path)?;
        }
        pin_program(program, K_BPF_PROGRAM_PIN)?;
        populate_protected_devices(&policy.protected_devices)?;
        let cgroup = open_root_cgroup()?;
        let result = unsafe {
            bpf_prog_attach(
                program_fd(program),
                cgroup.get(),
                BPF_CGROUP_DEVICE,
                BPF_F_ALLOW_MULTI,
            )
        };
        if result != 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, "挂载 cgroup device BPF program"));
        }
        attached = true;
        Ok(())
    })();
    if let Err(original) = rollout {
        let rollback = (|| -> Result<(), SandboxError> {
            if attached {
                let cgroup = open_root_cgroup()?;
                let result = unsafe {
                    bpf_prog_detach2(program_fd(program), cgroup.get(), BPF_CGROUP_DEVICE)
                };
                if result != 0 {
                    let errno = errno_now();
                    if errno != libc::ENOENT {
                        return Err(system_from_errno(errno, "回滚 cgroup device BPF program"));
                    }
                }
            }
            remove_pins()?;
            Ok(())
        })();
        if let Err(rollback_error) = rollback {
            return Err(SandboxError::runtime(format!(
                "BPF 加载失败且回滚失败: {rollback_error}"
            )));
        }
        return Err(original);
    }
    Ok(())
}

pub fn validate_bpf_status_ready(object_path: &Path) -> Result<(), SandboxError> {
    if !pins_ready() {
        return Err(SandboxError::runtime("BPF 程序尚未加载"));
    }
    let program = open_pin(K_BPF_PROGRAM_PIN)?;
    validate_pinned_program_identity(program.get(), object_path)?;
    validate_pinned_maps(program.get())?;
    let cgroup = open_root_cgroup()?;
    let expected = program_id(program.get())?;
    if !validate_device_reserve_attachments(cgroup.get(), Some(expected))? {
        return Err(SandboxError::runtime("BPF 程序尚未挂载"));
    }
    Ok(())
}

pub fn validate_bpf_list_ready(object_path: &Path) -> Result<(), SandboxError> {
    if !any_pin_exists() && cgroup_names()?.is_empty() {
        return Ok(());
    }
    validate_bpf_status_ready(object_path)
}

pub fn ensure_bpf_ready(object_path: &Path, policy: &BpfPolicy) -> Result<(), SandboxError> {
    if pins_ready() {
        let program = open_pin(K_BPF_PROGRAM_PIN)?;
        validate_pinned_program_identity(program.get(), object_path)?;
        validate_pinned_maps(program.get())?;
        let pid = current_pid();
        let host_mnt_ns = mount_namespace_of(pid)?;
        let host_user_ns = user_namespace_of(pid)?;
        if host_mnt_ns == 0 || host_user_ns == 0 {
            return Err(SandboxError::runtime(
                "无法读取宿主 mount/user namespace，拒绝复用 pinned BPF",
            ));
        }
        validate_pinned_policy(program.get(), policy, host_mnt_ns, host_user_ns)?;
        validate_pinned_protected_devices(policy)?;
        let cgroup = open_root_cgroup()?;
        if !is_attached(cgroup.get(), program.get())? {
            let result = unsafe {
                bpf_prog_attach(
                    program.get(),
                    cgroup.get(),
                    BPF_CGROUP_DEVICE,
                    BPF_F_ALLOW_MULTI,
                )
            };
            if result != 0 {
                let errno = errno_now();
                return Err(system_from_errno(
                    errno,
                    "重新挂载 cgroup device BPF program",
                ));
            }
        }
        return Ok(());
    }
    if any_pin_exists() {
        return Err(SandboxError::reload_required(
            "BPF pin 不完整或来自旧版本，需要先 cleanup",
        ));
    }
    if !cgroup_names()?.is_empty() {
        return Err(SandboxError::reload_required(
            "存在 sandbox cgroup，但 BPF maps 已丢失",
        ));
    }
    load_fresh_object(object_path, policy)
}

pub fn require_bpf_ready() -> Result<(), SandboxError> {
    if !pins_ready() {
        return Err(SandboxError::runtime("BPF 程序尚未加载"));
    }
    let program = open_pin(K_BPF_PROGRAM_PIN)?;
    let cgroup = open_root_cgroup()?;
    if !is_attached(cgroup.get(), program.get())? {
        return Err(SandboxError::runtime("BPF 程序尚未挂载"));
    }
    Ok(())
}

pub fn unload_bpf() -> Result<(), SandboxError> {
    let cgroup = open_root_cgroup()?;
    let mut attached = attached_program_ids(cgroup.get())?;
    if pin_exists(K_BPF_PROGRAM_PIN) {
        let program = open_pin(K_BPF_PROGRAM_PIN)?;
        let id = program_id(program.get())?;
        if attached.contains(&id) {
            let result =
                unsafe { bpf_prog_detach2(program.get(), cgroup.get(), BPF_CGROUP_DEVICE) };
            if result != 0 {
                let errno = errno_now();
                if errno != libc::ENOENT {
                    return Err(system_from_errno(errno, "分离 cgroup device BPF program"));
                }
            }
        }
        attached = attached_program_ids(cgroup.get())?;
    }
    if !attached.is_empty() {
        return Err(SandboxError::runtime(
            "仍有未能确认归属的 cgroup device BPF program，保留 pin 和隔离",
        ));
    }
    remove_pins()
}

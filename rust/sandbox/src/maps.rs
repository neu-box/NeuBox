use std::collections::HashSet;
use std::ffi::c_void;
use std::io::Write;

use crate::constants::{
    K_CONTAINER_OWNER_PIN, K_PROTECTED_DEVICES_PIN, K_RESERVED_DEVICES_PIN, K_RESERVED_MAJORS_PIN,
};
use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::ffi::{
    BPF_ANY, bpf_map_delete_elem, bpf_map_get_next_key, bpf_map_lookup_elem, bpf_map_update_elem,
};
use crate::libbpf::{open_pin, pin_exists};
use crate::policy::{BpfPolicy, CgroupMajorKey, DeviceId};
use crate::reservation::validate_reservation_conflicts;

pub fn read_entries<K: Copy + Default, V: Copy + Default>(
    descriptor: i32,
) -> Result<Vec<(K, V)>, SandboxError> {
    let mut entries = Vec::new();
    let mut current: Option<K> = None;
    loop {
        let mut next = K::default();
        let key_pointer = match &current {
            Some(key) => (key as *const K).cast::<c_void>(),
            None => std::ptr::null(),
        };
        let result = unsafe {
            bpf_map_get_next_key(
                descriptor,
                key_pointer,
                (&mut next as *mut K).cast::<c_void>(),
            )
        };
        if result != 0 {
            let errno = errno_now();
            if errno == libc::ENOENT {
                return Ok(entries);
            }
            return Err(system_from_errno(errno, "遍历 BPF map"));
        }

        let mut value = V::default();
        let lookup = unsafe {
            bpf_map_lookup_elem(
                descriptor,
                (&next as *const K).cast::<c_void>(),
                (&mut value as *mut V).cast::<c_void>(),
            )
        };
        if lookup == 0 {
            entries.push((next, value));
        } else {
            let errno = errno_now();
            if errno != libc::ENOENT {
                return Err(system_from_errno(errno, "读取 BPF map"));
            }
        }
        current = Some(next);
    }
}

pub fn populate_protected_devices(devices: &[DeviceId]) -> Result<(), SandboxError> {
    let protected_map = open_pin(K_PROTECTED_DEVICES_PIN)?;
    for device in devices {
        let present = 1_u8;
        let result = unsafe {
            bpf_map_update_elem(
                protected_map.get(),
                (device as *const DeviceId).cast::<c_void>(),
                (&present as *const u8).cast::<c_void>(),
                BPF_ANY,
            )
        };
        if result != 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, "写入 protected_devices"));
        }
    }
    Ok(())
}

pub fn validate_pinned_protected_devices(policy: &BpfPolicy) -> Result<(), SandboxError> {
    if !pin_exists(K_PROTECTED_DEVICES_PIN) {
        return Err(SandboxError::reload_required(
            "缺少 pinned protected_devices map",
        ));
    }
    let map = open_pin(K_PROTECTED_DEVICES_PIN)?;
    let entries = read_entries::<DeviceId, u8>(map.get())?;
    let mut actual = Vec::new();
    for (device, value) in entries {
        if value != 1 {
            return Err(SandboxError::reload_required(
                "pinned protected_devices 含非规范值；不会就地覆盖",
            ));
        }
        actual.push(device);
    }
    actual.sort_unstable();
    actual.dedup();
    if actual != policy.protected_devices {
        return Err(SandboxError::reload_required(
            "pinned protected_devices 内容与当前配置不一致；不会就地改写长期保护池",
        ));
    }
    Ok(())
}

pub fn reserve_devices(cgroup_id: u64, devices: &[DeviceId]) -> Result<(), SandboxError> {
    if devices.is_empty() {
        return Ok(());
    }

    let reserved = open_pin(K_RESERVED_DEVICES_PIN)?;
    let existing = read_entries::<DeviceId, u64>(reserved.get())?;
    validate_reservation_conflicts(cgroup_id, devices, &existing)?;

    let majors = open_pin(K_RESERVED_MAJORS_PIN)?;
    let mut seen_majors = HashSet::new();
    for device in devices {
        let result = unsafe {
            bpf_map_update_elem(
                reserved.get(),
                (device as *const DeviceId).cast::<c_void>(),
                (&cgroup_id as *const u64).cast::<c_void>(),
                BPF_ANY,
            )
        };
        if result != 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, "写入 reserved_devices"));
        }
        if !seen_majors.insert(device.major) {
            continue;
        }
        let key = CgroupMajorKey {
            cgroup_id,
            major: device.major,
            padding: 0,
        };
        let present = 1_u8;
        let result = unsafe {
            bpf_map_update_elem(
                majors.get(),
                (&key as *const CgroupMajorKey).cast::<c_void>(),
                (&present as *const u8).cast::<c_void>(),
                BPF_ANY,
            )
        };
        if result != 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, "写入 reserved_majors"));
        }
    }
    Ok(())
}

pub fn release_all_devices(cgroup_id: u64) -> Result<(), SandboxError> {
    if !pin_exists(K_RESERVED_DEVICES_PIN)
        && !pin_exists(K_RESERVED_MAJORS_PIN)
        && !pin_exists(K_CONTAINER_OWNER_PIN)
    {
        return Ok(());
    }

    let reserved = open_pin(K_RESERVED_DEVICES_PIN)?;
    for (device, owner) in read_entries::<DeviceId, u64>(reserved.get())? {
        if owner == cgroup_id {
            let result = unsafe {
                bpf_map_delete_elem(
                    reserved.get(),
                    (&device as *const DeviceId).cast::<c_void>(),
                )
            };
            if result != 0 {
                let errno = errno_now();
                if errno != libc::ENOENT {
                    return Err(system_from_errno(errno, "删除 reserved_devices 条目"));
                }
            }
        }
    }

    let majors = open_pin(K_RESERVED_MAJORS_PIN)?;
    for (key, _value) in read_entries::<CgroupMajorKey, u8>(majors.get())? {
        if key.cgroup_id == cgroup_id {
            let result = unsafe {
                bpf_map_delete_elem(
                    majors.get(),
                    (&key as *const CgroupMajorKey).cast::<c_void>(),
                )
            };
            if result != 0 {
                let errno = errno_now();
                if errno != libc::ENOENT {
                    return Err(system_from_errno(errno, "删除 reserved_majors 条目"));
                }
            }
        }
    }

    if pin_exists(K_CONTAINER_OWNER_PIN) {
        let owners = open_pin(K_CONTAINER_OWNER_PIN)?;
        for (mount_namespace, owner) in read_entries::<u64, u64>(owners.get())? {
            if owner == cgroup_id {
                let result = unsafe {
                    bpf_map_delete_elem(
                        owners.get(),
                        (&mount_namespace as *const u64).cast::<c_void>(),
                    )
                };
                if result != 0 {
                    let errno = errno_now();
                    if errno != libc::ENOENT {
                        return Err(system_from_errno(errno, "删除 container_owner 条目"));
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn register_container_owner(mount_namespace: u64, cgroup_id: u64) -> Result<(), SandboxError> {
    if mount_namespace == 0 {
        return Err(SandboxError::invalid_argument("mount namespace 不能为 0"));
    }
    let owners = open_pin(K_CONTAINER_OWNER_PIN)?;
    let result = unsafe {
        bpf_map_update_elem(
            owners.get(),
            (&mount_namespace as *const u64).cast::<c_void>(),
            (&cgroup_id as *const u64).cast::<c_void>(),
            BPF_ANY,
        )
    };
    if result != 0 {
        let errno = errno_now();
        return Err(system_from_errno(errno, "写入 container_owner"));
    }
    Ok(())
}

pub fn unregister_container_owner(mount_namespace: u64) -> Result<(), SandboxError> {
    if !pin_exists(K_CONTAINER_OWNER_PIN) {
        return Ok(());
    }
    let owners = open_pin(K_CONTAINER_OWNER_PIN)?;
    let result = unsafe {
        bpf_map_delete_elem(
            owners.get(),
            (&mount_namespace as *const u64).cast::<c_void>(),
        )
    };
    if result != 0 {
        let errno = errno_now();
        if errno != libc::ENOENT {
            return Err(system_from_errno(errno, "删除 container_owner 条目"));
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub fn container_owner_of(mount_namespace: u64) -> Result<Option<u64>, SandboxError> {
    if !pin_exists(K_CONTAINER_OWNER_PIN) {
        return Ok(None);
    }
    let owners = open_pin(K_CONTAINER_OWNER_PIN)?;
    let mut owner = 0_u64;
    let result = unsafe {
        bpf_map_lookup_elem(
            owners.get(),
            (&mount_namespace as *const u64).cast::<c_void>(),
            (&mut owner as *mut u64).cast::<c_void>(),
        )
    };
    if result != 0 {
        let errno = errno_now();
        if errno == libc::ENOENT {
            return Ok(None);
        }
        return Err(system_from_errno(errno, "读取 container_owner"));
    }
    Ok(Some(owner))
}

pub fn container_owners() -> Result<Vec<(u64, u64)>, SandboxError> {
    if !pin_exists(K_CONTAINER_OWNER_PIN) {
        return Ok(Vec::new());
    }
    let owners = open_pin(K_CONTAINER_OWNER_PIN)?;
    read_entries::<u64, u64>(owners.get())
}

pub fn dump_bpf_maps(output: &mut dyn Write) -> Result<(), SandboxError> {
    let _ = writeln!(output, "  [reserved_devices]");
    if !pin_exists(K_RESERVED_DEVICES_PIN) {
        let _ = writeln!(output, "    (未加载)");
    } else {
        let reserved = open_pin(K_RESERVED_DEVICES_PIN)?;
        let entries = read_entries::<DeviceId, u64>(reserved.get())?;
        if entries.is_empty() {
            let _ = writeln!(output, "    (无)");
        }
        for (device, owner) in entries {
            let _ = writeln!(
                output,
                "    {}:{} -> cgroup {}",
                device.major, device.minor, owner
            );
        }
    }

    let _ = writeln!(output, "  [reserving_cgroups]");
    if !pin_exists(K_RESERVED_MAJORS_PIN) {
        let _ = writeln!(output, "    (未加载)");
    } else {
        let majors = open_pin(K_RESERVED_MAJORS_PIN)?;
        let entries = read_entries::<CgroupMajorKey, u8>(majors.get())?;
        if entries.is_empty() {
            let _ = writeln!(output, "    (无)");
        }
        for (key, value) in entries {
            let _ = writeln!(
                output,
                "    cgroup {}, major {} -> {}",
                key.cgroup_id,
                key.major,
                u32::from(value)
            );
        }
    }

    let _ = writeln!(output, "  [container_owner]");
    if !pin_exists(K_CONTAINER_OWNER_PIN) {
        let _ = writeln!(output, "    (未加载)");
    } else {
        let entries = container_owners()?;
        if entries.is_empty() {
            let _ = writeln!(output, "    (无)");
        }
        for (mount_namespace, owner) in entries {
            let _ = writeln!(output, "    mnt ns {} -> cgroup {}", mount_namespace, owner);
        }
    }

    let _ = writeln!(output, "  [protected_devices]");
    if !pin_exists(K_PROTECTED_DEVICES_PIN) {
        let _ = writeln!(output, "    (未加载)");
    } else {
        let map = open_pin(K_PROTECTED_DEVICES_PIN)?;
        let entries = read_entries::<DeviceId, u8>(map.get())?;
        if entries.is_empty() {
            let _ = writeln!(output, "    (无)");
        }
        for (device, value) in entries {
            let _ = writeln!(
                output,
                "    {}:{} -> {}",
                device.major,
                device.minor,
                u32::from(value)
            );
        }
    }
    Ok(())
}

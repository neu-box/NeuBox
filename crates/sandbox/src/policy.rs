use crate::error::SandboxError;

pub const K_MAX_MANAGED_MAJORS: usize = 16;
pub const K_MAX_SHARED_DEVICES: usize = 16;
pub const K_MAX_PROTECTED_DEVICES: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId {
    pub major: u32,
    pub minor: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CgroupMajorKey {
    pub cgroup_id: u64,
    pub major: u32,
    pub padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BpfConfig {
    pub major_count: u32,
    pub majors: [u32; K_MAX_MANAGED_MAJORS],
    pub shared_count: u32,
    pub shared: [DeviceId; K_MAX_SHARED_DEVICES],
    pub host_mnt_ns: u64,
    pub host_user_ns: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BpfPolicy {
    pub managed_majors: Vec<u32>,
    pub shared_devices: Vec<DeviceId>,
    pub protected_devices: Vec<DeviceId>,
}

pub fn parse_decimal_u64(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let mut value = 0_u64;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some(value)
}

fn parse_u32(text: &str, description: &str) -> Result<u32, SandboxError> {
    if text.is_empty() {
        return Err(SandboxError::invalid_argument(format!(
            "{description}不能为空"
        )));
    }
    let Some(value) = parse_decimal_u64(text) else {
        return Err(SandboxError::invalid_argument(format!(
            "非法{description}: {text}"
        )));
    };
    if value > u64::from(u32::MAX) {
        return Err(SandboxError::invalid_argument(format!(
            "{description}超出 uint32 范围: {text}"
        )));
    }
    Ok(value as u32)
}

fn split_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        while index < bytes.len() && matches!(bytes[index], b',' | b' ' | b'\t' | b'\n' | b'\r') {
            index += 1;
        }
        let start = index;
        while index < bytes.len() && !matches!(bytes[index], b',' | b' ' | b'\t' | b'\n' | b'\r') {
            index += 1;
        }
        if index > start {
            tokens.push(&text[start..index]);
        }
    }
    tokens
}

fn device_text(device: &DeviceId) -> String {
    format!("{}:{}", device.major, device.minor)
}

fn major_list_text(majors: &[u32]) -> String {
    let mut text = String::from("[");
    for (index, major) in majors.iter().enumerate() {
        if index != 0 {
            text.push_str(", ");
        }
        text.push_str(&major.to_string());
    }
    text.push(']');
    text
}

fn device_list_text(devices: &[DeviceId]) -> String {
    let mut text = String::from("[");
    for (index, device) in devices.iter().enumerate() {
        if index != 0 {
            text.push_str(", ");
        }
        text.push_str(&device_text(device));
    }
    text.push(']');
    text
}

fn check_capacity(
    majors: usize,
    shared: usize,
    protected_count: usize,
) -> Result<(), SandboxError> {
    if majors > K_MAX_MANAGED_MAJORS {
        return Err(SandboxError::invalid_argument(format!(
            "受管 major 清单超过上限 {} 项: 实际 {majors} 项",
            K_MAX_MANAGED_MAJORS
        )));
    }
    if shared > K_MAX_SHARED_DEVICES {
        return Err(SandboxError::invalid_argument(format!(
            "共享设备清单超过上限 {} 项: 实际 {shared} 项",
            K_MAX_SHARED_DEVICES
        )));
    }
    if protected_count > K_MAX_PROTECTED_DEVICES {
        return Err(SandboxError::invalid_argument(format!(
            "保护设备清单超过上限 {} 项: 实际 {protected_count} 项",
            K_MAX_PROTECTED_DEVICES
        )));
    }
    Ok(())
}

pub fn normalize_bpf_policy(policy: &BpfPolicy) -> Result<BpfPolicy, SandboxError> {
    let mut normalized = policy.clone();
    normalized.managed_majors.sort_unstable();
    normalized.managed_majors.dedup();
    normalized.shared_devices.sort_unstable();
    normalized.shared_devices.dedup();
    normalized.protected_devices.sort_unstable();
    normalized.protected_devices.dedup();
    check_capacity(
        normalized.managed_majors.len(),
        normalized.shared_devices.len(),
        normalized.protected_devices.len(),
    )?;
    let managed: std::collections::HashSet<u32> =
        normalized.managed_majors.iter().copied().collect();
    let shared: std::collections::HashSet<DeviceId> =
        normalized.shared_devices.iter().copied().collect();
    for device in &normalized.protected_devices {
        if !managed.contains(&device.major) {
            return Err(SandboxError::invalid_argument(format!(
                "保护设备的 major 不在受管清单内: {}",
                device_text(device)
            )));
        }
        if shared.contains(device) {
            return Err(SandboxError::invalid_argument(format!(
                "保护设备同时被声明为共享设备: {}",
                device_text(device)
            )));
        }
    }
    Ok(normalized)
}

pub fn parse_managed_majors(text: &str) -> Result<Vec<u32>, SandboxError> {
    let mut majors = Vec::new();
    for token in split_tokens(text) {
        majors.push(parse_u32(token, "受管 major")?);
    }
    Ok(majors)
}

pub fn parse_shared_devices(text: &str) -> Result<Vec<DeviceId>, SandboxError> {
    let mut devices = Vec::new();
    for token in split_tokens(text) {
        let Some(colon) = token.find(':') else {
            return Err(SandboxError::invalid_argument(format!(
                "非法共享设备（需要精确 major:minor）: {token}"
            )));
        };
        let major = parse_u32(&token[..colon], "共享设备 major")?;
        let minor = parse_u32(&token[colon + 1..], "共享设备 minor")?;
        devices.push(DeviceId { major, minor });
    }
    Ok(devices)
}

pub fn parse_protected_devices(text: &str) -> Result<Vec<DeviceId>, SandboxError> {
    let mut devices = Vec::new();
    for token in split_tokens(text) {
        let Some(colon) = token.find(':') else {
            return Err(SandboxError::invalid_argument(format!(
                "非法保护设备（需要精确 major:minor）: {token}"
            )));
        };
        let major = parse_u32(&token[..colon], "保护设备 major")?;
        let minor = parse_u32(&token[colon + 1..], "保护设备 minor")?;
        devices.push(DeviceId { major, minor });
    }
    Ok(devices)
}

pub fn policy_from_config(config: &BpfConfig) -> Result<BpfPolicy, SandboxError> {
    if config.major_count as usize > K_MAX_MANAGED_MAJORS {
        return Err(SandboxError::runtime(format!(
            ".rodata 受管 major 数量超限: {} > {}",
            config.major_count, K_MAX_MANAGED_MAJORS
        )));
    }
    if config.shared_count as usize > K_MAX_SHARED_DEVICES {
        return Err(SandboxError::runtime(format!(
            ".rodata 共享设备数量超限: {} > {}",
            config.shared_count, K_MAX_SHARED_DEVICES
        )));
    }
    let mut policy = BpfPolicy::default();
    for major in config.majors.iter().take(config.major_count as usize) {
        policy.managed_majors.push(*major);
    }
    for device in config.shared.iter().take(config.shared_count as usize) {
        policy.shared_devices.push(*device);
    }
    normalize_bpf_policy(&policy)
}

pub fn config_from_policy(
    policy: &BpfPolicy,
    host_mnt_ns: u64,
    host_user_ns: u64,
) -> Result<BpfConfig, SandboxError> {
    if host_mnt_ns == 0 {
        return Err(SandboxError::invalid_argument(
            "宿主 mount namespace 不能为 0",
        ));
    }
    if host_user_ns == 0 {
        return Err(SandboxError::invalid_argument(
            "宿主 user namespace 不能为 0",
        ));
    }
    let normalized = normalize_bpf_policy(policy)?;
    let mut config = BpfConfig {
        major_count: normalized.managed_majors.len() as u32,
        shared_count: normalized.shared_devices.len() as u32,
        host_mnt_ns,
        host_user_ns,
        ..BpfConfig::default()
    };
    for (index, major) in normalized.managed_majors.iter().enumerate() {
        config.majors[index] = *major;
    }
    for (index, device) in normalized.shared_devices.iter().enumerate() {
        config.shared[index] = *device;
    }
    Ok(config)
}

pub fn describe_config_mismatch(
    actual: &BpfConfig,
    expected: &BpfPolicy,
    host_mnt_ns: u64,
    host_user_ns: u64,
) -> String {
    let wanted = match normalize_bpf_policy(expected)
        .and_then(|normalized| config_from_policy(&normalized, host_mnt_ns, host_user_ns))
    {
        Ok(config) => config,
        Err(error) => return format!("期望策略不合法: {error}"),
    };
    if actual.major_count as usize > K_MAX_MANAGED_MAJORS {
        return format!(
            ".rodata 受管 major 数量超限: {} > {}",
            actual.major_count, K_MAX_MANAGED_MAJORS
        );
    }
    if actual.shared_count as usize > K_MAX_SHARED_DEVICES {
        return format!(
            ".rodata 共享设备数量超限: {} > {}",
            actual.shared_count, K_MAX_SHARED_DEVICES
        );
    }
    let observed = match policy_from_config(actual) {
        Ok(policy) => policy,
        Err(error) => return format!("无法解析 pinned 配置: {error}"),
    };
    let normalized = match normalize_bpf_policy(expected) {
        Ok(policy) => policy,
        Err(error) => return format!("期望策略不合法: {error}"),
    };
    if observed.managed_majors != normalized.managed_majors {
        return format!(
            "受管 major 清单不一致: 期望 {}，实际 {}",
            major_list_text(&normalized.managed_majors),
            major_list_text(&observed.managed_majors)
        );
    }
    if observed.shared_devices != normalized.shared_devices {
        return format!(
            "共享设备清单不一致: 期望 {}，实际 {}",
            device_list_text(&normalized.shared_devices),
            device_list_text(&observed.shared_devices)
        );
    }
    if actual.host_mnt_ns != wanted.host_mnt_ns {
        return format!(
            "宿主 mount namespace 不一致: 期望 {}，实际 {}",
            wanted.host_mnt_ns, actual.host_mnt_ns
        );
    }
    if actual.host_user_ns != wanted.host_user_ns {
        return format!(
            "宿主 user namespace 不一致: 期望 {}，实际 {}",
            wanted.host_user_ns, actual.host_user_ns
        );
    }
    String::new()
}

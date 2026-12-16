use crate::error::SandboxError;
use crate::policy::DeviceId;

fn device_text(device: &DeviceId) -> String {
    format!("{}:{}", device.major, device.minor)
}

fn conflict_error(requested: &DeviceId, existing: &DeviceId, owner: u64) -> SandboxError {
    SandboxError::runtime(format!(
        "设备预留冲突: 请求 {}，但现有预留 {} 属于 cgroup {}",
        device_text(requested),
        device_text(existing),
        owner
    ))
}

pub fn validate_reservation_conflicts(
    cgroup_id: u64,
    requested: &[DeviceId],
    existing: &[(DeviceId, u64)],
) -> Result<(), SandboxError> {
    for request in requested {
        for (occupied, owner) in existing {
            if *owner != cgroup_id
                && occupied.major == request.major
                && occupied.minor == request.minor
            {
                return Err(conflict_error(request, occupied, *owner));
            }
        }
    }
    Ok(())
}

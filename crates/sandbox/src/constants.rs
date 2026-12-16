pub const K_CGROUP_ROOT: &str = "/sys/fs/cgroup";
pub const K_CGROUP_PREFIX: &str = "sandbox_";

pub const K_BPF_PROGRAM_PIN: &str = "/sys/fs/bpf/device_block";
pub const K_BPF_MAP_DIRECTORY: &str = "/sys/fs/bpf/sandbox_maps";
pub const K_RESERVED_DEVICES_PIN: &str = "/sys/fs/bpf/sandbox_maps/reserved_devices";
pub const K_RESERVED_MAJORS_PIN: &str = "/sys/fs/bpf/sandbox_maps/reserved_majors";
pub const K_CONTAINER_OWNER_PIN: &str = "/sys/fs/bpf/sandbox_maps/container_owner";
pub const K_PROTECTED_DEVICES_PIN: &str = "/sys/fs/bpf/sandbox_maps/protected_devices";

pub const K_LOCK_FILE: &str = "/run/neu-box/sandbox.lock";
pub const K_STATE_DIRECTORY: &str = "/run/neu-box/sandbox-state";

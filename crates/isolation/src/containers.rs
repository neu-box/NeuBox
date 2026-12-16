use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use crate::error::{DockerExecutorError, docker_error};
use crate::host::Platform;

#[derive(Debug, Clone)]
pub(crate) struct ContainerIdentity {
    pub(crate) container_ref: String,
    pub(crate) container_id: String,
    pub(crate) init_host_pid: i64,
    pub(crate) init_start_time: i64,
    pub(crate) mount_namespace: u64,
    pub(crate) container_cgroup: String,
    #[allow(dead_code)]
    pub(crate) started_at: String,
}

impl ContainerIdentity {
    #[allow(dead_code)]
    pub(crate) fn is_alive(&self, platform: &Platform) -> bool {
        identity_alive(
            platform,
            self.init_host_pid,
            self.init_start_time,
            self.mount_namespace,
        )
    }
}

pub(crate) enum ProcReadError {
    Docker(DockerExecutorError),
    Io(io::Error),
}

impl fmt::Display for ProcReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProcReadError::Docker(err) => write!(f, "{err}"),
            ProcReadError::Io(err) => write!(f, "{err}"),
        }
    }
}

pub(crate) fn read_unified_cgroup(platform: &Platform, pid: i64) -> Result<String, ProcReadError> {
    let path = platform.proc_pid_path(pid, "cgroup");
    let contents = fs::read_to_string(path).map_err(ProcReadError::Io)?;
    for line in contents.lines() {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next().unwrap_or("");
        let _controllers = parts.next().unwrap_or("");
        let path_part = parts.next().unwrap_or("");
        if hierarchy == "0" {
            return Ok(path_part.to_string());
        }
    }
    Err(ProcReadError::Docker(docker_error(
        "docker_container_pid_invalid",
        format!("PID {pid} 没有 cgroup v2 记录"),
    )))
}

pub(crate) fn namespace_inode(platform: &Platform, pid: i64, namespace: &str) -> io::Result<u64> {
    let path = platform.proc_pid_path(pid, &format!("ns/{namespace}"));
    Ok(fs::metadata(path)?.ino())
}

pub(crate) fn mount_namespace_of(platform: &Platform, pid: i64) -> Result<u64, ProcReadError> {
    match namespace_inode(platform, pid, "mnt") {
        Ok(inode) => Ok(inode),
        Err(err) if err.kind() == ErrorKind::NotFound => Err(ProcReadError::Docker(docker_error(
            "docker_container_pid_invalid",
            format!("PID {pid} 已不存在，无法读取 mount namespace"),
        ))),
        Err(err) => Err(ProcReadError::Io(err)),
    }
}

pub(crate) fn process_start_time(
    platform: &Platform,
    pid: i64,
) -> Result<i64, DockerExecutorError> {
    let path = platform.proc_pid_path(pid, "stat");
    let read = fs::read_to_string(path);
    let raw = read.map_err(|err| {
        docker_error(
            "docker_container_pid_invalid",
            format!("无法读取 PID {pid} 的启动时间: {err}"),
        )
    })?;
    let trimmed = raw.trim();
    let after_comm = trimmed
        .rsplit_once(')')
        .map(|(_, rest)| rest)
        .ok_or_else(|| {
            docker_error(
                "docker_container_pid_invalid",
                format!("无法读取 PID {pid} 的启动时间"),
            )
        })?;
    let field = after_comm.split_whitespace().nth(19).ok_or_else(|| {
        docker_error(
            "docker_container_pid_invalid",
            format!("无法读取 PID {pid} 的启动时间"),
        )
    })?;
    field.parse::<i64>().map_err(|_| {
        docker_error(
            "docker_container_pid_invalid",
            format!("无法读取 PID {pid} 的启动时间"),
        )
    })
}

#[allow(dead_code)]
pub(crate) fn process_state(platform: &Platform, pid: i64) -> String {
    let path = platform.proc_pid_path(pid, "status");
    let Ok(contents) = fs::read_to_string(path) else {
        return String::new();
    };
    for line in contents.lines() {
        if line.starts_with("State:")
            && let Some(token) = line.split_whitespace().nth(1)
        {
            return token.to_string();
        }
    }
    String::new()
}

#[allow(dead_code)]
pub(crate) fn same_container_namespaces(
    platform: &Platform,
    left_pid: i64,
    right_pid: i64,
) -> bool {
    for namespace in ["mnt", "pid", "net", "ipc", "uts", "user", "cgroup"] {
        let left = namespace_inode(platform, left_pid, namespace);
        let right = namespace_inode(platform, right_pid, namespace);
        match (left, right) {
            (Ok(l), Ok(r)) if l == r => {}
            _ => return false,
        }
    }
    true
}

pub(crate) fn identity_alive(
    platform: &Platform,
    init_host_pid: i64,
    init_start_time: i64,
    mount_namespace: u64,
) -> bool {
    match process_start_time(platform, init_host_pid) {
        Ok(start_time) if start_time == init_start_time => {}
        _ => return false,
    }
    match mount_namespace_of(platform, init_host_pid) {
        Ok(namespace) => namespace == mount_namespace,
        Err(_) => false,
    }
}

fn map_runtime_proc_error(err: ProcReadError, prefix: &str) -> DockerExecutorError {
    match err {
        ProcReadError::Docker(err) => err,
        ProcReadError::Io(err) => {
            docker_error("docker_container_pid_invalid", format!("{prefix}: {err}"))
        }
    }
}

pub(crate) fn container_identity(
    platform: &Platform,
    container_ref: &str,
    timeout: Duration,
) -> Result<ContainerIdentity, DockerExecutorError> {
    let container_ref = container_ref.trim();
    if container_ref.is_empty() {
        return Err(docker_error(
            "docker_container_required",
            "container 不能为空",
        ));
    }
    let info = match platform.docker.inspect(container_ref, timeout) {
        Ok(info) => info,
        Err(err) if err.code() == "docker_unavailable" => return Err(err),
        Err(err) if err.is_not_found() => {
            return Err(docker_error(
                "docker_container_not_found",
                format!("找不到容器 {container_ref}: {}", err.message),
            ));
        }
        Err(err) => {
            return Err(docker_error(
                "docker_container_not_found",
                format!("找不到容器 {container_ref}: {}", err.message),
            ));
        }
    };
    if info.running != Some(true) || info.paused == Some(true) {
        return Err(docker_error(
            "docker_container_not_running",
            format!("容器 {container_ref} 必须处于 running 且未 paused"),
        ));
    }
    let init_pid = info.pid;
    if init_pid <= 0 || !platform.proc_exists(init_pid) {
        return Err(docker_error(
            "docker_container_pid_invalid",
            format!("无法取得容器 {container_ref} 的 init host PID"),
        ));
    }
    let cgroup = match read_unified_cgroup(platform, init_pid) {
        Ok(cgroup) => cgroup,
        Err(ProcReadError::Docker(err)) => return Err(err),
        Err(ProcReadError::Io(err)) => {
            return Err(docker_error(
                "docker_container_pid_invalid",
                format!("无法读取容器 {container_ref} 的 cgroup: {err}"),
            ));
        }
    };
    let mount_namespace = match mount_namespace_of(platform, init_pid) {
        Ok(namespace) => namespace,
        Err(ProcReadError::Docker(err)) => return Err(err),
        Err(ProcReadError::Io(err)) => {
            return Err(docker_error(
                "docker_container_pid_invalid",
                format!("无法读取容器 {container_ref} 的 mount namespace: {err}"),
            ));
        }
    };
    let host_mount = platform.self_mount_namespace_inode().map_err(|err| {
        docker_error(
            "docker_container_pid_invalid",
            format!("无法读取宿主机 mount namespace: {err}"),
        )
    })?;
    if mount_namespace == host_mount {
        return Err(docker_error(
            "docker_container_same_mount_namespace",
            format!("{container_ref} 与宿主机共用 mount namespace，不是容器"),
        ));
    }
    let start_time = process_start_time(platform, init_pid)?;
    Ok(ContainerIdentity {
        container_ref: container_ref.to_string(),
        container_id: info.id,
        init_host_pid: init_pid,
        init_start_time: start_time,
        mount_namespace,
        container_cgroup: cgroup,
        started_at: info.started_at,
    })
}

pub(crate) fn runtime_container_identity(
    platform: &Platform,
    container_id: &str,
    init_host_pid: i64,
) -> Result<ContainerIdentity, DockerExecutorError> {
    let container_id = container_id.trim();
    if container_id.is_empty() {
        return Err(docker_error(
            "docker_container_required",
            "container_id 不能为空",
        ));
    }
    let pid = init_host_pid;
    if pid <= 0 || !platform.proc_exists(pid) {
        return Err(docker_error(
            "docker_container_pid_invalid",
            format!("容器 PID {pid} 不存在"),
        ));
    }
    let cgroup = read_unified_cgroup(platform, pid)
        .map_err(|err| map_runtime_proc_error(err, "读取 OCI 容器身份失败"))?;
    let mount_namespace = mount_namespace_of(platform, pid)
        .map_err(|err| map_runtime_proc_error(err, "读取 OCI 容器身份失败"))?;
    let start_time = process_start_time(platform, pid)?;
    let host_mount = platform.self_mount_namespace_inode().map_err(|err| {
        docker_error(
            "docker_container_pid_invalid",
            format!("读取 OCI 容器身份失败: {err}"),
        )
    })?;
    if mount_namespace == host_mount {
        return Err(docker_error(
            "docker_container_same_mount_namespace",
            format!("{container_id} 与宿主机共用 mount namespace，不是容器"),
        ));
    }
    Ok(ContainerIdentity {
        container_ref: container_id.to_string(),
        container_id: container_id.to_string(),
        init_host_pid: pid,
        init_start_time: start_time,
        mount_namespace,
        container_cgroup: cgroup,
        started_at: String::new(),
    })
}

pub(crate) fn verify_identity(
    platform: &Platform,
    identity: &ContainerIdentity,
) -> Result<(), DockerExecutorError> {
    let start_time = process_start_time(platform, identity.init_host_pid)?;
    if start_time != identity.init_start_time {
        return Err(docker_error(
            "docker_container_changed",
            format!("容器 {} 已重启或 init 进程已变化", identity.container_ref),
        ));
    }
    let mount = match mount_namespace_of(platform, identity.init_host_pid) {
        Ok(mount) => mount,
        Err(ProcReadError::Docker(err)) => return Err(err),
        Err(ProcReadError::Io(err)) => {
            return Err(docker_error(
                "docker_container_pid_invalid",
                format!(
                    "无法读取 PID {} 的 mount namespace: {err}",
                    identity.init_host_pid
                ),
            ));
        }
    };
    if mount != identity.mount_namespace {
        return Err(docker_error(
            "docker_container_changed",
            format!("容器 {} 的 mount namespace 已变化", identity.container_ref),
        ));
    }
    Ok(())
}

pub(crate) fn parent_pid(platform: &Platform, pid: i64) -> i64 {
    let path = platform.proc_pid_path(pid, "stat");
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    let Some((_, after)) = raw.rsplit_once(')') else {
        return 0;
    };
    after
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
}

pub(crate) fn cgroup_of(platform: &Platform, pid: i64) -> String {
    let path = platform.proc_pid_path(pid, "cgroup");
    match fs::read_to_string(path) {
        Ok(contents) => {
            for line in contents.lines() {
                let mut parts = line.splitn(3, ':');
                let hierarchy = parts.next().unwrap_or("");
                let _controllers = parts.next().unwrap_or("");
                let path_part = parts.next().unwrap_or("");
                if hierarchy == "0" {
                    let stripped = path_part.trim_end_matches('/');
                    return if stripped.is_empty() {
                        "/".to_string()
                    } else {
                        stripped.to_string()
                    };
                }
            }
            String::new()
        }
        Err(err) => {
            if err.kind() != ErrorKind::NotFound {
                eprintln!("读取 PID {pid} 的 cgroup 失败: {err}");
            }
            String::new()
        }
    }
}

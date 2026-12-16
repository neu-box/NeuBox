use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::docker::{DockerBackend, UnixDocker};
use crate::error::{NativeError, NativeOutput};
use crate::native::NativeProcess;

pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> f64;
    fn monotonic(&self) -> f64;
    fn sleep(&self, duration: Duration);
}

pub(crate) trait UidLookup: Send + Sync {
    fn uid_for_user(&self, name: &str) -> Option<u32>;
}

pub(crate) trait NativeBackend: Send + Sync {
    fn run(&self, args: &[String]) -> Result<NativeOutput, NativeError>;
}

pub(crate) trait PidFdOpener: Send + Sync {
    fn open(&self, pid: i64) -> io::Result<OwnedFd>;
}

pub(crate) trait ProcessKiller: Send + Sync {
    fn kill(&self, pid: i64, signal: i32) -> io::Result<()>;
}

pub(crate) trait FdPoller: Send + Sync {
    fn readable(&self, fd: RawFd) -> bool;
    fn wait(&self, fds: &[RawFd], timeout: Duration) -> io::Result<usize>;
}

struct SystemClock {
    start: Instant,
}

impl SystemClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
    }

    fn monotonic(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

struct SystemUidLookup;

impl UidLookup for SystemUidLookup {
    fn uid_for_user(&self, name: &str) -> Option<u32> {
        let c_name = CString::new(name).ok()?;
        let mut buffer = vec![0u8; 4096];
        for _ in 0..4 {
            let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
            let mut result: *mut libc::passwd = std::ptr::null_mut();
            let rc = unsafe {
                libc::getpwnam_r(
                    c_name.as_ptr(),
                    pwd.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            };
            if rc == libc::ERANGE {
                buffer.resize(buffer.len() * 2, 0);
                continue;
            }
            if rc != 0 || result.is_null() {
                return None;
            }
            let uid = unsafe { (*result).pw_uid };
            return Some(uid);
        }
        None
    }
}

struct SystemPidFdOpener;

impl PidFdOpener for SystemPidFdOpener {
    fn open(&self, pid: i64) -> io::Result<OwnedFd> {
        if pid <= 0 || pid > i32::MAX as i64 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
        }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
    }
}

struct SystemKiller;

impl ProcessKiller for SystemKiller {
    fn kill(&self, pid: i64, signal: i32) -> io::Result<()> {
        if pid <= 0 || pid > i32::MAX as i64 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
        }
        let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct SystemFdPoller;

impl FdPoller for SystemFdPoller {
    fn readable(&self, fd: RawFd) -> bool {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pollfd, 1, 0) };
        rc > 0 && pollfd.revents != 0
    }

    fn wait(&self, fds: &[RawFd], timeout: Duration) -> io::Result<usize> {
        let mut pollfds: Vec<libc::pollfd> = fds
            .iter()
            .map(|fd| libc::pollfd {
                fd: *fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(rc as usize)
    }
}

pub(crate) fn env_text(name: &str, default: &str) -> String {
    let value = std::env::var(name).unwrap_or_else(|_| default.to_string());
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

pub(crate) fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = value.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

pub(crate) fn lexically_normalize(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => output.push(prefix.as_os_str()),
            Component::RootDir => output.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !output.pop() {
                    output.push("..");
                }
            }
            Component::Normal(part) => output.push(part),
        }
    }
    if output.as_os_str().is_empty() {
        output.push(".");
    }
    output
}

pub(crate) fn absolute_resolved(path: &Path) -> PathBuf {
    let expanded = if let Some(text) = path.to_str() {
        expand_tilde(text)
    } else {
        path.to_path_buf()
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    fs::canonicalize(&absolute).unwrap_or_else(|_| lexically_normalize(&absolute))
}

pub(crate) fn sandbox_executable_path() -> PathBuf {
    let configured = env_text("NEU_BOX_SANDBOX_EXECUTABLE", "");
    if configured.is_empty() {
        absolute_resolved(Path::new("/usr/libexec/neu-box/neu-box-sandbox"))
    } else {
        absolute_resolved(Path::new(&configured))
    }
}

pub(crate) type DevicePathsProvider = Arc<dyn Fn() -> anyhow::Result<Vec<String>> + Send + Sync>;

pub(crate) struct Platform {
    pub(crate) cgroup_root: PathBuf,
    pub(crate) proc_root: PathBuf,
    pub(crate) native_state_dir: PathBuf,
    pub(crate) native: Arc<dyn NativeBackend>,
    pub(crate) docker: Arc<dyn DockerBackend>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) uid_lookup: Arc<dyn UidLookup>,
    pub(crate) pidfd: Arc<dyn PidFdOpener>,
    pub(crate) killer: Arc<dyn ProcessKiller>,
    pub(crate) poller: Arc<dyn FdPoller>,
    pub(crate) device_paths: Option<DevicePathsProvider>,
}

impl Platform {
    pub(crate) fn production() -> Self {
        Self::production_with_device_paths(None)
    }

    pub(crate) fn production_with_device_paths(device_paths: Option<DevicePathsProvider>) -> Self {
        let executable = sandbox_executable_path();
        let native = NativeProcess::new(executable, Duration::from_secs(30));
        Self {
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            proc_root: PathBuf::from("/proc"),
            native_state_dir: PathBuf::from("/run/neu-box/sandbox-state"),
            native: Arc::new(native),
            docker: Arc::new(UnixDocker::from_env()),
            clock: Arc::new(SystemClock::new()),
            uid_lookup: Arc::new(SystemUidLookup),
            pidfd: Arc::new(SystemPidFdOpener),
            killer: Arc::new(SystemKiller),
            poller: Arc::new(SystemFdPoller),
            device_paths,
        }
    }

    pub(crate) fn device_paths(&self) -> anyhow::Result<Vec<String>> {
        match &self.device_paths {
            Some(provider) => provider(),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn cgroup_path(&self, name: &str) -> PathBuf {
        self.cgroup_root.join(format!("sandbox_{name}"))
    }

    pub(crate) fn native_state_path(&self, name: &str) -> PathBuf {
        self.native_state_dir.join(format!("cgroup_id_{name}"))
    }

    pub(crate) fn proc_pid_path(&self, pid: i64, suffix: &str) -> PathBuf {
        let mut path = self.proc_root.join(pid.to_string());
        if !suffix.is_empty() {
            for part in suffix.split('/') {
                path.push(part);
            }
        }
        path
    }

    pub(crate) fn proc_self_path(&self, suffix: &str) -> PathBuf {
        let mut path = self.proc_root.join("self");
        if !suffix.is_empty() {
            for part in suffix.split('/') {
                path.push(part);
            }
        }
        path
    }

    pub(crate) fn proc_exists(&self, pid: i64) -> bool {
        fs::metadata(self.proc_root.join(pid.to_string())).is_ok()
    }

    pub(crate) fn self_mount_namespace_inode(&self) -> io::Result<u64> {
        Ok(fs::metadata(self.proc_self_path("ns/mnt"))?.ino())
    }

    pub(crate) fn native_state_exists(&self, name: &str) -> bool {
        fs::symlink_metadata(self.native_state_path(name)).is_ok()
    }
}

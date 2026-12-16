use std::ffi::{c_int, c_void};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::cgroup::validate_sandbox_name;
use crate::constants::{K_LOCK_FILE, K_STATE_DIRECTORY};
use crate::error::{SandboxError, errno_now, system_from_errno};
use crate::fsutil::{cstring_path, remove_path_if_exists};
use crate::sys;

pub struct ProcessLock {
    descriptor: c_int,
}

impl ProcessLock {
    pub fn acquire() -> Result<Self, SandboxError> {
        let lock_path = Path::new(K_LOCK_FILE);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| SandboxError::from_io("创建 sandbox 锁目录", error))?;
        }
        let path = cstring_path(lock_path)?;
        let descriptor = unsafe {
            sys::open(
                path.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC,
                0o600 as c_int,
            )
        };
        if descriptor < 0 {
            let errno = errno_now();
            return Err(system_from_errno(errno, "打开 sandbox 锁文件"));
        }
        if unsafe { sys::flock(descriptor, libc::LOCK_EX) } != 0 {
            let errno = errno_now();
            let _ = unsafe { sys::close(descriptor) };
            return Err(system_from_errno(errno, "锁定 sandbox 状态"));
        }
        Ok(Self { descriptor })
    }
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = unsafe { sys::close(self.descriptor) };
    }
}

fn cgroup_state_path(name: &str) -> PathBuf {
    Path::new(K_STATE_DIRECTORY).join(format!("cgroup_id_{name}"))
}

fn write_atomic(target: &Path, content: &str) -> Result<(), SandboxError> {
    let filename = target
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = target
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!(".{filename}.tmp.{}", unsafe { sys::getpid() }));
    let temporary_c = cstring_path(&temporary)?;
    let descriptor = unsafe {
        sys::open(
            temporary_c.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600 as c_int,
        )
    };
    if descriptor < 0 {
        let errno = errno_now();
        return Err(system_from_errno(
            errno,
            format!("创建状态临时文件 {}", temporary.display()),
        ));
    }

    let result = (|| -> Result<(), SandboxError> {
        let bytes = content.as_bytes();
        let mut cursor = 0_usize;
        while cursor < bytes.len() {
            let written = unsafe {
                sys::write(
                    descriptor,
                    bytes[cursor..].as_ptr().cast::<c_void>(),
                    bytes.len() - cursor,
                )
            };
            if written < 0 {
                let errno = errno_now();
                return Err(system_from_errno(
                    errno,
                    format!("写入状态临时文件 {}", temporary.display()),
                ));
            }
            if written == 0 {
                return Err(SandboxError::runtime(format!(
                    "写入状态文件返回 0 字节: {}",
                    temporary.display()
                )));
            }
            cursor += written as usize;
        }
        if unsafe { sys::fsync(descriptor) } != 0 {
            let errno = errno_now();
            return Err(system_from_errno(
                errno,
                format!("同步状态临时文件 {}", temporary.display()),
            ));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = unsafe { sys::close(descriptor) };
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }

    if unsafe { sys::close(descriptor) } != 0 {
        let errno = errno_now();
        let _ = fs::remove_file(&temporary);
        return Err(system_from_errno(
            errno,
            format!("关闭状态临时文件 {}", temporary.display()),
        ));
    }

    let target_c = cstring_path(target)?;
    if unsafe { sys::rename(temporary_c.as_ptr(), target_c.as_ptr()) } != 0 {
        let errno = errno_now();
        return Err(system_from_errno(
            errno,
            format!("重命名状态临时文件 {}", temporary.display()),
        ));
    }
    Ok(())
}

pub fn write_state_cgroup_id(name: &str, cgroup_id: u64) -> Result<(), SandboxError> {
    validate_sandbox_name(name)?;
    if cgroup_id == 0 {
        return Err(SandboxError::invalid_argument("cgroup ID 不能为 0"));
    }
    fs::create_dir_all(K_STATE_DIRECTORY)
        .map_err(|error| SandboxError::from_io("创建 sandbox 状态目录", error))?;
    write_atomic(&cgroup_state_path(name), &format!("{cgroup_id}\n"))
}

fn parse_state_u64(bytes: &[u8]) -> Option<u64> {
    let mut index = 0_usize;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'+' {
        index += 1;
    }
    let start = index;
    let mut value = 0_u64;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(bytes[index] - b'0'))?;
        index += 1;
    }
    if index == start {
        return None;
    }
    Some(value)
}

pub fn read_state_cgroup_id(name: &str) -> Result<u64, SandboxError> {
    validate_sandbox_name(name)?;
    let path = cgroup_state_path(name);
    let parsed = (|| -> Option<u64> {
        let mut file = fs::File::open(path).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        parse_state_u64(&bytes)
    })();
    match parsed {
        Some(value) if value != 0 => Ok(value),
        _ => Err(SandboxError::runtime(format!(
            "缺少有效 cgroup ID 状态: {name}"
        ))),
    }
}

pub fn state_exists(name: &str) -> Result<bool, SandboxError> {
    validate_sandbox_name(name)?;
    let path = cgroup_state_path(name);
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::ENOTDIR)
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(SandboxError::from_io("读取 sandbox 状态", error)),
    }
}

pub fn remove_state(name: &str) -> Result<(), SandboxError> {
    validate_sandbox_name(name)?;
    let _ = remove_path_if_exists(&cgroup_state_path(name), "删除 sandbox cgroup 状态")?;
    Ok(())
}

pub fn remove_all_state() -> Result<(), SandboxError> {
    let entries = match fs::read_dir(K_STATE_DIRECTORY) {
        Ok(entries) => entries,
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
        Err(error) => return Err(SandboxError::from_io("读取 sandbox 状态目录", error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| SandboxError::from_io("遍历 sandbox 状态目录", error))?;
        let filename = entry.file_name().to_string_lossy().into_owned();
        if filename.starts_with("cgroup_id_") {
            let _ = remove_path_if_exists(&entry.path(), "删除 sandbox 状态")?;
        }
    }
    let _ = remove_path_if_exists(Path::new(K_STATE_DIRECTORY), "删除 sandbox 状态目录")?;
    Ok(())
}

pub fn state_names() -> Result<Vec<String>, SandboxError> {
    let entries = match fs::read_dir(K_STATE_DIRECTORY) {
        Ok(entries) => entries,
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(Vec::new()),
        Err(error) => return Err(SandboxError::from_io("读取 sandbox 状态目录", error)),
    };
    let prefix = "cgroup_id_";
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| SandboxError::from_io("遍历 sandbox 状态目录", error))?;
        let filename = entry.file_name().to_string_lossy().into_owned();
        if !filename.starts_with(prefix) || filename.len() == prefix.len() {
            continue;
        }
        let name = &filename[prefix.len()..];
        if validate_sandbox_name(name).is_err() {
            continue;
        }
        names.push(name.to_string());
    }
    names.sort();
    Ok(names)
}

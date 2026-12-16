use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::error::SandboxError;

pub fn cstring_path(path: &Path) -> Result<CString, SandboxError> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| SandboxError::runtime("路径包含空字节"))
}

pub fn cstring_str(value: &str) -> Result<CString, SandboxError> {
    CString::new(value.as_bytes()).map_err(|_| SandboxError::runtime("路径包含空字节"))
}

pub fn write_file(path: &Path, value: &str) -> Result<(), SandboxError> {
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.write_all(value.as_bytes())?;
        Ok(())
    })();
    if result.is_err() {
        return Err(SandboxError::runtime(format!(
            "无法写入 {}",
            path.display()
        )));
    }
    Ok(())
}

pub fn try_write(path: &Path, value: &str) -> bool {
    write_file(path, value).is_ok()
}

pub fn read_line(path: &Path) -> Result<String, SandboxError> {
    let bytes = fs::read(path)
        .map_err(|_| SandboxError::runtime(format!("无法读取 {}", path.display())))?;
    if bytes.is_empty() {
        return Err(SandboxError::runtime(format!(
            "无法读取 {}",
            path.display()
        )));
    }
    let end = bytes
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

pub fn remove_path_if_exists(path: &Path, operation: &str) -> Result<bool, SandboxError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::ENOTDIR)
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(SandboxError::from_io(operation, error)),
    };
    let result = if metadata.is_dir() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(error) => Err(SandboxError::from_io(operation, error)),
    }
}

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::constants::{K_CGROUP_PREFIX, K_CGROUP_ROOT};
use crate::error::{SandboxError, system_from_errno};
use crate::fsutil::{read_line, try_write, write_file};
use crate::sys;

pub fn validate_sandbox_name(name: &str) -> Result<(), SandboxError> {
    if name.is_empty() || name.len() > 128 || name == "." || name == ".." {
        return Err(SandboxError::invalid_argument("非法 sandbox 名称"));
    }
    for byte in name.bytes() {
        if !byte.is_ascii_alphanumeric() && byte != b'_' && byte != b'-' && byte != b'.' {
            return Err(SandboxError::invalid_argument(
                "sandbox 名称只能包含字母、数字、_、-、.",
            ));
        }
    }
    Ok(())
}

fn path_for(name: &str) -> Result<PathBuf, SandboxError> {
    validate_sandbox_name(name)?;
    Ok(Path::new(K_CGROUP_ROOT).join(format!("{K_CGROUP_PREFIX}{name}")))
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT) | Some(libc::ENOTDIR)
    )
}

fn path_exists(path: &Path) -> Result<bool, SandboxError> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(SandboxError::from_io(
            &format!("读取 {}", path.display()),
            error,
        )),
    }
}

fn is_directory_path(path: &Path) -> Result<bool, SandboxError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(SandboxError::from_io(
            &format!("读取 {}", path.display()),
            error,
        )),
    }
}

fn parse_pid_stream(bytes: &[u8]) -> Vec<i32> {
    let mut processes = Vec::new();
    let mut index = 0_usize;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let start = index;
        if bytes[index] == b'+' || bytes[index] == b'-' {
            index += 1;
        }
        let digits_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == digits_start {
            break;
        }
        let text = match std::str::from_utf8(&bytes[start..index]) {
            Ok(text) => text,
            Err(_) => break,
        };
        let Ok(value) = text.parse::<i64>() else {
            break;
        };
        if value < i64::from(i32::MIN) || value > i64::from(i32::MAX) {
            break;
        }
        processes.push(value as i32);
    }
    processes
}

fn event_is(cgroup: &Path, expected: &str, expected_value: i32) -> bool {
    let Ok(bytes) = fs::read(cgroup.join("cgroup.events")) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let mut tokens = text.split_ascii_whitespace();
    while let Some(name) = tokens.next() {
        let Some(value_text) = tokens.next() else {
            break;
        };
        let Ok(value) = value_text.parse::<i32>() else {
            break;
        };
        if name == expected {
            return value == expected_value;
        }
    }
    false
}

fn collect_processes_recursive(
    directory: &Path,
    processes: &mut Vec<i32>,
) -> Result<(), SandboxError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied || is_missing(&error) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(SandboxError::from_io(
                &format!("遍历 {}", directory.display()),
                error,
            ));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) => {
                return Err(SandboxError::from_io(
                    &format!("遍历 {}", directory.display()),
                    error,
                ));
            }
        };
        let path = entry.path();
        if entry.file_name() == OsStr::new("cgroup.procs")
            && let Ok(bytes) = fs::read(&path)
        {
            processes.extend(parse_pid_stream(&bytes));
        }
        let is_directory = match entry.file_type() {
            Ok(file_type) => file_type.is_dir(),
            Err(_) => fs::metadata(&path)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false),
        };
        if is_directory {
            paths.push(path);
        }
    }
    for path in paths {
        collect_processes_recursive(&path, processes)?;
    }
    Ok(())
}

fn collect_processes(cgroup: &Path) -> Result<Vec<i32>, SandboxError> {
    let mut processes = Vec::new();
    collect_processes_recursive(cgroup, &mut processes)?;
    Ok(processes)
}

fn wait_until_empty(cgroup: &Path, attempts: usize) -> Result<(), SandboxError> {
    for _ in 0..attempts {
        if !path_exists(cgroup)? || event_is(cgroup, "populated", 0) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn kill_processes(cgroup: &Path) -> Result<(), SandboxError> {
    if try_write(&cgroup.join("cgroup.freeze"), "1") {
        for _ in 0..20 {
            if event_is(cgroup, "frozen", 1) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    if try_write(&cgroup.join("cgroup.kill"), "1") {
        wait_until_empty(cgroup, 50)?;
    }
    for process in collect_processes(cgroup)? {
        let _ = unsafe { sys::kill(process, libc::SIGKILL) };
    }
    wait_until_empty(cgroup, 20)
}

fn collect_child_directories(
    directory: &Path,
    children: &mut Vec<PathBuf>,
) -> Result<(), SandboxError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied || is_missing(&error) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(SandboxError::from_io(
                &format!("遍历 {}", directory.display()),
                error,
            ));
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(error) => {
                return Err(SandboxError::from_io(
                    &format!("遍历 {}", directory.display()),
                    error,
                ));
            }
        };
        let path = entry.path();
        let is_directory = match entry.file_type() {
            Ok(file_type) => file_type.is_dir(),
            Err(_) => fs::metadata(&path)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false),
        };
        if is_directory {
            children.push(path.clone());
            collect_child_directories(&path, children)?;
        }
    }
    Ok(())
}

fn remove_children(cgroup: &Path) -> Result<(), SandboxError> {
    let mut children = Vec::new();
    collect_child_directories(cgroup, &mut children)?;
    for child in children.iter().rev() {
        let _ = fs::remove_dir(child);
    }
    Ok(())
}

fn command_line(process: i32) -> String {
    let path = format!("/proc/{process}/cmdline");
    let Ok(mut bytes) = fs::read(path) else {
        return "(已退出)".to_string();
    };
    for byte in &mut bytes {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn parse_stoull_prefix(text: &str) -> Result<u64, SandboxError> {
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    let mut negative = false;
    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
        negative = bytes[index] == b'-';
        index += 1;
    }
    let start = index;
    let mut value = 0_u64;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        let digit = u64::from(bytes[index] - b'0');
        value = value
            .checked_mul(10)
            .and_then(|current| current.checked_add(digit))
            .ok_or_else(|| SandboxError::runtime("stoull"))?;
        index += 1;
    }
    if index == start {
        return Err(SandboxError::invalid_argument("stoull"));
    }
    if negative {
        value = 0_u64.wrapping_sub(value);
    }
    Ok(value)
}

pub fn cgroup_exists(name: &str) -> Result<bool, SandboxError> {
    is_directory_path(&path_for(name)?)
}

pub fn cgroup_id(name: &str) -> Result<u64, SandboxError> {
    let path = path_for(name)?;
    match fs::metadata(&path) {
        Ok(metadata) => Ok(metadata.ino()),
        Err(error) => {
            if let Some(errno) = error.raw_os_error() {
                return Err(system_from_errno(
                    errno,
                    format!("读取 cgroup ID: {}", path.display()),
                ));
            }
            Err(SandboxError::from_io(
                &format!("读取 cgroup ID: {}", path.display()),
                error,
            ))
        }
    }
}

pub fn mount_namespace_of(process: i32) -> Result<u64, SandboxError> {
    if process <= 0 {
        return Err(SandboxError::invalid_argument(format!(
            "PID 非法: {process}"
        )));
    }
    let path = format!("/proc/{process}/ns/mnt");
    match fs::metadata(&path) {
        Ok(metadata) => Ok(metadata.ino()),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Err(SandboxError::runtime(
            format!("进程不存在，无法读取 mount namespace: PID {process}"),
        )),
        Err(error) => {
            if let Some(errno) = error.raw_os_error() {
                Err(system_from_errno(
                    errno,
                    format!("读取 mount namespace: {path}"),
                ))
            } else {
                Err(SandboxError::from_io(
                    &format!("读取 mount namespace: {path}"),
                    error,
                ))
            }
        }
    }
}

pub fn user_namespace_of(process: i32) -> Result<u64, SandboxError> {
    if process <= 0 {
        return Err(SandboxError::invalid_argument(format!(
            "PID 非法: {process}"
        )));
    }
    let path = format!("/proc/{process}/ns/user");
    let inode = match fs::metadata(&path) {
        Ok(metadata) => metadata.ino(),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
            return Err(SandboxError::runtime(format!(
                "进程不存在，无法读取 user namespace: PID {process}"
            )));
        }
        Err(error) => {
            if let Some(errno) = error.raw_os_error() {
                return Err(system_from_errno(
                    errno,
                    format!("读取 user namespace: {path}"),
                ));
            }
            return Err(SandboxError::from_io(
                &format!("读取 user namespace: {path}"),
                error,
            ));
        }
    };
    if inode == 0 {
        return Err(SandboxError::runtime(format!(
            "user namespace inode 为 0: PID {process}"
        )));
    }
    Ok(inode)
}

pub fn create_cgroup(name: &str, cpu_count: u64, memory_bytes: u64) -> Result<u64, SandboxError> {
    let path = path_for(name)?;
    if path_exists(&path)? {
        return Err(SandboxError::runtime(format!("sandbox 已存在: {name}")));
    }

    let _ = try_write(
        &Path::new(K_CGROUP_ROOT).join("cgroup.subtree_control"),
        "+cpu +memory",
    );
    fs::create_dir_all(&path).map_err(|error| SandboxError::from_io("创建 cgroup", error))?;
    let result = (|| -> Result<u64, SandboxError> {
        if cpu_count != 0 {
            if cpu_count > u64::MAX / 100000 {
                return Err(SandboxError::invalid_argument("CPU 数量过大"));
            }
            write_file(
                &path.join("cpu.max"),
                &format!("{} 100000", cpu_count * 100000),
            )?;
        }
        if memory_bytes != 0 {
            write_file(&path.join("memory.max"), &memory_bytes.to_string())?;
            if path_exists(&path.join("memory.swap.max"))? {
                write_file(&path.join("memory.swap.max"), "0")?;
            }
        }
        cgroup_id(name)
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir(&path);
        return Err(error);
    }
    result
}

pub fn join_cgroup(name: &str, process: i32) -> Result<(), SandboxError> {
    if process <= 0 || !is_directory_path(Path::new(&format!("/proc/{process}")))? {
        return Err(SandboxError::invalid_argument(format!(
            "PID 不存在: {process}"
        )));
    }
    let path = path_for(name)?;
    if !is_directory_path(&path)? {
        return Err(SandboxError::runtime(format!("sandbox 不存在: {name}")));
    }
    write_file(&path.join("cgroup.procs"), &process.to_string())
}

pub fn destroy_cgroup(name: &str) -> Result<(), SandboxError> {
    let path = path_for(name)?;
    if !is_directory_path(&path)? {
        return Ok(());
    }
    kill_processes(&path)?;
    remove_children(&path)?;
    let _ = crate::fsutil::remove_path_if_exists(&path, "删除 cgroup")?;
    Ok(())
}

pub fn cgroup_names() -> Result<Vec<String>, SandboxError> {
    let mut names = Vec::new();
    let entries = fs::read_dir(K_CGROUP_ROOT)
        .map_err(|error| SandboxError::from_io("读取 cgroup 根目录", error))?;
    for entry in entries {
        let entry = entry.map_err(|error| SandboxError::from_io("遍历 cgroup 根目录", error))?;
        let is_directory = is_directory_path(&entry.path())?;
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        let Some(name) = filename.strip_prefix(K_CGROUP_PREFIX) else {
            continue;
        };
        if is_directory {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

pub fn show_cgroup_status(name: &str, output: &mut dyn Write) -> Result<(), SandboxError> {
    let path = path_for(name)?;
    if !is_directory_path(&path)? {
        return Err(SandboxError::runtime(format!("sandbox 不存在: {name}")));
    }

    let cpu = read_line(&path.join("cpu.max"))?;
    let limit = read_line(&path.join("memory.max"))?;
    let usage = read_line(&path.join("memory.current"))?;
    let _ = writeln!(output, "=== 沙盒: {name} ===");
    let _ = writeln!(output, "cgroup: v2");
    let _ = writeln!(output);
    let _ = writeln!(output, "--- CPU ---");
    let _ = writeln!(output, "{cpu}");
    let _ = writeln!(output);
    let _ = writeln!(output, "--- 内存 ---");
    if limit == "max" {
        let _ = writeln!(output, "  limit:  不限");
    } else {
        let bytes = parse_stoull_prefix(&limit)?;
        let _ = writeln!(output, "  limit:  {limit} bytes ({}M)", bytes / 1024 / 1024);
    }
    let _ = writeln!(output, "  usage:  {usage} bytes");
    let _ = writeln!(output);
    Ok(())
}

pub fn show_cgroup_processes(name: &str, output: &mut dyn Write) -> Result<(), SandboxError> {
    let path = path_for(name)?;
    let processes_path = path.join("cgroup.procs");
    let mut file = fs::File::open(&processes_path)
        .map_err(|_| SandboxError::runtime(format!("无法读取 {}", processes_path.display())))?;
    let mut bytes = Vec::new();
    let _ = std::io::Read::read_to_end(&mut file, &mut bytes);
    let processes = parse_pid_stream(&bytes);
    if processes.is_empty() {
        let _ = writeln!(output, "  (空)");
    } else {
        for process in processes {
            let _ = writeln!(output, "  PID {}  {}", process, command_line(process));
        }
    }
    Ok(())
}

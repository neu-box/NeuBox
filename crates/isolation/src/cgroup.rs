use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::host::{Platform, lexically_normalize};

pub(crate) fn path(platform: &Platform, name: &str) -> PathBuf {
    platform.cgroup_path(name)
}

#[allow(dead_code)]
pub(crate) fn list_names(platform: &Platform) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(entries) = fs::read_dir(&platform.cgroup_root) else {
        return names;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        let Some(name) = text.strip_prefix("sandbox_") else {
            continue;
        };
        let entry_path = entry.path();
        if fs::metadata(&entry_path)
            .map(|meta| meta.is_dir())
            .unwrap_or(false)
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    names
}

fn read_pids_recursive(root: &Path, directory: &Path, pids: &mut BTreeSet<i64>) -> io::Result<()> {
    let procs_path = directory.join("cgroup.procs");
    match fs::read_to_string(&procs_path) {
        Ok(contents) => {
            for raw_line in contents.lines() {
                let raw = raw_line.trim();
                if raw.is_empty() {
                    continue;
                }
                let pid = raw.parse::<i64>().map_err(|_| {
                    io::Error::new(
                        ErrorKind::InvalidData,
                        format!("{} 包含非法 PID: {raw:?}", procs_path.display()),
                    )
                })?;
                if pid > 0 {
                    pids.insert(pid);
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !root.is_dir() {
                return Ok(());
            }
            if !directory.is_dir() {
                return Ok(());
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    }

    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            read_pids_recursive(root, &entry.path(), pids)?;
        }
    }
    Ok(())
}

pub(crate) fn read_snapshot(
    platform: &Platform,
    name: &str,
) -> io::Result<Option<(Vec<i64>, bool)>> {
    let root = path(platform, name);
    if !root.is_dir() {
        return Ok(None);
    }
    let mut pid_set = BTreeSet::new();
    read_pids_recursive(&root, &root, &mut pid_set)?;
    let mut pids: Vec<i64> = pid_set.into_iter().collect();
    if !root.is_dir() {
        return Ok(None);
    }

    let mut populated = !pids.is_empty();
    let events_path = root.join("cgroup.events");
    match fs::read_to_string(&events_path) {
        Ok(contents) => {
            let mut events = HashMap::new();
            for line in contents.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 2 {
                    events.insert(parts[0].to_string(), parts[1].to_string());
                }
            }
            if let Some(value) = events.get("populated") {
                match value.as_str() {
                    "0" => populated = false,
                    "1" => populated = true,
                    other => {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!("{} 包含非法 populated 值: {other:?}", events_path.display()),
                        ));
                    }
                }
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if !root.is_dir() {
                return Ok(None);
            }
        }
        Err(err) => return Err(err),
    }

    if populated {
        let mut refreshed = BTreeSet::new();
        read_pids_recursive(&root, &root, &mut refreshed)?;
        if !root.is_dir() {
            return Ok(None);
        }
        pids = refreshed.into_iter().collect();
    } else {
        pids.clear();
    }
    Ok(Some((pids, populated)))
}

fn normalize_cgroup_target(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            normal => stack.push(normal),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

pub(crate) fn move_pid(platform: &Platform, pid: i64, cgroup_path: &str) -> bool {
    if pid <= 0 {
        eprintln!("迁移 cgroup 失败: PID 必须为正整数 ({pid})");
        return false;
    }
    let normalized = normalize_cgroup_target(cgroup_path);
    let root = lexically_normalize(platform.cgroup_root.as_path());
    let target_dir = lexically_normalize(
        &platform
            .cgroup_root
            .join(normalized.trim_start_matches('/')),
    );
    if !target_dir.starts_with(&root) {
        eprintln!("拒绝无效 cgroup 路径: {cgroup_path}");
        return false;
    }
    let procs_path = target_dir.join("cgroup.procs");
    if let Err(err) = fs::write(&procs_path, pid.to_string()) {
        eprintln!("将 PID {pid} 迁移到 cgroup {normalized} 失败: {err}");
        return false;
    }

    let proc_cgroup = platform.proc_pid_path(pid, "cgroup");
    let contents = match fs::read_to_string(&proc_cgroup) {
        Ok(contents) => contents,
        Err(err) => {
            eprintln!("将 PID {pid} 迁移到 cgroup {normalized} 失败: {err}");
            return false;
        }
    };
    let mut actual = String::new();
    for line in contents.lines() {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next().unwrap_or("");
        let _controllers = parts.next().unwrap_or("");
        let path_part = parts.next().unwrap_or("");
        if hierarchy == "0" {
            let stripped = path_part.trim_end_matches('/');
            actual = if stripped.is_empty() {
                "/".to_string()
            } else {
                stripped.to_string()
            };
            break;
        }
    }
    let expected = {
        let stripped = normalized.trim_end_matches('/');
        if stripped.is_empty() {
            "/".to_string()
        } else {
            stripped.to_string()
        }
    };
    if actual != expected {
        eprintln!("PID {pid} cgroup 迁移核验失败: expected={expected} actual={actual}");
        return false;
    }
    eprintln!("PID {pid} 已迁移到 cgroup {normalized}");
    true
}

pub(crate) fn hard_kill(platform: &Platform, name: &str, timeout: Duration) -> Result<()> {
    let cg_path = path(platform, name);
    if !cg_path.is_dir() {
        return Ok(());
    }
    let kill_file = cg_path.join("cgroup.kill");
    let kill_written = kill_file.exists() && fs::write(&kill_file, "1").is_ok();
    if !kill_written {
        eprintln!(
            "cgroup.kill 不可用，退回到遍历 PID 发送 SIGKILL: {}",
            cg_path.display()
        );
    }
    let deadline = platform.clock.monotonic() + timeout.as_secs_f64();
    loop {
        if !cg_path.is_dir() {
            return Ok(());
        }
        match read_snapshot(platform, name) {
            Ok(None) => return Ok(()),
            Ok(Some((pids, populated))) => {
                if !populated && pids.is_empty() {
                    return Ok(());
                }
                if !kill_written {
                    for pid in pids {
                        if pid <= 0 {
                            continue;
                        }
                        if let Err(err) = platform.killer.kill(pid, libc::SIGKILL) {
                            eprintln!("向 PID {pid} 发送 SIGKILL 失败: {err}");
                        }
                    }
                }
            }
            Err(err) => {
                eprintln!("读取 cgroup 状态失败: {err}");
            }
        }
        let remaining = deadline - platform.clock.monotonic();
        if remaining <= 0.0 {
            return Err(anyhow!(
                "沙盒 '{name}' 的 cgroup 未在 {}s 内清空",
                timeout.as_secs_f64()
            ));
        }
        platform.clock.sleep(Duration::from_millis(
            50.min((remaining * 1000.0).max(1.0) as u64),
        ));
    }
}

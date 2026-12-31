use crate::Sandbox;
use crate::env::{LD_LIBRARY_PATH, sanitize_ld_library_path};
use crate::log::{TaskLog, result_dict};
use crate::sys::{self, UserInfo};
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const GATE_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const READER_GRACE: Duration = Duration::from_secs(5);

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn choose_target(task: &Value, prefer_target: bool) -> &Value {
    let first = if prefer_target {
        task.get("target")
    } else {
        task.get("target_spec")
    };
    let second = if prefer_target {
        task.get("target_spec")
    } else {
        task.get("target")
    };
    for candidate in [first, second] {
        if let Some(value) = candidate
            && !value.is_null()
            && value.as_object().map(|m| !m.is_empty()).unwrap_or(true)
        {
            return value;
        }
    }
    static EMPTY: Value = Value::Null;
    &EMPTY
}

fn build_environment(
    target: &Value,
    username: &str,
    account: &UserInfo,
) -> Result<BTreeMap<OsString, OsString>, String> {
    let mut env_map: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    if let Some(env_obj) = target.get("env").and_then(Value::as_object) {
        for (key, raw) in env_obj {
            let Some(value) = scalar_string(raw) else {
                return Err(format!("environment value for {key} is not a scalar"));
            };
            env_map.insert(OsString::from(key), OsString::from(value));
        }
    }
    env_map.insert(OsString::from("PYTHONUNBUFFERED"), OsString::from("1"));
    let ld_key = OsString::from(LD_LIBRARY_PATH);
    if let Some(value) = env_map.get(&ld_key).and_then(|v| v.to_str()) {
        match sanitize_ld_library_path(value) {
            Some(cleaned) => {
                env_map.insert(ld_key.clone(), OsString::from(cleaned));
            }
            None => {
                env_map.remove(&ld_key);
            }
        }
    }
    env_map.insert(OsString::from("HOME"), OsString::from(&account.dir));
    env_map.insert(OsString::from("USER"), OsString::from(username));
    env_map.insert(OsString::from("LOGNAME"), OsString::from(username));
    env_map.insert(OsString::from("NEU_BOX_USER"), OsString::from(username));
    env_map.remove(&OsString::from("BASH_ENV"));
    env_map.remove(&OsString::from("ENV"));
    Ok(env_map)
}

struct ScriptFd {
    fd: i32,
}

impl Drop for ScriptFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

fn create_script_fd(command: &str, account: &UserInfo) -> Result<ScriptFd, String> {
    let name = CString::new("neubox-task-script").expect("static name");
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let guard = ScriptFd { fd };
    let bytes = command.as_bytes();
    let mut written = 0usize;
    while written < bytes.len() {
        let rc = unsafe {
            libc::write(
                fd,
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.to_string());
        }
        written += rc as usize;
    }
    if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let current = unsafe { (libc::geteuid(), libc::getegid()) };
    if (account.uid, account.gid) != (current.0, current.1)
        && unsafe { libc::fchown(fd, account.uid, account.gid) } != 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    if unsafe { libc::fchmod(fd, 0o400) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 100) };
    if duplicated < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    unsafe {
        libc::close(fd);
    }
    let mut guard = guard;
    guard.fd = -1;
    Ok(ScriptFd { fd: duplicated })
}

fn build_shell_args(
    task: &Value,
    command: &str,
    command_mode: &str,
    account: &UserInfo,
) -> Result<(Vec<String>, Option<ScriptFd>), String> {
    match command_mode {
        "script" => {
            let script = create_script_fd(command, account)?;
            let path = format!("/proc/self/fd/{}", script.fd);
            Ok((
                vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "kill -STOP \"$$\"; exec /bin/bash -i \"$1\"".to_string(),
                    "neu-box".to_string(),
                    path,
                ],
                Some(script),
            ))
        }
        "argv" => {
            let Some(argv) = task.get("command_argv").and_then(Value::as_array) else {
                return Err("argv 任务缺少 command_argv".to_string());
            };
            if argv.is_empty() {
                return Err("argv 任务缺少 command_argv".to_string());
            }
            let mut args = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "kill -STOP \"$$\"; exec /bin/bash -i -c 'exec \"$@\"' neu-box \"$@\"".to_string(),
                "neu-box".to_string(),
            ];
            for value in argv {
                let Some(text) = value.as_str() else {
                    return Err("command_argv 必须是字符串数组".to_string());
                };
                args.push(text.to_string());
            }
            Ok((args, None))
        }
        "command" => Ok((
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "kill -STOP \"$$\"; exec /bin/bash -i -c \"$1\"".to_string(),
                "neu-box".to_string(),
                command.to_string(),
            ],
            None,
        )),
        other => Err(format!("未知的任务执行模式: {other}")),
    }
}

fn exit_code(status: ExitStatus) -> i64 {
    if let Some(code) = status.code() {
        code as i64
    } else if let Some(signal) = status.signal() {
        -(signal as i64)
    } else {
        -1
    }
}

fn wait_bounded(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn kill_process_group(pgid: i32) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn kill_process(pid: i32) {
    if pid > 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn join_reader_timeout(mut handle: Option<JoinHandle<()>>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let finished = handle.as_ref().is_some_and(|h| h.is_finished());
        if finished {
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn create_output_pipe() -> Result<(File, File, File), String> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let read_file = unsafe { File::from_raw_fd(fds[0]) };
    let dup = unsafe { libc::fcntl(fds[1], libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        let err = std::io::Error::last_os_error().to_string();
        unsafe {
            libc::close(fds[1]);
        }
        drop(read_file);
        return Err(err);
    }
    let write_one = unsafe { File::from_raw_fd(fds[1]) };
    let write_two = unsafe { File::from_raw_fd(dup) };
    Ok((read_file, write_one, write_two))
}

fn spawn_reader(read_file: File, output: Arc<Mutex<String>>, log: Arc<TaskLog>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut file = read_file;
        let mut buffer = [0u8; 4096];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let text = String::from_utf8_lossy(&buffer[..count]).into_owned();
                    {
                        let mut guard = output.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push_str(&text);
                    }
                    let _ = log.write_str(&text);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

fn exception_result(message: &str) -> Value {
    result_dict(
        -1,
        "",
        &format!("Execution error: {message}"),
        false,
        Some("exception"),
    )
}

fn cancelled_result(returncode: i64, stdout: &str) -> Value {
    result_dict(returncode, stdout, "", false, Some("用户手动取消"))
}

fn idle_result(returncode: i64, stdout: &str, hard_kill_ok: bool) -> Value {
    let error = if hard_kill_ok {
        "idle_timeout"
    } else {
        "idle_timeout;hard_kill_failed"
    };
    result_dict(returncode, stdout, "", true, Some(error))
}

pub(crate) fn run_host(
    task: &Value,
    sandbox_name: &str,
    log_path: &Path,
    sandbox: &dyn Sandbox,
    stop: &AtomicU8,
    started: &(dyn Fn() + Sync),
    timeout: Option<Duration>,
) -> Value {
    match stop.load(Ordering::Acquire) {
        1 => return cancelled_result(-1, ""),
        2 => {
            let ok = sandbox.hard_kill(sandbox_name).is_ok();
            return idle_result(124, "", ok);
        }
        _ => {}
    }
    let username = task.get("user_id").and_then(Value::as_str).unwrap_or("");
    if username.trim().is_empty() {
        return result_dict(
            -1,
            "",
            &format!("Unknown user: {username}"),
            false,
            Some("unknown_user"),
        );
    }
    let account = match sys::lookup_user(username) {
        Ok(Some(account)) => account,
        Ok(None) | Err(_) => {
            return result_dict(
                -1,
                "",
                &format!("Unknown user: {username}"),
                false,
                Some("unknown_user"),
            );
        }
    };
    if account.uid == 0 {
        return result_dict(
            -1,
            "",
            "root task user is not allowed",
            false,
            Some("root_user"),
        );
    }
    let Some(command) = task.get("command").and_then(Value::as_str) else {
        return exception_result("task 缺少 command");
    };
    let target = choose_target(task, true);
    let command_mode = match task.get("command_mode") {
        None | Some(Value::Null) => "command",
        Some(Value::String(text)) if text.is_empty() => "command",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return exception_result("command_mode 必须是字符串"),
    };
    let log = match TaskLog::new(log_path) {
        Ok(log) => Arc::new(log),
        Err(err) => return exception_result(&err.to_string()),
    };
    let environment = match build_environment(target, username, &account) {
        Ok(env) => env,
        Err(err) => return exception_result(&err),
    };
    let (shell_args, script_guard) = match build_shell_args(task, command, command_mode, &account) {
        Ok(value) => value,
        Err(err) => return exception_result(&err),
    };
    let script_fd = script_guard.as_ref().map(|script| script.fd);
    if shell_args.iter().any(|arg| arg.contains('\0')) {
        return exception_result("embedded null byte in arguments");
    }
    let (read_file, write_one, write_two) = match create_output_pipe() {
        Ok(pipe) => pipe,
        Err(err) => return exception_result(&err),
    };
    let mut builder = Command::new("/bin/sh");
    builder.args(&shell_args[1..]);
    builder.stdin(Stdio::null());
    builder.stdout(Stdio::from(write_one));
    builder.stderr(Stdio::from(write_two));
    builder.env_clear();
    for (key, value) in &environment {
        builder.env(key, value);
    }
    let workdir = target
        .get("workdir")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(account.dir.as_str());
    builder.current_dir(workdir);
    let current_uid = unsafe { libc::geteuid() };
    let current_gid = unsafe { libc::getegid() };
    let switch = if (account.uid, account.gid) != (current_uid, current_gid) {
        match sys::user_groups(username, account.gid) {
            Ok(groups) => Some((account.uid, account.gid, groups)),
            Err(err) => return exception_result(&err),
        }
    } else {
        None
    };
    unsafe {
        builder.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(fd) = script_fd
                && libc::fcntl(fd, libc::F_SETFD, 0) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if let Some((uid, gid, groups)) = &switch {
                if libc::setgroups(groups.len(), groups.as_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setgid(*gid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::setuid(*uid) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(err) => {
            return result_dict(
                -1,
                "",
                &format!("Execution error: {err}"),
                false,
                Some("exception"),
            );
        }
    };
    drop(builder);
    drop(script_guard);
    let pid = child.id() as i32;
    let gate_deadline = Instant::now() + GATE_TIMEOUT;
    loop {
        let state = sys::process_state(pid);
        if state == "T" || state == "t" {
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return result_dict(
                    -1,
                    "",
                    "sandbox_gate_failed",
                    false,
                    Some("sandbox_gate_failed"),
                );
            }
            Ok(None) => {}
            Err(err) => {
                kill_process_group(pid);
                wait_bounded(&mut child, CONFIRM_TIMEOUT);
                return exception_result(&err.to_string());
            }
        }
        let stop_value = stop.load(Ordering::Acquire);
        if stop_value == 1 {
            kill_process_group(pid);
            let status = wait_bounded(&mut child, CONFIRM_TIMEOUT);
            let code = status.map(exit_code).unwrap_or(-1);
            return cancelled_result(code, "");
        }
        if stop_value == 2 {
            kill_process_group(pid);
            wait_bounded(&mut child, CONFIRM_TIMEOUT);
            let ok = sandbox.hard_kill(sandbox_name).is_ok();
            return idle_result(124, "", ok);
        }
        if Instant::now() >= gate_deadline {
            kill_process_group(pid);
            wait_bounded(&mut child, CONFIRM_TIMEOUT);
            return exception_result("sandbox gate timeout");
        }
        thread::sleep(POLL_INTERVAL);
    }
    if sandbox.join(sandbox_name, pid).is_err() {
        kill_process_group(pid);
        wait_bounded(&mut child, CONFIRM_TIMEOUT);
        return result_dict(
            -1,
            "",
            "sandbox_join_failed",
            false,
            Some("sandbox_join_failed"),
        );
    }
    let stop_value = stop.load(Ordering::Acquire);
    if stop_value != 0 {
        kill_process_group(pid);
        let status = wait_bounded(&mut child, CONFIRM_TIMEOUT);
        if stop_value == 2 {
            let ok = sandbox.hard_kill(sandbox_name).is_ok();
            return idle_result(124, "", ok);
        }
        let code = status.map(exit_code).unwrap_or(-1);
        return cancelled_result(code, "");
    }
    if unsafe { libc::kill(pid, libc::SIGCONT) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            wait_bounded(&mut child, CONFIRM_TIMEOUT);
            return result_dict(
                -1,
                "",
                "sandbox_join_failed",
                false,
                Some("sandbox_join_failed"),
            );
        }
        kill_process_group(pid);
        wait_bounded(&mut child, CONFIRM_TIMEOUT);
        return exception_result(&err.to_string());
    }
    let started_mono = Instant::now();
    started();
    let deadline = timeout.map(|duration| started_mono + duration);
    let output = Arc::new(Mutex::new(String::new()));
    let reader = spawn_reader(read_file, output.clone(), log);
    let mut reader = Some(reader);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = exit_code(status);
                let hard_kill_ok = sandbox.hard_kill(sandbox_name).is_ok();
                let grace = if hard_kill_ok {
                    READER_GRACE
                } else {
                    Duration::from_secs(1)
                };
                join_reader_timeout(reader.take(), grace);
                let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return result_dict(code, &stdout, "", false, None);
            }
            Ok(None) => {}
            Err(err) => {
                kill_process_group(pid);
                wait_bounded(&mut child, CONFIRM_TIMEOUT);
                join_reader_timeout(reader.take(), Duration::from_secs(1));
                return result_dict(
                    -1,
                    "",
                    &format!("Execution error: {err}"),
                    false,
                    Some("exception"),
                );
            }
        }
        let stop_value = stop.load(Ordering::Acquire);
        if stop_value == 1 {
            kill_process_group(pid);
            let status = wait_bounded(&mut child, CONFIRM_TIMEOUT);
            let hard_kill_ok = sandbox.hard_kill(sandbox_name).is_ok();
            let grace = if hard_kill_ok {
                READER_GRACE
            } else {
                Duration::from_secs(1)
            };
            join_reader_timeout(reader.take(), grace);
            let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let code = status.map(exit_code).unwrap_or(-1);
            return cancelled_result(code, &stdout);
        }
        if stop_value == 2 {
            let hard_kill_ok = sandbox.hard_kill(sandbox_name).is_ok();
            let confirm_deadline = Instant::now() + CONFIRM_TIMEOUT;
            let mut exited = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
                if Instant::now() >= confirm_deadline {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
            if !hard_kill_ok || !exited {
                drop(reader.take());
                let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return idle_result(124, &stdout, false);
            }
            join_reader_timeout(reader.take(), READER_GRACE);
            let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return idle_result(124, &stdout, true);
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            let hard_kill_ok = sandbox.hard_kill(sandbox_name).is_ok();
            if let Ok(None) = child.try_wait() {
                kill_process(pid);
            }
            wait_bounded(&mut child, CONFIRM_TIMEOUT);
            join_reader_timeout(reader.take(), READER_GRACE);
            let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let error = if hard_kill_ok {
                "execution_timeout".to_string()
            } else {
                "execution_timeout;hard_kill_failed".to_string()
            };
            return result_dict(124, &stdout, "", true, Some(&error));
        }
        if stop_value == 3 {
            let killed = sandbox.hard_kill(sandbox_name).is_ok();
            if !killed && let Ok(None) = child.try_wait() {
                kill_process(pid);
            }
            let status = wait_bounded(&mut child, CONFIRM_TIMEOUT);
            join_reader_timeout(reader.take(), READER_GRACE);
            let stdout = output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(status) = status else {
                return result_dict(-1, &stdout, "", false, Some("preemption_unconfirmed"));
            };
            // Normal exit can race with the scheduler's request. Never replay it.
            let error = (status.signal() == Some(libc::SIGKILL)).then_some(if killed {
                "preempted"
            } else {
                "preemption_failed"
            });
            return result_dict(exit_code(status), &stdout, "", false, error);
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod fd_tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn script_fd_is_high_cloexec_and_closed_on_drop() {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let account = UserInfo {
            uid,
            gid,
            dir: "/tmp".to_string(),
        };
        let content = "printf test\n";
        let guard = create_script_fd(content, &account).unwrap();
        assert!(guard.fd >= 100);
        let flags = unsafe { libc::fcntl(guard.fd, libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::fstat(guard.fd, &mut stat) }, 0);
        assert_eq!(stat.st_size as usize, content.len());
        let raw = guard.fd;
        drop(guard);
        let after = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert_eq!(after, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
    }

    #[test]
    fn output_pipe_fds_are_cloexec() {
        let (read_file, write_one, write_two) = create_output_pipe().unwrap();
        for file in [&read_file, &write_one, &write_two] {
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0);
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }
}

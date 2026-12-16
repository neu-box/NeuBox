use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::output::OutputSink;

pub const PROTOCOL_VERSION: i64 = 1;
pub const PHASE_PREPARE: &str = "prepare";
pub const PHASE_EXEC: &str = "exec";
pub const STATUS_OK: &str = "ok";
pub const STATUS_SKIP: &str = "skip";
pub const STATUS_DENY: &str = "deny";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 << 10;
const WAIT_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub subcommand: String,
    pub bundle: String,
    pub process: String,
    pub hook: String,
    pub hook_phase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hook {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub phase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub phase: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subcommand: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bundle: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub process: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<Hook>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub changed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

pub fn phase_for(subcommand: &str) -> &'static str {
    if subcommand == "exec" {
        PHASE_EXEC
    } else {
        PHASE_PREPARE
    }
}

pub const DISABLED: &str = "none";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Decision {
    pub skipped: bool,
    pub changed: bool,
}

#[derive(Clone)]
pub struct Executor {
    pub path: String,
    pub timeout: Duration,
    pub stderr: Option<OutputSink>,
}

pub fn enabled(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty() && path != DISABLED
}

pub fn validate_path(path: &str) -> Result<(), String> {
    let path = path.trim();
    if !std::path::Path::new(path).is_absolute() {
        return Err(format!(
            "驱动处理程序必须是绝对路径：{:?}（或用 {:?} 显式停用）",
            path, DISABLED
        ));
    }
    let info =
        fs::metadata(path).map_err(|error| format!("驱动处理程序 {:?} 不可用：{}", path, error))?;
    if !info.is_file() {
        return Err(format!("驱动处理程序 {:?} 不是普通文件", path));
    }
    if info.permissions().mode() & 0o111 == 0 {
        return Err(format!("驱动处理程序 {:?} 没有可执行位", path));
    }
    Ok(())
}

impl Executor {
    pub fn call(&self, spec: &Spec) -> Result<Decision, String> {
        if !enabled(&self.path) {
            return Err("没有配置驱动处理程序".to_string());
        }
        validate_path(&self.path)?;

        let phase = phase_for(&spec.subcommand);
        let request = Request {
            version: PROTOCOL_VERSION,
            phase: phase.to_string(),
            subcommand: spec.subcommand.clone(),
            bundle: if phase == PHASE_PREPARE {
                spec.bundle.clone()
            } else {
                String::new()
            },
            process: if phase == PHASE_EXEC {
                spec.process.clone()
            } else {
                String::new()
            },
            hook: Some(Hook {
                path: spec.hook.clone(),
                phase: spec.hook_phase.clone(),
            }),
        };
        let payload = serde_json::to_vec(&request)
            .map_err(|error| format!("序列化 {} 阶段的请求：{}", phase, error))?;
        let mut stdin_payload = payload;
        stdin_payload.push(b'\n');

        let timeout = if self.timeout.is_zero() {
            DEFAULT_TIMEOUT
        } else {
            self.timeout
        };

        let mut command = Command::new(&self.path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if self.stderr.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        command.process_group(0);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Err(format!(
                    "驱动处理程序 {} 在 {} 阶段失败：{}{}",
                    self.path,
                    phase,
                    error,
                    self.stderr_hint()
                ));
            }
        };
        let pid = child.id() as i32;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&stdin_payload);
        }

        let output_buffer = Arc::new(Mutex::new(Vec::new()));
        let overflow = Arc::new(AtomicBool::new(false));
        let (stdout_tx, stdout_rx) = mpsc::channel();

        let stdout_pipe = child.stdout.take();
        let stdout_buffer = Arc::clone(&output_buffer);
        let stdout_overflow = Arc::clone(&overflow);
        let stdout_handle = stdout_pipe.map(|mut reader| {
            std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if !stdout_overflow.load(Ordering::SeqCst) {
                                let mut buffer =
                                    stdout_buffer.lock().unwrap_or_else(|e| e.into_inner());
                                let remaining = MAX_RESPONSE_BYTES.saturating_sub(buffer.len());
                                if n > remaining {
                                    if remaining > 0 {
                                        buffer.extend_from_slice(&chunk[..remaining]);
                                    }
                                    stdout_overflow.store(true, Ordering::SeqCst);
                                } else {
                                    buffer.extend_from_slice(&chunk[..n]);
                                }
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = stdout_tx.send(());
            })
        });

        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_handle = match (child.stderr.take(), self.stderr.clone()) {
            (Some(mut reader), Some(sink)) => Some(std::thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                let mut sink = sink;
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let _ = sink.write_all(&chunk[..n]);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = stderr_tx.send(());
            })),
            _ => None,
        };

        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let mut overflowed = false;
        let mut wait_error: Option<String> = None;
        let mut exit_status = None;

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    wait_error = Some(error.to_string());
                    break;
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                kill_process_group(pid);
                break;
            }
            if overflow.load(Ordering::SeqCst) {
                overflowed = true;
                kill_process_group(pid);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        if timed_out || overflowed || (exit_status.is_none() && wait_error.is_none()) {
            let _ = wait_for_child_after_kill(&mut child);
        }

        let wait_deadline = Instant::now() + WAIT_DELAY;
        wait_thread(
            stdout_handle,
            &stdout_rx,
            &wait_deadline,
            pid,
            overflowed || timed_out,
        );
        wait_thread(
            stderr_handle,
            &stderr_rx,
            &wait_deadline,
            pid,
            overflowed || timed_out,
        );

        if timed_out {
            return Err(format!(
                "驱动处理程序 {} 在 {} 阶段超时（{}）：容器不会启动",
                self.path,
                phase,
                format_duration(timeout)
            ));
        }
        if overflowed || overflow.load(Ordering::SeqCst) {
            return Err(format!(
                "驱动处理程序 {} 在 {} 阶段的 stdout 超过 {} 字节：stdout 是协议通道，日志应写 stderr",
                self.path, phase, MAX_RESPONSE_BYTES
            ));
        }

        let run_error = if let Some(error) = wait_error {
            Some(error)
        } else if let Some(status) = exit_status {
            if status.success() {
                None
            } else {
                Some(format_exit_status(status))
            }
        } else {
            Some("进程未正常退出".to_string())
        };

        if let Some(error) = run_error {
            return Err(format!(
                "驱动处理程序 {} 在 {} 阶段失败：{}{}",
                self.path,
                phase,
                error,
                self.stderr_hint()
            ));
        }

        let raw = output_buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let response = parse_response(&raw).map_err(|error| {
            format!(
                "驱动处理程序 {} 在 {} 阶段的答复无法使用：{}",
                self.path, phase, error
            )
        })?;
        match response.status.as_str() {
            STATUS_OK => Ok(Decision {
                skipped: false,
                changed: response.changed,
            }),
            STATUS_SKIP => Ok(Decision {
                skipped: true,
                changed: false,
            }),
            STATUS_DENY => {
                let mut reason = response.reason.trim().to_string();
                if reason.is_empty() {
                    reason = "驱动处理程序没有给出原因".to_string();
                }
                Err(format!(
                    "驱动处理程序 {} 拒绝了这个容器的 {}：{}",
                    self.path, phase, reason
                ))
            }
            other => Err(format!(
                "驱动处理程序 {} 在 {} 阶段返回了不认识的 status {:?}（可选：ok/skip/deny）",
                self.path, phase, other
            )),
        }
    }

    fn stderr_hint(&self) -> String {
        let Some(sink) = &self.stderr else {
            return String::new();
        };
        let Some(buffer) = sink.buffer_hint() else {
            return String::new();
        };
        if buffer.is_empty() {
            return String::new();
        }
        format!("（handler stderr：{}）", truncate(&buffer))
    }
}

fn kill_process_group(pid: i32) {
    let result = unsafe { libc::kill(-pid, libc::SIGKILL) };
    if result != 0 {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn wait_for_child_after_kill(child: &mut std::process::Child) -> Result<(), String> {
    use wait_timeout::ChildExt;
    match child.wait_timeout(Duration::from_secs(2)) {
        Ok(Some(_)) | Ok(None) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn wait_thread(
    handle: Option<std::thread::JoinHandle<()>>,
    rx: &mpsc::Receiver<()>,
    deadline: &Instant,
    pid: i32,
    already_killed: bool,
) {
    if handle.is_none() {
        return;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(()) => {
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
        Err(_) => {
            if !already_killed {
                kill_process_group(pid);
            }
            let _ = rx.recv_timeout(Duration::from_millis(200));
            drop(handle);
        }
    }
}

fn format_exit_status(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        format!("exit status {}", code)
    } else if let Some(signal) = status.signal() {
        format!("signal: {}", signal)
    } else {
        "exit status unknown".to_string()
    }
}

fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if duration.subsec_nanos() == 0 {
        format!("{}s", duration.as_secs())
    } else if duration.as_secs() == 0 && millis > 0 {
        format!("{}ms", millis)
    } else {
        format!("{}s", duration.as_secs_f64())
    }
}

pub fn parse_response(raw: &[u8]) -> Result<Response, String> {
    let mut trimmed = raw;
    while let Some((first, rest)) = trimmed.split_first() {
        if first.is_ascii_whitespace() {
            trimmed = rest;
        } else {
            let _ = first;
            break;
        }
    }
    while let Some((last, rest)) = trimmed.split_last() {
        if last.is_ascii_whitespace() {
            trimmed = rest;
        } else {
            break;
        }
    }
    if trimmed.is_empty() {
        return Err("stdout 是空的（协议要求一个 JSON 对象）".to_string());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(trimmed);
    let response = Response::deserialize(&mut deserializer)
        .map_err(|error| format!("不是合法 JSON（{}）：{}", error, truncate(trimmed)))?;
    match serde_json::Value::deserialize(&mut deserializer) {
        Err(error) if error.is_eof() => {}
        _ => {
            return Err(format!("stdout 里有多余内容：{}", truncate(trimmed)));
        }
    }
    if response.version != PROTOCOL_VERSION {
        return Err(format!(
            "协议版本 {} 与本 runtime 的 {} 不一致",
            response.version, PROTOCOL_VERSION
        ));
    }
    Ok(response)
}

fn truncate(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim().replace('\n', " | ");
    if text.len() > 400 {
        let mut end = 400;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;
    use tempfile::TempDir;

    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    fn write_script(dir: &TempDir, body: &str) -> String {
        let path = dir.path().join("handler");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(format!("#!/bin/sh\n{}\n", body).as_bytes())
            .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        drop(file);
        path.to_string_lossy().into_owned()
    }

    fn executor(path: &str) -> Executor {
        Executor {
            path: path.to_string(),
            timeout: Duration::from_secs(5),
            stderr: Some(OutputSink::buffer()),
        }
    }

    #[test]
    fn phase_selection() {
        assert_eq!(phase_for("exec"), PHASE_EXEC);
        for sub in ["create", "run", ""] {
            assert_eq!(phase_for(sub), PHASE_PREPARE);
        }
    }

    #[test]
    fn enabled_and_path_validation() {
        assert!(!enabled(""));
        assert!(!enabled("none"));
        assert!(enabled("/usr/bin/foo"));
        assert!(validate_path("handler").is_err());
        let dir = TempDir::new().unwrap();
        let noexec = dir.path().join("noexec");
        fs::write(&noexec, b"#!/bin/sh\n").unwrap();
        assert!(validate_path(&noexec.to_string_lossy()).is_err());
        assert!(validate_path(&dir.path().to_string_lossy()).is_err());
    }

    #[test]
    fn call_accepts_ok_changed_skip_deny_and_rejects_bad_replies() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let ok_path = write_script(
            &dir,
            "cat >/dev/null\nprintf '{\"version\":1,\"status\":\"ok\",\"changed\":true}'",
        );
        let decision = executor(&ok_path)
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/b".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert!(!decision.skipped);
        assert!(decision.changed);

        let skip_path = write_script(
            &dir,
            "cat >/dev/null\nprintf '{\"version\":1,\"status\":\"skip\"}'",
        );
        let decision = executor(&skip_path)
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/b".to_string(),
                ..Default::default()
            })
            .unwrap();
        assert!(decision.skipped);

        for body in [
            "cat >/dev/null\n",
            "cat >/dev/null\necho hello\n",
            "cat >/dev/null; printf '{\"version\":1}'",
            "cat >/dev/null; printf '{\"version\":2,\"status\":\"ok\"}'",
            "cat >/dev/null; printf '{\"version\":1,\"status\":\"maybe\"}'",
            "cat >/dev/null; printf '{\"version\":1,\"status\":\"ok\"}{\"version\":1,\"status\":\"ok\"}'",
        ] {
            let path = write_script(&dir, body);
            assert!(
                executor(&path)
                    .call(&Spec {
                        subcommand: "create".to_string(),
                        bundle: "/b".to_string(),
                        ..Default::default()
                    })
                    .is_err(),
                "body should fail: {body}"
            );
        }
    }

    #[test]
    fn nonzero_exit_includes_stderr_hint() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let path = write_script(&dir, "cat >/dev/null\necho 'handler broke' >&2\nexit 3");
        let err = executor(&path)
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/b".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("handler broke"), "{err}");
        assert!(err.contains("exit status 3"), "{err}");
    }

    #[test]
    fn path_is_validated_every_call() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let path = write_script(
            &dir,
            "cat >/dev/null\nprintf '{\"version\":1,\"status\":\"ok\"}'",
        );
        assert!(
            executor(&path)
                .call(&Spec {
                    subcommand: "create".to_string(),
                    ..Default::default()
                })
                .is_ok()
        );
        fs::remove_file(&path).unwrap();
        assert!(
            executor(&path)
                .call(&Spec {
                    subcommand: "create".to_string(),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn request_shape_prepare_and_exec() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("request.json");
        let body = format!(
            "cat > {}\nprintf '{{\"version\":1,\"status\":\"ok\"}}'",
            out.to_string_lossy()
        );
        let path = write_script(&dir, &body);
        executor(&path)
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/run/bundle".to_string(),
                hook: "/usr/libexec/neu-box/neu-box-hook".to_string(),
                hook_phase: "createRuntime".to_string(),
                ..Default::default()
            })
            .unwrap();
        let raw = fs::read(&out).unwrap();
        let request: Request = serde_json::from_slice(&raw).unwrap();
        assert_eq!(request.version, PROTOCOL_VERSION);
        assert_eq!(request.phase, PHASE_PREPARE);
        assert_eq!(request.bundle, "/run/bundle");
        assert!(request.process.is_empty());
        assert_eq!(
            request.hook.as_ref().unwrap().path,
            "/usr/libexec/neu-box/neu-box-hook"
        );
        assert_eq!(request.hook.as_ref().unwrap().phase, "createRuntime");

        let out_exec = dir.path().join("exec.json");
        let body_exec = format!(
            "cat > {}\nprintf '{{\"version\":1,\"status\":\"ok\"}}'",
            out_exec.to_string_lossy()
        );
        let exec_path = write_script(&dir, &body_exec);
        executor(&exec_path)
            .call(&Spec {
                subcommand: "exec".to_string(),
                bundle: "/should-not-appear".to_string(),
                process: "/run/process.json".to_string(),
                ..Default::default()
            })
            .unwrap();
        let raw_exec = fs::read(&out_exec).unwrap();
        let request_exec: Request = serde_json::from_slice(&raw_exec).unwrap();
        assert_eq!(request_exec.phase, PHASE_EXEC);
        assert_eq!(request_exec.process, "/run/process.json");
        assert!(request_exec.bundle.is_empty());
    }

    #[test]
    fn timeout_and_overflow_are_bounded() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        let dir = TempDir::new().unwrap();
        let timeout_path = write_script(&dir, "cat >/dev/null\nsleep 30 &\nwait");
        let called = Executor {
            path: timeout_path,
            timeout: Duration::from_millis(200),
            stderr: Some(OutputSink::discard()),
        };
        let start = Instant::now();
        let err = called
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/b".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("超时"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(6));

        let huge_path = write_script(
            &dir,
            "cat >/dev/null\nyes 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
        );
        let called = Executor {
            path: huge_path,
            timeout: Duration::from_secs(5),
            stderr: Some(OutputSink::discard()),
        };
        let start = Instant::now();
        let err = called
            .call(&Spec {
                subcommand: "create".to_string(),
                bundle: "/b".to_string(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("stdout"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn parse_response_truncates_long_garbage() {
        let long = vec![b'x'; 5000];
        let err = parse_response(&long).unwrap_err();
        assert!(err.len() < 1000, "{}", err.len());
    }

    #[test]
    fn not_enabled_fails_loudly() {
        let _spawn_guard = SPAWN_LOCK.lock().unwrap();
        for x in ["", "none"] {
            let executor = Executor {
                path: x.to_string(),
                timeout: Duration::from_secs(1),
                stderr: None,
            };
            assert!(
                executor
                    .call(&Spec {
                        subcommand: "create".to_string(),
                        ..Default::default()
                    })
                    .is_err()
            );
        }
    }
}

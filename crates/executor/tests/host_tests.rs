use neubox_executor::{Sandbox, run};
use serde_json::{Value, json};
use std::ffi::CStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

struct FakeSandbox {
    events: Mutex<Vec<String>>,
    join_fail: AtomicBool,
    hard_kill_fail: AtomicBool,
    release_fail: AtomicBool,
}

impl FakeSandbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            join_fail: AtomicBool::new(false),
            hard_kill_fail: AtomicBool::new(false),
            release_fail: AtomicBool::new(false),
        })
    }

    fn record(&self, event: String) {
        self.events.lock().unwrap().push(event);
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

impl Sandbox for FakeSandbox {
    fn join(&self, name: &str, pid: i32) -> anyhow::Result<()> {
        self.record(format!("join:{name}:{pid}"));
        if self.join_fail.load(Ordering::Acquire) {
            anyhow::bail!("join failed");
        }
        Ok(())
    }

    fn hard_kill(&self, name: &str) -> anyhow::Result<()> {
        self.record(format!("hard_kill:{name}"));
        if self.hard_kill_fail.load(Ordering::Acquire) {
            anyhow::bail!("hard kill failed");
        }
        Ok(())
    }

    fn release_container(&self, mnt: u64) -> anyhow::Result<()> {
        self.record(format!("release:{mnt}"));
        if self.release_fail.load(Ordering::Acquire) {
            anyhow::bail!("release failed");
        }
        Ok(())
    }
}

struct StartedCounter(std::sync::atomic::AtomicUsize);

impl StartedCounter {
    fn new() -> Self {
        Self(std::sync::atomic::AtomicUsize::new(0))
    }
    fn call(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

fn current_user() -> Option<(String, u32)> {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return None;
    }
    let entry = unsafe { libc::getpwuid(uid) };
    if entry.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr((*entry).pw_name) }
        .to_string_lossy()
        .into_owned();
    Some((name, uid))
}

fn run_task(task: Value, sandbox: &Arc<FakeSandbox>, stop_value: u8) -> (Value, usize, String) {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("nested").join("task.log");
    let stop = AtomicU8::new(stop_value);
    let started = StartedCounter::new();
    let callback = {
        let started_ref = &started;
        move || started_ref.call()
    };
    let result = run(
        &task,
        "sbx_test_deadbeef1234",
        &[],
        Path::new("/nonexistent-db-path-unused-for-host"),
        &log_path,
        sandbox.as_ref(),
        &stop,
        &callback,
    )
    .unwrap();
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
    (result, started.count(), log_text)
}

#[test]
fn host_argv_execution_and_environment() {
    let Some((user, _)) = current_user() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let sandbox = FakeSandbox::new();
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": "",
        "command_mode": "argv",
        "command_argv": [
            "/bin/sh",
            "-c",
            "printf '%s|%s|%s' \"$1\" \"$X_MARK\" \"$PYTHONUNBUFFERED\"",
            "neu-box",
            "a b 'c'"
        ],
        "target": {
            "type": "host",
            "workdir": dir.path(),
            "env": {"X_MARK": "abc", "BASH_ENV": "/definitely/not/sourced"}
        },
        "effective_timeout_seconds": null
    });
    let (result, started, log_text) = run_task(task, &sandbox, 0);
    assert_eq!(started, 1);
    assert_eq!(result["returncode"], 0, "result={result:?}");
    assert_eq!(result["timed_out"], false);
    assert!(result["error"].is_null());
    let stdout = result["stdout"].as_str().unwrap();
    assert!(stdout.contains("a b 'c'|abc|1"), "stdout={stdout:?}");
    assert!(log_text.contains("a b 'c'|abc|1"));
    let events = sandbox.events();
    assert!(events.iter().any(|event| event.starts_with("join:")));
    assert!(events.iter().any(|event| event.starts_with("hard_kill:")));
}

#[test]
fn host_script_fidelity_and_memfd() {
    let Some((user, _)) = current_user() else {
        return;
    };
    let sandbox = FakeSandbox::new();
    let script = "cat <<'EOF'\nhello script\nEOF\n  printf ' tail'\n\n";
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": script,
        "command_mode": "script",
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let (result, started, _log) = run_task(task, &sandbox, 0);
    assert_eq!(started, 1);
    assert_eq!(result["returncode"], 0, "result={result:?}");
    let stdout = result["stdout"].as_str().unwrap();
    assert!(stdout.contains("hello script"), "stdout={stdout:?}");
    assert!(stdout.contains(" tail"), "stdout={stdout:?}");
}

#[test]
fn host_unknown_user() {
    let sandbox = FakeSandbox::new();
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": "no-such-neubox-user-xyz",
        "command": "true",
        "command_mode": "command",
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let (result, started, _log) = run_task(task, &sandbox, 0);
    assert_eq!(started, 0);
    assert_eq!(result["error"], "unknown_user");
    assert_eq!(result["stderr"], "Unknown user: no-such-neubox-user-xyz");
    assert!(sandbox.events().is_empty());
}

#[test]
fn host_join_failure_never_starts() {
    let Some((user, _)) = current_user() else {
        return;
    };
    let sandbox = FakeSandbox::new();
    sandbox.join_fail.store(true, Ordering::Release);
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": "true",
        "command_mode": "command",
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let (result, started, _log) = run_task(task, &sandbox, 0);
    assert_eq!(started, 0);
    assert_eq!(result["error"], "sandbox_join_failed");
    assert_eq!(result["stderr"], "sandbox_join_failed");
}

#[test]
fn host_timeout_hard_kills() {
    let Some((user, _)) = current_user() else {
        return;
    };
    let sandbox = FakeSandbox::new();
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": "",
        "command_mode": "argv",
        "command_argv": ["/bin/sh", "-c", "exec sleep 5"],
        "target": {"type": "host"},
        "effective_timeout_seconds": 0.5
    });
    let started_at = std::time::Instant::now();
    let (result, started, _log) = run_task(task, &sandbox, 0);
    assert!(started_at.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(started, 1);
    assert_eq!(result["returncode"], 124);
    assert_eq!(result["timed_out"], true);
    assert_eq!(result["error"], "execution_timeout");
    assert!(sandbox.events().iter().any(|e| e.starts_with("hard_kill:")));
}

#[test]
fn host_stop_before_start_never_executes() {
    let sandbox = FakeSandbox::new();
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": "no-such-user-for-stop-test",
        "command": "true",
        "command_mode": "command",
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let (result, started, _log) = run_task(task.clone(), &sandbox, 1);
    assert_eq!(started, 0);
    assert_eq!(result["returncode"], -1);
    assert_eq!(result["timed_out"], false);
    assert!(result["stderr"] == "");
    assert!(sandbox.events().is_empty());
    let (idle, started_idle, _log2) = run_task(task, &sandbox, 2);
    assert_eq!(started_idle, 0);
    assert_eq!(idle["returncode"], 124);
    assert_eq!(idle["timed_out"], true);
    assert_eq!(idle["error"], "idle_timeout");
    assert_eq!(sandbox.events().len(), 1);
}

#[test]
fn invalid_timeout_is_rejected_without_start() {
    let sandbox = FakeSandbox::new();
    let task = json!({
        "task_id": "deadbeef1234",
        "user_id": "no-such-user",
        "command": "true",
        "command_mode": "command",
        "target": {"type": "host"},
        "effective_timeout_seconds": 0
    });
    let (result, started, _log) = run_task(task, &sandbox, 0);
    assert_eq!(started, 0);
    assert_eq!(result["returncode"], -1);
    assert_eq!(result["timed_out"], false);
    assert!(result["error"].as_str().unwrap().contains("timeout"));
    assert!(sandbox.events().is_empty());
}

fn proc_self_fd_targets() -> Vec<String> {
    let mut targets = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
        for entry in entries.flatten() {
            if let Ok(target) = std::fs::read_link(entry.path()) {
                targets.push(target.to_string_lossy().into_owned());
            }
        }
    }
    targets
}

#[test]
fn concurrent_jobs_do_not_inherit_sibling_script_fd() {
    let Some((user, _)) = current_user() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let sandbox = FakeSandbox::new();
    let script_log = dir.path().join("script.log");
    let started_flag = Arc::new(AtomicBool::new(false));
    let started_for_thread = started_flag.clone();
    let script_task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": "sleep 3\n",
        "command_mode": "script",
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let script_sandbox = sandbox.clone();
    let script_log_thread = script_log.clone();
    let script_handle = std::thread::spawn(move || {
        let stop = AtomicU8::new(0);
        let callback = move || started_for_thread.store(true, Ordering::Release);
        run(
            &script_task,
            "sbx_test_scriptfd1234",
            &[],
            Path::new("/nonexistent-db"),
            &script_log_thread,
            script_sandbox.as_ref(),
            &stop,
            &callback,
        )
        .unwrap()
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !started_flag.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        started_flag.load(Ordering::Acquire),
        "script job did not start"
    );
    let parent_fds = proc_self_fd_targets();
    assert!(
        parent_fds
            .iter()
            .all(|target| !target.contains("neubox-task-script")),
        "parent retained script fd: {parent_fds:?}"
    );
    let sibling_task = json!({
        "task_id": "deadbeef1234",
        "user_id": user,
        "command": "",
        "command_mode": "argv",
        "command_argv": [
            "/bin/sh",
            "-c",
            "for f in /proc/self/fd/*; do readlink \"$f\" 2>/dev/null || true; done"
        ],
        "target": {"type": "host"},
        "effective_timeout_seconds": null
    });
    let (sibling_result, sibling_started, _sibling_log) = run_task(sibling_task, &sandbox, 0);
    assert_eq!(sibling_started, 1);
    assert_eq!(sibling_result["returncode"], 0);
    let sibling_stdout = sibling_result["stdout"].as_str().unwrap();
    assert!(
        !sibling_stdout.contains("neubox-task-script"),
        "sibling inherited script fd: {sibling_stdout:?}"
    );
    let script_result = script_handle.join().unwrap();
    assert_eq!(script_result["returncode"], 0);
    assert_eq!(script_result["timed_out"], false);
}

#[test]
fn host_confirms_preemption_after_start() {
    let Some((user, _)) = current_user() else {
        return;
    };
    // The executor joins its own stopped child before calling started().
    struct ChildSandbox(Mutex<Option<i32>>);
    impl Sandbox for ChildSandbox {
        fn join(&self, _: &str, pid: i32) -> anyhow::Result<()> {
            *self.0.lock().unwrap() = Some(pid);
            Ok(())
        }
        fn hard_kill(&self, _: &str) -> anyhow::Result<()> {
            let pid = self.0.lock().unwrap().take().unwrap();
            assert!(pid > 0);
            assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
            Ok(())
        }
        fn release_container(&self, _: u64) -> anyhow::Result<()> {
            unreachable!()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let stop = AtomicU8::new(0);
    let task = json!({
        "task_id":"deadbeef1234","user_id":user,"command_mode":"argv","command":"",
        "command_argv":["/bin/sleep","5"],"target":{"type":"host"}
    });
    let result = run(
        &task,
        "sbx_test_deadbeef1234",
        &[],
        &dir.path().join("db"),
        &dir.path().join("log"),
        &ChildSandbox(Mutex::new(None)),
        &stop,
        &|| stop.store(3, Ordering::Release),
    )
    .unwrap();
    assert_eq!(result["returncode"], -9);
    assert_eq!(result["error"], "preempted");
    assert_eq!(result["timed_out"], false);
}

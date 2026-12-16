use crate::cli::{DEFAULT_CONFIG, DEFAULT_MANIFEST, DEFAULT_NEUBOX, DEFAULT_SERVICE, Options};
use crate::client::{HttpResult, WorkerClient};
use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use wait_timeout::ChildExt;

pub const DEFAULT_DEVICE_FILTER: &str = "davinci[0-9]+";
pub const DEFAULT_REAPER_INTERVAL: f64 = 30.0;
pub const POLL_INTERVAL: f64 = 0.25;

pub const OPEN_OK: i32 = 0;
pub const OPEN_DENIED: i32 = 1;
pub const OPEN_INCONCLUSIVE: i32 = 2;
pub const OPEN_TIMEOUT: i32 = 3;

pub const PROBE_SCRIPT_NAME: &str = "probe_device_open.sh";
pub const PROBE_SCRIPT: &str = r#"#!/bin/bash
node="$1"
message="$(LC_ALL=C timeout 10 bash -c 'exec 3<>"$1"' _ "$node" 2>&1)"
rc=$?
if [ "$rc" -eq 0 ]; then echo INSIDE_OPEN_OK; exit 0; fi
if [ "$rc" -eq 124 ]; then echo INSIDE_OPEN_TIMEOUT; exit 3; fi
case "$message" in
    *'Operation not permitted'*|*'Permission denied'*|*'不允许的操作'*|*'权限不够'*)
        echo INSIDE_OPEN_DENIED; exit 1 ;;
esac
echo "INSIDE_OPEN_INCONCLUSIVE rc=$rc ${message:-}"
exit 2
"#;

pub const CONTAINER_PROBE_MARKER: &str = "CONTAINER_PROBE_RC=";
pub const CONTAINER_OPEN_OK: &str = "CONTAINER_PROBE_RC=0";

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn unique_token() -> String {
    let counter = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ counter.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    format!("{:012x}", mixed & 0xffff_ffff_ffff)
}

pub fn is_local_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, _)) = bracketed.split_once(']') else {
            return false;
        };
        host
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|address| address.is_loopback())
        .unwrap_or(false)
}

fn required_counter(maintenance: &serde_json::Map<String, Value>, field: &str) -> Result<u64> {
    maintenance.get(field).and_then(Value::as_u64).with_context(|| {
        format!(
            "maintenance safety check: GET /maintenance field {field} is missing or not an unsigned integer counter; fail closed"
        )
    })
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<&'a str> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .with_context(|| {
            format!("maintenance safety check: {context} entry is missing nonempty {field:?}")
        })
}

pub fn ensure_idle_requirement(idle: &[u64], count: usize, total_devices: i64) -> Result<()> {
    if idle.len() < count {
        bail!(
            "required prerequisite failed: this test needs {count} idle device(s), found {} ({idle:?}; total_devices={total_devices})",
            idle.len()
        );
    }
    Ok(())
}

pub fn ensure_container_runtime_matches(runtime: &str, expected: &str) -> Result<()> {
    if runtime != expected {
        bail!(
            "required prerequisite failed: dockerd default-runtime is {:?}, expected {:?}; OCI runtime hook will not be invoked",
            if runtime.is_empty() {
                "(empty)"
            } else {
                runtime
            },
            expected
        );
    }
    Ok(())
}

pub fn validate_maintenance_work(
    maintenance_json: &Value,
    tasks_json: &Value,
    owned_tasks: &HashSet<String>,
) -> Result<()> {
    let maintenance = maintenance_json
        .get("maintenance")
        .and_then(Value::as_object)
        .context("maintenance safety check: GET /maintenance response is missing object field 'maintenance'")?;
    let running_total = required_counter(maintenance, "running_total")?;
    let running_tasks_count = required_counter(maintenance, "running_tasks")?;
    let running_acquires = required_counter(maintenance, "running_acquires")?;
    let pending_tasks_count = required_counter(maintenance, "pending_tasks")?;
    let pending_acquires = required_counter(maintenance, "pending_acquires")?;
    let dispatching = required_counter(maintenance, "dispatching")?;
    let allocations_in_flight = required_counter(maintenance, "allocations_in_flight")?;
    for (field, value) in [
        ("running_acquires", running_acquires),
        ("pending_acquires", pending_acquires),
        ("dispatching", dispatching),
        ("allocations_in_flight", allocations_in_flight),
    ] {
        if value != 0 {
            bail!(
                "maintenance safety check failed closed: {field}={value}, expected 0 before maintenance"
            );
        }
    }
    let expected_running_total = running_tasks_count
        .checked_add(running_acquires)
        .context("maintenance safety check: running_total counter overflow")?;
    if running_total != expected_running_total {
        bail!(
            "maintenance safety check failed closed: inconsistent counts running_total={running_total}, running_tasks={running_tasks_count}, running_acquires={running_acquires}"
        );
    }
    if let Some(errors) = maintenance.get("maintenance_errors") {
        let errors = errors.as_object().context(
            "maintenance safety check: GET /maintenance maintenance_errors is not an object; fail closed",
        )?;
        if !errors.is_empty() {
            bail!(
                "maintenance safety check failed closed: maintenance_errors is nonempty: {errors:?}"
            );
        }
    }
    if let Some(lifecycle) = maintenance.get("sandbox_lifecycle") {
        let lifecycle = lifecycle.as_object().context(
            "maintenance safety check: GET /maintenance sandbox_lifecycle is not an object; fail closed",
        )?;
        if let Some(residuals) = lifecycle.get("residuals") {
            let residuals = residuals.as_array().context(
                "maintenance safety check: GET /maintenance sandbox_lifecycle.residuals is not an array; fail closed",
            )?;
            if !residuals.is_empty() {
                bail!(
                    "maintenance safety check failed closed: sandbox_lifecycle.residuals is nonempty: {residuals:?}"
                );
            }
        }
    }

    let queue = tasks_json
        .get("queue")
        .and_then(Value::as_array)
        .context("maintenance safety check: GET /tasks response is missing array field 'queue'")?;
    let mut seen_tasks = HashSet::new();
    let mut seen_acquires = HashSet::new();
    let mut active_running = HashSet::new();
    let mut active_pending = HashSet::new();
    for entry in queue {
        let object = entry
            .as_object()
            .context("maintenance safety check: GET /tasks queue entry is not an object")?;
        let kind = required_string(object, "kind", "GET /tasks")?;
        match kind {
            "task" => {
                let task_id = required_string(object, "task_id", "GET /tasks task")?;
                let id = required_string(object, "id", "GET /tasks task")?;
                if task_id != id {
                    bail!(
                        "maintenance safety check failed closed: task queue entry has mismatched task_id {task_id:?} and id {id:?}"
                    );
                }
                if !seen_tasks.insert(task_id.to_string()) {
                    bail!(
                        "maintenance safety check failed closed: duplicate task queue entry {task_id:?}"
                    );
                }
                let status = required_string(object, "status", "GET /tasks task")?;
                match status {
                    "completed" | "failed" | "cancelled" => {}
                    "running" => {
                        if !owned_tasks.contains(task_id) {
                            bail!(
                                "maintenance safety check failed closed: foreign running task {task_id:?} is not owned by this acceptance run"
                            );
                        }
                        active_running.insert(task_id.to_string());
                    }
                    "queued" => {
                        if !owned_tasks.contains(task_id) {
                            bail!(
                                "maintenance safety check failed closed: foreign queued task {task_id:?} is not owned by this acceptance run"
                            );
                        }
                        active_pending.insert(task_id.to_string());
                    }
                    other => bail!(
                        "maintenance safety check failed closed: unknown task status {other:?} for {task_id:?}"
                    ),
                }
            }
            "acquire" => {
                let id = required_string(object, "id", "GET /tasks acquire")?;
                if !seen_acquires.insert(id.to_string()) {
                    bail!(
                        "maintenance safety check failed closed: duplicate acquire queue entry {id:?}"
                    );
                }
                let status = required_string(object, "status", "GET /tasks acquire")?;
                match status {
                    "released" | "interrupted" | "cancelled" | "failed" => {}
                    "active" | "queued" | "allocating" | "running" => bail!(
                        "maintenance safety check failed closed: active acquire {id:?} (status {status}) prevents maintenance even if its id collides with a task"
                    ),
                    other => bail!(
                        "maintenance safety check failed closed: unknown acquire status {other:?} for {id:?}"
                    ),
                }
            }
            other => {
                bail!("maintenance safety check failed closed: unknown queue entry kind {other:?}")
            }
        }
    }
    if active_running.len() as u64 != running_tasks_count {
        bail!(
            "maintenance safety check failed closed: inconsistent counts maintenance.running_tasks={running_tasks_count} but queue has {} unique running task(s)",
            active_running.len()
        );
    }
    if active_pending.len() as u64 != pending_tasks_count {
        bail!(
            "maintenance safety check failed closed: inconsistent counts maintenance.pending_tasks={pending_tasks_count} but queue has {} unique queued task(s)",
            active_pending.len()
        );
    }
    Ok(())
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Clone, Debug, Default)]
pub struct TaskRequest {
    pub command: String,
    pub device_num: i64,
    pub device_ids: Vec<String>,
    pub cpu: i64,
    pub memory: i64,
    pub mem_unit: String,
    pub priority: i64,
    pub est_time: i64,
    pub user: Option<String>,
    pub target: Option<Value>,
}

impl TaskRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            mem_unit: "GB".to_string(),
            ..Self::default()
        }
    }

    pub fn device_num(mut self, value: i64) -> Self {
        self.device_num = value;
        self
    }

    pub fn device_ids(mut self, values: &[u64]) -> Self {
        self.device_ids = values.iter().map(|value| value.to_string()).collect();
        self
    }

    pub fn cpu(mut self, value: i64) -> Self {
        self.cpu = value;
        self
    }

    pub fn memory(mut self, value: i64, unit: &str) -> Self {
        self.memory = value;
        self.mem_unit = unit.to_string();
        self
    }

    pub fn priority(mut self, value: i64) -> Self {
        self.priority = value;
        self
    }

    pub fn target(mut self, value: Value) -> Self {
        self.target = Some(value);
        self
    }
}

#[derive(Clone, Debug)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Debug)]
pub struct CommandOutput {
    pub returncode: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl CommandOutput {
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
            .trim()
            .to_string()
    }
}

fn read_stream(mut stream: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = String::new();
        let _ = stream.read_to_string(&mut text);
        text
    })
}

pub fn run_command_full(
    argv: &[String],
    env: &[(String, String)],
    input: Option<&str>,
    timeout: f64,
    cwd: Option<&Path>,
) -> Result<CommandOutput> {
    if argv.is_empty() {
        bail!("cannot run an empty command");
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    if let Some(directory) = cwd {
        command.current_dir(directory);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start command: {}", argv.join(" ")))?;
    if let Some(text) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(text.as_bytes())
            .context("write command stdin")?;
    }
    let stdout_pipe = child.stdout.take().context("capture command stdout")?;
    let stderr_pipe = child.stderr.take().context("capture command stderr")?;
    let stdout_reader = read_stream(stdout_pipe);
    let stderr_reader = read_stream(stderr_pipe);
    let wait = child
        .wait_timeout(Duration::from_secs_f64(timeout.max(0.05)))
        .context("wait for command")?;
    let timed_out = wait.is_none();
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let returncode = wait.and_then(|status| status.code());
    Ok(CommandOutput {
        returncode,
        stdout,
        stderr,
        timed_out,
    })
}

pub fn run_command(argv: &[String], input: Option<&str>, timeout: f64) -> Result<CommandOutput> {
    run_command_full(argv, &[], input, timeout, None)
}

pub fn which(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return is_executable(&path).then_some(path);
    }
    let path_var = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path_var) {
        let candidate = directory.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

pub fn read_env_file(path: &Path) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let Ok(contents) = fs::read_to_string(path) else {
        return values;
    };
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
        values.insert(key.trim().to_string(), value.to_string());
    }
    values
}

fn account_from_passwd(pwd: &libc::passwd) -> Option<Account> {
    if pwd.pw_name.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .into_owned();
    Some(Account {
        name,
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
    })
}

pub fn user_account(name: &str) -> Option<Account> {
    let name_c = CString::new(name).ok()?;
    let mut buffer = vec![0 as libc::c_char; 16384];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let code = unsafe {
        libc::getpwnam_r(
            name_c.as_ptr(),
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if code != 0 || result.is_null() {
        return None;
    }
    account_from_passwd(&pwd)
}

pub fn account_by_uid(uid: u32) -> Option<Account> {
    let mut buffer = vec![0 as libc::c_char; 16384];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let code = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if code != 0 || result.is_null() {
        return None;
    }
    account_from_passwd(&pwd)
}

pub fn user_exists(name: &str) -> bool {
    user_account(name).is_some()
}

pub fn user_uid(name: &str) -> Option<u32> {
    user_account(name).map(|account| account.uid)
}

pub fn current_user() -> String {
    let uid = unsafe { libc::getuid() };
    account_by_uid(uid)
        .map(|account| account.name)
        .unwrap_or_else(|| uid.to_string())
}

pub fn default_task_user_with<F, G>(
    current_name: &str,
    current_uid: u32,
    sudo_user: &str,
    exists: F,
    uid_of: G,
) -> String
where
    F: Fn(&str) -> bool,
    G: Fn(&str) -> u32,
{
    if current_uid != 0 {
        return current_name.to_string();
    }
    let sudo_user = sudo_user.trim();
    if !sudo_user.is_empty() && exists(sudo_user) && uid_of(sudo_user) != 0 {
        return sudo_user.to_string();
    }
    current_name.to_string()
}

pub fn default_task_user() -> String {
    let current_name = current_user();
    let current_uid = user_uid(&current_name).unwrap_or_else(|| unsafe { libc::getuid() });
    let sudo_user = std::env::var("SUDO_USER").unwrap_or_default();
    default_task_user_with(
        &current_name,
        current_uid,
        &sudo_user,
        user_exists,
        |name| user_uid(name).unwrap_or(0),
    )
}

pub fn groups_for_account(account: &Account) -> Result<Vec<u32>> {
    let name = CString::new(account.name.as_str()).context("account name contains NUL")?;
    let mut count: libc::c_int = 64;
    let mut groups = vec![0 as libc::gid_t; count as usize];
    let code =
        unsafe { libc::getgrouplist(name.as_ptr(), account.gid, groups.as_mut_ptr(), &mut count) };
    if code == -1 {
        groups.resize(count.max(1) as usize, 0);
        let second = unsafe {
            libc::getgrouplist(name.as_ptr(), account.gid, groups.as_mut_ptr(), &mut count)
        };
        if second == -1 {
            bail!("getgrouplist failed for {}", account.name);
        }
    }
    groups.truncate(count.max(0) as usize);
    Ok(groups)
}

pub fn drop_probe_privileges_with(
    account: &Account,
    groups: &[u32],
    mut geteuid: impl FnMut() -> u32,
    mut getegid: impl FnMut() -> u32,
    mut setgroups: impl FnMut(&[u32]) -> std::result::Result<(), String>,
    mut setgid: impl FnMut(u32) -> std::result::Result<(), String>,
    mut setuid: impl FnMut(u32) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let euid = geteuid();
    if euid != 0 {
        let egid = getegid();
        if euid != account.uid || egid != account.gid {
            return Err(format!(
                "cannot switch from UID/GID {euid}:{egid} to {}:{}",
                account.uid, account.gid
            ));
        }
        return Ok(());
    }
    setgroups(groups)?;
    setgid(account.gid)?;
    setuid(account.uid)?;
    Ok(())
}

fn drop_probe_privileges_libc(
    account: &Account,
    groups: &[u32],
) -> std::result::Result<(), String> {
    drop_probe_privileges_with(
        account,
        groups,
        || unsafe { libc::geteuid() },
        || unsafe { libc::getegid() },
        |values| {
            let raw: Vec<libc::gid_t> = values.to_vec();
            let code = unsafe { libc::setgroups(raw.len(), raw.as_ptr()) };
            if code == 0 {
                Ok(())
            } else {
                Err(format!(
                    "setgroups failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
        },
        |gid| {
            if unsafe { libc::setgid(gid) } == 0 {
                Ok(())
            } else {
                Err(format!(
                    "setgid failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
        },
        |uid| {
            if unsafe { libc::setuid(uid) } == 0 {
                Ok(())
            } else {
                Err(format!(
                    "setuid failed: {}",
                    std::io::Error::last_os_error()
                ))
            }
        },
    )
}

pub fn process_alive(pid: u32) -> bool {
    let Ok(contents) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = contents.rsplit_once(')') else {
        return false;
    };
    rest.split_whitespace()
        .next()
        .map(|state| state != "Z")
        .unwrap_or(false)
}

pub fn process_cgroup(pid: u32) -> String {
    let Ok(contents) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return String::new();
    };
    for line in contents.lines() {
        if let Some(path) = line.strip_prefix("0::") {
            return path.trim().to_string();
        }
    }
    String::new()
}

pub fn inside_sandbox() -> bool {
    fs::read_to_string("/proc/self/cgroup")
        .map(|contents| contents.contains("sandbox_"))
        .unwrap_or(false)
}

pub fn minor_from_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text
            .split(':')
            .next_back()
            .and_then(|part| part.parse::<u64>().ok()),
        _ => None,
    }
}

pub fn minor_of(device: &str) -> Option<u64> {
    device
        .split(':')
        .next_back()
        .and_then(|part| part.parse::<u64>().ok())
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64().unwrap_or(1) != 0,
        Value::String(text) => text != "0" && !text.is_empty(),
        Value::Null => false,
        _ => true,
    }
}

pub fn container_probe_command(node: &str, hold: u64) -> String {
    format!(
        "out=$( ( exec 3<{node} ) 2>&1 ); rc=$?; \
         printf 'CONTAINER_PROBE_RC=%s\\n' \"$rc\"; \
         printf 'CONTAINER_PROBE_MSG=%s\\n' \"$out\"; \
         sleep {hold}"
    )
}

#[derive(Clone, Debug, Default)]
pub struct Mark {
    containers: HashSet<String>,
    sandboxes: HashSet<String>,
    tasks: HashSet<String>,
}

pub enum Prerequisite<T> {
    Ready(T),
    Skip(String),
}

pub struct Deployment {
    pub url: String,
    pub user: String,
    pub config_path: String,
    pub manifest_path: String,
    pub service: String,
    pub neubox_binary: String,
    pub task_timeout: f64,
    pub reaper_timeout: f64,
    pub poll: f64,
    pub client: WorkerClient,
    pub tempdir: TempDir,
    pub probe_script: PathBuf,
    pub created_tasks: Vec<String>,
    pub created_sandboxes: Vec<String>,
    pub created_containers: Vec<String>,
    config_cache: Option<HashMap<String, String>>,
}

impl Deployment {
    pub fn new(options: &Options) -> Result<Self> {
        let user = if options.user.trim().is_empty() {
            default_task_user()
        } else {
            options.user.trim().to_string()
        };
        let tempdir = tempfile::Builder::new()
            .prefix("neu-box-deployment-")
            .tempdir()
            .context("create acceptance temp directory")?;
        fs::set_permissions(tempdir.path(), fs::Permissions::from_mode(0o777))
            .context("set acceptance temp directory permissions")?;
        let probe_script = tempdir.path().join(PROBE_SCRIPT_NAME);
        fs::write(&probe_script, PROBE_SCRIPT).context("write device probe script")?;
        fs::set_permissions(&probe_script, fs::Permissions::from_mode(0o755))
            .context("set probe script permissions")?;
        let client = WorkerClient::new(&options.url, crate::client::HTTP_TIMEOUT);
        Ok(Self {
            url: options.url.clone(),
            user,
            config_path: if options.config.is_empty() {
                DEFAULT_CONFIG.to_string()
            } else {
                options.config.clone()
            },
            manifest_path: if options.manifest.is_empty() {
                DEFAULT_MANIFEST.to_string()
            } else {
                options.manifest.clone()
            },
            service: if options.service.is_empty() {
                DEFAULT_SERVICE.to_string()
            } else {
                options.service.clone()
            },
            neubox_binary: if options.neubox.is_empty() {
                DEFAULT_NEUBOX.to_string()
            } else {
                options.neubox.clone()
            },
            task_timeout: options.task_timeout,
            reaper_timeout: options.reaper_timeout,
            poll: POLL_INTERVAL,
            client,
            tempdir,
            probe_script,
            created_tasks: Vec::new(),
            created_sandboxes: Vec::new(),
            created_containers: Vec::new(),
            config_cache: None,
        })
    }

    pub fn cleanup(&mut self) {
        let containers = self.created_containers.clone();
        for container in containers {
            self.remove_container(&container);
        }
        let sandboxes = self.created_sandboxes.clone();
        for name in sandboxes {
            let _ = self.client.release(&name, None, Some(self.task_timeout));
        }
        if !self.created_tasks.is_empty() {
            let _ = self.client.delete_tasks(&self.created_tasks);
        }
    }

    pub fn mark(&self) -> Mark {
        Mark {
            containers: self.created_containers.iter().cloned().collect(),
            sandboxes: self.created_sandboxes.iter().cloned().collect(),
            tasks: self.created_tasks.iter().cloned().collect(),
        }
    }

    pub fn cleanup_since(&mut self, mark: &Mark) -> Vec<String> {
        let mut recycled = Vec::new();
        let new_containers: Vec<String> = self
            .created_containers
            .iter()
            .filter(|name| !mark.containers.contains(*name))
            .cloned()
            .collect();
        for container in new_containers {
            self.remove_container(&container);
            self.created_containers.retain(|name| name != &container);
            recycled.push(format!("container {container}"));
        }
        let online = self
            .client
            .healthz_timeout(5.0)
            .map(|result| result.status == 200)
            .unwrap_or(false);
        let new_sandboxes: Vec<String> = self
            .created_sandboxes
            .iter()
            .filter(|name| !mark.sandboxes.contains(*name))
            .cloned()
            .collect();
        for name in new_sandboxes {
            if online {
                let _ = self.client.release(&name, None, Some(self.task_timeout));
                self.created_sandboxes.retain(|entry| entry != &name);
                recycled.push(format!("sandbox {name}"));
            } else {
                recycled.push(format!("sandbox {name} (worker offline, deferred)"));
            }
        }
        let stale: Vec<String> = self
            .created_tasks
            .iter()
            .filter(|task| !mark.tasks.contains(*task))
            .cloned()
            .collect();
        if !stale.is_empty() && online {
            if self.client.delete_tasks(&stale).is_ok() {
                for task in &stale {
                    self.created_tasks.retain(|entry| entry != task);
                    recycled.push(format!("task {task}"));
                }
            }
        } else if !stale.is_empty() {
            for task in &stale {
                recycled.push(format!("task {task} (worker offline, deferred)"));
            }
        }
        recycled
    }

    pub fn config(&mut self) -> &HashMap<String, String> {
        if self.config_cache.is_none() {
            self.config_cache = Some(read_env_file(Path::new(&self.config_path)));
        }
        self.config_cache.as_ref().unwrap()
    }

    pub fn device_filter(&mut self) -> String {
        self.config()
            .get("NEU_BOX_DEVICE_FILTER")
            .cloned()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_DEVICE_FILTER.to_string())
    }

    pub fn reaper_interval(&mut self) -> f64 {
        self.config()
            .get("NEU_BOX_SANDBOX_REAPER_INTERVAL")
            .and_then(|raw| raw.parse::<f64>().ok())
            .map(|value| value.max(1.0))
            .unwrap_or(DEFAULT_REAPER_INTERVAL)
    }

    pub fn manifest(&self) -> Result<Value> {
        let contents = fs::read_to_string(&self.manifest_path).with_context(|| {
            format!(
                "cannot read installed manifest {} (installed by worker RPM?)",
                self.manifest_path
            )
        })?;
        serde_json::from_str(&contents)
            .with_context(|| format!("{} is not valid JSON", self.manifest_path))
    }

    pub fn ensure_live_task_user(&self) -> Result<()> {
        let account = user_account(&self.user).with_context(|| {
            format!(
                "task user {:?} does not exist; pass --user with a real non-root Linux account",
                self.user
            )
        })?;
        if account.uid == 0 {
            bail!(
                "ordinary command tasks must not use root/UID0 account {:?}; choose a non-root --user",
                self.user
            );
        }
        Ok(())
    }

    pub fn task_payload(&self, request: &TaskRequest) -> Value {
        let mut payload = json!({
            "user_id": request.user.clone().unwrap_or_else(|| self.user.clone()),
            "command": request.command,
            "device_num": request.device_num,
            "cpu": request.cpu,
            "memory": request.memory,
            "mem_unit": request.mem_unit,
            "priority": request.priority,
            "est_time": request.est_time,
        });
        if !request.device_ids.is_empty() {
            payload["device_num"] = json!(0);
            payload["device_ids"] = json!(request.device_ids);
        }
        if let Some(target) = &request.target {
            payload["target"] = target.clone();
        }
        payload
    }

    pub fn create_task(&self, payload: &Value) -> Result<HttpResult> {
        self.client.create_task(payload)
    }

    pub fn delete_owned_tasks(&mut self, task_ids: &[String]) -> Result<HttpResult> {
        for task_id in task_ids {
            if !self.created_tasks.contains(task_id) {
                bail!(
                    "refusing to delete task {task_id:?} that was not created by this acceptance run"
                );
            }
        }
        self.client.delete_tasks(task_ids)
    }

    pub fn cancel_owned_entry(&mut self, identifier: &str) -> Result<HttpResult> {
        if !self.created_tasks.contains(&identifier.to_string()) {
            bail!(
                "refusing to cancel task {identifier:?} that was not created by this acceptance run"
            );
        }
        self.client.cancel_entry(identifier, "task", None)
    }

    pub fn submit(&mut self, request: TaskRequest) -> Result<String> {
        self.ensure_live_task_user()?;
        let payload = self.task_payload(&request);
        let result = self
            .create_task(&payload)
            .with_context(|| format!("POST /tasks for {}", request.command))?;
        if result.status != 202 {
            bail!(
                "task submission rejected (HTTP {}): {}\nrequest: {}",
                result.status,
                result.text.chars().take(1000).collect::<String>(),
                payload
            );
        }
        let task_id = result
            .value("task_id")?
            .as_str()
            .context("task_id is not a string")?
            .to_string();
        if !self.created_tasks.contains(&task_id) {
            self.created_tasks.push(task_id.clone());
        }
        Ok(task_id)
    }

    pub fn get_task(&self, task_id: &str) -> Result<Value> {
        let result = self.client.task(task_id)?;
        if result.status != 200 {
            bail!(
                "GET /tasks/{task_id} failed (HTTP {}): {}",
                result.status,
                result.text.chars().take(1000).collect::<String>()
            );
        }
        result.json()
    }

    pub fn wait_task(&self, task_id: &str, timeout: Option<f64>) -> Result<Value> {
        let budget = timeout.unwrap_or(self.task_timeout);
        let deadline = Instant::now() + Duration::from_secs_f64(budget);
        let mut state = String::new();
        while Instant::now() < deadline {
            let task = self.get_task(task_id)?;
            state = task
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if matches!(state.as_str(), "completed" | "failed" | "cancelled") {
                return Ok(task);
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "task {task_id} did not finish within {:.0}s (state {})",
            budget,
            if state.is_empty() { "unknown" } else { &state }
        )
    }

    pub fn wait_task_running(&self, task_id: &str, timeout: Option<f64>) -> Result<Value> {
        let budget = timeout.unwrap_or(self.task_timeout);
        let deadline = Instant::now() + Duration::from_secs_f64(budget);
        let mut state = String::new();
        while Instant::now() < deadline {
            let task = self.get_task(task_id)?;
            state = task
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if state == "running" {
                return Ok(task);
            }
            if matches!(state.as_str(), "completed" | "failed" | "cancelled") {
                let log = self.task_log_text(task_id).unwrap_or_default();
                bail!(
                    "task {task_id} reached {state} before running; log:\n{}",
                    log.chars().take(2000).collect::<String>()
                );
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "task {task_id} did not enter running within {:.0}s (state {})",
            budget,
            if state.is_empty() { "unknown" } else { &state }
        )
    }

    pub fn task_log_text(&self, task_id: &str) -> Result<String> {
        let result = self.client.task_log_raw(task_id)?;
        if result.status != 200 {
            bail!(
                "read log for task {task_id} failed (HTTP {}): {}",
                result.status,
                result.text.chars().take(1000).collect::<String>()
            );
        }
        Ok(result.text)
    }

    pub fn wait_log_contains(&self, task_id: &str, marker: &str, timeout: f64) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let mut text = String::new();
        while Instant::now() < deadline {
            text = self.task_log_text(task_id)?;
            if text.contains(marker) {
                return Ok(text);
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "task {task_id} log did not contain {marker:?} within {timeout:.0}s; log:\n{}",
            text.chars().take(2000).collect::<String>()
        );
    }

    pub fn probe_command(&self, node: &str, hold: u64) -> String {
        let mut command = format!(
            "bash {} {}",
            shell_quote(&self.probe_script.to_string_lossy()),
            shell_quote(node)
        );
        if hold > 0 {
            command.push_str(&format!("; rc=$?; sleep {hold}; exit $rc"));
        }
        command
    }

    pub fn queue(&self, kind: Option<&str>, state: Option<&str>) -> Result<Vec<Value>> {
        let result = self.client.list_tasks_view(kind, state)?;
        if result.status != 200 {
            bail!(
                "GET /tasks failed (HTTP {}): {}",
                result.status,
                result.text.chars().take(1000).collect::<String>()
            );
        }
        let payload = result.json()?;
        Ok(payload
            .get("queue")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn queue_entry(&self, task_id: &str) -> Result<Option<Value>> {
        for entry in self.queue(None, None)? {
            let matches_task = entry
                .get("task_id")
                .and_then(Value::as_str)
                .map(|value| value == task_id)
                .unwrap_or(false)
                || entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|value| value == task_id)
                    .unwrap_or(false);
            if matches_task {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    pub fn status(&self) -> Result<Value> {
        let result = self.client.node_status()?;
        if result.status != 200 {
            bail!(
                "GET /status failed (HTTP {}): {}",
                result.status,
                result.text.chars().take(1000).collect::<String>()
            );
        }
        result.json()
    }

    pub fn idle_minors(&self) -> Result<Vec<u64>> {
        let status = self.status()?;
        let mut minors = Vec::new();
        if let Some(dev_status) = status.get("dev_status").and_then(Value::as_object) {
            for (minor, busy) in dev_status {
                if !is_truthy(busy)
                    && let Ok(parsed) = minor.parse::<u64>()
                {
                    minors.push(parsed);
                }
            }
        }
        minors.sort_unstable();
        Ok(minors)
    }

    pub fn protected_minors(&self) -> Result<Vec<u64>> {
        let status = self.status()?;
        let mut protected = Vec::new();
        let raw = status
            .get("device_telemetry")
            .and_then(|telemetry| telemetry.get("protected_devices"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for value in raw {
            if let Some(minor) = minor_from_value(&value) {
                protected.push(minor);
            }
        }
        protected.sort_unstable();
        Ok(protected)
    }

    pub fn require_idle(&self, count: usize) -> Result<Vec<u64>> {
        let idle = self.idle_minors()?;
        let total = self.total_devices()?;
        ensure_idle_requirement(&idle, count, total)?;
        Ok(idle.into_iter().take(count).collect())
    }

    pub fn externally_busy_minors(&self) -> Result<Vec<u64>> {
        let mut held: HashSet<u64> = HashSet::new();
        for task in self.queue(None, None)? {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "running" | "queued") {
                continue;
            }
            if let Some(devices) = task.get("devices").and_then(Value::as_array) {
                for device in devices {
                    if let Some(minor) = minor_from_value(device) {
                        held.insert(minor);
                    }
                }
            }
        }
        for sandbox in self.sandboxes(None)? {
            if let Some(devices) = sandbox.get("devices").and_then(Value::as_array) {
                for device in devices {
                    if let Some(minor) = minor_from_value(device) {
                        held.insert(minor);
                    }
                }
            }
        }
        let status = self.status()?;
        let mut busy = Vec::new();
        if let Some(dev_status) = status.get("dev_status").and_then(Value::as_object) {
            for (minor, value) in dev_status {
                if !is_truthy(value) {
                    continue;
                }
                if let Ok(parsed) = minor.parse::<u64>()
                    && !held.contains(&parsed)
                {
                    busy.push(parsed);
                }
            }
        }
        busy.sort_unstable();
        Ok(busy)
    }

    pub fn total_devices(&self) -> Result<i64> {
        let status = self.status()?;
        Ok(status
            .get("total_devices")
            .and_then(Value::as_i64)
            .unwrap_or(0))
    }

    pub fn idle_devices(&self) -> Result<i64> {
        let status = self.status()?;
        Ok(status
            .get("idle_devices")
            .and_then(Value::as_i64)
            .unwrap_or(0))
    }

    pub fn wait_idle_at_least(&self, expected: i64, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let mut idle = -1;
        while Instant::now() < deadline {
            idle = self.idle_devices()?;
            if idle >= expected {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "devices did not return to at least {expected} idle within {timeout:.0}s (currently {idle}); a sandbox may not have been released"
        )
    }

    pub fn wait_idle_at_most(&self, expected: i64, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let mut idle = -1;
        while Instant::now() < deadline {
            idle = self.idle_devices()?;
            if idle <= expected {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "devices did not drop to at most {expected} idle within {timeout:.0}s (currently {idle}); a sandbox may not hold its device"
        )
    }

    pub fn device_nodes(&mut self) -> Result<BTreeMap<u64, String>> {
        let filter = self.device_filter();
        let pattern = Regex::new(&filter).with_context(|| {
            format!(
                "{} NEU_BOX_DEVICE_FILTER is invalid: {filter:?}",
                self.config_path
            )
        })?;
        let entries = fs::read_dir("/dev").context("list /dev")?;
        let mut nodes = BTreeMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let full_match = pattern
                .find(&name)
                .map(|matched| matched.start() == 0 && matched.end() == name.len())
                .unwrap_or(false);
            if !full_match {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if !metadata.file_type().is_char_device() {
                continue;
            }
            let device = metadata.rdev();
            let minor = libc::minor(device as libc::dev_t) as u64;
            nodes.insert(minor, path.to_string_lossy().into_owned());
        }
        Ok(nodes)
    }

    pub fn device_node(&mut self, minor: u64) -> Result<String> {
        let nodes = self.device_nodes()?;
        nodes.get(&minor).cloned().with_context(|| {
            format!(
                "no character device with minor={minor} matching NEU_BOX_DEVICE_FILTER={:?} under /dev; found minors {:?}",
                self.device_filter(),
                nodes.keys().collect::<Vec<_>>()
            )
        })
    }

    pub fn probe_device_open(
        &self,
        path: &str,
        timeout: u32,
        user: Option<&str>,
        drop_privileges: bool,
    ) -> Result<i32> {
        let target = user.unwrap_or(&self.user);
        let account = if drop_privileges {
            let found = user_account(target).with_context(|| {
                format!("device-open probe user {target:?} does not exist; pass --user with a non-root account")
            })?;
            let groups = groups_for_account(&found)?;
            Some((found, groups))
        } else {
            None
        };
        let path_c = CString::new(path).context("device path contains NUL")?;
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            bail!(
                "fork failed for device-open probe: {}",
                std::io::Error::last_os_error()
            );
        }
        if pid == 0 {
            unsafe {
                libc::alarm(timeout.max(1));
            }
            if let Some((account, groups)) = &account
                && drop_probe_privileges_libc(account, groups).is_err()
            {
                unsafe { libc::_exit(OPEN_INCONCLUSIVE) };
            }
            let descriptor =
                unsafe { libc::open(path_c.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
            if descriptor >= 0 {
                unsafe {
                    libc::close(descriptor);
                    libc::_exit(OPEN_OK);
                }
            }
            let errno = unsafe { *libc::__errno_location() };
            let code = if errno == libc::EACCES || errno == libc::EPERM {
                OPEN_DENIED
            } else {
                OPEN_INCONCLUSIVE
            };
            unsafe { libc::_exit(code) };
        }
        let mut status: libc::c_int = 0;
        loop {
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                bail!("waitpid failed for device-open probe: {error}");
            }
            break;
        }
        if libc::WIFSIGNALED(status) {
            return Ok(OPEN_TIMEOUT);
        }
        Ok(libc::WEXITSTATUS(status))
    }

    pub fn probe_device_open_as_root(&self, path: &str, timeout: u32) -> Result<i32> {
        self.probe_device_open(path, timeout, None, false)
    }

    pub fn with_task_sandbox<F>(
        &mut self,
        device_ids: &[u64],
        device_num: i64,
        seconds: u64,
        f: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut Self, &str) -> Result<()>,
    {
        let mut request = TaskRequest::new(format!("sleep {seconds}"));
        if device_ids.is_empty() {
            request = request.device_num(device_num);
        } else {
            request = request.device_ids(device_ids);
        }
        let task_id = self.submit(request)?;
        let sandbox_name = format!("sbx_{}_{}.slice", self.user, task_id);
        if !self.created_sandboxes.contains(&sandbox_name) {
            self.created_sandboxes.push(sandbox_name.clone());
        }
        let result = match self.wait_task_running(&task_id, None) {
            Ok(_) => f(self, &sandbox_name),
            Err(error) => Err(error),
        };
        let _ = self.client.cancel_entry(&task_id, "task", None);
        let _ = self.wait_task(&task_id, Some(self.task_timeout.max(60.0)));
        let _ = self.wait_sandbox_gone(&sandbox_name, 60.0);
        self.created_sandboxes.retain(|name| name != &sandbox_name);
        result
    }

    pub fn sandboxes(&self, username: Option<&str>) -> Result<Vec<Value>> {
        let result = self.client.dev_list(username)?;
        if result.status != 200 {
            bail!(
                "GET /sandbox/list failed (HTTP {}): {}",
                result.status,
                result.text.chars().take(1000).collect::<String>()
            );
        }
        Ok(result
            .json()?
            .get("sandboxes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub fn find_sandbox(&self, sandbox_name: &str) -> Result<Option<Value>> {
        for record in self.sandboxes(Some(&self.user))? {
            if record.get("name").and_then(Value::as_str) == Some(sandbox_name) {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    pub fn wait_sandbox_gone(&self, sandbox_name: &str, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if self.find_sandbox(sandbox_name)?.is_none() {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!("sandbox {sandbox_name} still present in /sandbox/list after {timeout:.0}s")
    }

    pub fn sandbox_of_container(&self, container_ref: &str) -> Result<HttpResult> {
        self.client.sandbox_status_container(container_ref)
    }

    pub fn wait_container_registered(&self, container_ref: &str, timeout: f64) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            let result = self.sandbox_of_container(container_ref)?;
            if result.status != 200 {
                bail!(
                    "GET /sandbox/status?container={container_ref} failed (HTTP {}): {}",
                    result.status,
                    result.text.chars().take(1000).collect::<String>()
                );
            }
            let payload = result.json()?;
            if let Some(name) = payload.get("sandbox_name").and_then(Value::as_str)
                && !name.is_empty()
            {
                return Ok(name.to_string());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "container {container_ref} was not registered to any sandbox within {timeout:.0}s (hook missing or rejected)"
        )
    }

    pub fn wait_container_unregistered(&self, container_ref: &str, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            let result = self.sandbox_of_container(container_ref)?;
            if result.status == 200 {
                let payload = result.json()?;
                let registered = payload
                    .get("sandbox_name")
                    .and_then(Value::as_str)
                    .map(|name| !name.is_empty())
                    .unwrap_or(false);
                if !registered {
                    return Ok(());
                }
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!("container {container_ref} registration was not removed within {timeout:.0}s")
    }

    pub fn require_local_target(&self) -> Result<()> {
        if !is_local_url(&self.url) {
            bail!(
                "maintenance safety check failed closed: target {} is not a loopback/local Worker address; local service control cannot safely target a remote Worker",
                self.url
            );
        }
        Ok(())
    }

    pub fn ensure_no_foreign_work(&self) -> Result<()> {
        self.require_local_target()?;
        let maintenance = self.client.maintenance()?;
        if maintenance.status != 200 {
            bail!(
                "maintenance safety check failed closed: GET /maintenance returned HTTP {}: {}",
                maintenance.status,
                maintenance.text.chars().take(1000).collect::<String>()
            );
        }
        let maintenance_json = maintenance.json()?;
        let tasks = self.client.list_tasks()?;
        if tasks.status != 200 {
            bail!(
                "maintenance safety check failed closed: GET /tasks returned HTTP {}: {}",
                tasks.status,
                tasks.text.chars().take(1000).collect::<String>()
            );
        }
        let tasks_json = tasks.json()?;
        let owned_tasks: HashSet<String> = self.created_tasks.iter().cloned().collect();
        validate_maintenance_work(&maintenance_json, &tasks_json, &owned_tasks)
    }

    pub fn pause_worker(&self) -> Result<HttpResult> {
        self.require_local_target()?;
        self.ensure_no_foreign_work()?;
        self.client.pause()
    }

    pub fn check_service_control(&self) -> std::result::Result<(), String> {
        if !is_local_url(&self.url) {
            return Err(format!(
                "maintenance safety check failed closed: target {} is not a loopback/local Worker address",
                self.url
            ));
        }
        if unsafe { libc::geteuid() } != 0 {
            return Err(
                "service start/stop requires root (run acceptance with sudo for maintenance tests)"
                    .to_string(),
            );
        }
        if which("systemctl").is_none() {
            return Err(
                "systemctl is not installed; maintenance tests require a systemd deployment host"
                    .to_string(),
            );
        }
        if which(&self.neubox_binary).is_none() {
            return Err(format!(
                "neubox binary {:?} is missing or not executable; pass --deployment-neubox",
                self.neubox_binary
            ));
        }
        Ok(())
    }

    pub fn require_service_control(&self) -> Result<()> {
        self.check_service_control()
            .map_err(|reason| anyhow!(reason))
    }

    pub fn service_active(&self) -> Result<bool> {
        let result = run_command(
            &[
                "systemctl".to_string(),
                "is-active".to_string(),
                "--quiet".to_string(),
                self.service.clone(),
            ],
            None,
            30.0,
        )?;
        Ok(result.returncode == Some(0))
    }

    pub fn worker_main_pid(&self) -> Result<u32> {
        let result = run_command(
            &[
                "systemctl".to_string(),
                "show".to_string(),
                "--property=MainPID".to_string(),
                "--value".to_string(),
                self.service.clone(),
            ],
            None,
            30.0,
        )?;
        if result.returncode != Some(0) {
            bail!(
                "systemctl show --property=MainPID --value {} failed (exit {:?}): {}",
                self.service,
                result.returncode,
                result.combined().chars().take(1000).collect::<String>()
            );
        }
        let raw = result.stdout.trim();
        let pid = raw
            .parse::<u32>()
            .with_context(|| format!("{} MainPID is not a number: {raw:?}", self.service))?;
        if pid <= 1 {
            bail!("{} MainPID={pid}: service is not running", self.service);
        }
        Ok(pid)
    }

    pub fn stop_worker(&self, timeout: f64) -> Result<()> {
        self.require_service_control()?;
        self.ensure_no_foreign_work()?;
        let pid = self.worker_main_pid()?;
        let code = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if code != 0 {
            bail!(
                "failed to send SIGTERM to Worker MainPID {pid}: {}",
                std::io::Error::last_os_error()
            );
        }
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if !self.service_active()? {
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
        if self.service_active()? {
            bail!("{} did not stop within {timeout:.0}s", self.service);
        }
        self.wait_process_gone(pid, timeout)?;
        self.wait_worker_down(20.0)
    }

    pub fn wait_process_gone(&self, pid: u32, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if !process_alive(pid) {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!("process {pid} did not exit within {timeout:.0}s")
    }

    pub fn run_node(&self, args: &[String], timeout: f64) -> Result<CommandOutput> {
        self.require_service_control()?;
        if args.first().map(String::as_str) == Some("pause") {
            self.ensure_no_foreign_work()?;
        }
        let mut argv = vec![self.neubox_binary.clone(), "node".to_string()];
        argv.extend(args.iter().cloned());
        argv.push("--config".to_string());
        argv.push(self.config_path.clone());
        let result = run_command(&argv, None, timeout)?;
        if result.timed_out || result.returncode != Some(0) {
            bail!(
                "management command failed: {} (exit {:?}, timed_out={}):\n{}",
                argv.join(" "),
                result.returncode,
                result.timed_out,
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        Ok(result)
    }

    pub fn start_worker(&self, timeout: f64) -> Result<()> {
        self.require_service_control()?;
        let result = self.run_node(
            &[
                "setup".to_string(),
                "--timeout".to_string(),
                format!("{}", timeout as u64),
            ],
            timeout + 120.0,
        )?;
        if result.timed_out || result.returncode != Some(0) {
            bail!(
                "starting Worker failed (exit {:?}):\n{}",
                result.returncode,
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        self.wait_worker_up(timeout)
    }

    pub fn restart_worker(&self, timeout: f64) -> Result<()> {
        self.stop_worker(timeout)?;
        self.start_worker(timeout)
    }

    pub fn wait_worker_up(&self, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let mut last = String::new();
        while Instant::now() < deadline {
            match self.client.healthz() {
                Ok(result) if result.status == 200 => return Ok(()),
                Ok(result) => {
                    last = format!(
                        "HTTP {}: {}",
                        result.status,
                        result.text.chars().take(400).collect::<String>()
                    );
                }
                Err(error) => last = error.to_string(),
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "Worker did not become healthy within {timeout:.0}s (service active={}); last probe: {last}",
            self.service_active().unwrap_or(false)
        )
    }

    pub fn wait_worker_down(&self, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if self.client.healthz().is_err() {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!("Worker still accepted HTTP requests after {timeout:.0}s")
    }

    pub fn require_docker(&self) -> std::result::Result<(), String> {
        if which("docker").is_none() {
            return Err(
                "docker command is not installed; container acceptance requires Docker on the deployment host"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn docker(&self, args: &[&str], timeout: f64) -> Result<CommandOutput> {
        self.require_docker().map_err(|reason| anyhow!(reason))?;
        let mut argv = vec!["docker".to_string()];
        argv.extend(args.iter().map(|arg| (*arg).to_string()));
        run_command(&argv, None, timeout)
    }

    pub fn docker_info(&self) -> Result<String> {
        let result = self.docker(&["info"], 60.0)?;
        if result.returncode != Some(0) {
            bail!(
                "docker info failed; Docker daemon unavailable:\n{}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        if !result.stdout.contains("Server Version") {
            bail!(
                "docker info has no Server Version; client could not reach daemon:\n{}",
                result.stdout.chars().take(2000).collect::<String>()
            );
        }
        Ok(result.stdout)
    }

    pub fn default_runtime(&self) -> Result<String> {
        let result = self.docker(&["info", "--format", "{{.DefaultRuntime}}"], 60.0)?;
        if result.returncode != Some(0) {
            bail!(
                "docker info --format '{{{{.DefaultRuntime}}}}' failed; daemon unavailable:\n{}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        Ok(result.stdout.trim().to_string())
    }

    pub fn container_removed(&self, reference: &str) -> Result<bool> {
        let result = self.docker(&["inspect", "--format", "{{.Id}}", reference], 30.0)?;
        Ok(result.returncode != Some(0))
    }

    pub fn wait_container_removed(&self, reference: &str, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            if self.container_removed(reference)? {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!("container {reference} still exists after {timeout:.0}s (docker inspect succeeded)")
    }

    pub fn wait_container_stopped(&self, reference: &str, timeout: f64) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let mut state = "(not checked)".to_string();
        while Instant::now() < deadline {
            let result = self.docker(
                &["inspect", "--format", "{{.State.Running}}", reference],
                30.0,
            )?;
            if result.returncode != Some(0) {
                bail!(
                    "container {reference} disappeared; releasing a sandbox must stop the container, not delete it: {}",
                    result.combined().chars().take(500).collect::<String>()
                );
            }
            state = result.stdout.trim().to_string();
            if state == "false" {
                return Ok(());
            }
            thread::sleep(Duration::from_secs_f64(self.poll));
        }
        bail!(
            "container {reference} did not stop within {timeout:.0}s (State.Running={state:?}); authorization was not revoked"
        )
    }

    pub fn local_images(&self) -> Result<Vec<String>> {
        let result = self.docker(
            &["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"],
            60.0,
        )?;
        if result.returncode != Some(0) {
            bail!(
                "docker image ls failed:\n{}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        Ok(result
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.contains("<none>"))
            .map(ToString::to_string)
            .collect())
    }

    pub fn resolve_image(&self) -> Result<Prerequisite<String>> {
        let requested = std::env::var("NEU_BOX_CONTAINER_IMAGE")
            .unwrap_or_default()
            .trim()
            .to_string();
        let available = self.local_images()?;
        if !requested.is_empty() {
            if available.iter().any(|image| image == &requested) {
                return Ok(Prerequisite::Ready(requested));
            }
            return Ok(Prerequisite::Skip(format!(
                "NEU_BOX_CONTAINER_IMAGE={requested:?} is not present locally; available: {available:?}"
            )));
        }
        if let Some(image) = available.into_iter().next() {
            return Ok(Prerequisite::Ready(image));
        }
        Ok(Prerequisite::Skip(
            "no local Docker images available; container tests will not pull images".to_string(),
        ))
    }

    pub fn container_devices(&mut self) -> Result<Vec<String>> {
        let nodes = self.device_nodes()?;
        Ok(nodes.into_values().collect())
    }

    pub fn docker_run(&self, args: &[&str], detach: bool, timeout: f64) -> Result<CommandOutput> {
        let mut argv = vec!["run"];
        if detach {
            argv.push("-d");
        }
        argv.extend_from_slice(args);
        self.docker(&argv, timeout)
    }

    pub fn container_id_of(&self, reference: &str) -> Result<String> {
        let result = self.docker(&["inspect", "--format", "{{.Id}}", reference], 30.0)?;
        if result.returncode != Some(0) {
            bail!(
                "docker inspect {reference} failed:\n{}",
                result.combined().chars().take(2000).collect::<String>()
            );
        }
        Ok(result.stdout.trim().to_string())
    }

    pub fn remove_container(&mut self, reference: &str) {
        if self.require_docker().is_err() {
            return;
        }
        let _ = self.docker(&["rm", "-f", "-v", reference], 60.0);
    }

    pub fn require_container_image(&mut self) -> Result<Prerequisite<String>> {
        if let Err(reason) = self.require_docker() {
            return Ok(Prerequisite::Skip(reason));
        }
        self.resolve_image()
    }

    pub fn require_container_runtime(&self) -> Result<Prerequisite<()>> {
        if let Err(reason) = self.require_docker() {
            return Ok(Prerequisite::Skip(reason));
        }
        let expected = std::env::var("NEU_BOX_CONTAINER_RUNTIME")
            .unwrap_or_else(|_| "neu-box-runtime".to_string());
        let runtime = self.default_runtime()?;
        ensure_container_runtime_matches(&runtime, &expected)?;
        Ok(Prerequisite::Ready(()))
    }
}

pub fn run_container(
    deployment: &mut Deployment,
    image: &str,
    annotation: Option<&str>,
    command: &str,
    detach: bool,
    timeout: f64,
) -> Result<(String, CommandOutput)> {
    let name = format!("neu-box-acc-{}", unique_token());
    let devices = deployment.container_devices()?;
    let mut args: Vec<String> = vec!["--name".to_string(), name.clone()];
    if let Some(annotation) = annotation {
        args.push("--annotation".to_string());
        args.push(format!("sandbox_cgroup={annotation}"));
    }
    for node in &devices {
        args.push("--device".to_string());
        args.push(node.clone());
    }
    args.push("--entrypoint".to_string());
    args.push("sh".to_string());
    args.push(image.to_string());
    args.push("-c".to_string());
    args.push(command.to_string());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    if !deployment.created_containers.contains(&name) {
        deployment.created_containers.push(name.clone());
    }
    let result = deployment.docker_run(&arg_refs, detach, timeout)?;
    Ok((name, result))
}

pub fn container_log(deployment: &Deployment, reference: &str) -> Result<String> {
    let result = deployment.docker(&["logs", reference], 60.0)?;
    Ok(format!("{}{}", result.stdout, result.stderr))
}

pub fn wait_container_log_count(
    deployment: &Deployment,
    reference: &str,
    marker: &str,
    count: usize,
    timeout: f64,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    let mut text = String::new();
    let mut seen = 0;
    while Instant::now() < deadline {
        text = container_log(deployment, reference)?;
        seen = text.matches(marker).count();
        if seen >= count {
            return Ok(text);
        }
        thread::sleep(Duration::from_secs_f64(deployment.poll));
    }
    bail!(
        "container {reference} log contains marker {marker:?} only {seen} time(s), expected at least {count}; log:\n{}",
        text.chars().take(2000).collect::<String>()
    )
}

pub fn require_container_not_running(
    deployment: &Deployment,
    reference: &str,
    context: &str,
) -> Result<()> {
    let result = deployment.docker(
        &["inspect", "--format", "{{.State.Running}}", reference],
        30.0,
    )?;
    if result.returncode != Some(0) {
        return Ok(());
    }
    let running = result.stdout.trim();
    if running != "false" {
        bail!("{context}, but container {reference} is still running (State.Running={running:?})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn default_task_user_prefers_nonroot_sudo_invoker() {
        let exists = |name: &str| name == "root" || name == "alice";
        let uid = |name: &str| if name == "root" { 0 } else { 1000 };
        assert_eq!(
            default_task_user_with("root", 0, "alice", exists, uid),
            "alice"
        );
        assert_eq!(
            default_task_user_with("root", 0, "missing", exists, uid),
            "root"
        );
        assert_eq!(
            default_task_user_with("root", 0, "root", exists, uid),
            "root"
        );
        assert_eq!(
            default_task_user_with("alice", 1000, "bob", exists, uid),
            "alice"
        );
    }

    #[test]
    fn probe_privilege_drop_sets_groups_then_gid_then_uid() {
        let account = Account {
            name: "alice".to_string(),
            uid: 1000,
            gid: 1001,
        };
        let events: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let result = drop_probe_privileges_with(
            &account,
            &[1001, 2000],
            || 0,
            || 0,
            |values| {
                events.borrow_mut().push(format!("groups:{values:?}"));
                Ok(())
            },
            |value| {
                events.borrow_mut().push(format!("gid:{value}"));
                Ok(())
            },
            |value| {
                events.borrow_mut().push(format!("uid:{value}"));
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(
            *events.borrow(),
            vec!["groups:[1001, 2000]", "gid:1001", "uid:1000"]
        );
    }

    #[test]
    fn probe_privilege_drop_rejects_wrong_nonroot_identity() {
        let account = Account {
            name: "alice".to_string(),
            uid: 1000,
            gid: 1001,
        };
        let result = drop_probe_privileges_with(
            &account,
            &[1001],
            || 1000,
            || 1001,
            |_| panic!("must not change groups as non-root"),
            |_| panic!("must not change gid as non-root"),
            |_| panic!("must not change uid as non-root"),
        );
        assert!(result.is_ok());
        let rejected = drop_probe_privileges_with(
            &account,
            &[1001],
            || 1000,
            || 999,
            |_| panic!("must not change groups as non-root"),
            |_| panic!("must not change gid as non-root"),
            |_| panic!("must not change uid as non-root"),
        );
        assert!(rejected.is_err());
    }

    #[test]
    fn probe_device_open_forks_and_drops_to_selected_user() {
        let tempdir = tempfile::tempdir().unwrap();
        let options = Options {
            user: current_user(),
            config: tempdir
                .path()
                .join("worker.env")
                .to_string_lossy()
                .into_owned(),
            manifest: tempdir
                .path()
                .join("manifest.json")
                .to_string_lossy()
                .into_owned(),
            ..Options::default()
        };
        let deployment = Deployment::new(&options).unwrap();
        let result = deployment
            .probe_device_open("/dev/null", 10, None, true)
            .unwrap();
        assert_eq!(result, OPEN_OK);
    }

    #[test]
    fn config_parser_reads_env_files() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path().join("worker.env");
        fs::write(
            &path,
            "# comment\nNEU_BOX_DEVICE_FILTER=\"davinci[0-9]+\"\nNEU_BOX_SANDBOX_REAPER_INTERVAL=5\n",
        )
        .unwrap();
        let values = read_env_file(&path);
        assert_eq!(
            values.get("NEU_BOX_DEVICE_FILTER").unwrap(),
            "davinci[0-9]+"
        );
        assert_eq!(values.get("NEU_BOX_SANDBOX_REAPER_INTERVAL").unwrap(), "5");
    }

    #[test]
    fn task_payload_clears_device_num_for_explicit_ids() {
        let tempdir = tempfile::tempdir().unwrap();
        let options = Options {
            user: current_user(),
            config: tempdir
                .path()
                .join("worker.env")
                .to_string_lossy()
                .into_owned(),
            manifest: tempdir
                .path()
                .join("manifest.json")
                .to_string_lossy()
                .into_owned(),
            ..Options::default()
        };
        let deployment = Deployment::new(&options).unwrap();
        let payload = deployment.task_payload(
            &TaskRequest::new("true")
                .device_ids(&[0, 2])
                .priority(1)
                .target(json!({"type": "docker", "image": "x"})),
        );
        assert_eq!(payload["device_num"], 0);
        assert_eq!(payload["device_ids"], json!(["0", "2"]));
        assert_eq!(payload["priority"], 1);
        assert_eq!(payload["target"]["type"], "docker");
        let payload = deployment.task_payload(&TaskRequest::new("true"));
        assert_eq!(payload["device_num"], 0);
        assert!(payload.get("device_ids").is_none());
    }

    #[test]
    fn shell_quote_handles_apostrophes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn unprivileged_command_timeout_is_reported() {
        let result = run_command(
            &["sh".to_string(), "-c".to_string(), "sleep 2".to_string()],
            None,
            0.1,
        )
        .unwrap();
        assert!(result.timed_out);
        assert_ne!(result.returncode, Some(0));
    }

    fn base_maintenance() -> Value {
        json!({
            "maintenance": {
                "running_total": 0,
                "running_tasks": 0,
                "running_acquires": 0,
                "pending_tasks": 0,
                "pending_acquires": 0,
                "dispatching": 0,
                "allocations_in_flight": 0,
                "maintenance_errors": {},
                "sandbox_lifecycle": {"residuals": []}
            }
        })
    }

    fn base_tasks() -> Value {
        json!({"queue": []})
    }

    fn task_entry(id: &str, status: &str) -> Value {
        json!({"kind": "task", "task_id": id, "id": id, "status": status})
    }

    fn acquire_entry(id: &str, status: &str) -> Value {
        json!({"kind": "acquire", "id": id, "status": status})
    }

    #[test]
    fn local_target_guard_accepts_loopback_only() {
        assert!(is_local_url("http://127.0.0.1:59075"));
        assert!(is_local_url("http://localhost:59075/"));
        assert!(is_local_url("http://[::1]:59075"));
        assert!(!is_local_url("http://192.0.2.10:59075"));
        assert!(!is_local_url("https://worker.example.invalid"));
        assert!(!is_local_url("not-a-url"));
        assert!(!is_local_url("http://[::1"));
    }

    #[test]
    fn maintenance_guard_accepts_owned_running_and_queued_with_old_acquire() {
        let owned_tasks: HashSet<String> = ["run-own", "queued-own"]
            .into_iter()
            .map(ToString::to_string)
            .collect();
        let mut maintenance = base_maintenance();
        maintenance["maintenance"]["running_total"] = json!(1);
        maintenance["maintenance"]["running_tasks"] = json!(1);
        maintenance["maintenance"]["pending_tasks"] = json!(1);
        let tasks = json!({
            "queue": [
                task_entry("run-own", "running"),
                task_entry("queued-own", "queued"),
                acquire_entry("old", "released")
            ]
        });
        validate_maintenance_work(&maintenance, &tasks, &owned_tasks).unwrap();
    }

    #[test]
    fn maintenance_guard_rejects_foreign_and_active_acquire_work() {
        let owned_tasks = HashSet::new();
        let mut maintenance = base_maintenance();
        maintenance["maintenance"]["running_total"] = json!(1);
        maintenance["maintenance"]["running_tasks"] = json!(1);
        let tasks = json!({"queue": [task_entry("foreign-run", "running")]});
        let error = validate_maintenance_work(&maintenance, &tasks, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("foreign-run"));
        assert!(error.contains("owned"));

        let mut maintenance = base_maintenance();
        maintenance["maintenance"]["pending_tasks"] = json!(1);
        let tasks = json!({"queue": [task_entry("foreign-queued", "queued")]});
        let error = validate_maintenance_work(&maintenance, &tasks, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("foreign-queued"));

        let collision_owned: HashSet<String> = ["collision".to_string()].into_iter().collect();
        for status in ["active", "queued", "allocating"] {
            let tasks = json!({"queue": [acquire_entry("collision", status)]});
            let error = validate_maintenance_work(&base_maintenance(), &tasks, &collision_owned)
                .unwrap_err()
                .to_string();
            assert!(error.contains("collision"));
            assert!(error.contains("acquire"));
        }
    }

    #[test]
    fn maintenance_guard_ignores_terminal_task_and_acquire_states() {
        let owned_tasks = HashSet::new();
        let tasks = json!({
            "queue": [
                task_entry("old-completed", "completed"),
                task_entry("old-failed", "failed"),
                task_entry("old-cancelled", "cancelled"),
                acquire_entry("old-released", "released"),
                acquire_entry("old-interrupted", "interrupted"),
                acquire_entry("old-acquire-cancelled", "cancelled"),
                acquire_entry("old-acquire-failed", "failed")
            ]
        });
        validate_maintenance_work(&base_maintenance(), &tasks, &owned_tasks).unwrap();
    }

    #[test]
    fn maintenance_guard_rejects_count_mismatch_duplicates_and_unknown_states() {
        let owned_tasks: HashSet<String> = ["t".to_string()].into_iter().collect();

        let mut total_mismatch = base_maintenance();
        total_mismatch["maintenance"]["running_total"] = json!(2);
        total_mismatch["maintenance"]["running_tasks"] = json!(1);
        let tasks = json!({"queue": [task_entry("t", "running")]});
        let error = validate_maintenance_work(&total_mismatch, &tasks, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("running_total"));

        let mut running_mismatch = base_maintenance();
        running_mismatch["maintenance"]["running_total"] = json!(2);
        running_mismatch["maintenance"]["running_tasks"] = json!(2);
        let error = validate_maintenance_work(&running_mismatch, &tasks, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("inconsistent counts"));

        let mut pending_mismatch = base_maintenance();
        pending_mismatch["maintenance"]["pending_tasks"] = json!(2);
        let queued = json!({"queue": [task_entry("t", "queued")]});
        let error = validate_maintenance_work(&pending_mismatch, &queued, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("inconsistent counts"));

        let unknown_task = json!({"queue": [task_entry("t", "paused")]});
        let error = validate_maintenance_work(&base_maintenance(), &unknown_task, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown task status"));

        let unknown_acquire = json!({"queue": [acquire_entry("a", "mystery")]});
        let error = validate_maintenance_work(&base_maintenance(), &unknown_acquire, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown acquire status"));

        let mut duplicate_counts = base_maintenance();
        duplicate_counts["maintenance"]["running_total"] = json!(2);
        duplicate_counts["maintenance"]["running_tasks"] = json!(2);
        let duplicate_task = json!({
            "queue": [task_entry("t", "running"), task_entry("t", "running")]
        });
        let error = validate_maintenance_work(&duplicate_counts, &duplicate_task, &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate"));

        let duplicate_acquire = json!({
            "queue": [
                acquire_entry("old", "released"),
                acquire_entry("old", "released")
            ]
        });
        let error =
            validate_maintenance_work(&base_maintenance(), &duplicate_acquire, &owned_tasks)
                .unwrap_err()
                .to_string();
        assert!(error.contains("duplicate"));
    }

    #[test]
    fn maintenance_guard_fails_closed_on_bad_counters_errors_ids_and_residuals() {
        let owned_tasks = HashSet::new();
        let mut missing = base_maintenance();
        missing["maintenance"]
            .as_object_mut()
            .unwrap()
            .remove("pending_tasks");
        assert!(validate_maintenance_work(&missing, &base_tasks(), &owned_tasks).is_err());

        let mut string_counter = base_maintenance();
        string_counter["maintenance"]["running_tasks"] = json!("0");
        assert!(validate_maintenance_work(&string_counter, &base_tasks(), &owned_tasks).is_err());

        for field in [
            "running_acquires",
            "pending_acquires",
            "dispatching",
            "allocations_in_flight",
        ] {
            let mut nonzero = base_maintenance();
            nonzero["maintenance"][field] = json!(1);
            assert!(validate_maintenance_work(&nonzero, &base_tasks(), &owned_tasks).is_err());
        }

        let mut errors = base_maintenance();
        errors["maintenance"]["maintenance_errors"] = json!({"task": "boom"});
        let error = validate_maintenance_work(&errors, &base_tasks(), &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("maintenance_errors"));

        let mut residuals = base_maintenance();
        residuals["maintenance"]["sandbox_lifecycle"]["residuals"] = json!(["sbx_left"]);
        let error = validate_maintenance_work(&residuals, &base_tasks(), &owned_tasks)
            .unwrap_err()
            .to_string();
        assert!(error.contains("residuals"));

        for bad_queue in [
            json!({"queue": [{"kind": "task", "id": "t", "status": "running"}]}),
            json!({"queue": [{"kind": "task", "task_id": "t", "status": "running"}]}),
            json!({"queue": [{"kind": "task", "task_id": "t", "id": "other", "status": "running"}]}),
            json!({"queue": [{"kind": "task", "task_id": "t", "id": "t"}]}),
            json!({"queue": [{"kind": "acquire", "status": "released"}]}),
            json!({"queue": ["not-an-object"]}),
            json!({"queue": [{"kind": "mystery", "id": "t", "status": "running"}]}),
            json!({}),
        ] {
            assert!(
                validate_maintenance_work(&base_maintenance(), &bad_queue, &owned_tasks).is_err()
            );
        }
    }

    #[test]
    fn required_prerequisite_failures_are_not_skip_prefixed() {
        let idle_error = ensure_idle_requirement(&[], 1, 1).unwrap_err().to_string();
        assert!(idle_error.contains("required prerequisite failed"));
        assert!(!idle_error.starts_with("precondition unmet:"));
        assert!(!idle_error.starts_with("skipped:"));
        assert!(ensure_idle_requirement(&[0], 1, 1).is_ok());

        let runtime_error = ensure_container_runtime_matches("runc", "neu-box-runtime")
            .unwrap_err()
            .to_string();
        assert!(runtime_error.contains("required prerequisite failed"));
        assert!(!runtime_error.starts_with("precondition unmet:"));
        assert!(ensure_container_runtime_matches("neu-box-runtime", "neu-box-runtime").is_ok());
    }

    #[test]
    fn maintenance_work_guard_fetches_mock_worker_endpoints() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let port = address.port();
        let handle = thread::spawn(move || {
            for expected in ["/maintenance", "/tasks"] {
                let request = server.recv().unwrap();
                assert_eq!(request.url(), expected);
                let body = if expected == "/maintenance" {
                    base_maintenance().to_string()
                } else {
                    base_tasks().to_string()
                };
                request
                    .respond(tiny_http::Response::from_string(body))
                    .unwrap();
            }
        });
        let tempdir = tempfile::tempdir().unwrap();
        let options = Options {
            url: format!("http://127.0.0.1:{port}"),
            user: current_user(),
            config: tempdir
                .path()
                .join("worker.env")
                .to_string_lossy()
                .into_owned(),
            manifest: tempdir
                .path()
                .join("manifest.json")
                .to_string_lossy()
                .into_owned(),
            ..Options::default()
        };
        let deployment = Deployment::new(&options).unwrap();
        deployment.ensure_no_foreign_work().unwrap();
        handle.join().unwrap();
    }
}

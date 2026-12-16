use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::fs;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::OpenFlags;
use rusqlite::backup::Backup;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

use crate::common::{expanduser, resolve_lenient, utc_compact_now};

const OLD_ROOT: &str = "/opt/neu-box/current";
const OLD_UNIT: &str = "neu-box-worker.service";
const NEW_UNIT: &str = "neuboxd.service";
const NEW_NEUBOX: &str = "/usr/local/bin/neubox";
const CONFIG: &str = "/etc/neu-box/worker.env";
const RUNTIME_CONFIG: &str = "/etc/neu-box/runtime.env";
const DB_DEFAULT: &str = "/var/lib/neu-box/worker/neu_box.db";
const RUNTIME_NAME: &str = "neu-box-runtime";
const RUNTIME_PATH: &str = "/usr/libexec/neu-box/neu-box-runtime";
const HTTP_TIMEOUT: u64 = 45;

static APT_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone)]
pub struct MigrationError(pub String);

impl std::fmt::Display for MigrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MigrationError {}

fn migration_error(message: impl Into<String>) -> MigrationError {
    MigrationError(message.into())
}

fn log(message: impl AsRef<str>) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", message.as_ref());
    let _ = out.flush();
}

fn log_stderr(message: impl AsRef<str>) {
    let mut out = io::stderr().lock();
    let _ = writeln!(out, "{}", message.as_ref());
    let _ = out.flush();
}

fn py_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(value) => py_bool(*value).to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn option_i64_repr(value: Option<i64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "None".to_string(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait CommandRunner {
    fn run(
        &self,
        argv: &[String],
        capture: bool,
        env: Option<&[(String, String)]>,
        timeout: Option<u64>,
    ) -> Result<CommandOutput, MigrationError>;
}

#[derive(Debug, Default)]
pub struct SystemRunner;

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| status.signal().map_or(-1, |signal| -signal))
}

impl CommandRunner for SystemRunner {
    fn run(
        &self,
        argv: &[String],
        capture: bool,
        env: Option<&[(String, String)]>,
        timeout: Option<u64>,
    ) -> Result<CommandOutput, MigrationError> {
        let Some(program) = argv.first() else {
            return Err(migration_error("empty command"));
        };
        let mut command = Command::new(program);
        command.args(&argv[1..]);
        if let Some(values) = env {
            for (key, value) in values {
                command.env(key, value);
            }
        }
        if capture {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            if let Some(seconds) = timeout {
                let mut child = command
                    .spawn()
                    .map_err(|err| migration_error(format!("cannot start {program}: {err}")))?;
                let mut stdout = child.stdout.take();
                let mut stderr = child.stderr.take();
                let stdout_thread = thread::spawn(move || {
                    let mut buffer = Vec::new();
                    if let Some(handle) = stdout.as_mut() {
                        let _ = handle.read_to_end(&mut buffer);
                    }
                    buffer
                });
                let stderr_thread = thread::spawn(move || {
                    let mut buffer = Vec::new();
                    if let Some(handle) = stderr.as_mut() {
                        let _ = handle.read_to_end(&mut buffer);
                    }
                    buffer
                });
                let status = match child.wait_timeout(Duration::from_secs(seconds)) {
                    Ok(Some(status)) => status,
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_thread.join();
                        let _ = stderr_thread.join();
                        return Err(migration_error(format!(
                            "command timed out after {seconds} seconds: {}",
                            argv.join(" ")
                        )));
                    }
                    Err(err) => {
                        return Err(migration_error(format!("cannot wait for {program}: {err}")));
                    }
                };
                let stdout = stdout_thread.join().unwrap_or_default();
                let stderr = stderr_thread.join().unwrap_or_default();
                Ok(CommandOutput {
                    returncode: exit_code(&status),
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                })
            } else {
                let output = command
                    .output()
                    .map_err(|err| migration_error(format!("cannot start {program}: {err}")))?;
                Ok(CommandOutput {
                    returncode: exit_code(&output.status),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                })
            }
        } else {
            let status = command
                .status()
                .map_err(|err| migration_error(format!("cannot start {program}: {err}")))?;
            Ok(CommandOutput {
                returncode: exit_code(&status),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }
}

fn run(
    runner: &dyn CommandRunner,
    argv: &[&str],
    capture: bool,
    check: bool,
    env: Option<&[(String, String)]>,
    timeout: Option<u64>,
) -> Result<CommandOutput, MigrationError> {
    let owned: Vec<String> = argv.iter().map(|item| (*item).to_string()).collect();
    let rendered = owned.join(" ");
    log(format!("+ {rendered}"));
    let completed = runner.run(&owned, capture, env, timeout)?;
    if check && completed.returncode != 0 {
        let detail = if capture {
            if !completed.stderr.is_empty() {
                completed.stderr.trim().to_string()
            } else {
                completed.stdout.trim().to_string()
            }
        } else {
            String::new()
        };
        let mut message = format!("command failed ({}): {}", completed.returncode, rendered);
        if !detail.is_empty() {
            message.push('\n');
            message.push_str(&detail);
        }
        return Err(migration_error(message));
    }
    Ok(completed)
}

fn command_path(name: &str) -> Result<String, MigrationError> {
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            let candidate = directory.join(name);
            if let Ok(metadata) = fs::metadata(&candidate)
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return Ok(candidate.display().to_string());
            }
        }
    }
    Err(migration_error(format!("missing required command: {name}")))
}

pub fn read_env_file(path: &Path) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return values;
    };
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !stripped.contains('=') {
            continue;
        }
        let (key, value) = stripped.split_once('=').expect("checked contains '='");
        values.insert(
            key.trim().to_string(),
            value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string(),
        );
    }
    values
}

fn parse_os_release_text(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.to_string(), value.trim().trim_matches('"').to_string());
        }
    }
    values
}

fn os_release() -> BTreeMap<String, String> {
    match fs::read_to_string("/etc/os-release") {
        Ok(text) => parse_os_release_text(&text),
        Err(_) => BTreeMap::new(),
    }
}

fn c_array_to_string(array: &[libc::c_char]) -> String {
    // SAFETY: kernel-provided utsname fields are NUL-terminated.
    unsafe { CStr::from_ptr(array.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn uname_info() -> Result<(String, String, String), MigrationError> {
    let mut buffer = MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: uname writes into the provided valid buffer and we check its return code.
    if unsafe { libc::uname(buffer.as_mut_ptr()) } != 0 {
        return Err(migration_error(format!(
            "uname failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: uname returned success, so the buffer is initialized.
    let info = unsafe { buffer.assume_init() };
    Ok((
        c_array_to_string(&info.sysname),
        c_array_to_string(&info.release),
        c_array_to_string(&info.machine),
    ))
}

#[cfg(target_env = "gnu")]
fn libc_version() -> (String, String) {
    // SAFETY: gnu_get_libc_version returns either NULL or a static C string.
    let pointer = unsafe { libc::gnu_get_libc_version() };
    if pointer.is_null() {
        return (String::new(), String::new());
    }
    // SAFETY: checked non-null; the returned pointer is a valid NUL-terminated string.
    let version = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    ("glibc".to_string(), version)
}

#[cfg(not(target_env = "gnu"))]
fn libc_version() -> (String, String) {
    (String::new(), String::new())
}

fn check_host(runner: &dyn CommandRunner, expected_devices: i64) -> Result<(), MigrationError> {
    let (sysname, kernel, machine_name) = uname_info()?;
    if sysname != "Linux" {
        return Err(migration_error("this migration is Linux-only"));
    }
    let machine = machine_name.to_lowercase();
    if !matches!(machine.as_str(), "x86_64" | "amd64") {
        return Err(migration_error(format!(
            "amd64 target required, got {machine}"
        )));
    }
    let release = os_release();
    let release_id = release.get("ID").map_or("?", String::as_str);
    let version_id = release.get("VERSION_ID").map_or("?", String::as_str);
    if release_id != "ubuntu" || !version_id.starts_with("20.04") {
        return Err(migration_error(format!(
            "expected Ubuntu 20.04, got {release_id} {version_id}"
        )));
    }
    let (libc_name, libc_ver) = libc_version();
    if libc_name != "glibc" || libc_ver != "2.31" {
        return Err(migration_error(format!(
            "expected glibc 2.31, got {libc_name} {libc_ver}"
        )));
    }
    let dpkg_arch = run(
        runner,
        &["dpkg", "--print-architecture"],
        true,
        true,
        None,
        None,
    )?
    .stdout
    .trim()
    .to_string();
    if dpkg_arch != "amd64" {
        return Err(migration_error(format!(
            "dpkg architecture is {dpkg_arch}, expected amd64"
        )));
    }
    let pattern = Regex::new(r"^(\d+)\.(\d+)").expect("kernel regex");
    let valid_kernel = pattern.captures(&kernel).is_some_and(|captures| {
        let major = captures[1].parse::<u64>().unwrap_or(0);
        let minor = captures[2].parse::<u64>().unwrap_or(0);
        (major, minor) >= (5, 11)
    });
    if !valid_kernel {
        return Err(migration_error(format!(
            "kernel 5.11+ required, got {kernel}"
        )));
    }
    for path in [
        "/sys/kernel/btf/vmlinux",
        "/sys/fs/cgroup/cgroup.controllers",
    ] {
        if !Path::new(path).exists() {
            return Err(migration_error(format!(
                "required kernel feature missing: {path}"
            )));
        }
    }
    for name in [
        "systemctl",
        "docker",
        "dpkg",
        "dpkg-deb",
        "dpkg-query",
        "apt-get",
        "nvidia-smi",
    ] {
        command_path(name)?;
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return Err(migration_error(
            "cgroup v2 is not mounted at /sys/fs/cgroup",
        ));
    }
    log(format!(
        "host: Ubuntu 20.04 amd64 glibc 2.31, kernel {kernel}, expected GPUs={expected_devices}"
    ));
    Ok(())
}

fn package_fields(
    runner: &dyn CommandRunner,
    deb: &Path,
) -> Result<BTreeMap<String, String>, MigrationError> {
    let format = "${Package}\n${Version}\n${Architecture}\n";
    let deb_text = deb.display().to_string();
    let completed = run(
        runner,
        &["dpkg-deb", "--show", "--showformat", format, &deb_text],
        true,
        true,
        None,
        None,
    )?;
    let lines: Vec<String> = completed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if lines.len() < 3 {
        return Err(migration_error(format!(
            "cannot parse DEB control fields: {}",
            completed.stdout.trim()
        )));
    }
    let mut fields = BTreeMap::new();
    fields.insert("package".to_string(), lines[0].clone());
    fields.insert("version".to_string(), lines[1].clone());
    fields.insert("architecture".to_string(), lines[2].clone());
    Ok(fields)
}

fn check_package(
    runner: &dyn CommandRunner,
    deb: &Path,
) -> Result<BTreeMap<String, String>, MigrationError> {
    if !deb.is_file() {
        return Err(migration_error(format!(
            "DEB does not exist: {}",
            deb.display()
        )));
    }
    let fields = package_fields(runner, deb)?;
    let package = fields.get("package").map(String::as_str).unwrap_or("");
    let architecture = fields.get("architecture").map(String::as_str).unwrap_or("");
    let version = fields.get("version").map(String::as_str).unwrap_or("");
    if package != "neubox" {
        return Err(migration_error(format!(
            "DEB package is {package}, expected neubox"
        )));
    }
    if architecture != "amd64" {
        return Err(migration_error(format!(
            "DEB architecture is {architecture}, expected amd64"
        )));
    }
    log(format!(
        "package: neubox {version} amd64 ({})",
        deb.display()
    ));
    Ok(fields)
}

fn installed_package(runner: &dyn CommandRunner) -> Result<Option<String>, MigrationError> {
    let completed = run(
        runner,
        &["dpkg-query", "-W", "-f=${Status}", "neubox"],
        true,
        false,
        None,
        None,
    )?;
    if completed.returncode != 0 {
        return Ok(None);
    }
    let status = completed.stdout.trim();
    if status == "install ok installed" {
        Ok(Some(status.to_string()))
    } else {
        Ok(None)
    }
}

fn unit_fragment(
    runner: &dyn CommandRunner,
    unit: &str,
) -> Result<Option<PathBuf>, MigrationError> {
    let completed = run(
        runner,
        &[
            "systemctl",
            "show",
            "--property=FragmentPath",
            "--value",
            unit,
        ],
        true,
        false,
        None,
        None,
    )?;
    let value = completed.stdout.trim();
    if !value.is_empty() && value != "not-found" {
        return Ok(Some(PathBuf::from(value)));
    }
    let fallback = PathBuf::from("/etc/systemd/system").join(format!("{unit}.service"));
    if fallback.is_file() {
        Ok(Some(fallback))
    } else {
        Ok(None)
    }
}

fn unit_active(runner: &dyn CommandRunner, unit: &str) -> Result<bool, MigrationError> {
    let completed = run(
        runner,
        &["systemctl", "is-active", "--quiet", unit],
        true,
        false,
        None,
        None,
    )?;
    Ok(completed.returncode == 0)
}

fn unit_enabled(runner: &dyn CommandRunner, unit: &str) -> Result<bool, MigrationError> {
    let completed = run(
        runner,
        &["systemctl", "is-enabled", "--quiet", unit],
        true,
        false,
        None,
        None,
    )?;
    Ok(completed.returncode == 0)
}

fn find_sandbox_sh(root: &Path) -> Result<Option<PathBuf>, MigrationError> {
    let mut matches = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries {
            let entry = entry.map_err(|err| migration_error(err.to_string()))?;
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.is_file()
                && path.file_name().and_then(|name| name.to_str()) == Some("sandbox.sh")
            {
                matches.push(path);
            }
        }
    }
    matches.sort();
    Ok(matches.into_iter().next())
}

#[derive(Debug, Clone)]
struct OldPaths {
    resolved: PathBuf,
    worker: PathBuf,
    sandbox: PathBuf,
    unit: PathBuf,
    active: bool,
    enabled: bool,
}

fn old_paths_at(
    runner: &dyn CommandRunner,
    old_root: &Path,
    old_unit: &str,
) -> Result<OldPaths, MigrationError> {
    if !old_root.exists() {
        return Err(migration_error(format!(
            "old deployment not found: {}",
            old_root.display()
        )));
    }
    let resolved = fs::canonicalize(old_root)
        .map_err(|err| migration_error(format!("old deployment symlink is broken: {err}")))?;
    let worker = resolved.join("worker").join("neu-box-worker");
    let executable = fs::metadata(&worker)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    if !executable {
        return Err(migration_error(format!(
            "old Worker executable missing: {}",
            worker.display()
        )));
    }
    let candidates = [
        resolved.join("share/neu-box/sandbox/v2/sandbox.sh"),
        old_root.join("share/neu-box/sandbox/v2/sandbox.sh"),
    ];
    let mut sandbox = candidates.iter().find(|path| path.is_file()).cloned();
    if sandbox.is_none() {
        sandbox = find_sandbox_sh(&resolved)?;
    }
    let sandbox = sandbox.ok_or_else(|| {
        migration_error(format!(
            "old sandbox.sh not found below {}",
            resolved.display()
        ))
    })?;
    let unit = unit_fragment(runner, old_unit)?
        .ok_or_else(|| migration_error(format!("old unit file not found: {old_unit}")))?;
    let active = unit_active(runner, old_unit)?;
    let enabled = unit_enabled(runner, old_unit)?;
    Ok(OldPaths {
        resolved,
        worker,
        sandbox,
        unit,
        active,
        enabled,
    })
}

fn old_paths(runner: &dyn CommandRunner) -> Result<OldPaths, MigrationError> {
    old_paths_at(runner, Path::new(OLD_ROOT), OLD_UNIT)
}

fn check_new_unit_not_active(runner: &dyn CommandRunner) -> Result<(), MigrationError> {
    if unit_active(runner, NEW_UNIT)? {
        return Err(migration_error(format!(
            "{NEW_UNIT} is already active; this script only migrates the old /opt deployment"
        )));
    }
    Ok(())
}

fn http_json(runner: &dyn CommandRunner, url: &str, timeout: u64) -> Result<Value, MigrationError> {
    let _ = runner;
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(timeout))
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|err| migration_error(format!("cannot query local Worker {url}: {err}")))?;
    response
        .into_json::<Value>()
        .map_err(|err| migration_error(format!("cannot query local Worker {url}: {err}")))
}

fn value_to_python_string(value: rusqlite::types::Value) -> String {
    match value {
        rusqlite::types::Value::Null => "None".to_string(),
        rusqlite::types::Value::Integer(value) => value.to_string(),
        rusqlite::types::Value::Real(value) => value.to_string(),
        rusqlite::types::Value::Text(value) => value,
        rusqlite::types::Value::Blob(value) => String::from_utf8_lossy(&value).into_owned(),
    }
}

fn db_status(database: &Path) -> Result<(BTreeMap<String, i64>, i64), MigrationError> {
    if !database.is_file() {
        return Err(migration_error(format!(
            "database not found: {}",
            database.display()
        )));
    }
    let connection = rusqlite::Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| migration_error(format!("cannot open database: {err}")))?;
    let mut statement = connection
        .prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status")
        .map_err(|err| migration_error(format!("cannot query tasks: {err}")))?;
    let rows = statement
        .query_map([], |row| {
            let status: rusqlite::types::Value = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((value_to_python_string(status), count))
        })
        .map_err(|err| migration_error(format!("cannot query tasks: {err}")))?;
    let mut statuses = BTreeMap::new();
    for row in rows {
        let (status, count) =
            row.map_err(|err| migration_error(format!("cannot read tasks row: {err}")))?;
        statuses.insert(status, count);
    }
    let sandboxes = connection
        .query_row("SELECT COUNT(*) FROM sandboxes", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap_or(0);
    Ok((statuses, sandboxes))
}

fn require_device_baseline(
    total: Option<i64>,
    idle: Option<i64>,
    expected: i64,
    allow_busy: bool,
) -> Result<(), MigrationError> {
    if total != Some(expected) {
        return Err(migration_error(format!(
            "GPU total does not match the fixed baseline: total={} expected={expected}",
            option_i64_repr(total)
        )));
    }
    if allow_busy {
        if idle.is_none_or(|value| value < 1) {
            return Err(migration_error(format!(
                "no idle GPU available for acceptance: idle={} expected>=1",
                option_i64_repr(idle)
            )));
        }
    } else if idle != Some(expected) {
        return Err(migration_error(format!(
            "idle GPU count does not match the fixed baseline: idle={} expected={expected}",
            option_i64_repr(idle)
        )));
    }
    log(format!(
        "device baseline: total={} idle={} allow_busy={}",
        option_i64_repr(total),
        option_i64_repr(idle),
        if allow_busy { "yes" } else { "no" }
    ));
    Ok(())
}

pub trait HostProc {
    fn host_mnt_ns(&self) -> Result<u64, String>;
    fn proc_mnt_ns(&self, pid: i32) -> Result<u64, String>;
    fn proc_cgroup(&self, pid: i32) -> Result<String, String>;
    fn proc_starttime_state(&self, pid: i32) -> Result<(String, u64), String>;
    fn proc_comm(&self, pid: i32) -> String;
    fn proc_exists(&self, pid: i32) -> bool;
}

#[derive(Debug, Default)]
pub struct ProcFs;

impl HostProc for ProcFs {
    fn host_mnt_ns(&self) -> Result<u64, String> {
        fs::metadata("/proc/1/ns/mnt")
            .map(|metadata| metadata.ino())
            .map_err(|err| err.to_string())
    }

    fn proc_mnt_ns(&self, pid: i32) -> Result<u64, String> {
        fs::metadata(format!("/proc/{pid}/ns/mnt"))
            .map(|metadata| metadata.ino())
            .map_err(|err| err.to_string())
    }

    fn proc_cgroup(&self, pid: i32) -> Result<String, String> {
        fs::read_to_string(format!("/proc/{pid}/cgroup")).map_err(|err| err.to_string())
    }

    fn proc_starttime_state(&self, pid: i32) -> Result<(String, u64), String> {
        let text =
            fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|err| err.to_string())?;
        let closing = text
            .rfind(')')
            .ok_or_else(|| format!("cannot parse /proc/{pid}/stat"))?;
        let fields: Vec<&str> = text[closing + 2..].split_whitespace().collect();
        if fields.len() < 20 {
            return Err(format!("short /proc/{pid}/stat"));
        }
        let state = fields[0].to_string();
        let starttime = fields[19]
            .parse::<u64>()
            .map_err(|err| format!("cannot parse /proc/{pid}/stat: {err}"))?;
        Ok((state, starttime))
    }

    fn proc_comm(&self, pid: i32) -> String {
        fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|text| text.trim().to_string())
            .unwrap_or_else(|_| "?".to_string())
    }

    fn proc_exists(&self, pid: i32) -> bool {
        Path::new(&format!("/proc/{pid}")).is_dir()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GpuJobSnapshot {
    pub pid: i32,
    pub comm: String,
    pub state: String,
    pub starttime: u64,
    pub cgroup: String,
    pub mnt_ns: u64,
    pub host_mnt_ns: u64,
}

pub type GpuJobSnapshots = BTreeMap<String, GpuJobSnapshot>;

fn inspect_host_gpu_jobs(
    proc_source: &dyn HostProc,
    pids: &[String],
) -> Result<GpuJobSnapshots, MigrationError> {
    let host_mnt = proc_source
        .host_mnt_ns()
        .map_err(|err| migration_error(format!("cannot read host mount namespace: {err}")))?;
    let mut snapshots = BTreeMap::new();
    for raw in pids {
        let pid = raw
            .trim()
            .parse::<i32>()
            .map_err(|_| migration_error(format!("invalid GPU compute PID: '{raw}'")))?;
        if pid <= 1 {
            return Err(migration_error(format!("refusing GPU compute PID {pid}")));
        }
        if !proc_source.proc_exists(pid) {
            return Err(migration_error(format!(
                "GPU compute PID {pid} disappeared before ownership proof"
            )));
        }
        let inspected = (|| -> Result<(String, u64, String, u64), String> {
            let (state, starttime) = proc_source.proc_starttime_state(pid)?;
            let cgroup = proc_source.proc_cgroup(pid)?;
            let mnt_ns = proc_source.proc_mnt_ns(pid)?;
            Ok((state, starttime, cgroup, mnt_ns))
        })();
        let (state, starttime, cgroup, mnt_ns) = inspected
            .map_err(|err| migration_error(format!("cannot prove GPU compute PID {pid}: {err}")))?;
        if state == "Z" {
            return Err(migration_error(format!(
                "GPU compute PID {pid} is a zombie, not live"
            )));
        }
        if mnt_ns != host_mnt {
            return Err(migration_error(format!(
                "GPU compute PID {pid} is not in the host mount namespace (mnt_ns={mnt_ns} host={host_mnt}); refusing container/unknown ownership"
            )));
        }
        for marker in ["sandbox_", "neu-box-worker.service", "neuboxd.service"] {
            if cgroup.contains(marker) {
                return Err(migration_error(format!(
                    "GPU compute PID {pid} belongs to {marker} (cgroup='{}'); refusing",
                    cgroup.trim()
                )));
            }
        }
        let comm = proc_source.proc_comm(pid);
        let snapshot = GpuJobSnapshot {
            pid,
            comm: comm.clone(),
            state,
            starttime,
            cgroup,
            mnt_ns,
            host_mnt_ns: host_mnt,
        };
        log(format!(
            "preserved host GPU job: pid={pid} comm={} starttime={starttime} cgroup={}",
            snapshot.comm,
            snapshot.cgroup.trim()
        ));
        snapshots.insert(pid.to_string(), snapshot);
    }
    Ok(snapshots)
}

fn verify_preserved_host_gpu_jobs(
    proc_source: &dyn HostProc,
    snapshots: &GpuJobSnapshots,
) -> Result<(), MigrationError> {
    if snapshots.is_empty() {
        return Ok(());
    }
    let mut ordered: Vec<(i32, &GpuJobSnapshot)> = snapshots
        .iter()
        .map(|(raw, snapshot)| {
            let pid = raw.parse::<i32>().unwrap_or(snapshot.pid);
            (pid, snapshot)
        })
        .collect();
    ordered.sort_by_key(|(pid, _)| *pid);
    for (pid, expected) in ordered {
        if !proc_source.proc_exists(pid) {
            log(format!(
                "preserved host GPU job pid={pid} ended naturally during migration; not claiming it was unaffected"
            ));
            continue;
        }
        let inspected = (|| -> Result<(String, u64, String, u64), String> {
            let (state, starttime) = proc_source.proc_starttime_state(pid)?;
            let cgroup = proc_source.proc_cgroup(pid)?;
            let mnt_ns = proc_source.proc_mnt_ns(pid)?;
            Ok((state, starttime, cgroup, mnt_ns))
        })();
        let (state, starttime, cgroup, mnt_ns) = inspected.map_err(|err| {
            migration_error(format!("cannot re-read preserved GPU job PID {pid}: {err}"))
        })?;
        if state == "Z" {
            log(format!(
                "preserved host GPU job pid={pid} is now a zombie/ended; not claiming it was unaffected"
            ));
            continue;
        }
        if starttime != expected.starttime {
            return Err(migration_error(format!(
                "preserved GPU job PID {pid} was reused (starttime {} -> {starttime})",
                expected.starttime
            )));
        }
        if cgroup != expected.cgroup {
            return Err(migration_error(format!(
                "preserved GPU job PID {pid} cgroup changed: '{:?}' -> '{:?}'",
                expected.cgroup, cgroup
            )));
        }
        if mnt_ns != expected.mnt_ns {
            return Err(migration_error(format!(
                "preserved GPU job PID {pid} mount namespace changed: {} -> {mnt_ns}",
                expected.mnt_ns
            )));
        }
        log(format!(
            "verified preserved host GPU job: pid={pid} starttime={starttime} cgroup={}",
            cgroup.trim()
        ));
    }
    Ok(())
}

fn check_gpu_safety(
    runner: &dyn CommandRunner,
    proc_source: &dyn HostProc,
    expected_devices: i64,
    allow_busy: bool,
    preserve_host_jobs: bool,
) -> Result<GpuJobSnapshots, MigrationError> {
    let inventory = run(
        runner,
        &["nvidia-smi", "--query-gpu=index", "--format=csv,noheader"],
        true,
        false,
        None,
        None,
    )?;
    if inventory.returncode != 0 {
        return Err(migration_error("nvidia-smi GPU inventory query failed"));
    }
    let observed = inventory
        .stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count() as i64;
    if observed != expected_devices {
        return Err(migration_error(format!(
            "nvidia-smi reports {observed} GPUs, expected {expected_devices}"
        )));
    }
    if allow_busy && !preserve_host_jobs {
        let memory = run(
            runner,
            &[
                "nvidia-smi",
                "--query-gpu=memory.used",
                "--format=csv,noheader,nounits",
            ],
            true,
            false,
            None,
            None,
        )?;
        if memory.returncode != 0 {
            return Err(migration_error("nvidia-smi GPU memory query failed"));
        }
        let mut values = Vec::new();
        for line in memory.stdout.lines() {
            let value = line.trim();
            if value.is_empty() {
                continue;
            }
            let parsed = value.parse::<f64>().map_err(|_| {
                migration_error(format!(
                    "cannot parse nvidia-smi memory.used value: '{value}'"
                ))
            })?;
            values.push(parsed);
        }
        if values.len() as i64 != expected_devices {
            return Err(migration_error(format!(
                "nvidia-smi returned {} memory values, expected {expected_devices}",
                values.len()
            )));
        }
        if values.iter().any(|value| *value > 200.0) {
            return Err(migration_error(format!(
                "--allow-busy-devices requires memory.used <= 200 MiB on every GPU; observed {values:?}"
            )));
        }
        log(format!(
            "busy-device safety: memory.used (MiB) = {values:?}"
        ));
    }
    let apps = run(
        runner,
        &[
            "nvidia-smi",
            "--query-compute-apps=pid",
            "--format=csv,noheader,nounits",
        ],
        true,
        false,
        None,
        None,
    )?;
    if apps.returncode != 0 {
        return Err(migration_error(
            "nvidia-smi compute-process query failed; refusing to guess GPU idleness",
        ));
    }
    let busy: Vec<String> = apps
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if !busy.is_empty() {
        if preserve_host_jobs {
            return inspect_host_gpu_jobs(proc_source, &busy);
        }
        return Err(migration_error(format!(
            "GPU compute processes still present; refusing migration: {busy:?}"
        )));
    }
    Ok(BTreeMap::new())
}

fn check_business_containers_do_not_request_gpus(
    runner: &dyn CommandRunner,
    container_ids: &[String],
) -> Result<(), MigrationError> {
    if container_ids.is_empty() {
        return Ok(());
    }
    let format = "{{.Id}}\t{{json .HostConfig.DeviceRequests}}\t{{.HostConfig.Privileged}}\t{{json .HostConfig.Devices}}";
    let mut argv = vec!["docker", "inspect", "--format", format];
    let ids: Vec<&str> = container_ids.iter().map(String::as_str).collect();
    argv.extend(ids);
    let completed = run(runner, &argv, true, true, None, None)?;
    for line in completed.stdout.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 4 {
            return Err(migration_error(format!(
                "cannot parse business-container inspect: {line:?}"
            )));
        }
        let container_id = fields[0];
        let requests = fields[1].trim();
        let privileged = fields[2].trim();
        let devices = fields[3].trim();
        if !matches!(requests, "" | "null" | "[]") {
            return Err(migration_error(format!(
                "business container {container_id} has a Docker device request; refusing --allow-busy-devices"
            )));
        }
        if privileged.eq_ignore_ascii_case("true") {
            return Err(migration_error(format!(
                "business container {container_id} is privileged; refusing --allow-busy-devices"
            )));
        }
        if !matches!(devices, "" | "null" | "[]") && devices.contains("/dev/nvidia") {
            return Err(migration_error(format!(
                "business container {container_id} explicitly mounts an NVIDIA device; refusing --allow-busy-devices"
            )));
        }
    }
    log("business containers: no GPU device request/privileged NVIDIA mount");
    Ok(())
}

fn sorted_glob(directory: &Path, prefix: &str) -> Result<Vec<PathBuf>, MigrationError> {
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory).map_err(|err| migration_error(err.to_string()))? {
        let entry = entry.map_err(|err| migration_error(err.to_string()))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with(prefix) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn check_idle(
    runner: &dyn CommandRunner,
    proc_source: &dyn HostProc,
    port: i64,
    database: &Path,
    expected_devices: i64,
    allow_busy: bool,
    preserve_host_jobs: bool,
) -> Result<(Value, GpuJobSnapshots), MigrationError> {
    let health = http_json(
        runner,
        &format!("http://127.0.0.1:{port}/healthz"),
        HTTP_TIMEOUT,
    )?;
    if !is_none_or_str(health.get("status"), "ok") {
        return Err(migration_error(format!(
            "old Worker health is not ok: {}",
            py_repr(health.get("status").unwrap_or(&Value::Null))
        )));
    }
    if health.get("role").and_then(Value::as_str) != Some("worker") {
        return Err(migration_error(format!(
            "old Worker health role is not worker: {}",
            py_repr(health.get("role").unwrap_or(&Value::Null))
        )));
    }
    if health.get("api_version").and_then(Value::as_i64) != Some(2) {
        return Err(migration_error(format!(
            "old Worker API is {}, expected 2",
            py_repr(health.get("api_version").unwrap_or(&Value::Null))
        )));
    }
    if !schema_version_ok(health.get("schema_version")) {
        return Err(migration_error(format!(
            "old Worker schema is {}, expected 3",
            py_repr(health.get("schema_version").unwrap_or(&Value::Null))
        )));
    }
    let status = http_json(
        runner,
        &format!("http://127.0.0.1:{port}/status"),
        HTTP_TIMEOUT,
    )?;
    if !is_none_or_str(status.get("status"), "online") {
        return Err(migration_error(format!(
            "old /status is {}",
            py_repr(status.get("status").unwrap_or(&Value::Null))
        )));
    }
    let Some(active_sandboxes) = status.get("active_sandboxes") else {
        return Err(migration_error(
            "old /status does not report active_sandboxes",
        ));
    };
    if !is_old_zero(active_sandboxes) {
        return Err(migration_error(format!(
            "old Worker still has active sandboxes: {}",
            py_repr(active_sandboxes)
        )));
    }
    let total = status.get("total_devices").and_then(Value::as_i64);
    let idle = status.get("idle_devices").and_then(Value::as_i64);
    require_device_baseline(total, idle, expected_devices, allow_busy)?;

    let (statuses, sandboxes) = db_status(database)?;
    let terminal: BTreeSet<&str> = [
        "completed",
        "success",
        "failed",
        "cancelled",
        "interrupted",
        "done",
    ]
    .into_iter()
    .collect();
    let nonterminal: BTreeMap<String, i64> = statuses
        .into_iter()
        .filter(|(key, value)| !terminal.contains(key.as_str()) && *value != 0)
        .collect();
    if !nonterminal.is_empty() || sandboxes != 0 {
        let tasks = serde_json::to_string(&nonterminal).unwrap_or_else(|_| "{}".to_string());
        return Err(migration_error(format!(
            "database still has active tasks/sandboxes: tasks={tasks} sandboxes={sandboxes}"
        )));
    }
    let cgroups = sorted_glob(Path::new("/sys/fs/cgroup"), "sandbox_")?;
    let states = sorted_glob(Path::new("/run/neu-box/sandbox-state"), "cgroup_id_")?;
    if !cgroups.is_empty() || !states.is_empty() {
        return Err(migration_error(format!(
            "old sandbox cgroups/state still exist: cgroups={cgroups:?} states={states:?}"
        )));
    }
    let gpu_jobs = check_gpu_safety(
        runner,
        proc_source,
        expected_devices,
        allow_busy,
        preserve_host_jobs,
    )?;
    log(format!(
        "idle: health worker/API2, active_sandboxes=0, DB/cgroups clean, GPUs={expected_devices}"
    ));
    Ok((status, gpu_jobs))
}

fn is_none_or_str(value: Option<&Value>, expected: &str) -> bool {
    match value {
        None => true,
        Some(Value::String(text)) => text == expected,
        _ => false,
    }
}

fn schema_version_ok(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(other) => other.as_i64() == Some(3),
    }
}

fn is_zero_or_none(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Number(number) => number.as_i64() == Some(0),
        Value::Bool(value) => !*value,
        _ => false,
    }
}

fn is_old_zero(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_i64() == Some(0),
        Value::Bool(value) => !*value,
        _ => false,
    }
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct ContainerInfo {
    name: String,
    pid: String,
    started_at: String,
    restart_count: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct DockerSnapshot {
    docker_pid: String,
    containers: BTreeMap<String, ContainerInfo>,
}

fn docker_snapshot(
    runner: &dyn CommandRunner,
    expected_containers: i64,
) -> Result<DockerSnapshot, MigrationError> {
    let listed_output = run(runner, &["docker", "ps", "-aq"], true, true, None, None)?;
    let listed: Vec<String> = listed_output
        .stdout
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if listed.len() as i64 != expected_containers {
        return Err(migration_error(format!(
            "expected {expected_containers} business containers, docker ps shows {}",
            listed.len()
        )));
    }
    let format = "{{.Id}}\t{{.Name}}\t{{.State.Pid}}\t{{.State.StartedAt}}\t{{.RestartCount}}";
    let mut argv = vec!["docker", "inspect", "--format", format];
    let ids: Vec<&str> = listed.iter().map(String::as_str).collect();
    argv.extend(ids);
    let completed = run(runner, &argv, true, true, None, None)?;
    let mut containers = BTreeMap::new();
    for line in completed.stdout.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 5 {
            return Err(migration_error(format!(
                "cannot parse docker inspect: {line:?}"
            )));
        }
        containers.insert(
            fields[0].to_string(),
            ContainerInfo {
                name: fields[1].trim_start_matches('/').to_string(),
                pid: fields[2].to_string(),
                started_at: fields[3].to_string(),
                restart_count: fields[4].to_string(),
            },
        );
    }
    let main_pid = run(
        runner,
        &[
            "systemctl",
            "show",
            "--property=MainPID",
            "--value",
            "docker",
        ],
        true,
        false,
        None,
        None,
    )?;
    let mut docker_pid = main_pid.stdout.trim().to_string();
    if docker_pid.is_empty() || docker_pid == "0" {
        let pid_file = Path::new("/run/docker.pid");
        docker_pid = if pid_file.is_file() {
            fs::read_to_string(pid_file)
                .unwrap_or_default()
                .trim()
                .to_string()
        } else {
            String::new()
        };
    }
    if docker_pid.is_empty() || docker_pid == "0" {
        return Err(migration_error("cannot determine docker MainPID"));
    }
    Ok(DockerSnapshot {
        docker_pid,
        containers,
    })
}

fn copy_tree_symlinks(source: &Path, destination: &Path) -> Result<(), MigrationError> {
    fs::create_dir_all(destination).map_err(|err| migration_error(err.to_string()))?;
    for entry in fs::read_dir(source).map_err(|err| migration_error(err.to_string()))? {
        let entry = entry.map_err(|err| migration_error(err.to_string()))?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let metadata =
            fs::symlink_metadata(&source_path).map_err(|err| migration_error(err.to_string()))?;
        if metadata.file_type().is_symlink() {
            let target =
                fs::read_link(&source_path).map_err(|err| migration_error(err.to_string()))?;
            std::os::unix::fs::symlink(&target, &destination_path)
                .map_err(|err| migration_error(err.to_string()))?;
        } else if metadata.is_dir() {
            copy_tree_symlinks(&source_path, &destination_path)?;
        } else {
            fs::copy(&source_path, &destination_path)
                .map_err(|err| migration_error(err.to_string()))?;
        }
        let permissions = fs::Permissions::from_mode(metadata.permissions().mode() & 0o7777);
        if !metadata.file_type().is_symlink() {
            let _ = fs::set_permissions(&destination_path, permissions);
        }
    }
    Ok(())
}

fn backup_database(database: &Path, destination: &Path) -> Result<(), MigrationError> {
    let source = rusqlite::Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| migration_error(format!("cannot open source database: {err}")))?;
    let mut target = rusqlite::Connection::open(destination)
        .map_err(|err| migration_error(format!("cannot open backup database: {err}")))?;
    {
        let backup = Backup::new(&source, &mut target)
            .map_err(|err| migration_error(format!("database backup failed: {err}")))?;
        backup
            .run_to_completion(5, Duration::from_millis(250), None)
            .map_err(|err| migration_error(format!("database backup failed: {err}")))?;
    }
    let integrity: String = target
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|err| migration_error(format!("database integrity check failed: {err}")))?;
    if integrity != "ok" {
        return Err(migration_error(format!(
            "database backup integrity check failed: {integrity}"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct BackupOptions<'a> {
    deb: &'a Path,
    backup_dir: Option<PathBuf>,
    skip_old_deployment_copy: bool,
}

fn backup_state(
    options: &BackupOptions<'_>,
    paths: &OldPaths,
    status: &Value,
    docker: &DockerSnapshot,
    gpu_jobs: &GpuJobSnapshots,
) -> Result<PathBuf, MigrationError> {
    let stamp = utc_compact_now();
    let backup = options
        .backup_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("/var/backups/neu-box/manual-migration-{stamp}")));
    if backup.exists() {
        let mut entries = fs::read_dir(&backup).map_err(|err| migration_error(err.to_string()))?;
        if entries.next().is_some() {
            return Err(migration_error(format!(
                "backup directory is not empty: {}",
                backup.display()
            )));
        }
    }
    fs::create_dir_all(&backup).map_err(|err| migration_error(err.to_string()))?;
    let _ = fs::set_permissions(&backup, fs::Permissions::from_mode(0o700));
    let config = read_env_file(Path::new(CONFIG));
    let database = PathBuf::from(
        config
            .get("NEU_BOX_DB_PATH")
            .filter(|value| !value.is_empty())
            .map(String::as_str)
            .unwrap_or(DB_DEFAULT),
    );
    let destination_db = backup.join("neu_box.db");
    backup_database(&database, &destination_db)?;
    let config_dir = backup.join("config");
    fs::create_dir_all(&config_dir).map_err(|err| migration_error(err.to_string()))?;
    let _ = fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700));
    for source_path in [Path::new(CONFIG), Path::new(RUNTIME_CONFIG)] {
        if source_path.is_file() {
            let file_name = source_path
                .file_name()
                .ok_or_else(|| migration_error("config path has no file name"))?;
            fs::copy(source_path, config_dir.join(file_name))
                .map_err(|err| migration_error(err.to_string()))?;
        }
    }
    let unit_dir = backup.join("unit");
    fs::create_dir_all(&unit_dir).map_err(|err| migration_error(err.to_string()))?;
    let _ = fs::set_permissions(&unit_dir, fs::Permissions::from_mode(0o700));
    let unit_name = paths
        .unit
        .file_name()
        .ok_or_else(|| migration_error("unit path has no file name"))?;
    fs::copy(&paths.unit, unit_dir.join(unit_name))
        .map_err(|err| migration_error(err.to_string()))?;
    if !options.skip_old_deployment_copy {
        let old_deploy = backup.join("old-deploy");
        copy_tree_symlinks(&paths.resolved, &old_deploy)?;
    }
    let runtime_config = Path::new(RUNTIME_CONFIG);
    let metadata = json!({
        "created_at": stamp,
        "old_root": OLD_ROOT,
        "old_resolved": paths.resolved.display().to_string(),
        "old_worker": paths.worker.display().to_string(),
        "old_sandbox": paths.sandbox.display().to_string(),
        "old_unit": paths.unit.display().to_string(),
        "old_unit_active": paths.active,
        "old_unit_enabled": paths.enabled,
        "worker_status": status,
        "docker": docker,
        "gpu_jobs": gpu_jobs,
        "database": database.display().to_string(),
        "config": CONFIG,
        "runtime_config": if runtime_config.is_file() { Some(RUNTIME_CONFIG) } else { None },
        "package": options.deb.display().to_string(),
    });
    let metadata_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&metadata)
            .map_err(|err| migration_error(format!("cannot encode metadata: {err}")))?
    );
    fs::write(backup.join("metadata.json"), metadata_text)
        .map_err(|err| migration_error(err.to_string()))?;
    let gpu_text = format!(
        "{}\n",
        serde_json::to_string_pretty(gpu_jobs)
            .map_err(|err| migration_error(format!("cannot encode gpu jobs: {err}")))?
    );
    fs::write(backup.join("gpu-jobs.json"), gpu_text)
        .map_err(|err| migration_error(err.to_string()))?;
    log(format!("backup: {}", backup.display()));
    Ok(backup)
}

fn stop_old(runner: &dyn CommandRunner, paths: &OldPaths) -> Result<(), MigrationError> {
    if paths.active {
        run(
            runner,
            &["systemctl", "stop", OLD_UNIT],
            false,
            true,
            None,
            None,
        )?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while unit_active(runner, OLD_UNIT)? {
            if Instant::now() >= deadline {
                return Err(migration_error("old unit did not stop"));
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
    run(
        runner,
        &["systemctl", "disable", OLD_UNIT],
        false,
        false,
        None,
        None,
    )?;
    if unit_active(runner, OLD_UNIT)? || unit_enabled(runner, OLD_UNIT)? {
        return Err(migration_error(
            "old unit is still active/enabled after stop/disable",
        ));
    }
    log(format!("old unit stopped and disabled: {OLD_UNIT}"));
    Ok(())
}

fn cleanup_old(runner: &dyn CommandRunner, paths: &OldPaths) -> Result<(), MigrationError> {
    log(format!(
        "running original clean-up: {}",
        paths.sandbox.display()
    ));
    let sandbox_text = paths.sandbox.display().to_string();
    let completed = run(
        runner,
        &[&sandbox_text, "cleanup"],
        false,
        false,
        None,
        None,
    )?;
    if completed.returncode != 0 {
        return Err(migration_error(format!(
            "old sandbox.sh cleanup failed (exit {})",
            completed.returncode
        )));
    }
    for pin in ["/sys/fs/bpf/device_block", "/sys/fs/bpf/sandbox_maps"] {
        if fs::symlink_metadata(pin).is_ok() {
            return Err(migration_error(format!(
                "old BPF pin still present after cleanup: {pin}"
            )));
        }
    }
    let cgroups = sorted_glob(Path::new("/sys/fs/cgroup"), "sandbox_")?;
    let states = sorted_glob(Path::new("/run/neu-box/sandbox-state"), "cgroup_id_")?;
    if !cgroups.is_empty() || !states.is_empty() {
        return Err(migration_error(format!(
            "old sandbox cgroups/state remain after cleanup: cgroups={cgroups:?} states={states:?}"
        )));
    }
    if let Ok(bpftool) = command_path("bpftool") {
        let completed = run(
            runner,
            &[&bpftool, "cgroup", "show", "/sys/fs/cgroup"],
            true,
            false,
            None,
            None,
        )?;
        if completed.returncode != 0 {
            return Err(migration_error(format!(
                "bpftool cgroup show failed (exit {}); cannot prove the old device_reserve program is detached: {}",
                completed.returncode,
                completed.stderr.trim()
            )));
        }
        if completed.stdout.contains("device_reserve") {
            return Err(migration_error(
                "old device_reserve program is still attached to the root cgroup",
            ));
        }
    } else {
        return Err(migration_error(
            "bpftool not found; cannot prove the old device_reserve program is detached after cleanup. Install bpftool (or provide it on PATH) and re-run; do not install the DEB while an old cgroup-device program may still be attached.",
        ));
    }
    log("old sandbox/BPF state cleaned; snap pins were not touched");
    Ok(())
}

fn move_old_root_at(old_root: &Path, stamp: &str) -> Result<PathBuf, MigrationError> {
    let parent = old_root
        .parent()
        .ok_or_else(|| migration_error("old root has no parent"))?;
    let target = parent.join(format!("current.pre-deb-{stamp}"));
    if target.exists() || fs::symlink_metadata(&target).is_ok() {
        return Err(migration_error(format!(
            "old-deployment rename target already exists: {}",
            target.display()
        )));
    }
    fs::rename(old_root, &target).map_err(|err| migration_error(err.to_string()))?;
    log(format!(
        "old deployment symlink moved: {} -> {}",
        old_root.display(),
        target.display()
    ));
    Ok(target)
}

fn move_old_root(old_root: &Path) -> Result<PathBuf, MigrationError> {
    let stamp = utc_compact_now();
    move_old_root_at(old_root, &stamp)
}

fn restore_old_service(runner: &dyn CommandRunner, paths: &OldPaths) -> Result<(), MigrationError> {
    log("restoring old unit after pre-install failure");
    run(
        runner,
        &["systemctl", "enable", OLD_UNIT],
        false,
        false,
        None,
        None,
    )?;
    if paths.active {
        run(
            runner,
            &["systemctl", "start", OLD_UNIT],
            false,
            false,
            None,
            None,
        )?;
    }
    run(
        runner,
        &["systemctl", "daemon-reload"],
        false,
        false,
        None,
        None,
    )?;
    Ok(())
}

fn install_deb(runner: &dyn CommandRunner, deb: &Path) -> Result<(), MigrationError> {
    let env = vec![
        ("DEBIAN_FRONTEND".to_string(), "noninteractive".to_string()),
        ("APT_LISTCHANGES_FRONTEND".to_string(), "none".to_string()),
    ];
    let deb_text = deb.display().to_string();
    run(
        runner,
        &[
            "apt-get",
            "install",
            "-y",
            "-o",
            "Dpkg::Options::=--force-confdef",
            "-o",
            "Dpkg::Options::=--force-confold",
            "--allow-downgrades",
            &deb_text,
        ],
        false,
        true,
        Some(&env),
        None,
    )?;
    Ok(())
}

fn set_owner_root(path: &Path) {
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    // SAFETY: c_path is a valid NUL-terminated path; chown failure is intentionally ignored.
    let _ = unsafe { libc::chown(c_path.as_ptr(), 0, 0) };
}

fn restore_config_at(
    backup: &Path,
    config_path: &Path,
    runtime_config_path: &Path,
) -> Result<(), MigrationError> {
    let source_dir = backup.join("config");
    let config_name = config_path
        .file_name()
        .ok_or_else(|| migration_error("config path has no file name"))?;
    let runtime_name = runtime_config_path
        .file_name()
        .ok_or_else(|| migration_error("runtime config path has no file name"))?;
    let source_config = source_dir.join(config_name);
    if !source_config.is_file() {
        let name = config_name.to_string_lossy();
        return Err(migration_error(format!("backup is missing {name}")));
    }
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).map_err(|err| migration_error(err.to_string()))?;
    }
    fs::copy(&source_config, config_path).map_err(|err| migration_error(err.to_string()))?;
    let _ = fs::set_permissions(config_path, fs::Permissions::from_mode(0o640));
    set_owner_root(config_path);
    let runtime = source_dir.join(runtime_name);
    if runtime.is_file() {
        if let Some(parent) = runtime_config_path.parent() {
            fs::create_dir_all(parent).map_err(|err| migration_error(err.to_string()))?;
        }
        fs::copy(&runtime, runtime_config_path).map_err(|err| migration_error(err.to_string()))?;
        let _ = fs::set_permissions(runtime_config_path, fs::Permissions::from_mode(0o640));
        set_owner_root(runtime_config_path);
    }
    log(format!(
        "restored site configuration from {}",
        source_dir.display()
    ));
    Ok(())
}

fn restore_config(backup: &Path) -> Result<(), MigrationError> {
    restore_config_at(backup, Path::new(CONFIG), Path::new(RUNTIME_CONFIG))
}

fn verify_installed(
    runner: &dyn CommandRunner,
    target: &BTreeMap<String, String>,
) -> Result<(), MigrationError> {
    let format = "${Package}\n${Version}\n${Architecture}\n";
    let format_argument = format!("-f={format}");
    let completed = run(
        runner,
        &["dpkg-query", "-W", &format_argument, "neubox"],
        true,
        true,
        None,
        None,
    )?;
    let fields: Vec<String> = completed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if fields.len() < 3 || fields[0] != "neubox" {
        return Err(migration_error(format!(
            "installed package is not neubox: {}",
            completed.stdout.trim()
        )));
    }
    let expected_version = target.get("version").map(String::as_str).unwrap_or("");
    if fields[1] != expected_version {
        return Err(migration_error(format!(
            "installed version {}, expected {expected_version}",
            fields[1]
        )));
    }
    if fields[2] != "amd64" {
        return Err(migration_error(format!(
            "installed architecture {}, expected amd64",
            fields[2]
        )));
    }
    log(format!("verified installed: neubox {} amd64", fields[1]));
    Ok(())
}

fn docker_live_runtime(runner: &dyn CommandRunner) -> Result<bool, MigrationError> {
    let default_runtime = run(
        runner,
        &["docker", "info", "--format", "{{.DefaultRuntime}}"],
        true,
        false,
        None,
        None,
    )?;
    if default_runtime.returncode != 0 || default_runtime.stdout.trim() != RUNTIME_NAME {
        return Ok(false);
    }
    let runtimes = run(
        runner,
        &["docker", "info", "--format", "{{json .Runtimes}}"],
        true,
        false,
        None,
        None,
    )?;
    if runtimes.returncode != 0 {
        return Ok(false);
    }
    let Ok(parsed) = serde_json::from_str::<Value>(runtimes.stdout.trim()) else {
        return Ok(false);
    };
    let matches = parsed
        .get(RUNTIME_NAME)
        .and_then(|value| value.get("path"))
        .and_then(Value::as_str)
        == Some(RUNTIME_PATH);
    Ok(matches)
}

fn reload_docker(runner: &dyn CommandRunner) -> Result<(), MigrationError> {
    run(
        runner,
        &["systemctl", "reload", "docker"],
        false,
        true,
        None,
        None,
    )?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !docker_live_runtime(runner)? {
        if Instant::now() >= deadline {
            return Err(migration_error(
                "Docker did not load neu-box-runtime after reload; Docker was NOT restarted",
            ));
        }
        thread::sleep(Duration::from_secs(1));
    }
    log("Docker reloaded (SIGHUP); containers were not restarted");
    Ok(())
}

fn setup_new(
    runner: &dyn CommandRunner,
    timeout: i64,
    new_neubox: &Path,
) -> Result<(), MigrationError> {
    let neubox_text = new_neubox.display().to_string();
    let timeout_text = timeout.to_string();
    let completed = run(
        runner,
        &[&neubox_text, "node", "setup", "--timeout", &timeout_text],
        false,
        false,
        None,
        None,
    )?;
    if completed.returncode == 0 {
        log("new setup completed and resumed the Worker");
        return Ok(());
    }
    if completed.returncode != 2 {
        return Err(migration_error(format!(
            "new setup failed (exit {}); Worker remains paused",
            completed.returncode
        )));
    }
    log("new setup wrote Docker config but needs a reload; reloading Docker");
    reload_docker(runner)?;
    run(
        runner,
        &[&neubox_text, "node", "resume"],
        false,
        true,
        None,
        None,
    )?;
    log("new Worker resumed after Docker reload");
    Ok(())
}

fn post_status(
    runner: &dyn CommandRunner,
    proc_source: &dyn HostProc,
    port: i64,
    expected_devices: i64,
    allow_busy: bool,
    preserve_host_jobs: bool,
    gpu_jobs: &GpuJobSnapshots,
) -> Result<(), MigrationError> {
    let status = http_json(
        runner,
        &format!("http://127.0.0.1:{port}/status"),
        HTTP_TIMEOUT,
    )?;
    let maintenance = status.get("maintenance").and_then(Value::as_object);
    let Some(maintenance) = maintenance else {
        return Err(migration_error(
            "new Worker did not expose maintenance status",
        ));
    };
    if is_truthy(maintenance.get("paused")) {
        return Err(migration_error("new Worker is still paused"));
    }
    for key in ["running_tasks", "running_acquires", "dispatching"] {
        if let Some(value) = maintenance.get(key)
            && !is_zero_or_none(value)
        {
            return Err(migration_error(format!(
                "new Worker not idle: {key}={}",
                py_repr(value)
            )));
        }
    }
    if let Some(value) = status.get("active_sandboxes")
        && !is_zero_or_none(value)
    {
        return Err(migration_error("new Worker still has active sandboxes"));
    }
    let total = status.get("total_devices").and_then(Value::as_i64);
    let idle = status.get("idle_devices").and_then(Value::as_i64);
    require_device_baseline(total, idle, expected_devices, allow_busy)?;
    if preserve_host_jobs {
        verify_preserved_host_gpu_jobs(proc_source, gpu_jobs)?;
    } else {
        check_gpu_safety(runner, proc_source, expected_devices, allow_busy, false)?;
    }
    log(format!(
        "new Worker status: devices total={} idle={}, no active sandboxes",
        option_i64_repr(total),
        option_i64_repr(idle)
    ));
    Ok(())
}

fn compare_docker(before: &DockerSnapshot, after: &DockerSnapshot) -> Result<(), MigrationError> {
    if before.docker_pid != after.docker_pid {
        return Err(migration_error(format!(
            "Docker PID changed: {} -> {} (reload must not restart Docker)",
            before.docker_pid, after.docker_pid
        )));
    }
    if before.containers != after.containers {
        let before_json = serde_json::to_string(&before.containers).unwrap_or_default();
        let after_json = serde_json::to_string(&after.containers).unwrap_or_default();
        return Err(migration_error(format!(
            "business containers changed across migration; before={before_json} after={after_json}"
        )));
    }
    log(format!(
        "Docker PID {} unchanged; {} containers unchanged (ID/PID/StartedAt/RestartCount)",
        before.docker_pid,
        before.containers.len()
    ));
    Ok(())
}

#[derive(Clone, Debug)]
pub struct MigrationArgs {
    pub deb: String,
    pub apply: bool,
    pub backup_dir: Option<String>,
    pub expected_devices: i64,
    pub preserve_host_gpu_jobs: bool,
    pub allow_busy_devices: bool,
    pub expected_containers: i64,
    pub timeout: i64,
    pub skip_old_deployment_copy: bool,
}

impl Default for MigrationArgs {
    fn default() -> Self {
        Self {
            deb: String::new(),
            apply: false,
            backup_dir: None,
            expected_devices: 4,
            preserve_host_gpu_jobs: false,
            allow_busy_devices: false,
            expected_containers: 5,
            timeout: 120,
            skip_old_deployment_copy: false,
        }
    }
}

#[derive(Debug)]
enum MigrateParsed {
    Args(MigrationArgs),
    Help,
}

fn parse_i64(option: &str, value: &str) -> Result<i64, String> {
    value
        .parse::<i64>()
        .map_err(|_| format!("argument {option}: invalid int value: '{value}'"))
}

fn parse_cli(args: &[String]) -> Result<MigrateParsed, String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(MigrateParsed::Help);
    }
    let mut parsed = MigrationArgs::default();
    let mut deb: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!("unrecognized arguments: {arg}"));
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg.as_str(), None),
        };
        if matches!(
            name,
            "--apply"
                | "--preserve-host-gpu-jobs"
                | "--allow-busy-devices"
                | "--skip-old-deployment-copy"
        ) {
            if inline.is_some() {
                return Err(format!("argument {name}: ignored explicit argument"));
            }
            match name {
                "--apply" => parsed.apply = true,
                "--preserve-host-gpu-jobs" => parsed.preserve_host_gpu_jobs = true,
                "--allow-busy-devices" => parsed.allow_busy_devices = true,
                "--skip-old-deployment-copy" => parsed.skip_old_deployment_copy = true,
                _ => {}
            }
            index += 1;
            continue;
        }
        let mut take_value = |option: &str| -> Result<String, String> {
            if let Some(value) = inline {
                return Ok(value.to_string());
            }
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("argument {option}: expected one argument"))
        };
        match name {
            "--deb" => deb = Some(take_value(name)?),
            "--backup-dir" => parsed.backup_dir = Some(take_value(name)?),
            "--expected-devices" => parsed.expected_devices = parse_i64(name, &take_value(name)?)?,
            "--expected-containers" => {
                parsed.expected_containers = parse_i64(name, &take_value(name)?)?
            }
            "--timeout" => parsed.timeout = parse_i64(name, &take_value(name)?)?,
            _ => return Err(format!("unrecognized arguments: {arg}")),
        }
        index += 1;
    }
    parsed.deb = deb.ok_or_else(|| "the following arguments are required: --deb".to_string())?;
    Ok(MigrateParsed::Args(parsed))
}

fn validate_arguments(args: &MigrationArgs, effective_uid: u32) -> Result<(), String> {
    if args.apply && effective_uid != 0 {
        return Err("--apply must run as root".to_string());
    }
    if args.timeout <= 0 {
        return Err("--timeout must be positive".to_string());
    }
    if args.preserve_host_gpu_jobs && !args.allow_busy_devices {
        return Err("--preserve-host-gpu-jobs requires --allow-busy-devices".to_string());
    }
    Ok(())
}

fn print_help() {
    println!(
        "usage: neubox-migrate-legacy-opt --deb PATH [options]\n\n\
         One-shot, review-first migration from the old /opt Neu Box deployment to DEB."
    );
}

fn execute_migration(
    runner: &dyn CommandRunner,
    proc_source: &dyn HostProc,
    args: &MigrationArgs,
    deb: &Path,
) -> Result<(), MigrationError> {
    APT_STARTED.store(false, Ordering::SeqCst);
    check_host(runner, args.expected_devices)?;
    let target = check_package(runner, deb)?;
    if installed_package(runner)?.is_some() {
        return Err(migration_error(
            "neubox is already installed; this script only migrates the old /opt deployment. Use `neubox node update` or apt for a normal upgrade.",
        ));
    }
    check_new_unit_not_active(runner)?;
    let paths = old_paths(runner)?;
    let config = read_env_file(Path::new(CONFIG));
    let database = PathBuf::from(
        config
            .get("NEU_BOX_DB_PATH")
            .filter(|value| !value.is_empty())
            .map(String::as_str)
            .unwrap_or(DB_DEFAULT),
    );
    let port = match config.get("NEU_BOX_PORT").filter(|value| !value.is_empty()) {
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| migration_error(format!("invalid NEU_BOX_PORT: {value}")))?,
        None => 59075,
    };
    log(format!(
        "old deployment: {OLD_ROOT} -> {}",
        paths.resolved.display()
    ));
    log(format!(
        "old unit: {} (active={} enabled={})",
        paths.unit.display(),
        py_bool(paths.active),
        py_bool(paths.enabled)
    ));
    let (status, gpu_jobs) = check_idle(
        runner,
        proc_source,
        port,
        &database,
        args.expected_devices,
        args.allow_busy_devices,
        args.preserve_host_gpu_jobs,
    )?;
    let docker = docker_snapshot(runner, args.expected_containers)?;
    if args.allow_busy_devices {
        let ids: Vec<String> = docker.containers.keys().cloned().collect();
        check_business_containers_do_not_request_gpus(runner, &ids)?;
    }
    log(format!(
        "Docker: pid={} containers={}",
        docker.docker_pid,
        docker.containers.len()
    ));

    if !args.apply {
        log("");
        log("DRY-RUN passed. No state was changed.");
        log("Re-run with sudo and --apply to perform the migration.");
        return Ok(());
    }

    let backup_options = BackupOptions {
        deb,
        backup_dir: args.backup_dir.as_ref().map(|value| expanduser(value)),
        skip_old_deployment_copy: args.skip_old_deployment_copy,
    };
    let backup = backup_state(&backup_options, &paths, &status, &docker, &gpu_jobs)?;
    if let Err(err) = (|| -> Result<(), MigrationError> {
        stop_old(runner, &paths)?;
        cleanup_old(runner, &paths)?;
        move_old_root(Path::new(OLD_ROOT))?;
        Ok(())
    })() {
        restore_old_service(runner, &paths)?;
        return Err(err);
    }
    APT_STARTED.store(true, Ordering::SeqCst);
    if let Err(err) = (|| -> Result<(), MigrationError> {
        install_deb(runner, deb)?;
        restore_config(&backup)?;
        verify_installed(runner, &target)?;
        Ok(())
    })() {
        log("");
        log("Migration stopped before the new setup completed.");
        log(format!("Backup: {}", backup.display()));
        log(
            "apt/dpkg was attempted, so the old Worker will NOT be restarted (schema may already have advanced). Keep the Worker paused and inspect the backup/diagnostics.",
        );
        return Err(err);
    }
    setup_new(runner, args.timeout, Path::new(NEW_NEUBOX))?;
    let after = docker_snapshot(runner, args.expected_containers)?;
    compare_docker(&docker, &after)?;
    post_status(
        runner,
        proc_source,
        port,
        args.expected_devices,
        args.allow_busy_devices,
        args.preserve_host_gpu_jobs,
        &gpu_jobs,
    )?;
    log("");
    log("MIGRATION COMPLETE");
    log(format!("Backup: {}", backup.display()));
    log(
        "GPU functional checks (external open denial/release, hook registration, CUDA smoke test) are still a separate maintenance-window step.",
    );
    Ok(())
}

pub fn run_cli(args: &[String], runner: &dyn CommandRunner, proc_source: &dyn HostProc) -> i32 {
    let parsed = match parse_cli(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            log_stderr("usage: neubox-migrate-legacy-opt --deb PATH [options]");
            log_stderr(format!("neubox-migrate-legacy-opt: error: {message}"));
            return 2;
        }
    };
    let parsed = match parsed {
        MigrateParsed::Help => {
            print_help();
            return 0;
        }
        MigrateParsed::Args(args) => args,
    };
    // SAFETY: geteuid is a simple query with no preconditions.
    let effective_uid = unsafe { libc::geteuid() };
    if let Err(message) = validate_arguments(&parsed, effective_uid) {
        log_stderr("usage: neubox-migrate-legacy-opt --deb PATH [options]");
        log_stderr(format!("neubox-migrate-legacy-opt: error: {message}"));
        return 2;
    }
    let deb = resolve_lenient(&expanduser(&parsed.deb)).unwrap_or_else(|_| expanduser(&parsed.deb));
    let result = execute_migration(runner, proc_source, &parsed, &deb);
    match result {
        Ok(()) => 0,
        Err(err) => {
            if APT_STARTED.load(Ordering::SeqCst) {
                log_stderr(
                    "migration failed after apt/dpkg was attempted; the old Worker will NOT be restarted automatically. Keep it paused and inspect the backup/diagnostics.",
                );
            }
            log_stderr(format!("migration failed: {err}"));
            1
        }
    }
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_cli(&args, &SystemRunner, &ProcFs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;
    use std::sync::Mutex;
    use tempfile::tempdir;

    struct FakeRunner {
        responses: Mutex<VecDeque<CommandOutput>>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        fn new(responses: Vec<CommandOutput>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            argv: &[String],
            _capture: bool,
            _env: Option<&[(String, String)]>,
            _timeout: Option<u64>,
        ) -> Result<CommandOutput, MigrationError> {
            self.calls.lock().unwrap().push(argv.to_vec());
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default();
            Ok(response)
        }
    }

    fn output(returncode: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            returncode,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn read_env_file_ignores_comments_and_quotes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("worker.env");
        fs::write(
            &path,
            "# comment\nNEU_BOX_PORT=59075\nNEU_BOX_DB_PATH=\"/var/lib/neu-box/worker/neu_box.db\"\nEMPTY=\n",
        )
        .unwrap();
        let values = read_env_file(&path);
        assert_eq!(
            values.get("NEU_BOX_PORT").map(String::as_str),
            Some("59075")
        );
        assert_eq!(
            values.get("NEU_BOX_DB_PATH").map(String::as_str),
            Some("/var/lib/neu-box/worker/neu_box.db")
        );
        assert_eq!(values.get("EMPTY").map(String::as_str), Some(""));
    }

    #[test]
    fn os_release_parser_extracts_id_and_version() {
        let values = parse_os_release_text("ID=ubuntu\nVERSION_ID=\"20.04\"\nNAME=Ubuntu\n");
        assert_eq!(values.get("ID").map(String::as_str), Some("ubuntu"));
        assert_eq!(values.get("VERSION_ID").map(String::as_str), Some("20.04"));
    }

    #[test]
    fn compare_docker_requires_identical_pid_and_containers() {
        let container = ContainerInfo {
            name: "a".to_string(),
            pid: "42".to_string(),
            started_at: "t".to_string(),
            restart_count: "0".to_string(),
        };
        let mut containers = BTreeMap::new();
        containers.insert("abc".to_string(), container.clone());
        let before = DockerSnapshot {
            docker_pid: "3140".to_string(),
            containers: containers.clone(),
        };
        let after = before.clone();
        compare_docker(&before, &after).unwrap();

        let changed_pid = DockerSnapshot {
            docker_pid: "3141".to_string(),
            ..after.clone()
        };
        let error = compare_docker(&before, &changed_pid).unwrap_err();
        assert!(error.0.contains("Docker PID changed"));

        let mut changed_containers = BTreeMap::new();
        changed_containers.insert(
            "abc".to_string(),
            ContainerInfo {
                pid: "43".to_string(),
                ..container
            },
        );
        let changed = DockerSnapshot {
            docker_pid: "3140".to_string(),
            containers: changed_containers,
        };
        let error = compare_docker(&before, &changed).unwrap_err();
        assert!(error.0.contains("containers changed"));
    }

    #[test]
    fn restore_config_preserves_site_values_and_runtime_env() {
        let directory = tempdir().unwrap();
        let backup = directory.path().join("backup");
        let config_dir = backup.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let config = directory.path().join("etc/worker.env");
        let runtime = directory.path().join("etc/runtime.env");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "NEW_DEFAULT=1\n").unwrap();
        fs::write(&runtime, "OLD_DEFAULT=1\n").unwrap();
        fs::write(
            config_dir.join("worker.env"),
            "NEU_BOX_PORT=61234\nSITE=keep\n",
        )
        .unwrap();
        fs::write(
            config_dir.join("runtime.env"),
            "NEU_BOX_DRIVER_HANDLER=/site/handler\n",
        )
        .unwrap();
        restore_config_at(&backup, &config, &runtime).unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "NEU_BOX_PORT=61234\nSITE=keep\n"
        );
        assert_eq!(
            fs::read_to_string(&runtime).unwrap(),
            "NEU_BOX_DRIVER_HANDLER=/site/handler\n"
        );
        assert_eq!(file_mode_for_test(&config), 0o640);
    }

    fn file_mode_for_test(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn allow_busy_relaxes_only_the_idle_count() {
        require_device_baseline(Some(4), Some(4), 4, false).unwrap();
        let error = require_device_baseline(Some(4), Some(2), 4, false).unwrap_err();
        assert!(error.0.contains("idle GPU count"));

        require_device_baseline(Some(4), Some(2), 4, true).unwrap();
        let error = require_device_baseline(Some(4), Some(0), 4, true).unwrap_err();
        assert!(error.0.contains("no idle GPU"));
        let error = require_device_baseline(Some(3), Some(1), 4, true).unwrap_err();
        assert!(error.0.contains("GPU total"));
    }

    #[test]
    fn busy_device_safety_accepts_low_memory_and_rejects_bad_values() {
        let proc_source = FakeProc::default();
        let runner = FakeRunner::new(vec![
            output(0, "0\n1\n2\n3\n", ""),
            output(0, "0\n0\n0\n0\n", ""),
            output(0, "", ""),
        ]);
        check_gpu_safety(&runner, &proc_source, 4, true, false).unwrap();
        let calls = runner.calls();
        assert!(
            calls
                .iter()
                .any(|call| call.join(" ").contains("memory.used"))
        );
        assert!(
            calls
                .iter()
                .any(|call| call.join(" ").contains("compute-apps"))
        );

        let runner = FakeRunner::new(vec![
            output(0, "0\n1\n2\n3\n", ""),
            output(0, "0\n0\n250\n0\n", ""),
            output(0, "", ""),
        ]);
        let error = check_gpu_safety(&runner, &proc_source, 4, true, false).unwrap_err();
        assert!(error.0.contains("memory.used"));

        let runner = FakeRunner::new(vec![
            output(0, "0\n1\n2\n3\n", ""),
            output(0, "12345\n", ""),
        ]);
        let error = check_gpu_safety(&runner, &proc_source, 4, false, false).unwrap_err();
        assert!(error.0.contains("compute processes"));
    }

    #[test]
    fn preserve_host_jobs_skips_memory_and_returns_snapshots() {
        let proc_source = FakeProc::default();
        let runner = FakeRunner::new(vec![
            output(0, "0\n1\n2\n3\n", ""),
            output(0, "992039\n", ""),
        ]);
        let snapshots = check_gpu_safety(&runner, &proc_source, 4, true, true).unwrap();
        assert!(snapshots.contains_key("992039"));
        assert!(
            !runner
                .calls()
                .iter()
                .any(|call| call.join(" ").contains("memory.used"))
        );
    }

    #[derive(Default)]
    struct FakeProc {
        state: Mutex<Option<FakeProcState>>,
    }

    #[derive(Clone)]
    struct FakeProcState {
        host_mnt: u64,
        proc_mnt: u64,
        cgroup: String,
        state_and_start: Option<(String, u64)>,
        exists: bool,
    }

    impl FakeProc {
        fn with_state(state: FakeProcState) -> Self {
            Self {
                state: Mutex::new(Some(state)),
            }
        }
    }

    impl HostProc for FakeProc {
        fn host_mnt_ns(&self) -> Result<u64, String> {
            let guard = self.state.lock().unwrap();
            if let Some(state) = guard.as_ref() {
                Ok(state.host_mnt)
            } else {
                Ok(100)
            }
        }
        fn proc_mnt_ns(&self, _pid: i32) -> Result<u64, String> {
            let guard = self.state.lock().unwrap();
            if let Some(state) = guard.as_ref() {
                Ok(state.proc_mnt)
            } else {
                Ok(100)
            }
        }
        fn proc_cgroup(&self, _pid: i32) -> Result<String, String> {
            let guard = self.state.lock().unwrap();
            if let Some(state) = guard.as_ref() {
                Ok(state.cgroup.clone())
            } else {
                Ok("0::/system.slice/ssh.service\n".to_string())
            }
        }
        fn proc_starttime_state(&self, _pid: i32) -> Result<(String, u64), String> {
            let guard = self.state.lock().unwrap();
            if let Some(state) = guard.as_ref() {
                state
                    .state_and_start
                    .clone()
                    .ok_or_else(|| "gone".to_string())
            } else {
                Ok(("S".to_string(), 12345))
            }
        }
        fn proc_comm(&self, _pid: i32) -> String {
            "worker".to_string()
        }
        fn proc_exists(&self, _pid: i32) -> bool {
            let guard = self.state.lock().unwrap();
            if let Some(state) = guard.as_ref() {
                state.exists
            } else {
                true
            }
        }
    }

    fn ssh_proc() -> FakeProc {
        FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/ssh.service\n".to_string(),
            state_and_start: Some(("S".to_string(), 12345)),
            exists: true,
        })
    }

    #[test]
    fn inspect_host_gpu_jobs_accepts_only_host_ssh_cgroup() {
        let proc_source = ssh_proc();
        let snapshots = inspect_host_gpu_jobs(&proc_source, &["4242".to_string()]).unwrap();
        assert_eq!(snapshots["4242"].starttime, 12345);
        assert_eq!(
            snapshots["4242"].cgroup.trim(),
            "0::/system.slice/ssh.service"
        );

        let wrong_ns = FakeProc::with_state(FakeProcState {
            proc_mnt: 200,
            ..FakeProcState {
                host_mnt: 100,
                proc_mnt: 100,
                cgroup: "0::/system.slice/ssh.service\n".to_string(),
                state_and_start: Some(("S".to_string(), 12345)),
                exists: true,
            }
        });
        let error = inspect_host_gpu_jobs(&wrong_ns, &["4242".to_string()]).unwrap_err();
        assert!(error.0.contains("host mount namespace"));

        let sandbox = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/sandbox_x\n".to_string(),
            state_and_start: Some(("S".to_string(), 12345)),
            exists: true,
        });
        let error = inspect_host_gpu_jobs(&sandbox, &["4242".to_string()]).unwrap_err();
        assert!(error.0.contains("sandbox_"));

        let new_unit = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/neuboxd.service\n".to_string(),
            state_and_start: Some(("S".to_string(), 12345)),
            exists: true,
        });
        let error = inspect_host_gpu_jobs(&new_unit, &["4242".to_string()]).unwrap_err();
        assert!(error.0.contains("neuboxd.service"));

        let unreadable = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/ssh.service\n".to_string(),
            state_and_start: None,
            exists: true,
        });
        let error = inspect_host_gpu_jobs(&unreadable, &["4242".to_string()]).unwrap_err();
        assert!(error.0.contains("cannot prove"));
    }

    #[test]
    fn verify_preserved_jobs_checks_starttime_cgroup_and_allows_ended() {
        let proc_source = ssh_proc();
        let mut snapshots = GpuJobSnapshots::new();
        snapshots.insert(
            "4242".to_string(),
            GpuJobSnapshot {
                pid: 4242,
                comm: "worker".to_string(),
                state: "S".to_string(),
                starttime: 12345,
                cgroup: "0::/system.slice/ssh.service\n".to_string(),
                mnt_ns: 100,
                host_mnt_ns: 100,
            },
        );
        verify_preserved_host_gpu_jobs(&proc_source, &snapshots).unwrap();

        let reused = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/ssh.service\n".to_string(),
            state_and_start: Some(("S".to_string(), 12346)),
            exists: true,
        });
        let error = verify_preserved_host_gpu_jobs(&reused, &snapshots).unwrap_err();
        assert!(error.0.contains("was reused"));

        let changed_cgroup = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/other.service\n".to_string(),
            state_and_start: Some(("S".to_string(), 12345)),
            exists: true,
        });
        let error = verify_preserved_host_gpu_jobs(&changed_cgroup, &snapshots).unwrap_err();
        assert!(error.0.contains("cgroup changed"));

        let mut ended = GpuJobSnapshots::new();
        ended.insert(
            "99999999".to_string(),
            GpuJobSnapshot {
                pid: 99999999,
                comm: "worker".to_string(),
                state: "S".to_string(),
                starttime: 1,
                cgroup: "x".to_string(),
                mnt_ns: 1,
                host_mnt_ns: 1,
            },
        );
        let missing = FakeProc::with_state(FakeProcState {
            host_mnt: 100,
            proc_mnt: 100,
            cgroup: "0::/system.slice/ssh.service\n".to_string(),
            state_and_start: Some(("S".to_string(), 1)),
            exists: false,
        });
        verify_preserved_host_gpu_jobs(&missing, &ended).unwrap();
    }

    #[test]
    fn preserve_flag_requires_allow_busy() {
        let args = MigrationArgs {
            deb: "/tmp/neubox.deb".to_string(),
            preserve_host_gpu_jobs: true,
            ..MigrationArgs::default()
        };
        let error = validate_arguments(&args, 1000).unwrap_err();
        assert!(error.contains("requires --allow-busy-devices"));
        let nonroot = MigrationArgs {
            deb: "/tmp/neubox.deb".to_string(),
            apply: true,
            ..MigrationArgs::default()
        };
        let error = validate_arguments(&nonroot, 1000).unwrap_err();
        assert!(error.contains("must run as root"));
        let timeout = MigrationArgs {
            deb: "/tmp/neubox.deb".to_string(),
            timeout: 0,
            ..MigrationArgs::default()
        };
        assert!(validate_arguments(&timeout, 1000).is_err());
    }

    #[test]
    fn cli_parser_handles_flags_and_values() {
        let parsed = parse_cli(&[
            "--deb=/tmp/a.deb".to_string(),
            "--allow-busy-devices".to_string(),
            "--preserve-host-gpu-jobs".to_string(),
            "--expected-devices".to_string(),
            "8".to_string(),
        ])
        .unwrap();
        match parsed {
            MigrateParsed::Args(args) => {
                assert_eq!(args.deb, "/tmp/a.deb");
                assert!(args.allow_busy_devices);
                assert!(args.preserve_host_gpu_jobs);
                assert_eq!(args.expected_devices, 8);
            }
            _ => panic!("expected args"),
        }
        assert!(parse_cli(&[]).is_err());
        assert!(parse_cli(&["--deb".to_string()]).is_err());
    }

    #[test]
    fn business_container_guard_rejects_gpu_requests_and_privileged() {
        let runner = FakeRunner::new(vec![output(0, "id1\tnull\tfalse\t[]\n", "")]);
        check_business_containers_do_not_request_gpus(&runner, &["id1".to_string()]).unwrap();

        for (line, message) in [
            ("id1\t[{\"Count\":1}]\tfalse\t[]", "device request"),
            ("id1\tnull\ttrue\t[]", "privileged"),
            (
                "id1\tnull\tfalse\t[{\"PathOnHost\":\"/dev/nvidia3\"}]",
                "mounts an NVIDIA",
            ),
        ] {
            let runner = FakeRunner::new(vec![output(0, &format!("{line}\n"), "")]);
            let error =
                check_business_containers_do_not_request_gpus(&runner, &["id1".to_string()])
                    .unwrap_err();
            assert!(error.0.contains(message));
        }
    }

    #[test]
    fn move_old_root_preserves_releases_and_hides_stable_symlink() {
        let directory = tempdir().unwrap();
        let opt = directory.path().join("opt/neu-box");
        let release = opt.join("releases/0.4.1/worker");
        fs::create_dir_all(&release).unwrap();
        let current = opt.join("current");
        symlink(Path::new("releases/0.4.1"), &current).unwrap();
        let moved = move_old_root_at(&current, "20250101T000000Z").unwrap();
        assert!(!current.exists());
        assert!(
            fs::symlink_metadata(&moved)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::canonicalize(&moved).unwrap(),
            fs::canonicalize(opt.join("releases/0.4.1")).unwrap()
        );
        assert!(opt.join("releases/0.4.1").is_dir());
    }

    #[test]
    fn old_paths_fixture_finds_worker_sandbox_and_unit() {
        let directory = tempdir().unwrap();
        let opt = directory.path().join("opt/neu-box");
        let release = opt.join("releases/0.4.1");
        fs::create_dir_all(release.join("worker")).unwrap();
        fs::create_dir_all(release.join("share/neu-box/sandbox/v2")).unwrap();
        let worker = release.join("worker/neu-box-worker");
        fs::write(&worker, b"worker").unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
        let sandbox = release.join("share/neu-box/sandbox/v2/sandbox.sh");
        fs::write(&sandbox, b"#!/bin/sh\n").unwrap();
        let unit = directory.path().join("neu-box-worker.service");
        fs::write(&unit, b"[Unit]\n").unwrap();
        let current = opt.join("current");
        symlink(Path::new("releases/0.4.1"), &current).unwrap();
        let runner = FakeRunner::new(vec![
            output(0, &format!("{}\n", unit.display()), ""),
            output(0, "", ""),
            output(1, "", ""),
        ]);
        let paths = old_paths_at(&runner, &current, OLD_UNIT).unwrap();
        assert_eq!(paths.resolved, fs::canonicalize(&release).unwrap());
        assert_eq!(
            paths.worker,
            fs::canonicalize(&release)
                .unwrap()
                .join("worker/neu-box-worker")
        );
        assert_eq!(
            paths.sandbox,
            fs::canonicalize(&release)
                .unwrap()
                .join("share/neu-box/sandbox/v2/sandbox.sh")
        );
        assert_eq!(paths.unit, unit);
        assert!(paths.active);
        assert!(!paths.enabled);
    }

    #[test]
    fn db_status_and_backup_use_temporary_sqlite_fixture() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("neu_box.db");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE tasks (status TEXT);\
                 INSERT INTO tasks VALUES ('completed'), ('completed'), ('running');\
                 CREATE TABLE sandboxes (id INTEGER);",
            )
            .unwrap();
        drop(connection);
        let (statuses, sandboxes) = db_status(&database).unwrap();
        assert_eq!(statuses.get("completed").copied(), Some(2));
        assert_eq!(statuses.get("running").copied(), Some(1));
        assert_eq!(sandboxes, 0);

        let destination = directory.path().join("backup.db");
        backup_database(&database, &destination).unwrap();
        let copied = rusqlite::Connection::open(&destination).unwrap();
        let count: i64 = copied
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn copy_tree_symlinks_and_non_empty_backup_guard_use_temp_dirs() {
        let directory = tempdir().unwrap();
        let old_root = directory.path().join("opt/neu-box/current");
        let release = directory.path().join("opt/neu-box/releases/0.4.1");
        fs::create_dir_all(release.join("worker")).unwrap();
        let worker = release.join("worker/neu-box-worker");
        fs::write(&worker, b"worker").unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
        let sandbox = release.join("sandbox.sh");
        fs::write(&sandbox, b"#!/bin/sh\n").unwrap();
        symlink(Path::new("bin/worker"), release.join("worker-link")).unwrap();
        symlink(Path::new("releases/0.4.1"), &old_root).unwrap();

        let copied_tree = directory.path().join("old-deploy-copy");
        copy_tree_symlinks(&release, &copied_tree).unwrap();
        assert_eq!(
            fs::read(copied_tree.join("worker/neu-box-worker")).unwrap(),
            b"worker"
        );
        assert_eq!(
            fs::read_link(copied_tree.join("worker-link")).unwrap(),
            Path::new("bin/worker")
        );

        let unit = directory.path().join("unit.service");
        fs::write(&unit, b"[Unit]\n").unwrap();
        let paths = OldPaths {
            resolved: fs::canonicalize(&release).unwrap(),
            worker,
            sandbox,
            unit,
            active: true,
            enabled: true,
        };
        let database = directory.path().join("neu_box.db");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("CREATE TABLE tasks (status TEXT); CREATE TABLE sandboxes (id INTEGER);")
            .unwrap();
        drop(connection);
        let destination = directory.path().join("manual-backup");
        assert!(backup_database(&database, &destination.join("neu_box.db")).is_err());
        fs::create_dir_all(&destination).unwrap();
        backup_database(&database, &destination.join("neu_box.db")).unwrap();
        let non_empty = BackupOptions {
            deb: Path::new("/tmp/neubox.deb"),
            backup_dir: Some(destination.clone()),
            skip_old_deployment_copy: true,
        };
        let error = backup_state(
            &non_empty,
            &paths,
            &json!({}),
            &DockerSnapshot {
                docker_pid: "1".to_string(),
                containers: BTreeMap::new(),
            },
            &GpuJobSnapshots::new(),
        )
        .unwrap_err();
        assert!(error.0.contains("backup directory is not empty"));
    }
}

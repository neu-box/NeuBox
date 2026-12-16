use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wait_timeout::ChildExt;

use crate::common::{
    atomic_copy, atomic_write_bytes, default_backup_id, expanduser, file_mode, resolve_lenient,
    rooted, sha256_bytes, sha256_file, shell_quote, utc_iso_now,
};

pub const DEFAULT_LIBEXEC: &str = "/usr/libexec/neu-box";
pub const DEFAULT_INFO_DIR: &str = "/usr/share/neu-box/info";
pub const DEFAULT_BACKUP_DIR: &str = "/var/lib/neu-box/telemetry-hot-replace";
const SELF_CHECK_TIMEOUT_SECONDS: u64 = 10;
const SELF_CHECK_MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum HotError {
    Hot(String),
    Io(io::Error),
}

impl From<io::Error> for HotError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

fn hot(message: impl Into<String>) -> HotError {
    HotError::Hot(message.into())
}

fn valid_token(value: &str) -> bool {
    let pattern = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+~-]*$").expect("version regex");
    pattern.is_match(value)
}

#[derive(Clone, Debug)]
pub struct CommonArgs {
    pub root: String,
    pub libexec_dir: String,
    pub info_dir: String,
    pub backup_dir: String,
}

impl Default for CommonArgs {
    fn default() -> Self {
        Self {
            root: "/".to_string(),
            libexec_dir: DEFAULT_LIBEXEC.to_string(),
            info_dir: DEFAULT_INFO_DIR.to_string(),
            backup_dir: DEFAULT_BACKUP_DIR.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ApplyArgs {
    pub common: CommonArgs,
    pub collector: String,
    pub version: Option<String>,
    pub backup_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct RollbackArgs {
    pub common: CommonArgs,
    pub backup_id: Option<String>,
}

pub trait CollectorValidator {
    fn check(&self, path: &Path) -> Result<(), HotError>;
}

pub struct SystemCollectorValidator;

impl CollectorValidator for SystemCollectorValidator {
    fn check(&self, path: &Path) -> Result<(), HotError> {
        check_collector(path)
    }
}

fn native_elf_machine() -> Result<(String, u16), HotError> {
    let machine = std::env::consts::ARCH;
    match machine {
        "x86_64" | "amd64" => Ok((machine.to_string(), 62)),
        "aarch64" | "arm64" => Ok((machine.to_string(), 183)),
        _ => Err(hot(format!(
            "unsupported native architecture for collector validation: {machine}"
        ))),
    }
}

pub fn validate_collector_elf(path: &Path) -> Result<(), HotError> {
    let (machine_name, expected_machine) = native_elf_machine()?;
    let mut handle =
        File::open(path).map_err(|err| hot(format!("cannot read collector ELF header: {err}")))?;
    let mut header = [0_u8; 64];
    let read = handle
        .read(&mut header)
        .map_err(|err| hot(format!("cannot read collector ELF header: {err}")))?;
    if read < 64 || &header[..4] != b"\x7fELF" {
        return Err(hot(format!(
            "collector is not an ELF executable: {}",
            path.display()
        )));
    }
    if header[4] != 2 || header[5] != 1 {
        return Err(hot(format!(
            "collector must be a 64-bit little-endian ELF: {}",
            path.display()
        )));
    }
    let e_type = u16::from_le_bytes([header[16], header[17]]);
    let e_machine = u16::from_le_bytes([header[18], header[19]]);
    if !matches!(e_type, 2 | 3) {
        return Err(hot(format!(
            "collector ELF is not an executable: e_type={e_type}"
        )));
    }
    if e_machine != expected_machine {
        return Err(hot(format!(
            "collector ELF machine {e_machine} does not match native architecture {machine_name} ({expected_machine})"
        )));
    }
    Ok(())
}

pub fn self_check_collector(path: &Path) -> Result<(), HotError> {
    let mut child = Command::new(path)
        .arg("--self-check")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| hot(format!("cannot execute collector --self-check: {err}")))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| hot("cannot capture collector --self-check stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| hot("cannot capture collector --self-check stderr"))?;
    let stdout_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let stderr_thread = thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stderr.read_to_end(&mut buffer);
        buffer
    });
    let status = match child.wait_timeout(Duration::from_secs(SELF_CHECK_TIMEOUT_SECONDS)) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            return Err(hot(format!(
                "collector --self-check timed out after {SELF_CHECK_TIMEOUT_SECONDS} seconds"
            )));
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            return Err(hot(format!("cannot execute collector --self-check: {err}")));
        }
    };
    let stdout_bytes = stdout_thread.join().unwrap_or_default();
    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    if stdout_bytes.len() > SELF_CHECK_MAX_OUTPUT_BYTES
        || stderr_bytes.len() > SELF_CHECK_MAX_OUTPUT_BYTES
    {
        return Err(hot("collector --self-check output exceeded bound"));
    }
    if !status.success() {
        let code = status
            .code()
            .unwrap_or_else(|| status.signal().map_or(-1, |signal| -signal));
        return Err(hot(format!(
            "collector --self-check failed with exit code {code}"
        )));
    }
    let output = String::from_utf8_lossy(&stdout_bytes);
    if !output.trim().contains("neu-box-telemetry") {
        return Err(hot("collector --self-check output is not recognizable"));
    }
    Ok(())
}

pub fn check_collector(path: &Path) -> Result<(), HotError> {
    if !path.is_file() {
        return Err(hot(format!(
            "collector is not a regular file: {}",
            path.display()
        )));
    }
    let metadata = fs::metadata(path)?;
    let mode = metadata.permissions().mode();
    if mode & 0o100 == 0 {
        return Err(hot(format!(
            "collector is not executable: {}",
            path.display()
        )));
    }
    if metadata.len() == 0 {
        return Err(hot(format!("collector is empty: {}", path.display())));
    }
    validate_collector_elf(path)?;
    self_check_collector(path)?;
    Ok(())
}

fn version_for(collector: &Path, explicit: Option<&str>) -> Result<String, HotError> {
    if let Some(value) = explicit.filter(|value| !value.is_empty()) {
        let version = value.trim();
        if !valid_token(version) {
            return Err(hot(format!("unsafe collector version token: '{value}'")));
        }
        return Ok(version.to_string());
    }
    let digest = sha256_file(collector)?;
    Ok(digest.chars().take(16).collect())
}

fn wrapper_script(vendor: &str, collector_path: &str) -> String {
    let (vendor_arg, fallback) = if vendor == "nvidia" {
        (
            "nvidia",
            r#"{"total":0,"idle":0,"busy_ids":[],"vendor":"nvidia","devices":[]}"#,
        )
    } else {
        (
            "ascend",
            r#"{"total":0,"idle":0,"busy_ids":[],"vendor":"ascend","devices":[]}"#,
        )
    };
    const TEMPLATE: &str = r#"#!/bin/sh
# Thin compatibility wrapper for the direct-driver telemetry collector.
# Generated by neubox-hot-replace-telemetry; this wrapper only execs the
# direct collector and performs no parsing. NEU_BOX_TELEMETRY_COLLECTOR remains
# an explicit override for tests/operators. Custom NEU_BOX_DEVICE_INFO_SCRIPT
# paths are never modified by this wrapper.
set -u
DEFAULT_COLLECTOR=@DEFAULT_COLLECTOR@
COLLECTOR="${NEU_BOX_TELEMETRY_COLLECTOR:-}"
if [ -z "$COLLECTOR" ]; then
    if [ -x "$DEFAULT_COLLECTOR" ]; then
        COLLECTOR=$DEFAULT_COLLECTOR
    fi
fi
if [ -z "$COLLECTOR" ] || [ ! -x "$COLLECTOR" ]; then
    if [ "${1:-}" = "--details" ] || [ "${NEU_BOX_DEVICE_INFO_DETAILS:-0}" = "1" ]; then
        printf '%s\n' '@FALLBACK@'
    else
        printf '%s\n' '{"total":0,"idle":0,"busy_ids":[]}'
    fi
    exit 0
fi
exec "$COLLECTOR" @VENDOR_ARG@ "$@"
"#;
    TEMPLATE
        .replace("@DEFAULT_COLLECTOR@", &shell_quote(collector_path))
        .replace("@FALLBACK@", fallback)
        .replace("@VENDOR_ARG@", vendor_arg)
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct WrapperEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    existed: bool,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    backup: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct OldBinaryEntry {
    #[serde(default)]
    path: String,
    #[serde(default)]
    backup: Option<String>,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Manifest {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    backup_id: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    collector_source: String,
    #[serde(default)]
    collector_path: String,
    #[serde(default)]
    collector_sha256: String,
    #[serde(default)]
    installed_collector_new: bool,
    #[serde(default)]
    wrappers: Vec<WrapperEntry>,
    #[serde(default)]
    old_binary: Option<OldBinaryEntry>,
    #[serde(default)]
    created_at: String,
}

pub fn apply(args: &ApplyArgs) -> Result<Value, HotError> {
    apply_with(args, &SystemCollectorValidator)
}

pub fn apply_with(args: &ApplyArgs, validator: &dyn CollectorValidator) -> Result<Value, HotError> {
    let root = resolve_lenient(&expanduser(&args.common.root))?;
    if !root.is_dir() {
        return Err(hot(format!("--root does not exist: {}", root.display())));
    }
    let collector_source = resolve_lenient(&expanduser(&args.collector))?;
    validator.check(&collector_source)?;
    let version = version_for(&collector_source, args.version.as_deref())?;
    let libexec = rooted(&root, &args.common.libexec_dir).map_err(hot)?;
    let info_dir = rooted(&root, &args.common.info_dir).map_err(hot)?;
    let backup_root = rooted(&root, &args.common.backup_dir).map_err(hot)?;
    let telemetry_dir = libexec.join("telemetry");
    let versioned = telemetry_dir.join(format!("neu-box-telemetry-{version}"));
    let unversioned = libexec.join("neu-box-telemetry");

    let collector_bytes = fs::read(&collector_source)?;
    let collector_sha = sha256_bytes(&collector_bytes);
    let installed_collector_new = if versioned.exists() {
        if !versioned.is_file() || sha256_file(&versioned)? != collector_sha {
            return Err(hot(format!(
                "versioned collector already exists with different content: {}",
                versioned.display()
            )));
        }
        false
    } else {
        atomic_write_bytes(&versioned, &collector_bytes, 0o755)?;
        true
    };

    let wrappers = [
        ("gpu_info.sh", "nvidia", info_dir.join("gpu_info.sh")),
        ("npu_info.sh", "ascend", info_dir.join("npu_info.sh")),
    ];
    let backup_id = match args.backup_id.as_deref() {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => default_backup_id(&version),
    };
    if !valid_token(&backup_id) {
        return Err(hot(format!("unsafe backup id: '{backup_id}'")));
    }
    let backup_dir = backup_root.join(&backup_id);
    if backup_dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("backup directory already exists: {}", backup_dir.display()),
        )
        .into());
    }
    fs::create_dir_all(&backup_dir)?;

    let mut saved_wrappers = Vec::new();
    for (name, _vendor, path) in &wrappers {
        let mut entry = WrapperEntry {
            name: (*name).to_string(),
            path: path.display().to_string(),
            existed: false,
            mode: None,
            sha256: None,
            backup: None,
        };
        if path.is_file() {
            let mode = file_mode(path)?;
            entry.existed = true;
            entry.mode = Some(mode);
            entry.sha256 = Some(sha256_file(path)?);
            let backup_path = backup_dir.join(name);
            fs::copy(path, &backup_path)?;
            fs::set_permissions(&backup_path, fs::Permissions::from_mode(mode))?;
            entry.backup = Some(backup_path.display().to_string());
        }
        saved_wrappers.push(entry);
    }

    let mut old_binary_entry = None;
    if unversioned.is_file() {
        let old_binary_backup = backup_dir.join("old-neu-box-telemetry");
        let mode = file_mode(&unversioned)?;
        fs::copy(&unversioned, &old_binary_backup)?;
        fs::set_permissions(&old_binary_backup, fs::Permissions::from_mode(mode))?;
        old_binary_entry = Some(OldBinaryEntry {
            path: unversioned.display().to_string(),
            backup: Some(old_binary_backup.display().to_string()),
            mode: Some(mode),
            sha256: Some(sha256_file(&unversioned)?),
        });
    }

    let manifest = Manifest {
        schema: 1,
        backup_id: backup_id.clone(),
        version: version.clone(),
        collector_source: collector_source.display().to_string(),
        collector_path: versioned.display().to_string(),
        collector_sha256: collector_sha.clone(),
        installed_collector_new,
        wrappers: saved_wrappers.clone(),
        old_binary: old_binary_entry,
        created_at: utc_iso_now(),
    };
    let manifest_value = serde_json::to_value(&manifest)
        .map_err(|err| hot(format!("cannot encode manifest: {err}")))?;
    let manifest_bytes = {
        let mut bytes = serde_json::to_vec_pretty(&manifest_value)
            .map_err(|err| hot(format!("cannot encode manifest: {err}")))?;
        bytes.push(b'\n');
        bytes
    };
    let manifest_path = backup_dir.join("manifest.json");
    atomic_write_bytes(&manifest_path, &manifest_bytes, 0o600)?;

    let mut switched = Vec::new();
    let switch_result = (|| -> Result<(), HotError> {
        for (name, vendor, path) in &wrappers {
            let script = wrapper_script(vendor, &versioned.display().to_string());
            atomic_write_bytes(path, script.as_bytes(), 0o755)?;
            switched.push((*name).to_string());
        }
        Ok(())
    })();
    if let Err(err) = switch_result {
        for entry in &saved_wrappers {
            let path = PathBuf::from(&entry.path);
            if entry.existed {
                let backup_path = PathBuf::from(
                    entry
                        .backup
                        .as_deref()
                        .ok_or_else(|| hot("backup entry is missing backup path"))?,
                );
                atomic_copy(&backup_path, &path, entry.mode.unwrap_or(0o755))?;
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(remove_err) if remove_err.kind() == io::ErrorKind::NotFound => {}
                    Err(remove_err) => return Err(HotError::Io(remove_err)),
                }
            }
        }
        return Err(err);
    }

    let mut result_wrappers = BTreeMap::new();
    for (name, _vendor, path) in &wrappers {
        result_wrappers.insert((*name).to_string(), path.display().to_string());
    }
    Ok(json!({
        "status": "applied",
        "backup_id": backup_id,
        "backup_dir": backup_dir.display().to_string(),
        "collector": versioned.display().to_string(),
        "collector_sha256": collector_sha,
        "wrappers": result_wrappers,
        "switched": switched,
        "restarted_service": false,
    }))
}

fn select_backup(backup_root: &Path, backup_id: Option<&str>) -> Result<PathBuf, HotError> {
    if let Some(value) = backup_id.filter(|value| !value.is_empty()) {
        let candidate = backup_root.join(value);
        if !candidate.join("manifest.json").is_file() {
            return Err(hot(format!("backup not found: {}", candidate.display())));
        }
        return Ok(candidate);
    }
    let mut manifests = Vec::new();
    if backup_root.is_dir() {
        for entry in fs::read_dir(backup_root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").is_file() {
                manifests.push(path);
            }
        }
    }
    manifests.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    manifests
        .pop()
        .ok_or_else(|| hot("no telemetry hot-replace backup found"))
}

pub fn rollback(args: &RollbackArgs) -> Result<Value, HotError> {
    let root = resolve_lenient(&expanduser(&args.common.root))?;
    if !root.is_dir() {
        return Err(hot(format!("--root does not exist: {}", root.display())));
    }
    let backup_root = rooted(&root, &args.common.backup_dir).map_err(hot)?;
    let backup_dir = select_backup(&backup_root, args.backup_id.as_deref())?;
    let manifest_bytes = fs::read(backup_dir.join("manifest.json"))?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|err| hot(format!("cannot parse backup manifest: {err}")))?;
    let root_canonical = resolve_lenient(&root)?;
    let mut restored = Vec::new();
    for entry in &manifest.wrappers {
        let path = PathBuf::from(&entry.path);
        if root != Path::new("/") {
            let resolved = resolve_lenient(&path)?;
            if !resolved.starts_with(&root_canonical) {
                return Err(hot(format!(
                    "backup wrapper path escapes --root: {}",
                    path.display()
                )));
            }
        }
        if entry.existed {
            let backup_path = backup_dir.join(&entry.name);
            let mode = entry.mode.unwrap_or(0o755);
            atomic_copy(&backup_path, &path, mode)?;
            restored.push(path.display().to_string());
        } else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(HotError::Io(err)),
            }
        }
    }
    let restored_old_binary;
    if let Some(old_binary) = &manifest.old_binary {
        let old_backup = backup_dir.join("old-neu-box-telemetry");
        if old_backup.is_file() {
            let mode = old_binary.mode.filter(|value| *value != 0).unwrap_or(0o755);
            atomic_copy(&old_backup, &PathBuf::from(&old_binary.path), mode)?;
        }
        restored_old_binary = true;
    } else {
        restored_old_binary = false;
    }
    Ok(json!({
        "status": "rolled_back",
        "backup_id": manifest.backup_id,
        "restored_wrappers": restored,
        "restored_old_binary": restored_old_binary,
        "restarted_service": false,
    }))
}

pub fn status(common: &CommonArgs) -> Result<Value, HotError> {
    let root = resolve_lenient(&expanduser(&common.root))?;
    let backup_root = rooted(&root, &common.backup_dir).map_err(hot)?;
    let mut ids = Vec::new();
    if backup_root.is_dir() {
        for entry in fs::read_dir(&backup_root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("manifest.json").is_file() {
                ids.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    ids.sort();
    Ok(json!({"status": "ok", "backups": ids}))
}

#[derive(Debug)]
enum ParsedCommand {
    Apply(ApplyArgs),
    Rollback(RollbackArgs),
    Status(CommonArgs),
    Help,
}

fn option_value(
    args: &[String],
    index: &mut usize,
    inline: Option<&str>,
    option: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("argument {option}: expected one argument"))
}

fn parse_cli(args: &[String]) -> Result<ParsedCommand, String> {
    if args.is_empty() {
        return Err("the following arguments are required: command".to_string());
    }
    if args[0] == "-h" || args[0] == "--help" {
        return Ok(ParsedCommand::Help);
    }
    let command = args[0].as_str();
    if !matches!(command, "apply" | "rollback" | "status") {
        return Err(format!(
            "invalid choice: '{command}' (choose from 'apply', 'rollback', 'status')"
        ));
    }
    let rest = &args[1..];
    let mut common = CommonArgs::default();
    let mut collector: Option<String> = None;
    let mut version: Option<String> = None;
    let mut backup_id: Option<String> = None;
    let mut index = 0;
    while index < rest.len() {
        let arg = &rest[index];
        if arg == "-h" || arg == "--help" {
            return Ok(ParsedCommand::Help);
        }
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!("unrecognized arguments: {arg}"));
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg.as_str(), None),
        };
        match name {
            "--root" => common.root = option_value(rest, &mut index, inline, name)?,
            "--libexec-dir" => common.libexec_dir = option_value(rest, &mut index, inline, name)?,
            "--info-dir" => common.info_dir = option_value(rest, &mut index, inline, name)?,
            "--backup-dir" => common.backup_dir = option_value(rest, &mut index, inline, name)?,
            "--collector" if command == "apply" => {
                collector = Some(option_value(rest, &mut index, inline, name)?)
            }
            "--version" if command == "apply" => {
                version = Some(option_value(rest, &mut index, inline, name)?)
            }
            "--backup-id" if command != "status" => {
                backup_id = Some(option_value(rest, &mut index, inline, name)?)
            }
            _ => return Err(format!("unrecognized arguments: {arg}")),
        }
        index += 1;
    }
    match command {
        "apply" => {
            let collector = collector
                .ok_or_else(|| "the following arguments are required: --collector".to_string())?;
            Ok(ParsedCommand::Apply(ApplyArgs {
                common,
                collector,
                version,
                backup_id,
            }))
        }
        "rollback" => Ok(ParsedCommand::Rollback(RollbackArgs { common, backup_id })),
        _ => Ok(ParsedCommand::Status(common)),
    }
}

fn print_help() {
    println!(
        "usage: neubox-hot-replace-telemetry <apply|rollback|status> [options]\n\n\
         Atomic in-place hot replacement for the direct-driver telemetry collector."
    );
}

pub fn run_cli(args: &[String]) -> i32 {
    let parsed = match parse_cli(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("usage: neubox-hot-replace-telemetry <apply|rollback|status> [options]");
            eprintln!("neubox-hot-replace-telemetry: error: {message}");
            return 2;
        }
    };
    let result = match parsed {
        ParsedCommand::Help => {
            print_help();
            return 0;
        }
        ParsedCommand::Apply(args) => apply(&args),
        ParsedCommand::Rollback(args) => rollback(&args),
        ParsedCommand::Status(common) => status(&common),
    };
    match result {
        Ok(value) => match serde_json::to_string(&value) {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(err) => {
                eprintln!("hot-replace: cannot encode result: {err}");
                1
            }
        },
        Err(HotError::Hot(message)) => {
            eprintln!("hot-replace: {message}");
            2
        }
        Err(HotError::Io(err)) => {
            eprintln!("hot-replace: filesystem error: {err}");
            1
        }
    }
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_cli(&args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct FakeValidator;

    impl CollectorValidator for FakeValidator {
        fn check(&self, path: &Path) -> Result<(), HotError> {
            if path.is_file() {
                Ok(())
            } else {
                Err(hot("collector is not a regular file"))
            }
        }
    }

    fn make_collector(path: &Path, contents: &[u8]) {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn validate_elf_accepts_native_header_and_rejects_bad_fields() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("collector");
        let mut header = vec![0_u8; 64];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        let (_, machine) = native_elf_machine().unwrap();
        header[16..18].copy_from_slice(&2_u16.to_le_bytes());
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::write(&path, &header).unwrap();
        validate_collector_elf(&path).unwrap();

        let mut bad_magic = header.clone();
        bad_magic[0] = 0;
        fs::write(&path, &bad_magic).unwrap();
        let error = validate_collector_elf(&path).unwrap_err();
        assert!(format!("{error:?}").contains("not an ELF"));

        let mut bad_class = header.clone();
        bad_class[4] = 1;
        fs::write(&path, &bad_class).unwrap();
        assert!(validate_collector_elf(&path).is_err());

        let mut bad_type = header.clone();
        bad_type[16..18].copy_from_slice(&1_u16.to_le_bytes());
        fs::write(&path, &bad_type).unwrap();
        assert!(validate_collector_elf(&path).is_err());

        let mut bad_machine = header.clone();
        bad_machine[18..20].copy_from_slice(&999_u16.to_le_bytes());
        fs::write(&path, &bad_machine).unwrap();
        assert!(validate_collector_elf(&path).is_err());
    }

    #[test]
    fn self_check_accepts_fixture_and_rejects_unrecognized_or_failed_output() {
        let directory = tempdir().unwrap();
        let ok = directory.path().join("ok.sh");
        fs::write(&ok, "#!/bin/sh\necho neu-box-telemetry fixture\n").unwrap();
        fs::set_permissions(&ok, fs::Permissions::from_mode(0o755)).unwrap();
        self_check_collector(&ok).unwrap();

        let bad = directory.path().join("bad.sh");
        fs::write(&bad, "#!/bin/sh\necho something-else\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(self_check_collector(&bad).is_err());

        let fail = directory.path().join("fail.sh");
        fs::write(&fail, "#!/bin/sh\nexit 7\n").unwrap();
        fs::set_permissions(&fail, fs::Permissions::from_mode(0o755)).unwrap();
        let error = self_check_collector(&fail).unwrap_err();
        assert!(format!("{error:?}").contains("exit code 7"));
    }

    #[test]
    fn wrapper_scripts_are_shell_and_preserve_vendor_fallbacks() {
        let nvidia = wrapper_script("nvidia", "/usr/libexec/neu-box/telemetry/foo");
        assert!(nvidia.starts_with("#!/bin/sh\n"));
        assert!(nvidia.contains("DEFAULT_COLLECTOR=/usr/libexec/neu-box/telemetry/foo"));
        assert!(nvidia.contains("\"vendor\":\"nvidia\""));
        assert!(nvidia.contains("exec \"$COLLECTOR\" nvidia \"$@\""));
        assert!(nvidia.contains("printf '%s\\n'"));
        assert!(!nvidia.contains("python"));

        let ascend = wrapper_script("ascend", "/path with space/collector");
        assert!(ascend.contains("\"vendor\":\"ascend\""));
        assert!(ascend.contains("exec \"$COLLECTOR\" ascend \"$@\""));
        assert!(ascend.contains("'/path with space/collector'"));
    }

    #[test]
    fn apply_and_rollback_use_temp_root_and_preserve_backups() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(root.join("usr/share/neu-box/info")).unwrap();
        fs::create_dir_all(root.join("usr/libexec/neu-box")).unwrap();
        let wrapper = root.join("usr/share/neu-box/info/gpu_info.sh");
        fs::write(&wrapper, "#!/bin/sh\necho old gpu\n").unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o750)).unwrap();
        let old_binary = root.join("usr/libexec/neu-box/neu-box-telemetry");
        make_collector(&old_binary, b"old-binary");

        let collector = directory.path().join("collector");
        make_collector(&collector, b"new-collector-bytes");

        let args = ApplyArgs {
            common: CommonArgs {
                root: root.display().to_string(),
                ..CommonArgs::default()
            },
            collector: collector.display().to_string(),
            version: Some("v1.2.3".to_string()),
            backup_id: Some("backup-1".to_string()),
        };
        let result = apply_with(&args, &FakeValidator).unwrap();
        assert_eq!(result["status"], "applied");
        assert_eq!(result["backup_id"], "backup-1");
        assert_eq!(result["restarted_service"], false);
        let versioned = root.join("usr/libexec/neu-box/telemetry/neu-box-telemetry-v1.2.3");
        assert!(versioned.is_file());
        assert!(
            fs::read_to_string(&wrapper)
                .unwrap()
                .contains("DEFAULT_COLLECTOR=")
        );
        let npu = root.join("usr/share/neu-box/info/npu_info.sh");
        assert!(npu.is_file());
        assert!(
            root.join("var/lib/neu-box/telemetry-hot-replace/backup-1/manifest.json")
                .is_file()
        );
        let saved_gpu = root.join("var/lib/neu-box/telemetry-hot-replace/backup-1/gpu_info.sh");
        assert_eq!(
            fs::read_to_string(&saved_gpu).unwrap(),
            "#!/bin/sh\necho old gpu\n"
        );
        assert_eq!(file_mode(&saved_gpu).unwrap(), 0o750);

        let status = status(&CommonArgs {
            root: root.display().to_string(),
            ..CommonArgs::default()
        })
        .unwrap();
        assert_eq!(status["backups"], json!(["backup-1"]));

        // Sanity check the applied wrappers are syntactically valid shell.
        let shell_status = Command::new("/bin/sh")
            .arg("-n")
            .arg(&wrapper)
            .status()
            .unwrap();
        assert!(shell_status.success());

        let rollback = RollbackArgs {
            common: CommonArgs {
                root: root.display().to_string(),
                ..CommonArgs::default()
            },
            backup_id: Some("backup-1".to_string()),
        };
        let rolled = rollback_result(&rollback).unwrap();
        assert_eq!(rolled["status"], "rolled_back");
        assert_eq!(rolled["restored_old_binary"], true);
        assert_eq!(
            fs::read_to_string(&wrapper).unwrap(),
            "#!/bin/sh\necho old gpu\n"
        );
        assert_eq!(file_mode(&wrapper).unwrap(), 0o750);
        assert!(!npu.exists());
        assert_eq!(fs::read(&old_binary).unwrap(), b"old-binary");
        // Versioned collector is intentionally untouched by rollback.
        assert!(versioned.is_file());
    }

    fn rollback_result(args: &RollbackArgs) -> Result<Value, HotError> {
        rollback(args)
    }

    #[test]
    fn apply_refuses_existing_version_with_different_content() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(root.join("usr/libexec/neu-box/telemetry")).unwrap();
        let collector = directory.path().join("collector");
        make_collector(&collector, b"first");
        let versioned = root.join("usr/libexec/neu-box/telemetry/neu-box-telemetry-v1");
        fs::write(&versioned, b"different").unwrap();
        let args = ApplyArgs {
            common: CommonArgs {
                root: root.display().to_string(),
                ..CommonArgs::default()
            },
            collector: collector.display().to_string(),
            version: Some("v1".to_string()),
            backup_id: Some("b1".to_string()),
        };
        let error = apply_with(&args, &FakeValidator).unwrap_err();
        assert!(format!("{error:?}").contains("already exists with different content"));
    }

    #[test]
    fn rooted_rejects_escape_and_root_path() {
        let directory = tempdir().unwrap();
        let root = resolve_lenient(directory.path()).unwrap();
        let escaped = rooted(&root, "../outside").unwrap_err();
        assert!(escaped.contains("escapes --root"));
        let root_itself = rooted(&root, "/").unwrap_err();
        assert!(root_itself.contains("root directory"));
        let okay = rooted(&root, "/etc/neu-box").unwrap();
        assert_eq!(okay, root.join("etc/neu-box"));
    }

    #[test]
    fn cli_parser_handles_commands_and_required_collector() {
        let parsed = parse_cli(&["status".into(), "--root=/tmp/x".into()]).unwrap();
        match parsed {
            ParsedCommand::Status(common) => assert_eq!(common.root, "/tmp/x"),
            _ => panic!("expected status"),
        }
        let err = parse_cli(&["apply".into()]).unwrap_err();
        assert!(err.contains("--collector"));
        let parsed = parse_cli(&[
            "apply".into(),
            "--collector".into(),
            "/tmp/c".into(),
            "--version=v1".into(),
        ])
        .unwrap();
        match parsed {
            ParsedCommand::Apply(args) => {
                assert_eq!(args.collector, "/tmp/c");
                assert_eq!(args.version.as_deref(), Some("v1"));
            }
            _ => panic!("expected apply"),
        }
        assert!(parse_cli(&["bogus".into()]).is_err());
    }

    #[test]
    fn version_tokens_and_default_backup_ids_are_bounded() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("c");
        fs::write(&path, b"abc").unwrap();
        assert_eq!(version_for(&path, None).unwrap().len(), 16);
        assert!(version_for(&path, Some("bad id")).is_err());
        assert!(version_for(&path, Some("../x")).is_err());
        assert!(version_for(&path, Some("  ")).is_err());
        let id = default_backup_id("abcdef1234567890");
        assert!(id.contains("-abcdef123456-"));
        assert!(valid_token(&id));
    }
}

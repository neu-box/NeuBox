use super::facts::{
    self, CDI_DEVICE_PREFIX, EMPTY_VISIBLE_DEVICES, ENV_IMEX_CHANNELS, ENV_MIG_CONFIG,
    ENV_MIG_MONITOR, ENV_VISIBLE_DEVICES, Settings, detect_cdi_hooks, detect_dev_major,
    detect_unsupported, parse_prestart_state, query_lease, read_gpus, resolve_hook, select_gpus,
    self_path, set_spec_env, spec_env,
};
use crate::http::HttpClient;
use crate::ocispec;
use serde_json::{Map, Value};
use std::path::Path;
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub skipped: bool,
    pub changed: bool,
    pub denied: bool,
    pub reason: String,
    pub notes: Vec<String>,
}
fn deny_outcome(reason: String) -> Outcome {
    Outcome {
        denied: true,
        reason,
        ..Default::default()
    }
}
fn skip_outcome(note: String) -> Outcome {
    Outcome {
        skipped: true,
        notes: vec![note],
        ..Default::default()
    }
}
const HOOK_PHASE: &str = "prestart";
const REGISTRATION_HOOK_TIMEOUT: i64 = 10;
fn is_official_basename(name: &str) -> bool {
    matches!(
        name,
        "nvidia-container-runtime-hook" | "nvidia-container-toolkit"
    )
}
fn is_managed(spec: &ocispec::Document) -> Result<bool, String> {
    let sandbox = spec.sandbox()?;
    Ok(!sandbox.trim().is_empty())
}
#[derive(Debug, Default)]
struct GpuRequest {
    requested: bool,
    visible: String,
    detail: String,
}
fn inspect_gpu_request(spec: &ocispec::Document, nvidia_major: i32) -> Result<GpuRequest, String> {
    let env = spec_env(spec)?;
    let visible = env
        .get(ENV_VISIBLE_DEVICES)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let mut request = GpuRequest {
        requested: false,
        visible: visible.clone(),
        detail: String::new(),
    };
    match visible.as_str() {
        "" | EMPTY_VISIBLE_DEVICES | "none" => {}
        _ => request.requested = true,
    }
    match detect_cdi_hooks(spec) {
        Ok(Some(_)) | Err(_) => request.requested = true,
        Ok(None) => {}
    }
    let annotations = spec.annotations()?;
    for (key, value) in annotations {
        if key.starts_with("cdi.k8s.io/") && value.contains(CDI_DEVICE_PREFIX) {
            request.requested = true;
        }
    }
    for key in [ENV_MIG_CONFIG, ENV_MIG_MONITOR, ENV_IMEX_CHANNELS] {
        if env
            .get(key)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
        {
            request.requested = true;
        }
    }
    let exposure = find_gpu_exposure(spec, nvidia_major);
    if !exposure.is_empty() {
        request.requested = true;
        request.detail = format!("（spec 里已经预付了 NVIDIA 设备：{}）", exposure.join("、"));
    }
    if let Ok(hooks) = spec.hooks()
        && find_official_hook_record(&hooks).is_some()
    {
        request.requested = true;
    }
    Ok(request)
}
pub fn prepare(
    spec: &mut ocispec::Document,
    settings: &Settings,
    hook_path: &str,
    hook_phase_setting: &str,
) -> Outcome {
    let managed = match is_managed(spec) {
        Ok(managed) => managed,
        Err(error) => return deny_outcome(error),
    };
    let nvidia_major = detect_dev_major(&settings.dev_root);
    let request = match inspect_gpu_request(spec, nvidia_major) {
        Ok(request) => request,
        Err(error) => return deny_outcome(error),
    };
    if !request.requested && !managed {
        return skip_outcome(
            "普通容器（无 sandbox annotation、没有 NVIDIA 设备请求）：不注入 NVIDIA 链路"
                .to_string(),
        );
    }
    if !request.requested {
        return skip_outcome(format!(
            "受管容器没有 NVIDIA 设备请求（{}={:?}，spec 里也没有 NVIDIA 设备）：不做 NVIDIA 注入",
            ENV_VISIBLE_DEVICES, request.visible
        ));
    }
    if !managed {
        return deny_outcome(format!(
            "容器请求了 NVIDIA 设备（{}={:?}{}），但它没有 Neu Box 的 {} annotation：没有沙盒就没有设备租约，拒绝启动。需要在沙盒内用 `neubox docker start`，或把 {} 显式设成 {}",
            ENV_VISIBLE_DEVICES,
            request.visible,
            request.detail,
            facts::ANNOTATION_SANDBOX,
            ENV_VISIBLE_DEVICES,
            EMPTY_VISIBLE_DEVICES
        ));
    }
    if let Some(unsupported) = detect_unsupported(spec) {
        return deny_outcome(unsupported.reason);
    }
    let mut hooks = match spec.hooks() {
        Ok(hooks) => hooks,
        Err(error) => return deny_outcome(error),
    };
    let existing_official = find_official_hook_record(&hooks);
    let mut configured_hook = settings.hook_path.clone();
    if let Some(record) = &existing_official {
        configured_hook = ocispec::hook_path(record);
    }
    let official_hook_path = match resolve_hook(&configured_hook) {
        Ok(path) => path,
        Err(error) => return deny_outcome(error),
    };
    let mut notes = Vec::new();
    let self_path = match self_path() {
        Ok(path) => path,
        Err(error) => {
            return deny_outcome(format!("无法确定本 handler 自身的路径：{}", error));
        }
    };
    if !ocispec::valid_phase(hook_phase_setting) {
        notes.push(format!(
            "NEU_BOX_HOOK_PHASE={:?} 不是 OCI 阶段，改按 {} 排序",
            hook_phase_setting, HOOK_PHASE
        ));
    }
    let stripped = strip_gpu_exposure(spec, nvidia_major);
    if !stripped.is_empty() {
        notes.push(format!("已清除预付的 GPU 暴露：{}", stripped.join("、")));
    }
    let registration = find_hook_anywhere(spec, &hooks, hook_path);
    let found_registration = registration.is_some();
    let had_select = find_hook_anywhere(spec, &hooks, &self_path).is_some();
    remove_hook_everywhere(spec, &mut hooks, hook_path);
    remove_hook_everywhere(spec, &mut hooks, &self_path);
    remove_official_hook(spec, &mut hooks);
    let mut prestart: Vec<Value> = match spec.phase_hooks(&hooks, HOOK_PHASE) {
        Ok(entries) => entries,
        Err(error) => return deny_outcome(error),
    };
    let mut ordered = Vec::with_capacity(prestart.len() + 3);
    let registration = if !found_registration {
        match ocispec::hook_record(
            hook_path,
            &["neu-box-hook".to_string()],
            REGISTRATION_HOOK_TIMEOUT,
        ) {
            Ok(record) => record,
            Err(error) => {
                return deny_outcome(format!("构造登记 hook 记录失败：{}", error));
            }
        }
    } else {
        registration.unwrap_or(Value::Null)
    };
    ordered.push(registration);
    let select_record = match ocispec::hook_record(
        &self_path,
        &[
            "neu-box-nvidia-guard".to_string(),
            facts::SELECT_SUBCOMMAND.to_string(),
        ],
        REGISTRATION_HOOK_TIMEOUT,
    ) {
        Ok(record) => record,
        Err(error) => return deny_outcome(format!("构造 select hook 记录失败：{}", error)),
    };
    ordered.push(select_record);
    if had_select {
        notes.push("已用新记录替换掉旧的 select hook".to_string());
    }
    if let Some(record) = existing_official {
        ordered.push(record);
    } else {
        let record = match ocispec::hook_record(
            &official_hook_path,
            &[
                "nvidia-container-runtime-hook".to_string(),
                "prestart".to_string(),
            ],
            REGISTRATION_HOOK_TIMEOUT,
        ) {
            Ok(record) => record,
            Err(error) => {
                return deny_outcome(format!("构造 NVIDIA hook 记录失败：{}", error));
            }
        };
        ordered.push(record);
    }
    ordered.append(&mut prestart);
    let mut updated_hooks = hooks;
    updated_hooks.insert(HOOK_PHASE.to_string(), Value::Array(ordered));
    if let Err(error) = spec.set_hooks(updated_hooks) {
        return deny_outcome(error);
    }
    notes.push(format!(
        "hooks.{} 顺序：登记 {} → 选择 select → 官方 {}",
        HOOK_PHASE, hook_path, official_hook_path
    ));
    Outcome {
        changed: true,
        notes,
        ..Default::default()
    }
}
pub fn select(
    spec: &mut ocispec::Document,
    settings: &Settings,
    state: &[u8],
    client: Option<&dyn HttpClient>,
    worker_url: &str,
) -> Outcome {
    let mut notes = Vec::new();
    let identity = match parse_prestart_state(state) {
        Ok(identity) => identity,
        Err(error) => return deny_outcome(format!("无法确定容器身份：{}", error)),
    };
    if let Some(unsupported) = detect_unsupported(spec) {
        return deny_outcome(unsupported.reason);
    }
    let lease = match query_lease(worker_url, &identity.id, client) {
        Ok(lease) => lease,
        Err(error) => return deny_outcome(error),
    };
    notes.extend(lease.notes.iter().cloned());
    if !lease.found {
        return deny_outcome(format!(
            "容器 {} 在 Worker 上没有有效的设备授权（沙盒不存在、已释放或正在销毁）：没有租约就不注入 GPU，也不能把它降级成 CPU 容器悄悄启动",
            identity.id
        ));
    }
    if lease.devices.is_empty() {
        if let Err(error) = set_spec_env(spec, &[(ENV_VISIBLE_DEVICES, EMPTY_VISIBLE_DEVICES)]) {
            return deny_outcome(format!("写入 {} 失败：{}", ENV_VISIBLE_DEVICES, error));
        }
        notes.push(format!(
            "沙盒 {} 的租约里没有 GPU（CPU-only）：{}={}",
            lease.sandbox, ENV_VISIBLE_DEVICES, EMPTY_VISIBLE_DEVICES
        ));
        return Outcome {
            changed: true,
            notes,
            ..Default::default()
        };
    }
    let gpus = match read_gpus(&settings.proc_root, &settings.dev_root) {
        Ok(gpus) => gpus,
        Err(error) => {
            return deny_outcome(format!(
                "无法把租约映射到 GPU（{}）；拒绝在映射不清的情况下注入设备",
                error
            ));
        }
    };
    let selected = match select_gpus(&lease.devices, &gpus) {
        Ok(selected) => selected,
        Err(error) => return deny_outcome(error),
    };
    if selected.is_empty() {
        return deny_outcome(format!(
            "沙盒 {} 的租约里有设备 {}，但没有一台能映射到本机 GPU；拒绝启动",
            lease.sandbox,
            crate::go_slice(&lease.devices)
        ));
    }
    let mut uuids: Vec<String> = selected.iter().map(|gpu| gpu.uuid.clone()).collect();
    uuids.sort();
    let env = match spec_env(spec) {
        Ok(env) => env,
        Err(error) => return deny_outcome(format!("读容器环境变量失败：{}", error)),
    };
    let before = env
        .get(ENV_VISIBLE_DEVICES)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let after = uuids.join(",");
    if let Err(error) = set_spec_env(spec, &[(ENV_VISIBLE_DEVICES, &after)]) {
        return deny_outcome(format!("写入 {} 失败：{}", ENV_VISIBLE_DEVICES, error));
    }
    notes.push(format!(
        "沙盒 {} 的租约映射到 GPU {}：{} {:?} → {:?}",
        lease.sandbox, after, ENV_VISIBLE_DEVICES, before, after
    ));
    Outcome {
        changed: true,
        notes,
        ..Default::default()
    }
}
pub fn execute(
    process: &ocispec::Document,
    _settings: &Settings,
    _hook_phase_setting: &str,
) -> Outcome {
    if let Some(unsupported) = detect_unsupported(process) {
        return deny_outcome(unsupported.reason);
    }
    let env = match spec_env(process) {
        Ok(env) => env,
        Err(error) => return deny_outcome(format!("读 exec 进程环境变量失败：{}", error)),
    };
    let value = env
        .get(ENV_VISIBLE_DEVICES)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if value.is_empty() || value == EMPTY_VISIBLE_DEVICES {
        return Outcome {
            notes: vec![
                "exec 进程没有请求额外设备：沿用容器 create 时注入的设备与挂载".to_string(),
            ],
            ..Default::default()
        };
    }
    Outcome {
        notes: vec![format!(
            "exec 进程的 {}={:?} 不参与设备注入（设备在 create 时注入），保持原样",
            ENV_VISIBLE_DEVICES, value
        )],
        ..Default::default()
    }
}
fn gpu_device_name(path: &str) -> bool {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    let base = ocispec::base_name(trimmed);
    if matches!(
        base.as_str(),
        "nvidiactl" | "nvidia-modeset" | "nvidia-uvm" | "nvidia-uvm-tools" | "nvidia-caps"
    ) {
        return true;
    }
    let mut number = base
        .strip_prefix("nvidia")
        .map(|value| value.to_string())
        .unwrap_or_else(|| base.clone());
    let parent_base = Path::new(path)
        .parent()
        .map(|parent| ocispec::base_name(&parent.to_string_lossy()))
        .unwrap_or_else(|| ".".to_string());
    if base.starts_with("nvidia-cap") && parent_base == "nvidia-caps" {
        number = base
            .strip_prefix("nvidia-cap")
            .map(|value| value.to_string())
            .unwrap_or_else(|| base.clone());
    }
    if number.is_empty() || number == base {
        return false;
    }
    number.bytes().all(|byte| byte.is_ascii_digit())
}
fn object_array(raw: &Value) -> Result<Vec<Value>, ()> {
    match raw {
        Value::Null => Ok(Vec::new()),
        Value::Array(entries) => Ok(entries.clone()),
        _ => Err(()),
    }
}
fn to_object(raw: &Value) -> Result<Map<String, Value>, ()> {
    match raw {
        Value::Object(fields) => Ok(fields.clone()),
        _ => Err(()),
    }
}
fn string_field(raw: &Value, key: &str) -> String {
    let Value::Object(fields) = raw else {
        return String::new();
    };
    match fields.get(key) {
        Some(Value::String(value)) => value.clone(),
        _ => String::new(),
    }
}
fn first_non_empty(values: &[String]) -> String {
    for value in values {
        if !value.trim().is_empty() {
            return value.clone();
        }
    }
    String::new()
}
fn nvidia_rule_reason(rule: &Value, nvidia_major: i32) -> String {
    if nvidia_major <= 0 {
        return String::new();
    }
    let Value::Object(fields) = rule else {
        return String::new();
    };
    let allow = match fields.get("allow") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return String::new(),
    };
    let rule_type = match fields.get("type") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return String::new(),
    };
    let major = match fields.get("major") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) => Some(value),
            None => return String::new(),
        },
        Some(_) => return String::new(),
    };
    let minor = match fields.get("minor") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) => Some(value),
            None => return String::new(),
        },
        Some(_) => return String::new(),
    };
    let access = match fields.get("access") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return String::new(),
    };
    if !allow || rule_type != "c" {
        return String::new();
    }
    let Some(major) = major else {
        return String::new();
    };
    if major != nvidia_major as i64 {
        return String::new();
    }
    let minor_text = match minor {
        Some(value) => value.to_string(),
        None => "*".to_string(),
    };
    format!("allow c {}:{} {}（NVIDIA）", major, minor_text, access)
}
fn nvidia_device_paths(spec: &ocispec::Document) -> Vec<String> {
    let Ok((linux, true)) = spec.nested("linux") else {
        return Vec::new();
    };
    let Some(raw) = linux.get("devices") else {
        return Vec::new();
    };
    let Ok(entries) = object_array(raw) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = string_field(&entry, "path");
        if !path.is_empty() && gpu_device_name(&path) {
            paths.push(path);
        }
    }
    paths
}
fn nvidia_mount_paths(spec: &ocispec::Document) -> Vec<String> {
    let Some(raw) = spec.fields.get("mounts") else {
        return Vec::new();
    };
    let Ok(entries) = object_array(raw) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries {
        let source = string_field(&entry, "source");
        let destination = string_field(&entry, "destination");
        if gpu_device_name(&source) || gpu_device_name(&destination) {
            paths.push(first_non_empty(&[destination, source]));
        }
    }
    paths
}
fn nvidia_cgroup_rules(spec: &ocispec::Document, nvidia_major: i32) -> Vec<String> {
    let Ok((linux, true)) = spec.nested("linux") else {
        return Vec::new();
    };
    let Some(raw) = linux.get("resources") else {
        return Vec::new();
    };
    let Ok(resources) = to_object(raw) else {
        return Vec::new();
    };
    let Some(raw_rules) = resources.get("devices") else {
        return Vec::new();
    };
    let Ok(rules) = object_array(raw_rules) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for rule in rules {
        let reason = nvidia_rule_reason(&rule, nvidia_major);
        if !reason.is_empty() {
            matched.push(reason);
        }
    }
    matched
}
fn find_gpu_exposure(spec: &ocispec::Document, nvidia_major: i32) -> Vec<String> {
    let mut found = Vec::new();
    for path in nvidia_device_paths(spec) {
        found.push(format!("linux.devices {}", path));
    }
    for path in nvidia_mount_paths(spec) {
        found.push(format!("mount {}", path));
    }
    for rule in nvidia_cgroup_rules(spec, nvidia_major) {
        found.push(format!("linux.resources.devices {}", rule));
    }
    found
}
fn strip_gpu_exposure(spec: &mut ocispec::Document, nvidia_major: i32) -> Vec<String> {
    let mut stripped = Vec::new();
    let (mut linux, has_linux) = match spec.nested("linux") {
        Ok((fields, true)) => (fields, true),
        _ => (Map::new(), false),
    };
    if has_linux {
        let mut devices_changed = false;
        if let Some(raw) = linux.get("devices")
            && let Ok(entries) = object_array(raw)
        {
            let mut kept = Vec::with_capacity(entries.len());
            for entry in entries {
                let path = string_field(&entry, "path");
                if !path.is_empty() && gpu_device_name(&path) {
                    stripped.push(format!("linux.devices {}", path));
                    devices_changed = true;
                    continue;
                }
                kept.push(entry);
            }
            if devices_changed {
                linux.insert("devices".to_string(), Value::Array(kept));
            }
        }
        if let Some(raw) = linux.get("resources")
            && let Ok(mut resources) = to_object(raw)
        {
            if let Some(raw_devices) = resources.get("devices")
                && let Ok(rules) = object_array(raw_devices)
            {
                let mut kept = Vec::with_capacity(rules.len());
                let mut removed = false;
                for rule in rules {
                    let reason = nvidia_rule_reason(&rule, nvidia_major);
                    if !reason.is_empty() {
                        stripped.push(format!("linux.resources.devices {}", reason));
                        removed = true;
                        continue;
                    }
                    kept.push(rule);
                }
                if removed {
                    resources.insert("devices".to_string(), Value::Array(kept));
                }
            }
            linux.insert("resources".to_string(), Value::Object(resources));
        }
        if devices_changed || !stripped.is_empty() {
            let _ = spec.set_nested("linux", linux);
        }
    }
    if let Some(raw) = spec.fields.get("mounts").cloned()
        && let Ok(entries) = object_array(&raw)
    {
        let mut kept = Vec::with_capacity(entries.len());
        let mut removed = false;
        for entry in entries {
            let source = string_field(&entry, "source");
            let destination = string_field(&entry, "destination");
            if gpu_device_name(&source) || gpu_device_name(&destination) {
                stripped.push(format!("mount {}", first_non_empty(&[destination, source])));
                removed = true;
                continue;
            }
            kept.push(entry);
        }
        if removed {
            spec.fields.insert("mounts".to_string(), Value::Array(kept));
        }
    }
    stripped
}
fn find_hook_record(
    spec: &ocispec::Document,
    hooks: &Map<String, Value>,
    phase: &str,
    path: &str,
) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    let entries = spec.phase_hooks(hooks, phase).ok()?;
    entries
        .into_iter()
        .find(|entry| ocispec::hook_path(entry) == path)
}
fn find_hook_anywhere(
    spec: &ocispec::Document,
    hooks: &Map<String, Value>,
    path: &str,
) -> Option<Value> {
    if path.is_empty() {
        return None;
    }
    for phase in ocispec::PHASES {
        if let Some(record) = find_hook_record(spec, hooks, phase, path) {
            return Some(record);
        }
    }
    None
}
fn find_official_hook_record(hooks: &Map<String, Value>) -> Option<Value> {
    for phase in ocispec::PHASES {
        let Some(raw) = hooks.get(phase) else {
            continue;
        };
        let Value::Array(entries) = raw else {
            continue;
        };
        for entry in entries {
            let path = ocispec::hook_path(entry);
            if is_official_basename(&ocispec::base_name(&path)) {
                return Some(entry.clone());
            }
        }
    }
    None
}
fn remove_hook_everywhere(spec: &ocispec::Document, hooks: &mut Map<String, Value>, path: &str) {
    if path.is_empty() {
        return;
    }
    let phases: Vec<String> = hooks.keys().cloned().collect();
    for phase in phases {
        let Ok(entries) = spec.phase_hooks(hooks, &phase) else {
            continue;
        };
        let (kept, removed) = ocispec::remove_hook(&entries, path);
        if !removed {
            continue;
        }
        if kept.is_empty() {
            hooks.remove(&phase);
            continue;
        }
        hooks.insert(phase, Value::Array(kept));
    }
}
fn remove_official_hook(spec: &ocispec::Document, hooks: &mut Map<String, Value>) {
    let phases: Vec<String> = hooks.keys().cloned().collect();
    for phase in phases {
        let Ok(entries) = spec.phase_hooks(hooks, &phase) else {
            continue;
        };
        let mut kept = Vec::with_capacity(entries.len());
        let mut removed = false;
        for entry in entries {
            let path = ocispec::hook_path(&entry);
            if is_official_basename(&ocispec::base_name(&path)) {
                removed = true;
                continue;
            }
            kept.push(entry);
        }
        if !removed {
            continue;
        }
        if kept.is_empty() {
            hooks.remove(&phase);
            continue;
        }
        hooks.insert(phase, Value::Array(kept));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpClient, HttpResponse};
    use crate::ocispec;
    use serde_json::json;
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    struct MockClient {
        body: Vec<u8>,
        error: Option<crate::http::HttpError>,
        called: std::cell::Cell<usize>,
    }

    impl HttpClient for MockClient {
        fn get(&self, _url: &str) -> Result<HttpResponse, crate::http::HttpError> {
            self.called.set(self.called.get() + 1);
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(HttpResponse {
                status_code: 200,
                status: "200 OK".to_string(),
                body: Box::new(Cursor::new(self.body.clone())),
            })
        }
    }

    fn ok_client(body: Value) -> MockClient {
        MockClient {
            body: serde_json::to_vec(&body).unwrap(),
            error: None,
            called: std::cell::Cell::new(0),
        }
    }

    fn write_exec(dir: &TempDir, name: &str) -> String {
        let path = dir.path().join(name);
        fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn doc(body: Value) -> (ocispec::Document, TempDir) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        let document = ocispec::read_document(&path.to_string_lossy()).unwrap();
        (document, dir)
    }

    fn managed_spec(visible: &str) -> Value {
        let mut env = vec!["PATH=/usr/bin".to_string()];
        if !visible.is_empty() {
            env.push(format!("NVIDIA_VISIBLE_DEVICES={}", visible));
        }
        json!({
            "ociVersion": "1.0.2",
            "process": {"cwd": "/", "args": ["python", "train.py"], "env": env},
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice"},
            "linux": {"namespaces": [{"type": "mount"}]}
        })
    }

    fn settings_for(dir: &TempDir) -> Settings {
        Settings {
            hook_path: write_exec(dir, "nvidia-container-runtime-hook"),
            proc_root: dir.path().join("proc").to_string_lossy().into_owned(),
            dev_root: dir.path().join("dev").to_string_lossy().into_owned(),
            warnings: Vec::new(),
        }
    }

    fn registration_path() -> String {
        "/usr/libexec/neu-box/neu-box-hook".to_string()
    }

    #[test]
    fn plain_and_managed_without_gpu_are_skipped_untouched() {
        let settings = Settings {
            hook_path: "/nonexistent/hook".to_string(),
            proc_root: "/nonexistent".to_string(),
            dev_root: "/nonexistent".to_string(),
            warnings: Vec::new(),
        };
        let (mut spec, dir) = doc(json!({"process": {"cwd": "/", "args": ["sleep", "1"]}}));
        let before = fs::read(dir.path().join("config.json")).unwrap();
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(
            outcome.skipped && !outcome.denied && !outcome.changed,
            "{outcome:?}"
        );
        assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), before);

        let (mut spec, _) = doc(managed_spec(""));
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(outcome.skipped && !outcome.denied && !outcome.changed);
    }

    #[test]
    fn gpu_request_without_annotation_is_denied_and_missing_toolkit_fails() {
        let settings = Settings {
            hook_path: "/nonexistent/hook".to_string(),
            proc_root: "/nonexistent".to_string(),
            dev_root: "/nonexistent".to_string(),
            warnings: Vec::new(),
        };
        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["nvidia-smi"], "env": ["NVIDIA_VISIBLE_DEVICES=all"]}
        }));
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(outcome.denied, "{outcome:?}");
        assert!(
            outcome.reason.contains("sandbox_cgroup"),
            "{}",
            outcome.reason
        );

        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["nvidia-smi"]},
            "linux": {"devices": [{"path": "/dev/nvidia0", "type": "c", "major": 195, "minor": 0}]}
        }));
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(outcome.denied);

        let (mut spec, _) = doc(managed_spec("all"));
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(outcome.denied, "{outcome:?}");
        assert!(
            outcome.reason.contains("NVIDIA Container Toolkit"),
            "{}",
            outcome.reason
        );
    }

    #[test]
    fn prepare_orders_three_hooks_preserves_site_record_and_other_phases() {
        let dir = TempDir::new().unwrap();
        let settings = settings_for(&dir);
        let official = settings.hook_path.clone();
        let registration = registration_path();
        let (mut spec, spec_dir) = doc(json!({
            "process": {"cwd": "/", "args": ["python"], "env": ["NVIDIA_VISIBLE_DEVICES=all"]},
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice"},
            "hooks": {
                "prestart": [{
                    "path": official,
                    "args": ["nvidia-container-runtime-hook", "prestart", "--config", "/etc/nv.toml"],
                    "env": ["SITE=1"],
                    "timeout": 42
                }],
                "poststop": [{"path": "/usr/local/bin/cleanup"}]
            }
        }));
        let outcome = prepare(&mut spec, &settings, &registration, "createRuntime");
        assert!(!outcome.denied, "{}", outcome.reason);
        assert!(outcome.changed);
        spec.save().unwrap();
        let parsed: Value =
            serde_json::from_slice(&fs::read(spec_dir.path().join("config.json")).unwrap())
                .unwrap();
        let prestart = parsed["hooks"]["prestart"].as_array().unwrap();
        assert_eq!(prestart.len(), 3);
        assert_eq!(prestart[0]["path"], registration);
        let self_path = self_path().unwrap();
        assert_eq!(prestart[1]["path"], self_path);
        assert_eq!(
            prestart[1]["args"],
            json!(["neu-box-nvidia-guard", "select"])
        );
        assert_eq!(prestart[2]["path"], official);
        assert_eq!(prestart[2]["timeout"], 42);
        assert_eq!(prestart[2]["args"][3], "/etc/nv.toml");
        assert_eq!(prestart[2]["env"][0], "SITE=1");
        assert_eq!(
            parsed["hooks"]["poststop"][0]["path"],
            "/usr/local/bin/cleanup"
        );
        assert_eq!(parsed["process"]["cwd"], "/");
    }

    #[test]
    fn prepare_recognizes_alias_is_idempotent_and_validates_existing_hook() {
        let dir = TempDir::new().unwrap();
        let mut settings = settings_for(&dir);
        let alias_dir = TempDir::new().unwrap();
        let alias = write_exec(&alias_dir, "nvidia-container-toolkit");
        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["python"], "env": ["NVIDIA_VISIBLE_DEVICES=all"]},
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice"},
            "hooks": {"prestart": [{"path": alias, "args": ["nvidia-container-toolkit", "prestart"]}]}
        }));
        settings.hook_path = "/missing/default-hook".to_string();
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(!outcome.denied, "{}", outcome.reason);
        let hooks = spec.hooks().unwrap();
        let prestart = spec.phase_hooks(&hooks, "prestart").unwrap();
        assert_eq!(
            prestart
                .iter()
                .filter(|entry| ocispec::hook_path(entry) == alias)
                .count(),
            1
        );
        fs::remove_file(&alias).unwrap();
        let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
        assert!(outcome.denied);

        let dir = TempDir::new().unwrap();
        let settings = settings_for(&dir);
        let (mut spec, spec_dir) = doc(managed_spec("all"));
        for _ in 0..3 {
            let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
            assert!(!outcome.denied);
            spec.save().unwrap();
            spec = ocispec::read_document(&spec_dir.path().join("config.json").to_string_lossy())
                .unwrap();
        }
        let hooks = spec.hooks().unwrap();
        assert_eq!(spec.phase_hooks(&hooks, "prestart").unwrap().len(), 3);
    }

    #[test]
    fn prepare_rejects_unsupported_cdi_mig_imex() {
        let dir = TempDir::new().unwrap();
        let settings = settings_for(&dir);
        for extra_env in [
            json!([
                "NVIDIA_VISIBLE_DEVICES=all",
                "NVIDIA_MIG_CONFIG_DEVICES=all"
            ]),
            json!(["NVIDIA_VISIBLE_DEVICES=all", "NVIDIA_IMEX_CHANNELS=0"]),
            json!(["NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"]),
            json!(["NVIDIA_VISIBLE_DEVICES=0:0"]),
            json!(["NVIDIA_VISIBLE_DEVICES=MIG-GPU-1111/1/0"]),
        ] {
            let (mut spec, _) = doc(json!({
                "process": {"cwd": "/", "args": ["python"], "env": extra_env},
                "annotations": {"sandbox_cgroup": "sbx_root_1.slice"}
            }));
            let outcome = prepare(&mut spec, &settings, &registration_path(), "createRuntime");
            assert!(outcome.denied, "should deny {extra_env:?}");
        }
        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["python"], "env": ["NVIDIA_VISIBLE_DEVICES=void"]},
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice"},
            "hooks": {"createContainer": [{"path": "/usr/bin/nvidia-cdi-hook"}]}
        }));
        assert!(prepare(&mut spec, &settings, &registration_path(), "createRuntime").denied);
        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["python"], "env": []},
            "annotations": {"sandbox_cgroup": "sbx_root_1.slice", "cdi.k8s.io/gpu": "nvidia.com/gpu=0"}
        }));
        assert!(prepare(&mut spec, &settings, &registration_path(), "createRuntime").denied);
    }

    #[test]
    fn select_cpu_only_lease_writes_void_and_rejects_unauthorized() {
        let dir = TempDir::new().unwrap();
        let settings = settings_for(&dir);
        let (mut spec, spec_dir) = doc(managed_spec("all"));
        let client = ok_client(json!({
            "sandbox_name": "sbx_root_1.slice",
            "sandbox": {"state": "ACTIVE", "devices": []}
        }));
        let outcome = select(
            &mut spec,
            &settings,
            br#"{"id":"abc123"}"#,
            Some(&client),
            "http://worker",
        );
        assert!(!outcome.denied && outcome.changed, "{outcome:?}");
        spec.save().unwrap();
        let parsed: Value =
            serde_json::from_slice(&fs::read(spec_dir.path().join("config.json")).unwrap())
                .unwrap();
        let entries: Vec<&str> = parsed["process"]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(entries.contains(&"NVIDIA_VISIBLE_DEVICES=void"));
        assert!(entries.contains(&"PATH=/usr/bin"));

        for body in [
            json!({"sandbox_name": null, "sandbox": null}),
            json!({"sandbox_name": "sbx", "sandbox": {"state": "DESTROYING", "devices": []}}),
            json!({"sandbox_name": "sbx", "sandbox": {"state": "ACTIVE"}}),
        ] {
            let (mut spec, dir) = doc(managed_spec("all"));
            let before = fs::read(dir.path().join("config.json")).unwrap();
            let client = ok_client(body);
            let outcome = select(
                &mut spec,
                &settings,
                br#"{"id":"abc123"}"#,
                Some(&client),
                "http://worker",
            );
            assert!(outcome.denied, "{outcome:?}");
            assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), before);
        }

        let (mut spec, _) = doc(managed_spec("all"));
        let failing = MockClient {
            body: Vec::new(),
            error: Some(crate::http::HttpError {
                timeout: false,
                message: "unreachable".to_string(),
            }),
            called: std::cell::Cell::new(0),
        };
        assert!(
            select(
                &mut spec,
                &settings,
                br#"{"id":"abc123"}"#,
                Some(&failing),
                "http://worker"
            )
            .denied
        );

        let (mut spec, _) = doc(managed_spec("all"));
        let client = ok_client(json!({
            "sandbox_name": "sbx",
            "sandbox": {"state": "ACTIVE", "devices": ["195:0"]}
        }));
        let outcome = select(
            &mut spec,
            &settings,
            br#"{"id":"abc123"}"#,
            Some(&client),
            "http://worker",
        );
        assert!(outcome.denied, "missing procfs must fail closed");
    }

    #[test]
    fn select_rejects_bad_identity_and_unsupported_without_querying() {
        let dir = TempDir::new().unwrap();
        let settings = settings_for(&dir);
        let client = ok_client(json!({"sandbox_name": null, "sandbox": null}));
        let (mut spec, _) = doc(managed_spec("all"));
        assert!(select(&mut spec, &settings, b"{}", Some(&client), "http://worker").denied);
        assert_eq!(client.called.get(), 0);

        let (mut spec, _) = doc(managed_spec("nvidia.com/gpu=0"));
        assert!(
            select(
                &mut spec,
                &settings,
                br#"{"id":"abc"}"#,
                Some(&client),
                "http://worker"
            )
            .denied
        );
        assert_eq!(client.called.get(), 0);
    }

    #[test]
    fn exec_reports_without_widening_or_modifying() {
        let (process, dir) = doc(json!({
            "cwd": "/",
            "args": ["nvidia-smi"],
            "env": ["NVIDIA_VISIBLE_DEVICES=all"]
        }));
        let before = fs::read(dir.path().join("config.json")).unwrap();
        let outcome = execute(&process, &Settings::default(), "createRuntime");
        assert!(!outcome.denied && !outcome.changed);
        assert!(!outcome.notes.is_empty());
        assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), before);

        let (process, _) =
            doc(json!({"cwd": "/", "args": ["true"], "env": ["NVIDIA_VISIBLE_DEVICES=void"]}));
        let outcome = execute(&process, &Settings::default(), "createRuntime");
        assert!(!outcome.denied);
        assert!(outcome.notes[0].contains("exec"));

        let (process, _) = doc(json!({
            "cwd": "/",
            "args": ["true"],
            "env": ["NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"]
        }));
        assert!(execute(&process, &Settings::default(), "createRuntime").denied);
    }

    #[test]
    fn device_names_rules_and_exposure_stripping() {
        for path in [
            "/dev/nvidia0",
            "/dev/nvidia12",
            "/dev/nvidiactl",
            "/dev/nvidia-modeset",
            "/dev/nvidia-uvm",
            "/dev/nvidia-uvm-tools",
            "/dev/nvidia-caps",
            "/dev/nvidia-caps/nvidia-cap1",
        ] {
            assert!(gpu_device_name(path), "{path}");
        }
        for path in [
            "/data/nvidia-training",
            "/usr/lib/nvidia",
            "/home/user/nvidia_results",
            "/opt/libnvidia.so",
            "/dev/nvidia-caps/other",
        ] {
            assert!(!gpu_device_name(path), "{path}");
        }

        assert_eq!(
            nvidia_rule_reason(
                &json!({"allow": true, "type": "c", "major": 195, "access": "rw"}),
                195
            ),
            "allow c 195:* rw（NVIDIA）"
        );
        assert_eq!(
            nvidia_rule_reason(
                &json!({"allow": true, "type": "c", "major": 195, "minor": 3, "access": "rwm"}),
                195
            ),
            "allow c 195:3 rwm（NVIDIA）"
        );
        assert!(
            nvidia_rule_reason(&json!({"allow": false, "type": "c", "major": 195}), 195).is_empty()
        );
        assert!(
            nvidia_rule_reason(&json!({"allow": true, "type": "b", "major": 195}), 195).is_empty()
        );
        assert!(
            nvidia_rule_reason(&json!({"allow": true, "type": "c", "major": 234}), 195).is_empty()
        );
        assert!(
            nvidia_rule_reason(&json!({"allow": true, "type": "c", "major": 195}), 0).is_empty()
        );

        let (mut spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["python"]},
            "linux": {
                "devices": [
                    {"path": "/dev/nvidia0", "type": "c", "major": 195, "minor": 0},
                    {"path": "/dev/nvidiactl", "type": "c", "major": 195, "minor": 255},
                    {"path": "/dev/davinci0", "type": "c", "major": 234, "minor": 0}
                ],
                "resources": {"devices": [
                    {"allow": true, "type": "c", "major": 195, "access": "rw"},
                    {"allow": true, "type": "c", "major": 234, "access": "rw"}
                ]}
            },
            "mounts": [
                {"source": "/dev/nvidia0", "destination": "/dev/nvidia1", "type": "bind"},
                {"source": "/data", "destination": "/data", "type": "bind"}
            ]
        }));
        let stripped = strip_gpu_exposure(&mut spec, 195);
        assert!(
            stripped
                .iter()
                .any(|item| item.contains("linux.devices /dev/nvidia0"))
        );
        assert!(
            stripped
                .iter()
                .any(|item| item.contains("linux.resources.devices"))
        );
        assert!(stripped.iter().any(|item| item.contains("mount")));
        let text = serde_json::to_string(&Value::Object(spec.fields.clone())).unwrap();
        assert!(!text.contains("/dev/nvidia0"));
        assert!(!text.contains("/dev/nvidiactl"));
        assert!(!text.contains("/dev/nvidia1"));
        assert!(text.contains("/dev/davinci0"));
        assert!(text.contains("/data"));
        assert!(text.contains("234"));
    }

    #[test]
    fn exposure_findings_count_as_gpu_request() {
        let (spec, _) = doc(json!({
            "process": {"cwd": "/", "args": ["python"]},
            "linux": {"devices": [{"path": "/dev/nvidia0", "type": "c", "major": 195, "minor": 0}]}
        }));
        let request = inspect_gpu_request(&spec, 195).unwrap();
        assert!(request.requested);
        assert!(request.detail.contains("/dev/nvidia0"));
        let found = find_gpu_exposure(&spec, 195);
        assert_eq!(found, vec!["linux.devices /dev/nvidia0".to_string()]);
    }
}

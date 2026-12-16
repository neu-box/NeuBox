use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::config::{self, EnvProvider, SystemEnv};
use crate::http::{HttpClient, HttpResponse, UreqClient};
use crate::ocispec;

pub const ENV_HOOK_PATH: &str = "NEU_BOX_NVIDIA_HOOK";
pub const ENV_PROC_ROOT: &str = "NEU_BOX_NVIDIA_PROC_ROOT";
pub const ENV_DEV_ROOT: &str = "NEU_BOX_NVIDIA_DEV_ROOT";

pub const ANNOTATION_SANDBOX: &str = ocispec::ANNOTATION_KEY;
pub const SELECT_SUBCOMMAND: &str = "select";

pub const DEFAULT_HOOK_PATH: &str = "/usr/bin/nvidia-container-runtime-hook";
pub const DEFAULT_PROC_ROOT: &str = "/proc/driver/nvidia";
pub const DEFAULT_DEV_ROOT: &str = "/dev";

pub const ENV_VISIBLE_DEVICES: &str = "NVIDIA_VISIBLE_DEVICES";
pub const ENV_MIG_CONFIG: &str = "NVIDIA_MIG_CONFIG_DEVICES";
pub const ENV_MIG_MONITOR: &str = "NVIDIA_MIG_MONITOR_DEVICES";
pub const ENV_IMEX_CHANNELS: &str = "NVIDIA_IMEX_CHANNELS";

pub const EMPTY_VISIBLE_DEVICES: &str = "void";
pub const CDI_DEVICE_PREFIX: &str = "nvidia.com/gpu=";

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Settings {
    pub hook_path: String,
    pub proc_root: String,
    pub dev_root: String,
    pub warnings: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hook_path: DEFAULT_HOOK_PATH.to_string(),
            proc_root: DEFAULT_PROC_ROOT.to_string(),
            dev_root: DEFAULT_DEV_ROOT.to_string(),
            warnings: Vec::new(),
        }
    }
}

pub fn load_settings(path: &str) -> Settings {
    load_settings_with_env(path, &SystemEnv)
}

pub fn load_settings_with_env(path: &str, env: &dyn EnvProvider) -> Settings {
    let mut settings = Settings {
        hook_path: DEFAULT_HOOK_PATH.to_string(),
        proc_root: DEFAULT_PROC_ROOT.to_string(),
        dev_root: DEFAULT_DEV_ROOT.to_string(),
        warnings: Vec::new(),
    };
    let (values, warning) = config::values_with_env(path, env);
    if let Some(warning) = warning {
        settings.warnings.push(warning);
    }
    if let Some(value) = values.get(ENV_HOOK_PATH) {
        let value = value.trim();
        if !value.is_empty() {
            settings.hook_path = value.to_string();
        }
    }
    if let Some(value) = values.get(ENV_PROC_ROOT) {
        let value = value.trim();
        if !value.is_empty() {
            settings.proc_root = value.to_string();
        }
    }
    if let Some(value) = values.get(ENV_DEV_ROOT) {
        let value = value.trim();
        if !value.is_empty() {
            settings.dev_root = value.to_string();
        }
    }
    settings
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    pub major: i32,
    pub minor: i32,
    pub uuid: String,
    pub bus_id: String,
}

pub fn rdev_numbers(device: u64) -> (i32, i32) {
    let major = ((device >> 8) & 0xfff) as i32;
    let minor = ((device & 0xff) | ((device >> 12) & 0xfff00)) as i32;
    (major, minor)
}

pub fn read_gpus(proc_root: &str, dev_root: &str) -> Result<Vec<Gpu>, String> {
    let gpus_dir = Path::new(proc_root).join("gpus");
    let entries = fs::read_dir(&gpus_dir).map_err(|error| {
        format!(
            "读 {} 失败（NVIDIA 驱动没装或 procfs 不可读）：{}",
            gpus_dir.display(),
            error
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "读 {} 失败（NVIDIA 驱动没装或 procfs 不可读）：{}",
                gpus_dir.display(),
                error
            )
        })?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();

    let mut gpus = Vec::new();
    let mut by_minor: HashMap<i32, String> = HashMap::new();
    let mut by_uuid: HashMap<String, String> = HashMap::new();
    let mut major: i32 = -1;
    for name in names {
        let info_path = gpus_dir.join(&name).join("information");
        let sanitize = info_path.display().to_string();
        let raw =
            fs::read(&info_path).map_err(|error| format!("读 {} 失败：{}", sanitize, error))?;
        let text = String::from_utf8_lossy(&raw);
        let (minor, uuid) =
            parse_gpu_information(&text).map_err(|error| format!("{}：{}", sanitize, error))?;
        if let Some(previous) = by_minor.get(&minor) {
            return Err(format!(
                "{} 报的 Device Minor {} 与 {} 重复（脏 procfs？拒绝猜测）",
                sanitize, minor, previous
            ));
        }
        if let Some(previous) = by_uuid.get(&uuid) {
            return Err(format!(
                "{} 报的 GPU UUID {} 与 {} 重复（脏 procfs？拒绝猜测）",
                sanitize, uuid, previous
            ));
        }
        let (device_major, device_minor) = device_numbers_of(dev_root, minor)
            .map_err(|error| format!("{}：{}", sanitize, error))?;
        if device_minor != minor {
            return Err(format!(
                "{} 报的 Device Minor {} 与 /dev/nvidia{} 的实际次设备号 {} 不一致（映射不可信，拒绝猜测）",
                sanitize, minor, minor, device_minor
            ));
        }
        if major == -1 {
            major = device_major;
        } else if device_major != major {
            return Err(format!(
                "{} 的 /dev/nvidia{} 主设备号是 {}，与其它卡的 {} 不同（拒绝猜测）",
                sanitize, minor, device_major, major
            ));
        }
        by_minor.insert(minor, sanitize.clone());
        by_uuid.insert(uuid.clone(), sanitize);
        gpus.push(Gpu {
            major: device_major,
            minor,
            uuid,
            bus_id: name,
        });
    }
    gpus.sort_by_key(|gpu| gpu.minor);
    Ok(gpus)
}

pub fn detect_dev_major(dev_root: &str) -> i32 {
    for name in ["nvidiactl", "nvidia0"] {
        let path = Path::new(dev_root).join(name);
        let Ok(info) = fs::metadata(&path) else {
            continue;
        };
        if !info.file_type().is_char_device() {
            continue;
        }
        let (major, _) = rdev_numbers(info.rdev());
        return major;
    }
    0
}

fn device_numbers_of(dev_root: &str, minor: i32) -> Result<(i32, i32), String> {
    let path = Path::new(dev_root).join(format!("nvidia{}", minor));
    let display = path.display().to_string();
    let info = fs::metadata(&path).map_err(|error| {
        format!(
            "读不到 {}（设备节点缺失，无法核对它的 major/minor：{}），拒绝猜测",
            display, error
        )
    })?;
    if !info.file_type().is_char_device() {
        return Err(format!("{} 不是字符设备，拒绝猜测", display));
    }
    Ok(rdev_numbers(info.rdev()))
}

pub fn parse_gpu_information(text: &str) -> Result<(i32, String), String> {
    let mut minor_text = String::new();
    let mut uuid = String::new();
    for line in text.split('\n') {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Device Minor" => minor_text = value.trim().to_string(),
            "GPU UUID" => uuid = value.trim().to_string(),
            _ => {}
        }
    }
    if minor_text.is_empty() {
        return Err("缺少 Device Minor（驱动 procfs 格式不认识，拒绝猜测）".to_string());
    }
    let minor = minor_text
        .parse::<i64>()
        .map_err(|_| format!("Device Minor {:?} 不是非负整数", minor_text))?;
    if minor < 0 {
        return Err(format!("Device Minor {:?} 不是非负整数", minor_text));
    }
    if uuid.is_empty() {
        return Err("缺少 GPU UUID（驱动 procfs 格式不认识，拒绝猜测）".to_string());
    }
    Ok((minor as i32, uuid))
}

fn lease_devices_error(devices: &[String], reason: &str) -> String {
    format!(
        "Worker 报的设备清单不合法（{}）：{}",
        reason,
        crate::go_slice(devices)
    )
}

pub fn select_gpus(devices: &[String], gpus: &[Gpu]) -> Result<Vec<Gpu>, String> {
    if devices.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_minor = HashMap::new();
    for gpu in gpus {
        by_minor.insert(gpu.minor, gpu.clone());
    }
    let mut major: i64 = -1;
    let mut seen = HashMap::new();
    let mut selected = Vec::new();
    for device in devices {
        let Some((major_text, minor_text)) = device.split_once(':') else {
            return Err(lease_devices_error(
                devices,
                &format!("不是 major:minor 形式：{}", device),
            ));
        };
        let parsed_major = major_text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|value| *value >= 0)
            .ok_or_else(|| {
                lease_devices_error(devices, &format!("major 不是非负整数：{}", device))
            })?;
        let minor = minor_text
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|value| *value >= 0)
            .ok_or_else(|| {
                lease_devices_error(devices, &format!("minor 不是非负整数：{}", device))
            })?;
        if major == -1 {
            major = parsed_major;
        } else if parsed_major != major {
            return Err(lease_devices_error(
                devices,
                &format!(
                    "出现多个 major（{} 与 {}），Neu Box 的租约只有单一 major",
                    major, parsed_major
                ),
            ));
        }
        if seen.contains_key(&minor) {
            continue;
        }
        let Some(gpu) = by_minor.get(&(minor as i32)) else {
            return Err(format!(
                "租约里的设备（{}:{}）在本机 NVIDIA procfs 里找不到对应的卡（已知 minor：{}），拒绝猜测",
                major,
                minor,
                known_minors(gpus)
            ));
        };
        if gpu.major as i64 != major {
            return Err(format!(
                "租约里的设备（{}:{}）与 /dev/nvidia{} 的真实主设备号 {} 不一致：这不是同一台设备（跨厂商同 minor 会发错卡），拒绝启动",
                major, minor, minor, gpu.major
            ));
        }
        seen.insert(minor, true);
        selected.push(gpu.clone());
    }
    selected.sort_by_key(|gpu| gpu.minor);
    Ok(selected)
}

fn known_minors(gpus: &[Gpu]) -> String {
    let mut minors: Vec<i64> = gpus.iter().map(|gpu| gpu.minor as i64).collect();
    minors.sort();
    crate::go_int_slice(&minors)
}

pub fn resolve_hook(configured: &str) -> Result<String, String> {
    let path = configured.trim();
    if !path.is_empty() {
        if !Path::new(path).is_absolute() {
            return Err(format!("{} 必须是绝对路径，实际 {:?}", ENV_HOOK_PATH, path));
        }
        if !executable_file(path) {
            return Err(format!(
                "NVIDIA 官方 hook {:?} 不存在或不可执行（{}）；装 NVIDIA Container Toolkit 后重试",
                path, ENV_HOOK_PATH
            ));
        }
        return Ok(path.to_string());
    }
    let candidates = [
        "/usr/bin/nvidia-container-runtime-hook",
        "/usr/local/bin/nvidia-container-runtime-hook",
        "/usr/sbin/nvidia-container-runtime-hook",
    ];
    for candidate in candidates {
        if executable_file(candidate) {
            return Ok(candidate.to_string());
        }
    }
    Err(format!(
        "找不到 NVIDIA 官方 prestart hook（找过 {}）。装 NVIDIA Container Toolkit（legacy 模式）后重试，或用 {} 显式指定",
        candidates.join(", "),
        ENV_HOOK_PATH
    ))
}

fn executable_file(path: &str) -> bool {
    let Ok(info) = fs::metadata(path) else {
        return false;
    };
    info.is_file() && info.permissions().mode() & 0o111 != 0
}

#[derive(Debug, Clone, Default)]
pub struct Lease {
    pub found: bool,
    pub sandbox: String,
    pub devices: Vec<String>,
    pub notes: Vec<String>,
}

fn url_query_escape(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else if ch == ' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

pub fn query_lease(
    worker_url: &str,
    container_id: &str,
    client: Option<&dyn HttpClient>,
) -> Result<Lease, String> {
    if let Some(client) = client {
        query_lease_with(worker_url, container_id, client)
    } else {
        let default_client = UreqClient::new(HTTP_TIMEOUT);
        query_lease_with(worker_url, container_id, &default_client)
    }
}

fn query_lease_with(
    worker_url: &str,
    container_id: &str,
    client: &dyn HttpClient,
) -> Result<Lease, String> {
    let base = worker_url.strip_suffix('/').unwrap_or(worker_url);
    let endpoint = format!(
        "{}/sandbox/status?container={}",
        base,
        url_query_escape(container_id)
    );
    let HttpResponse {
        status_code,
        status,
        body: response_body,
    } = client.get(&endpoint).map_err(|error| {
        if error.timeout {
            format!("查询 {} 超时：拿不到容器的设备授权，容器不会启动", endpoint)
        } else {
            format!("查询 {} 失败：{}", endpoint, error.message)
        }
    })?;
    let mut body = Vec::new();
    let mut reader = response_body.take((1 << 20) as u64);
    reader
        .read_to_end(&mut body)
        .map_err(|error| format!("读 {} 的响应失败：{}", endpoint, error))?;
    if status_code != 200 {
        return Err(format!(
            "GET {} 返回 {}：{}",
            endpoint,
            status,
            snippet(&body)
        ));
    }
    let payload: Value = serde_json::from_slice(&body).map_err(|error| {
        format!(
            "解析 {} 的响应失败（{}）：{}",
            endpoint,
            error,
            snippet(&body)
        )
    })?;
    let object = match &payload {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return Err(format!(
                "解析 {} 的响应失败（不是 JSON 对象）：{}",
                endpoint,
                snippet(&body)
            ));
        }
    };
    let sandbox_name = match object.get("sandbox_name") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(format!(
                "解析 {} 的响应失败（sandbox_name 类型不对）：{}",
                endpoint,
                snippet(&body)
            ));
        }
    };
    let sandbox = match object.get("sandbox") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => {
            return Err(format!(
                "解析 {} 的响应失败（sandbox 类型不对）：{}",
                endpoint,
                snippet(&body)
            ));
        }
    };
    if sandbox_name
        .as_deref()
        .map(|name| name.trim().is_empty())
        .unwrap_or(true)
    {
        if sandbox.is_some() {
            return Err(format!(
                "GET {} 的响应自相矛盾：sandbox_name 为空却给了 sandbox 对象：{}",
                endpoint,
                snippet(&body)
            ));
        }
        return Ok(Lease::default());
    }
    let name = sandbox_name.unwrap_or_default();
    let Some(sandbox) = sandbox else {
        return Err(format!(
            "GET {} 的响应不完整：给了 sandbox_name={:?} 却没有 sandbox 对象（{}）",
            endpoint,
            name,
            snippet(&body)
        ));
    };
    let devices = match sandbox.get("devices") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(text) => values.push(text.clone()),
                    Value::Null => values.push(String::new()),
                    _ => {
                        return Err(format!(
                            "解析 {} 的响应失败（devices 元素不是字符串）：{}",
                            endpoint,
                            snippet(&body)
                        ));
                    }
                }
            }
            Some(values)
        }
        Some(_) => {
            return Err(format!(
                "解析 {} 的响应失败（devices 类型不对）：{}",
                endpoint,
                snippet(&body)
            ));
        }
    };
    let Some(devices) = devices else {
        return Err(format!(
            "GET {} 的响应不完整：沙盒 {} 没有 devices 字段（缺失或 null）。空数组才表示 CPU-only 租约",
            endpoint, name
        ));
    };
    let state = match sandbox.get("state") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(format!(
                "解析 {} 的响应失败（state 类型不对）：{}",
                endpoint,
                snippet(&body)
            ));
        }
    };
    let Some(state) = state else {
        return Err(format!(
            "GET {} 的响应不完整：沙盒 {} 没有 state 字段，无法确认授权仍然有效",
            endpoint, name
        ));
    };
    let state = state.trim().to_uppercase();
    if state.is_empty() {
        return Err(format!(
            "GET {} 的响应不完整：沙盒 {} 的 state 是空串，无法确认授权仍然有效",
            endpoint, name
        ));
    }
    let mut lease = Lease {
        found: false,
        sandbox: name.clone(),
        devices,
        notes: Vec::new(),
    };
    if state != "ACTIVE" {
        lease.notes.push(format!(
            "沙盒 {} 的状态是 {}，不是 ACTIVE：按没有 GPU 授权处理",
            name, state
        ));
        return Ok(lease);
    }
    lease.found = true;
    Ok(lease)
}

fn snippet(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim().replace('\n', " | ");
    if text.len() > 300 {
        let mut end = 300;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    } else {
        text
    }
}

#[derive(Debug, Clone)]
pub struct Unsupported {
    pub reason: String,
}

pub fn detect_unsupported(spec: &ocispec::Document) -> Option<Unsupported> {
    let env = match spec_env(spec) {
        Ok(env) => env,
        Err(error) => return Some(Unsupported { reason: error }),
    };
    let visible = env
        .get(ENV_VISIBLE_DEVICES)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if visible.contains(CDI_DEVICE_PREFIX) {
        return Some(Unsupported {
            reason: format!(
                "{}={:?} 是 CDI 设备名：本实现只支持 NVIDIA Container Toolkit 的 legacy 模式。请把 Toolkit 切成 legacy 后重跑：\n  sudo nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy\n然后重启 Docker。CDI/JIT-CDI 本轮不支持。",
                ENV_VISIBLE_DEVICES, visible
            ),
        });
    }
    for key in [ENV_MIG_CONFIG, ENV_MIG_MONITOR] {
        let value = env
            .get(key)
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        if !value.is_empty() {
            return Some(Unsupported {
                reason: format!(
                    "{}={:?}：MIG 管理设备不在本轮支持范围（租约按整卡 minor 建模），拒绝启动",
                    key, value
                ),
            });
        }
    }
    let imex = env
        .get(ENV_IMEX_CHANNELS)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    if !imex.is_empty() {
        return Some(Unsupported {
            reason: format!(
                "{}={:?}：IMEX 通道不在本轮支持范围，拒绝启动",
                ENV_IMEX_CHANNELS, imex
            ),
        });
    }
    if is_mig_visibility(&visible) {
        return Some(Unsupported {
            reason: format!(
                "{}={:?} 看起来是按 MIG 实例可见（本实现按整卡 minor 建模，没有 MIG 切片概念），不在本轮支持范围，拒绝启动",
                ENV_VISIBLE_DEVICES, visible
            ),
        });
    }
    match detect_cdi_hooks(spec) {
        Ok(Some(reason)) => return Some(Unsupported { reason }),
        Ok(None) => {}
        Err(reason) => return Some(Unsupported { reason }),
    }
    let annotations = match spec.annotations() {
        Ok(annotations) => annotations,
        Err(error) => return Some(Unsupported { reason: error }),
    };
    let mut keys: Vec<&String> = annotations.keys().collect();
    keys.sort();
    for key in keys {
        if key.starts_with("cdi.k8s.io/") {
            return Some(Unsupported {
                reason: format!(
                    "spec 里的 annotation {:?} 是 CDI 注入标记：本实现只支持 legacy 模式，请把 NVIDIA Container Toolkit 切成 legacy 后重跑",
                    key
                ),
            });
        }
    }
    None
}

pub fn is_mig_visibility(value: &str) -> bool {
    if value.is_empty() || value == "all" || value == "none" || value == EMPTY_VISIBLE_DEVICES {
        return false;
    }
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if item.starts_with("MIG-") || item.contains(':') {
            return true;
        }
    }
    false
}

pub fn detect_cdi_hooks(spec: &ocispec::Document) -> Result<Option<String>, String> {
    let hooks = spec.hooks()?;
    let mut phases: Vec<&String> = hooks.keys().collect();
    phases.sort();
    for phase in phases {
        let entries = spec.phase_hooks(&hooks, phase)?;
        for entry in entries {
            let path = ocispec::hook_path(&entry);
            if ocispec::base_name(&path).contains("nvidia-cdi-hook") {
                return Ok(Some(format!(
                    "spec 的 hooks.{} 里已经有 {}（CDI/JIT-CDI 注入器）：本实现只支持 legacy 模式，请把 NVIDIA Container Toolkit 切成 legacy（nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy）",
                    phase, path
                )));
            }
        }
    }
    Ok(None)
}

pub fn spec_env(spec: &ocispec::Document) -> Result<BTreeMap<String, String>, String> {
    let (process, nested) = match spec.nested("process")? {
        (fields, true) => (fields, true),
        (_, false) => (spec.fields.clone(), false),
    };
    let _ = nested;
    let Some(raw) = process.get("env") else {
        return Ok(BTreeMap::new());
    };
    let entries = ocispec::string_array(raw)
        .map_err(|error| format!("process.env 不是字符串数组：{}", error))?;
    let mut env = BTreeMap::new();
    for entry in entries {
        let (key, value) = match entry.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (entry, String::new()),
        };
        env.insert(key, value);
    }
    Ok(env)
}

pub fn set_spec_env(spec: &mut ocispec::Document, updates: &[(&str, &str)]) -> Result<(), String> {
    let (mut process, nested) = match spec.nested("process")? {
        (fields, true) => (fields, true),
        (_, false) => (spec.fields.clone(), false),
    };
    let mut entries: Vec<String> = match process.get("env") {
        None => Vec::new(),
        Some(raw) => ocispec::string_array(raw)
            .map_err(|error| format!("process.env 不是字符串数组：{}", error))?,
    };
    let mut remaining: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in updates {
        remaining.insert((*key).to_string(), (*value).to_string());
    }
    for entry in entries.iter_mut() {
        let key = match entry.split_once('=') {
            Some((key, _)) => key.to_string(),
            None => entry.clone(),
        };
        if let Some(value) = remaining.remove(&key) {
            *entry = format!("{}={}", key, value);
        }
    }
    for (key, value) in remaining {
        entries.push(format!("{}={}", key, value));
    }
    let encoded =
        serde_json::to_value(&entries).map_err(|error| format!("序列化 process.env：{}", error))?;
    process.insert("env".to_string(), encoded);
    if !nested {
        spec.fields
            .insert("env".to_string(), process.get("env").unwrap().clone());
        return Ok(());
    }
    spec.set_nested("process", process)
}

pub fn self_path() -> Result<String, String> {
    let path = std::env::current_exe().map_err(|error| error.to_string())?;
    match fs::canonicalize(&path) {
        Ok(resolved) => Ok(resolved.to_string_lossy().into_owned()),
        Err(_) => Ok(path.to_string_lossy().into_owned()),
    }
}

#[derive(Debug, Clone)]
pub struct ProcessIdentity {
    pub id: String,
    pub pid: i64,
    pub bundle: String,
}

pub fn parse_prestart_state(raw: &[u8]) -> Result<ProcessIdentity, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("解析容器状态：{}", error))?;
    let object = match value {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err("解析容器状态：顶层不是 JSON 对象".to_string()),
    };
    let id = match object.get("id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("解析容器状态：id 类型不对".to_string()),
    };
    let pid = match object.get("pid") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| "解析容器状态：pid 不是整数".to_string())?,
        Some(_) => return Err("解析容器状态：pid 类型不对".to_string()),
    };
    let bundle = match object.get("bundle") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("解析容器状态：bundle 类型不对".to_string()),
    };
    if id.trim().is_empty() {
        return Err("容器状态里没有 id".to_string());
    }
    Ok(ProcessIdentity { id, pid, bundle })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EnvProvider;
    use crate::http::HttpError;
    use serde_json::json;
    use std::io::Cursor;
    use tempfile::TempDir;

    struct MapEnv(HashMap<String, String>);

    impl MapEnv {
        fn new(pairs: &[(&str, &str)]) -> Self {
            let mut map = HashMap::new();
            for (key, value) in pairs {
                map.insert((*key).to_string(), (*value).to_string());
            }
            Self(map)
        }
    }

    impl EnvProvider for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn all(&self) -> Vec<(String, String)> {
            self.0
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        }
    }

    struct MockClient {
        status: u16,
        status_text: String,
        body: Vec<u8>,
        error: Option<HttpError>,
        last_url: std::cell::RefCell<String>,
    }

    impl MockClient {
        fn ok(body: Value) -> Self {
            Self {
                status: 200,
                status_text: "200 OK".to_string(),
                body: serde_json::to_vec(&body).unwrap(),
                error: None,
                last_url: std::cell::RefCell::new(String::new()),
            }
        }
    }

    impl HttpClient for MockClient {
        fn get(&self, url: &str) -> Result<HttpResponse, HttpError> {
            *self.last_url.borrow_mut() = url.to_string();
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(HttpResponse {
                status_code: self.status,
                status: format!("{} {}", self.status, self.status_text),
                body: Box::new(Cursor::new(self.body.clone())),
            })
        }
    }

    fn gpu(minor: i32, major: i32, uuid: &str) -> Gpu {
        Gpu {
            major,
            minor,
            uuid: uuid.to_string(),
            bus_id: format!("0000:{:02x}:00.0", minor),
        }
    }

    #[test]
    fn rdev_and_gpu_information_edge_cases() {
        assert_eq!(rdev_numbers(0x103), (1, 3));
        assert_eq!(rdev_numbers(0xC303), (195, 3));
        let (minor, uuid) =
            parse_gpu_information("Model: X\nGPU UUID: GPU-a\nDevice Minor: 7\n").unwrap();
        assert_eq!(minor, 7);
        assert_eq!(uuid, "GPU-a");
        assert!(parse_gpu_information("GPU UUID: GPU-a\n").is_err());
        assert!(parse_gpu_information("Device Minor: 0\n").is_err());
        assert!(parse_gpu_information("Device Minor: -1\nGPU UUID: GPU-a\n").is_err());
        assert!(parse_gpu_information("Device Minor: x\nGPU UUID: GPU-a\n").is_err());
    }

    #[test]
    fn read_gpus_fails_closed_on_missing_or_malformed_procfs() {
        let dir = TempDir::new().unwrap();
        assert!(read_gpus(&dir.path().join("absent").to_string_lossy(), "/x").is_err());

        let proc_root = TempDir::new().unwrap();
        let gpu_dir = proc_root.path().join("gpus").join("0000:00:00.0");
        fs::create_dir_all(&gpu_dir).unwrap();
        fs::write(
            gpu_dir.join("information"),
            "GPU UUID: GPU-a\nDevice Minor: 0\n",
        )
        .unwrap();
        // A regular file is not a character device, so mapping must fail.
        let dev_root = TempDir::new().unwrap();
        fs::write(dev_root.path().join("nvidia0"), b"not a char device").unwrap();
        let err = read_gpus(
            &proc_root.path().to_string_lossy(),
            &dev_root.path().to_string_lossy(),
        )
        .unwrap_err();
        assert!(err.contains("不是字符设备"), "{err}");

        // Duplicate minor is detected before device lookup.
        let proc_dup = TempDir::new().unwrap();
        for index in [0, 1] {
            let dir = proc_dup.path().join("gpus").join(format!("{:02}", index));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("information"),
                "GPU UUID: GPU-a\nDevice Minor: 0\n",
            )
            .unwrap();
        }
        assert!(
            read_gpus(
                &proc_dup.path().to_string_lossy(),
                &dev_root.path().to_string_lossy(),
            )
            .is_err()
        );
    }

    #[test]
    fn select_gpus_maps_dedups_sorts_and_rejects_bad_leases() {
        let gpus = vec![
            gpu(0, 195, "GPU-b"),
            gpu(1, 195, "GPU-a"),
            gpu(2, 195, "GPU-c"),
        ];
        let selected = select_gpus(
            &[
                "195:2".to_string(),
                "195:0".to_string(),
                "195:0".to_string(),
            ],
            &gpus,
        )
        .unwrap();
        assert_eq!(
            selected.iter().map(|g| g.uuid.as_str()).collect::<Vec<_>>(),
            vec!["GPU-b", "GPU-c"]
        );
        assert!(select_gpus(&[], &gpus).unwrap().is_empty());

        for devices in [
            vec!["nvidia0".to_string()],
            vec!["abc:0".to_string()],
            vec!["195:x".to_string()],
            vec!["195:0".to_string(), "236:0".to_string()],
            vec!["195:-9".to_string()],
            vec!["195:9".to_string()],
            vec!["196:0".to_string()],
        ] {
            assert!(select_gpus(&devices, &gpus).is_err(), "{devices:?}");
        }
    }

    #[test]
    fn resolve_hook_respects_configured_path() {
        let dir = TempDir::new().unwrap();
        let hook = dir.path().join("nvidia-hook");
        fs::write(&hook, b"#!/bin/sh\n").unwrap();
        assert!(resolve_hook(&hook.to_string_lossy()).is_err());
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_hook(&hook.to_string_lossy()).unwrap(),
            hook.to_string_lossy()
        );
        assert!(resolve_hook("relative-hook").is_err());
        assert!(resolve_hook("/no/such/hook").is_err());
    }

    #[test]
    fn query_lease_parses_active_inactive_missing_and_bad_responses() {
        let client = MockClient::ok(json!({
            "sandbox_name": "sbx_a",
            "sandbox": {"state": "active", "devices": ["195:0", "195:1"]}
        }));
        let lease = query_lease("http://worker/", "id with/slash", Some(&client)).unwrap();
        assert!(lease.found);
        assert_eq!(lease.sandbox, "sbx_a");
        assert_eq!(lease.devices, vec!["195:0", "195:1"]);
        assert_eq!(
            *client.last_url.borrow(),
            "http://worker/sandbox/status?container=id+with%2Fslash"
        );

        let missing = MockClient::ok(json!({"sandbox_name": null, "sandbox": null}));
        let lease = query_lease("http://worker", "id", Some(&missing)).unwrap();
        assert!(!lease.found);

        let inactive = MockClient::ok(json!({
            "sandbox_name": "sbx_b",
            "sandbox": {"state": "DESTROYING", "devices": ["195:0"]}
        }));
        let lease = query_lease("http://worker", "id", Some(&inactive)).unwrap();
        assert!(!lease.found);
        assert!(lease.notes[0].contains("DESTROYING"));

        for body in [
            json!({"sandbox_name": "sbx", "sandbox": null}),
            json!({"sandbox_name": "sbx", "sandbox": {"state": "ACTIVE"}}),
            json!({"sandbox_name": "sbx", "sandbox": {"state": "ACTIVE", "devices": null}}),
            json!({"sandbox_name": "sbx", "sandbox": {"devices": []}}),
            json!({"sandbox_name": "", "sandbox": {}}),
            json!({"sandbox_name": "sbx", "sandbox": {"state": "   ", "devices": []}}),
        ] {
            let client = MockClient::ok(body);
            assert!(query_lease("http://worker", "id", Some(&client)).is_err());
        }

        let bad_status = MockClient {
            status: 500,
            status_text: "Internal Server Error".to_string(),
            body: b"boom".to_vec(),
            error: None,
            last_url: std::cell::RefCell::new(String::new()),
        };
        let err = query_lease("http://worker", "id", Some(&bad_status)).unwrap_err();
        assert!(err.contains("500") && err.contains("boom"), "{err}");

        let timeout = MockClient {
            status: 200,
            status_text: String::new(),
            body: Vec::new(),
            error: Some(HttpError {
                timeout: true,
                message: "timed out".to_string(),
            }),
            last_url: std::cell::RefCell::new(String::new()),
        };
        assert!(
            query_lease("http://w", "id", Some(&timeout))
                .unwrap_err()
                .contains("超时")
        );
    }

    #[test]
    fn unsupported_modes_and_cdi_are_detected() {
        let doc = |env: Value| {
            let raw = serde_json::to_vec(&json!({"process": {"env": env}})).unwrap();
            ocispec::parse_document("/p", &raw).unwrap()
        };
        assert!(
            detect_unsupported(&doc(json!(["NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=0"]))).is_some()
        );
        assert!(detect_unsupported(&doc(json!(["NVIDIA_VISIBLE_DEVICES=0:0"]))).is_some());
        assert!(
            detect_unsupported(&doc(json!(["NVIDIA_VISIBLE_DEVICES=MIG-GPU-x/1/0"]))).is_some()
        );
        assert!(detect_unsupported(&doc(json!(["NVIDIA_MIG_CONFIG_DEVICES=all"]))).is_some());
        assert!(detect_unsupported(&doc(json!(["NVIDIA_IMEX_CHANNELS=0"]))).is_some());
        assert!(detect_unsupported(&doc(json!(["NVIDIA_VISIBLE_DEVICES=all"]))).is_none());
        assert!(!is_mig_visibility("all"));
        assert!(!is_mig_visibility("none"));
        assert!(!is_mig_visibility("GPU-a,GPU-b"));
        assert!(is_mig_visibility("0:0,GPU-a"));
        assert!(is_mig_visibility("MIG-GPU-abc/1/0"));

        let raw = serde_json::to_vec(&json!({
            "process": {"env": ["NVIDIA_VISIBLE_DEVICES=void"]},
            "annotations": {"sandbox_cgroup": "sbx", "cdi.k8s.io/gpu": "nvidia.com/gpu=0"},
            "hooks": {"createContainer": [{"path": "/usr/bin/nvidia-cdi-hook"}]}
        }))
        .unwrap();
        let spec = ocispec::parse_document("/p", &raw).unwrap();
        assert!(detect_unsupported(&spec).is_some());
    }

    #[test]
    fn spec_env_reads_both_shapes_and_updates_preserve_order() {
        let raw = serde_json::to_vec(&json!({
            "process": {
                "cwd": "/",
                "env": ["A=1", "B=2", "A=3", "PATH=/bin"],
                "other": true
            },
            "untouched": {"x": 1}
        }))
        .unwrap();
        let mut spec = ocispec::parse_document("/p", &raw).unwrap();
        let env = spec_env(&spec).unwrap();
        assert_eq!(env["A"], "3");
        assert_eq!(env["B"], "2");
        set_spec_env(&mut spec, &[("A", "new"), ("Z", "9")]).unwrap();
        let process = &spec.fields["process"];
        let entries = process["env"].as_array().unwrap();
        let texts: Vec<&str> = entries.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(texts, vec!["A=new", "B=2", "A=3", "PATH=/bin", "Z=9"]);
        assert_eq!(process["cwd"], "/");
        assert_eq!(process["other"], true);
        assert_eq!(spec.fields["untouched"]["x"], 1);

        let process_raw = serde_json::to_vec(&json!({
            "cwd": "/", "env": ["NVIDIA_VISIBLE_DEVICES=all"]
        }))
        .unwrap();
        let mut process = ocispec::parse_document("/p", &process_raw).unwrap();
        set_spec_env(&mut process, &[("NVIDIA_VISIBLE_DEVICES", "void")]).unwrap();
        assert_eq!(process.fields["env"][0], "NVIDIA_VISIBLE_DEVICES=void");
        assert_eq!(process.fields["cwd"], "/");

        let bad = ocispec::parse_document("/p", br#"{"process":{"env":"bad"}}"#).unwrap();
        assert!(spec_env(&bad).is_err());
    }

    #[test]
    fn load_settings_precedence_and_defaults() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("runtime.env");
        fs::write(
            &file,
            "NEU_BOX_NVIDIA_HOOK=/from/file\nNEU_BOX_NVIDIA_PROC_ROOT=/proc/x\n",
        )
        .unwrap();
        let file_text = file.to_string_lossy().into_owned();
        let settings = load_settings_with_env(&file_text, &MapEnv::new(&[]));
        assert_eq!(settings.hook_path, "/from/file");
        assert_eq!(settings.proc_root, "/proc/x");
        assert_eq!(settings.dev_root, DEFAULT_DEV_ROOT);
        assert!(settings.warnings.is_empty());

        let env = MapEnv::new(&[(ENV_HOOK_PATH, " /overridden "), (ENV_DEV_ROOT, "")]);
        let settings = load_settings_with_env(&file_text, &env);
        assert_eq!(settings.hook_path, "/overridden");

        let env_empty = MapEnv::new(&[(ENV_HOOK_PATH, "")]);
        let settings = load_settings_with_env(&file_text, &env_empty);
        assert_eq!(settings.hook_path, DEFAULT_HOOK_PATH);

        let settings = load_settings_with_env(&file_text, &MapEnv::new(&[]));
        assert_eq!(settings.hook_path, "/from/file");
    }

    #[test]
    fn prestart_state_parsing_rules() {
        let identity = parse_prestart_state(br#"{"id":"abc","pid":7,"bundle":"/b"}"#).unwrap();
        assert_eq!(identity.id, "abc");
        assert_eq!(identity.pid, 7);
        assert_eq!(identity.bundle, "/b");
        assert!(parse_prestart_state(b"null").is_err());
        assert!(parse_prestart_state(br#"{"pid":7}"#).is_err());
        assert!(parse_prestart_state(b"[]").is_err());
    }
}

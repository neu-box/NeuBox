use std::collections::HashMap;
use std::fs;
use std::io;

use serde_json::{Map, Value};

use crate::config::{self, EnvProvider, SystemEnv};
use crate::ocispec;

pub const DROP_CAPABILITY: &str = "CAP_AUDIT_READ";
const CAP_AUDIT_READ_BIT: u32 = 37;

pub const MODE_DROP: &str = "drop";
pub const MODE_DENY: &str = "deny";
pub const MODE_OFF: &str = "off";

pub const ENV_CAP_GUARD: &str = "NEU_BOX_CAP_GUARD";
pub const DEFAULT_MODE: &str = "drop";

const PRIVILEGED_MASK: u64 =
    ((1u64 << ((CAP_AUDIT_READ_BIT + 1) & 31)) - 1) << 32 | (u64::MAX >> 32);

fn cap_bits() -> HashMap<&'static str, u32> {
    let mut map = HashMap::new();
    for (index, name) in [
        "CAP_CHOWN",
        "CAP_DAC_OVERRIDE",
        "CAP_DAC_READ_SEARCH",
        "CAP_FOWNER",
        "CAP_FSETID",
        "CAP_KILL",
        "CAP_SETGID",
        "CAP_SETUID",
        "CAP_SETPCAP",
        "CAP_LINUX_IMMUTABLE",
        "CAP_NET_BIND_SERVICE",
        "CAP_NET_BROADCAST",
        "CAP_NET_ADMIN",
        "CAP_NET_RAW",
        "CAP_IPC_LOCK",
        "CAP_IPC_OWNER",
        "CAP_SYS_MODULE",
        "CAP_SYS_RAWIO",
        "CAP_SYS_CHROOT",
        "CAP_SYS_PTRACE",
        "CAP_SYS_PACCT",
        "CAP_SYS_ADMIN",
        "CAP_SYS_BOOT",
        "CAP_SYS_NICE",
        "CAP_SYS_RESOURCE",
        "CAP_SYS_TIME",
        "CAP_SYS_TTY_CONFIG",
        "CAP_MKNOD",
        "CAP_LEASE",
        "CAP_AUDIT_WRITE",
        "CAP_AUDIT_CONTROL",
        "CAP_SETFCAP",
        "CAP_MAC_OVERRIDE",
        "CAP_MAC_ADMIN",
        "CAP_SYSLOG",
        "CAP_WAKE_ALARM",
        "CAP_BLOCK_SUSPEND",
        "CAP_AUDIT_READ",
        "CAP_PERFMON",
        "CAP_BPF",
        "CAP_CHECKPOINT_RESTORE",
    ]
    .iter()
    .enumerate()
    {
        map.insert(*name, index as u32);
    }
    map
}

#[derive(Debug, Clone, Default)]
struct OciCapabilities {
    bounding: Vec<String>,
    effective: Vec<String>,
    permitted: Vec<String>,
    ambient: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub skipped: bool,
    pub changed: bool,
    pub denied: bool,
    pub reason: String,
    pub notes: Vec<String>,
}

impl Outcome {
    fn skipped() -> Self {
        Self {
            skipped: true,
            ..Default::default()
        }
    }

    fn denied(reason: String) -> Self {
        Self {
            denied: true,
            reason,
            ..Default::default()
        }
    }
}

fn parse_capabilities(raw: &Value) -> Result<OciCapabilities, String> {
    if matches!(raw, Value::Null) {
        return Ok(OciCapabilities::default());
    }
    let Value::Object(fields) = raw else {
        return Err("不是 JSON 对象".to_string());
    };
    let parse_field = |name: &str| -> Result<Vec<String>, String> {
        let Some(value) = fields.get(name) else {
            return Ok(Vec::new());
        };
        if matches!(value, Value::Null) {
            return Ok(Vec::new());
        }
        let Value::Array(items) = value else {
            return Err(format!("{} 不是数组", name));
        };
        let mut result = Vec::with_capacity(items.len());
        for item in items {
            match item {
                Value::String(text) => result.push(text.clone()),
                Value::Null => result.push(String::new()),
                _ => return Err(format!("{} 元素不是字符串", name)),
            }
        }
        Ok(result)
    };
    Ok(OciCapabilities {
        bounding: parse_field("bounding")?,
        effective: parse_field("effective")?,
        permitted: parse_field("permitted")?,
        ambient: parse_field("ambient")?,
    })
}

fn encode_capabilities(capabilities: &OciCapabilities) -> Value {
    let mut map = Map::new();
    let mut insert = |key: &str, values: &Vec<String>| {
        if !values.is_empty() {
            map.insert(
                key.to_string(),
                Value::Array(values.iter().cloned().map(Value::String).collect()),
            );
        }
    };
    insert("bounding", &capabilities.bounding);
    insert("effective", &capabilities.effective);
    insert("permitted", &capabilities.permitted);
    insert("ambient", &capabilities.ambient);
    Value::Object(map)
}

fn capabilities_from_names(names: &[String]) -> u64 {
    let bits = cap_bits();
    let mut value = 0u64;
    for name in names {
        let key = name.trim().to_uppercase();
        if let Some(bit) = bits.get(key.as_str()) {
            value |= 1u64 << bit;
            continue;
        }
        if let Ok(number) = key.parse::<i64>()
            && (0..64).contains(&number)
        {
            value |= 1u64 << (number as u32);
        }
    }
    value
}

fn covers_privileged_mask(bits: u64) -> bool {
    bits & PRIVILEGED_MASK == PRIVILEGED_MASK
}

fn drop_from_capabilities(caps: &mut OciCapabilities, capability: &str) -> bool {
    let mut changed = false;
    let mut drop_from = |list: &Vec<String>| -> Vec<String> {
        let mut kept = Vec::with_capacity(list.len());
        for name in list {
            if name.trim().eq_ignore_ascii_case(capability) {
                changed = true;
                continue;
            }
            kept.push(name.clone());
        }
        kept
    };
    caps.bounding = drop_from(&caps.bounding);
    caps.effective = drop_from(&caps.effective);
    caps.permitted = drop_from(&caps.permitted);
    caps.ambient = drop_from(&caps.ambient);
    changed
}

fn normalize_mode(mode: &str) -> String {
    match mode.trim().to_lowercase().as_str() {
        "" | MODE_DROP => MODE_DROP.to_string(),
        MODE_DENY => MODE_DENY.to_string(),
        MODE_OFF => MODE_OFF.to_string(),
        _ => MODE_DROP.to_string(),
    }
}

fn has_user_namespace(document: &ocispec::Document) -> bool {
    let Some(raw_linux) = document.fields.get("linux") else {
        return false;
    };
    if matches!(raw_linux, Value::Null) {
        return false;
    }
    let Value::Object(linux) = raw_linux else {
        return false;
    };
    let Some(raw_namespaces) = linux.get("namespaces") else {
        return false;
    };
    if matches!(raw_namespaces, Value::Null) {
        return false;
    }
    let Value::Array(namespaces) = raw_namespaces else {
        return false;
    };
    let mut types = Vec::with_capacity(namespaces.len());
    for namespace in namespaces {
        if matches!(namespace, Value::Null) {
            types.push(String::new());
            continue;
        }
        let Value::Object(fields) = namespace else {
            return false;
        };
        let type_name: String = match fields.get("type") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => return false,
        };
        types.push(type_name);
    }
    types.iter().any(|value| value.eq_ignore_ascii_case("user"))
}

pub fn prepare(bundle: &str, mode: &str) -> Outcome {
    let mode = normalize_mode(mode);
    if mode == MODE_OFF {
        return Outcome {
            skipped: true,
            notes: vec!["能力位守卫已关闭（NEU_BOX_CAP_GUARD=off）".to_string()],
            ..Default::default()
        };
    }
    let config_path = std::path::Path::new(bundle).join(ocispec::CONFIG_FILE_NAME);
    let config_path = config_path.to_string_lossy().into_owned();
    let raw = match fs::read(&config_path) {
        Ok(raw) => raw,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                return Outcome {
                    skipped: true,
                    notes: vec![format!(
                        "读 {} 失败（{}），能力位没检查，原样转发",
                        config_path, error
                    )],
                    ..Default::default()
                };
            }
            return Outcome::skipped();
        }
    };
    let mut document = match ocispec::parse_document(&config_path, &raw) {
        Ok(document) => document,
        Err(error) => {
            return Outcome {
                skipped: true,
                notes: vec![format!(
                    "{} 不是合法 OCI spec（{}），能力位没检查，原样转发",
                    config_path, error
                )],
                ..Default::default()
            };
        }
    };

    if has_user_namespace(&document) {
        return Outcome {
            skipped: true,
            notes: vec!["容器带 user namespace：驱动不会把它判成 admin，无需剪位".to_string()],
            ..Default::default()
        };
    }

    let (mut process_fields, found) = match document.nested("process") {
        Ok((fields, found)) => (fields, found),
        Err(error) => {
            return Outcome {
                skipped: true,
                notes: vec![format!(
                    "{} 的 process 看不明白（{}），能力位没检查，原样转发",
                    config_path, error
                )],
                ..Default::default()
            };
        }
    };
    if !found {
        return Outcome::skipped();
    }

    let outcome = guard_process_fields(&mut process_fields, &mode);
    if outcome.denied || outcome.skipped {
        return outcome;
    }
    if let Err(error) = document.set_nested("process", process_fields) {
        return Outcome::denied(error);
    }
    if let Err(error) = document.save() {
        return Outcome::denied(error);
    }
    Outcome {
        changed: true,
        notes: vec![format!("已从四个能力集合里剪掉 {}", DROP_CAPABILITY)],
        ..Default::default()
    }
}

pub fn exec(process_path: &str, mode: &str) -> Outcome {
    let mode = normalize_mode(mode);
    if mode == MODE_OFF {
        return Outcome {
            skipped: true,
            notes: vec!["能力位守卫已关闭（NEU_BOX_CAP_GUARD=off）".to_string()],
            ..Default::default()
        };
    }
    if process_path.is_empty() {
        return Outcome {
            skipped: true,
            notes: vec!["没有 --process 文件，能力位没检查".to_string()],
            ..Default::default()
        };
    }
    let raw = match fs::read(process_path) {
        Ok(raw) => raw,
        Err(error) => {
            return Outcome {
                skipped: true,
                notes: vec![format!(
                    "读 {} 失败（{}），能力位没检查",
                    process_path, error
                )],
                ..Default::default()
            };
        }
    };
    let mut document = match ocispec::parse_document(process_path, &raw) {
        Ok(document) => document,
        Err(error) => {
            return Outcome {
                skipped: true,
                notes: vec![format!(
                    "{} 看不明白（{}），能力位没检查",
                    process_path, error
                )],
                ..Default::default()
            };
        }
    };
    let outcome = guard_process_fields(&mut document.fields, &mode);
    if outcome.denied || outcome.skipped {
        return outcome;
    }
    if let Err(error) = document.save() {
        return Outcome::denied(error);
    }
    Outcome {
        changed: true,
        notes: vec![format!("已限制 exec 进程的 {}", DROP_CAPABILITY)],
        ..Default::default()
    }
}

fn guard_process_fields(process_fields: &mut Map<String, Value>, mode: &str) -> Outcome {
    let Some(raw_capabilities) = process_fields.get("capabilities") else {
        return Outcome::skipped();
    };
    let mut capabilities = match parse_capabilities(raw_capabilities) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            return Outcome {
                skipped: true,
                notes: vec![format!(
                    "process.capabilities 解析失败（{}），能力位没检查",
                    error
                )],
                ..Default::default()
            };
        }
    };

    let reachable = capabilities_from_names(&capabilities.permitted)
        & capabilities_from_names(&capabilities.bounding);
    if !covers_privileged_mask(reachable) {
        return Outcome::skipped();
    }

    if mode == MODE_DENY {
        return Outcome::denied(format!(
            "容器请求了全部能力位（等价 --privileged / --cap-add=ALL）：Ascend 驱动会把这类容器判成 admin，给它的 mount namespace 建出全量 UDA 设备表，NPU 沙盒隔离会失效。请去掉 --privileged/--cap-add=ALL，只加真正需要的能力位；需要保留全量时把 NEU_BOX_CAP_GUARD 设成 {}（我们会移除 {}）",
            MODE_DROP, DROP_CAPABILITY
        ));
    }

    if !drop_from_capabilities(&mut capabilities, DROP_CAPABILITY) {
        return Outcome::denied(format!(
            "容器能力集覆盖了驱动 admin 掩码，但 {} 不在 spec 里，拒绝创建以免隔离失效",
            DROP_CAPABILITY
        ));
    }
    process_fields.insert(
        "capabilities".to_string(),
        encode_capabilities(&capabilities),
    );
    Outcome::default()
}

pub struct Settings {
    pub mode: String,
    pub warnings: Vec<String>,
}

pub fn normalize(raw: &str) -> String {
    raw.trim().to_lowercase()
}

pub fn parse_mode(raw: &str) -> (String, bool) {
    match normalize(raw).as_str() {
        "" => (DEFAULT_MODE.to_string(), raw.is_empty()),
        MODE_DROP => (MODE_DROP.to_string(), true),
        MODE_DENY => (MODE_DENY.to_string(), true),
        MODE_OFF => (MODE_OFF.to_string(), true),
        _ => (DEFAULT_MODE.to_string(), false),
    }
}

pub fn valid_mode(mode: &str) -> bool {
    parse_mode(mode).1
}

pub fn load_settings(path: &str) -> Settings {
    load_settings_with_env(path, &SystemEnv)
}

pub fn load_settings_with_env(path: &str, env: &dyn EnvProvider) -> Settings {
    let mut settings = Settings {
        mode: DEFAULT_MODE.to_string(),
        warnings: Vec::new(),
    };
    let (file_values, warning) = config::file_values_with_env(path, env);
    if let Some(warning) = warning {
        settings.warnings.push(warning);
    }
    let mut raw = file_values.get(ENV_CAP_GUARD).cloned().unwrap_or_default();
    if let Some(value) = env.get(ENV_CAP_GUARD)
        && !value.is_empty()
    {
        raw = value;
    }
    let (mode, ok) = parse_mode(&raw);
    settings.mode = mode;
    if !ok {
        settings.warnings.push(format!(
            "{}={:?} 不是 {}/{}/{}，用默认值 {}",
            ENV_CAP_GUARD,
            normalize(&raw),
            MODE_DROP,
            MODE_DENY,
            MODE_OFF,
            DEFAULT_MODE
        ));
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EnvProvider;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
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

    fn full_caps() -> Vec<String> {
        let mut names: Vec<String> = cap_bits().keys().map(|name| name.to_string()).collect();
        names.sort();
        names
    }

    fn default_caps() -> Vec<String> {
        [
            "CAP_CHOWN",
            "CAP_DAC_OVERRIDE",
            "CAP_FOWNER",
            "CAP_FSETID",
            "CAP_KILL",
            "CAP_SETGID",
            "CAP_SETUID",
            "CAP_SETPCAP",
            "CAP_NET_BIND_SERVICE",
            "CAP_NET_RAW",
            "CAP_SYS_CHROOT",
            "CAP_MKNOD",
            "CAP_AUDIT_WRITE",
            "CAP_SETFCAP",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect()
    }

    fn write_bundle(body: &Value) -> (TempDir, String) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, serde_json::to_vec(body).unwrap()).unwrap();
        let bundle = dir.path().to_string_lossy().into_owned();
        (dir, bundle)
    }

    fn bundle_with_caps(caps: Vec<String>, extra: Value) -> (TempDir, String) {
        let mut body = json!({
            "process": {
                "cwd": "/root/repos",
                "args": ["sh", "-c", "sleep 3600"],
                "env": ["PATH=/usr/bin", "HOME=/root"],
                "terminal": true,
                "user": {"uid": 0, "gid": 0},
                "capabilities": {
                    "bounding": caps,
                    "effective": caps,
                    "permitted": caps,
                    "ambient": []
                }
            }
        });
        if let Value::Object(extra_fields) = extra {
            for (key, value) in extra_fields {
                body.as_object_mut().unwrap().insert(key, value);
            }
        }
        write_bundle(&body)
    }

    fn read_json(dir: &TempDir) -> Value {
        serde_json::from_slice(&fs::read(dir.path().join("config.json")).unwrap()).unwrap()
    }

    #[test]
    fn mask_matches_driver_and_drop_removes_from_all_sets() {
        assert_eq!(PRIVILEGED_MASK, 0x3FFFFFFFFF);
        assert!(covers_privileged_mask(
            capabilities_from_names(&full_caps())
        ));
        assert!(!covers_privileged_mask(capabilities_from_names(
            &default_caps()
        )));
        let without = capabilities_from_names(&full_caps()) & !(1u64 << CAP_AUDIT_READ_BIT);
        assert!(!covers_privileged_mask(without));

        let (dir, bundle) = bundle_with_caps(
            full_caps(),
            json!({"annotations": {"sandbox_cgroup": "sbx_root_1.slice"}}),
        );
        let outcome = prepare(&bundle, MODE_DROP);
        assert!(!outcome.denied && outcome.changed, "{outcome:?}");
        let parsed = read_json(&dir);
        let caps = &parsed["process"]["capabilities"];
        for field in ["bounding", "effective", "permitted", "ambient"] {
            if let Some(items) = caps.get(field).and_then(|value| value.as_array()) {
                assert!(
                    !items.iter().any(|item| {
                        item.as_str()
                            .map(|text| text.eq_ignore_ascii_case(DROP_CAPABILITY))
                            .unwrap_or(false)
                    }),
                    "{field} still has drop cap"
                );
            }
        }
        assert_eq!(parsed["process"]["cwd"], "/root/repos");
        assert_eq!(parsed["process"]["args"][0], "sh");
        assert_eq!(parsed["process"]["env"][0], "PATH=/usr/bin");
        assert_eq!(parsed["process"]["user"]["uid"], 0);
    }

    #[test]
    fn default_caps_and_plain_files_are_untouched() {
        let (dir, bundle) = bundle_with_caps(default_caps(), json!({}));
        let before = fs::read(dir.path().join("config.json")).unwrap();
        let outcome = prepare(&bundle, MODE_DROP);
        assert!(outcome.skipped && !outcome.changed && !outcome.denied);
        assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), before);

        let (dir, bundle) = bundle_with_caps(full_caps(), json!({}));
        let outcome = prepare(&bundle, MODE_DROP);
        assert!(outcome.changed && !outcome.denied);
        let parsed = read_json(&dir);
        assert_eq!(parsed["process"]["cwd"], "/root/repos");
    }

    #[test]
    fn userns_null_process_and_off_skip_safely() {
        let (_, bundle) = bundle_with_caps(
            full_caps(),
            json!({"linux": {"namespaces": [{"type": "user"}, {"type": "mount"}]}}),
        );
        let outcome = prepare(&bundle, MODE_DROP);
        assert!(outcome.skipped && !outcome.changed && !outcome.denied);

        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"process":null}"#).unwrap();
        let outcome = prepare(&dir.path().to_string_lossy(), MODE_DROP);
        assert!(outcome.skipped && !outcome.denied);
        let outcome = prepare(&dir.path().to_string_lossy(), MODE_OFF);
        assert!(outcome.skipped && !outcome.denied);
    }

    #[test]
    fn deny_mode_refuses_without_modifying_file() {
        let (dir, bundle) = bundle_with_caps(full_caps(), json!({}));
        let before = fs::read(dir.path().join("config.json")).unwrap();
        let outcome = prepare(&bundle, MODE_DENY);
        assert!(outcome.denied && !outcome.changed, "{outcome:?}");
        assert!(outcome.reason.contains(DROP_CAPABILITY));
        assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), before);
    }

    #[test]
    fn exec_strips_process_and_preserves_fields() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("process.json");
        let process = json!({
            "cwd": "/root/repos",
            "args": ["python", "train.py"],
            "env": ["PATH=/usr/bin"],
            "terminal": false,
            "capabilities": {
                "bounding": full_caps(),
                "effective": full_caps(),
                "permitted": full_caps(),
                "ambient": []
            }
        });
        fs::write(&path, serde_json::to_vec(&process).unwrap()).unwrap();
        assert!(exec(&path.to_string_lossy(), MODE_DENY).denied);
        let outcome = exec(&path.to_string_lossy(), MODE_DROP);
        assert!(outcome.changed && !outcome.denied, "{outcome:?}");
        let parsed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["cwd"], "/root/repos");
        assert_eq!(parsed["args"][0], "python");
        assert!(
            !serde_json::to_string(&parsed["capabilities"])
                .unwrap()
                .contains(DROP_CAPABILITY)
        );
        assert!(exec("", MODE_DROP).skipped);
    }

    #[test]
    fn permission_bits_are_preserved_and_bad_bundles_skip() {
        let (dir, bundle) = bundle_with_caps(full_caps(), json!({}));
        let path = dir.path().join("config.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!prepare(&bundle, MODE_DROP).denied);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let missing = TempDir::new().unwrap();
        assert!(prepare(&missing.path().to_string_lossy(), MODE_DROP).skipped);
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"process": {"#).unwrap();
        let outcome = prepare(&dir.path().to_string_lossy(), MODE_DROP);
        assert!(outcome.skipped && !outcome.notes.is_empty());
    }

    #[test]
    fn settings_modes_precedence_and_warnings() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("runtime.env");
        fs::write(&file, "NEU_BOX_CAP_GUARD=deny\n").unwrap();
        let file = file.to_string_lossy().into_owned();
        let settings = load_settings_with_env(&file, &MapEnv::new(&[]));
        assert_eq!(settings.mode, MODE_DENY);
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);

        let env = MapEnv::new(&[(ENV_CAP_GUARD, "off")]);
        assert_eq!(load_settings_with_env(&file, &env).mode, MODE_OFF);

        let env_empty = MapEnv::new(&[(ENV_CAP_GUARD, "")]);
        assert_eq!(load_settings_with_env(&file, &env_empty).mode, MODE_DENY);

        let env_spaces = MapEnv::new(&[(ENV_CAP_GUARD, "   ")]);
        let settings = load_settings_with_env(&file, &env_spaces);
        assert_eq!(settings.mode, MODE_DROP);
        assert!(settings.warnings.iter().any(|w| w.contains(ENV_CAP_GUARD)));

        let dir = TempDir::new().unwrap();
        let file = dir.path().join("runtime.env");
        fs::write(&file, "NEU_BOX_CAP_GUARD=paranoid\n").unwrap();
        let settings = load_settings_with_env(&file.to_string_lossy(), &MapEnv::new(&[]));
        assert_eq!(settings.mode, MODE_DROP);
        assert!(settings.warnings.iter().any(|w| w.contains("paranoid")));

        let dir = TempDir::new().unwrap();
        let file = dir.path().join("runtime.env");
        fs::write(&file, "NEU_BOX_CAP_GUARD=   \n").unwrap();
        let settings = load_settings_with_env(&file.to_string_lossy(), &MapEnv::new(&[]));
        assert_eq!(settings.mode, MODE_DROP);
        assert!(settings.warnings.is_empty());

        let dir = TempDir::new().unwrap();
        let file = dir.path().join("runtime.env");
        fs::write(&file, "NEU_BOX_CAP_GUARD=deny\n").unwrap();
        let env = MapEnv::new(&[(ENV_CAP_GUARD, "  DENY  ")]);
        let settings = load_settings_with_env(&file.to_string_lossy(), &env);
        assert_eq!(settings.mode, MODE_DENY);
        assert!(settings.warnings.is_empty());

        let env = MapEnv::new(&[(ENV_CAP_GUARD, "paranoid")]);
        let settings = load_settings_with_env(&file.to_string_lossy(), &env);
        assert_eq!(settings.mode, MODE_DROP);
        assert!(settings.warnings.iter().any(|w| w.contains("paranoid")));
    }

    #[test]
    fn settings_missing_file_still_drops_and_valid_mode() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("absent.env");
        let settings = load_settings_with_env(&missing.to_string_lossy(), &MapEnv::new(&[]));
        assert_eq!(settings.mode, MODE_DROP);
        assert!(!settings.warnings.is_empty());
        for mode in ["drop", "deny", "off", "OFF"] {
            assert!(valid_mode(mode));
        }
        for mode in ["paranoid", "drops", "0"] {
            assert!(!valid_mode(mode));
        }
    }
}

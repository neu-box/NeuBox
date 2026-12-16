use std::collections::HashMap;
use std::fs;
use std::io;
use std::time::Duration;

pub const ENV_WORKER_URL: &str = "NEU_BOX_WORKER_URL";
pub const ENV_HOOK_PATH: &str = "NEU_BOX_HOOK";
pub const ENV_HOOK_PHASE: &str = "NEU_BOX_HOOK_PHASE";
pub const ENV_REAL_RUNC: &str = "NEU_BOX_REAL_RUNC";
pub const ENV_CONFIG_PATH: &str = "NEU_BOX_CONFIG";
pub const ENV_DRIVER_HANDLER: &str = "NEU_BOX_DRIVER_HANDLER";
pub const ENV_DRIVER_TIMEOUT: &str = "NEU_BOX_DRIVER_TIMEOUT";

pub const DEFAULT_PATH: &str = "/etc/neu-box/runtime.env";
pub const PACKAGED_DEFAULTS_PATH: &str = "/usr/share/neu-box/runtime.env.example";

pub const DEFAULT_WORKER_URL: &str = "http://127.0.0.1:59075";
pub const DEFAULT_HOOK_PATH: &str = "/usr/libexec/neu-box/neu-box-hook";
pub const DEFAULT_HOOK_PHASE: &str = "createRuntime";
pub const DEFAULT_REAL_RUNC: &str = "/usr/local/bin/runc";
pub const DEFAULT_DRIVER_HANDLER: &str = "/usr/libexec/neu-box/neu-box-nvidia-guard";
pub const DEFAULT_DRIVER_TIMEOUT: &str = "10";

const DRIVER_DISABLED: &str = "none";

pub trait EnvProvider: Send + Sync {
    fn get(&self, key: &str) -> Option<String>;
    fn all(&self) -> Vec<(String, String)>;
}

pub struct SystemEnv;

impl EnvProvider for SystemEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
    fn all(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub worker_url: String,
    pub hook_path: String,
    pub hook_phase: String,
    pub real_runc: String,
    pub driver_handler: String,
    pub driver_timeout: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            worker_url: DEFAULT_WORKER_URL.to_string(),
            hook_path: DEFAULT_HOOK_PATH.to_string(),
            hook_phase: DEFAULT_HOOK_PHASE.to_string(),
            real_runc: DEFAULT_REAL_RUNC.to_string(),
            driver_handler: DEFAULT_DRIVER_HANDLER.to_string(),
            driver_timeout: DEFAULT_DRIVER_TIMEOUT.to_string(),
        }
    }
}

pub fn load(path: &str) -> (Config, Option<String>) {
    load_with_env(path, PACKAGED_DEFAULTS_PATH, &SystemEnv)
}

pub fn load_with_env(
    path: &str,
    packaged_path: &str,
    env: &dyn EnvProvider,
) -> (Config, Option<String>) {
    let mut cfg = Config::default();
    let mut warnings: Vec<String> = Vec::new();

    let packaged = read_env_file(packaged_path);
    match packaged.error {
        None => apply(&mut cfg, &packaged.values),
        Some(error) => {
            if !packaged.not_found {
                warnings.push(format!(
                    "读取包内默认配置 {} 失败（{}），用内置默认值",
                    packaged_path, error
                ));
            }
        }
    }

    match resolve_path(path, env) {
        Err(error) => warnings.push(error),
        Ok(resolved) => {
            let file = read_env_file(&resolved);
            if let Some(error) = &file.error {
                if file.not_found {
                    warnings.push(format!("配置文件 {} 不存在，使用默认值", resolved));
                } else {
                    warnings.push(format!("读取 {} 失败（{}），能认的键照用", resolved, error));
                }
            }
            apply(&mut cfg, &file.values);
        }
    }

    let mut env_values = HashMap::new();
    for key in [
        ENV_WORKER_URL,
        ENV_HOOK_PATH,
        ENV_HOOK_PHASE,
        ENV_REAL_RUNC,
        ENV_DRIVER_HANDLER,
        ENV_DRIVER_TIMEOUT,
    ] {
        env_values.insert(key.to_string(), env.get(key).unwrap_or_default());
    }
    apply(&mut cfg, &env_values);

    if !valid_driver_handler(&cfg.driver_handler) {
        let mut fallback = Config::default();
        let packaged = read_env_file(packaged_path);
        if packaged.error.is_none() {
            apply(&mut fallback, &packaged.values);
        }
        warnings.push(format!(
            "{}={:?} 既不是绝对路径也不是 {:?}，用默认值 {}",
            ENV_DRIVER_HANDLER, cfg.driver_handler, DRIVER_DISABLED, fallback.driver_handler
        ));
        cfg.driver_handler = fallback.driver_handler;
    }
    if let Err(error) = cfg.driver_timeout_duration() {
        warnings.push(error);
        cfg.driver_timeout = DEFAULT_DRIVER_TIMEOUT.to_string();
    }

    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("\n"))
    };
    (cfg, warning)
}

impl Config {
    pub fn driver_timeout_duration(&self) -> Result<Duration, String> {
        let mut raw = self.driver_timeout.trim().to_string();
        if raw.is_empty() {
            raw = DEFAULT_DRIVER_TIMEOUT.to_string();
        }
        match raw.parse::<i64>() {
            Ok(seconds) if seconds > 0 && seconds <= 300 => Ok(Duration::from_secs(seconds as u64)),
            _ => Err(format!(
                "{}={:?} 必须是 1..300 之间的整数秒，用默认值 {}",
                ENV_DRIVER_TIMEOUT, self.driver_timeout, DEFAULT_DRIVER_TIMEOUT
            )),
        }
    }
}

pub fn valid_driver_handler(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value == DRIVER_DISABLED || value.starts_with('/')
}

pub fn file_values(path: &str) -> (HashMap<String, String>, Option<String>) {
    file_values_with_env(path, &SystemEnv)
}

pub fn file_values_with_env(
    path: &str,
    env: &dyn EnvProvider,
) -> (HashMap<String, String>, Option<String>) {
    let mut values = HashMap::new();
    let mut warnings = Vec::new();
    let resolved = match resolve_path(path, env) {
        Err(error) => {
            warnings.push(error);
            return join_warning(values, warnings);
        }
        Ok(resolved) => resolved,
    };
    let file = read_env_file(&resolved);
    if let Some(error) = &file.error {
        if file.not_found {
            warnings.push(format!("配置文件 {} 不存在，使用默认值", resolved));
        } else {
            warnings.push(format!("读取 {} 失败（{}），能认的键照用", resolved, error));
        }
    }
    for (key, value) in file.values {
        values.insert(key, value);
    }
    join_warning(values, warnings)
}

fn join_warning(
    values: HashMap<String, String>,
    warnings: Vec<String>,
) -> (HashMap<String, String>, Option<String>) {
    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("\n"))
    };
    (values, warning)
}

pub fn values(path: &str) -> (HashMap<String, String>, Option<String>) {
    values_with_env(path, &SystemEnv)
}

pub fn values_with_env(
    path: &str,
    env: &dyn EnvProvider,
) -> (HashMap<String, String>, Option<String>) {
    let (mut values, warning) = file_values_with_env(path, env);
    for (key, value) in env.all() {
        if key.starts_with("NEU_BOX_") {
            values.insert(key, value);
        }
    }
    (values, warning)
}

fn resolve_path(explicit: &str, env: &dyn EnvProvider) -> Result<String, String> {
    let mut explicit = explicit.to_string();
    if explicit.is_empty() {
        explicit = env
            .get(ENV_CONFIG_PATH)
            .unwrap_or_default()
            .trim()
            .to_string();
    }
    if explicit.is_empty() {
        return Ok(DEFAULT_PATH.to_string());
    }
    if let Err(error) = fs::metadata(&explicit) {
        return Err(format!(
            "{} 指向的配置文件 {} 读不到：{}",
            ENV_CONFIG_PATH, explicit, error
        ));
    }
    Ok(explicit)
}

fn apply(cfg: &mut Config, values: &HashMap<String, String>) {
    if let Some(value) = values.get(ENV_WORKER_URL)
        && !value.is_empty()
    {
        cfg.worker_url = value.clone();
    }
    if let Some(value) = values.get(ENV_HOOK_PATH)
        && !value.is_empty()
    {
        cfg.hook_path = value.clone();
    }
    if let Some(value) = values.get(ENV_HOOK_PHASE)
        && !value.is_empty()
    {
        cfg.hook_phase = value.clone();
    }
    if let Some(value) = values.get(ENV_REAL_RUNC)
        && !value.is_empty()
    {
        cfg.real_runc = value.clone();
    }
    if let Some(value) = values.get(ENV_DRIVER_HANDLER) {
        let value = value.trim();
        if !value.is_empty() {
            cfg.driver_handler = value.to_string();
        }
    }
    if let Some(value) = values.get(ENV_DRIVER_TIMEOUT)
        && !value.is_empty()
    {
        cfg.driver_timeout = value.trim().to_string();
    }
}

struct EnvFileRead {
    values: HashMap<String, String>,
    error: Option<String>,
    not_found: bool,
}

fn read_env_file(path: &str) -> EnvFileRead {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) => {
            return EnvFileRead {
                values: HashMap::new(),
                error: Some(error.to_string()),
                not_found: error.kind() == io::ErrorKind::NotFound,
            };
        }
    };
    let text = String::from_utf8_lossy(&raw);
    let mut values = HashMap::new();
    let mut bad: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            bad.push(line.to_string());
            continue;
        };
        let key = key.strip_prefix("export ").unwrap_or(key).trim();
        if key.is_empty() {
            bad.push(line.to_string());
            continue;
        }
        values.insert(key.to_string(), parse_value(value));
    }
    if bad.is_empty() {
        EnvFileRead {
            values,
            error: None,
            not_found: false,
        }
    } else {
        EnvFileRead {
            values,
            error: Some(format!("不认识的行：{}", bad.join(" / "))),
            not_found: false,
        }
    }
}

fn parse_value(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let bytes = value.as_bytes();
    if bytes[0] == b'"' || bytes[0] == b'\'' {
        let quote = bytes[0];
        if let Some(offset) = value[1..].find(quote as char) {
            return value[1..1 + offset].to_string();
        }
        return value[1..].to_string();
    }
    for index in 1..bytes.len() {
        if bytes[index] == b'#' && (bytes[index - 1] == b' ' || bytes[index - 1] == b'\t') {
            return value[..index].trim().to_string();
        }
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    fn write_env(dir: &TempDir, content: &str) -> String {
        let path = dir.path().join("runtime.env");
        fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn defaults_match_contract() {
        let cfg = Config::default();
        assert_eq!(cfg.worker_url, "http://127.0.0.1:59075");
        assert_eq!(cfg.hook_path, "/usr/libexec/neu-box/neu-box-hook");
        assert_eq!(cfg.hook_phase, "createRuntime");
        assert_eq!(cfg.real_runc, "/usr/local/bin/runc");
        assert_eq!(cfg.driver_handler, DEFAULT_DRIVER_HANDLER);
        assert_eq!(cfg.driver_timeout, "10");
        assert_eq!(DEFAULT_HOOK_PHASE, "createRuntime");
        assert_eq!(
            DEFAULT_DRIVER_HANDLER,
            "/usr/libexec/neu-box/neu-box-nvidia-guard"
        );
        assert_eq!(
            PACKAGED_DEFAULTS_PATH,
            "/usr/share/neu-box/runtime.env.example"
        );
    }

    #[test]
    fn load_reads_file_and_environment_wins() {
        let dir = TempDir::new().unwrap();
        let path = write_env(
            &dir,
            "NEU_BOX_WORKER_URL=http://from-file:1\nNEU_BOX_HOOK_PHASE=prestart\n",
        );
        let missing = dir.path().join("absent.example");
        let env = MapEnv::new(&[(ENV_WORKER_URL, "http://from-env:2")]);
        let (cfg, warn) = load_with_env(&path, &missing.to_string_lossy(), &env);
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(cfg.worker_url, "http://from-env:2");
        assert_eq!(cfg.hook_phase, "prestart");
    }

    #[test]
    fn load_missing_file_warns_and_uses_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nope.env");
        let missing = dir.path().join("absent.example");
        let (cfg, warn) = load_with_env(
            &path.to_string_lossy(),
            &missing.to_string_lossy(),
            &MapEnv::new(&[]),
        );
        let warn = warn.expect("warning");
        assert!(warn.contains(&path.to_string_lossy().to_string()), "{warn}");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_empty_file_is_fine() {
        let dir = TempDir::new().unwrap();
        let path = write_env(&dir, "");
        let missing = dir.path().join("absent.example");
        let (cfg, warn) = load_with_env(&path, &missing.to_string_lossy(), &MapEnv::new(&[]));
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_syntax_export_quotes_comments_and_bad_lines() {
        let dir = TempDir::new().unwrap();
        let path = write_env(
            &dir,
            "# comment\n  # indented\nexport NEU_BOX_WORKER_URL=http://exported:1\nNEU_BOX_HOOK=\" /usr/local/bin/hook \"   # tail\nNEU_BOX_REAL_RUNC='/opt/runc'\nbad line without equals\n",
        );
        let missing = dir.path().join("absent.example");
        let (cfg, warn) = load_with_env(&path, &missing.to_string_lossy(), &MapEnv::new(&[]));
        let warn = warn.expect("syntax warning");
        assert!(warn.contains("bad line without equals"), "{warn}");
        assert_eq!(cfg.worker_url, "http://exported:1");
        assert_eq!(cfg.hook_path, " /usr/local/bin/hook ");
        assert_eq!(cfg.real_runc, "/opt/runc");
    }

    #[test]
    fn empty_value_does_not_override_and_env_config_works() {
        let dir = TempDir::new().unwrap();
        let path = write_env(&dir, "NEU_BOX_HOOK_PHASE=\nNEU_BOX_REAL_RUNC=/opt/runc\n");
        let missing = dir.path().join("absent.example");
        let env = MapEnv::new(&[(ENV_CONFIG_PATH, &path)]);
        let (cfg, warn) = load_with_env("", &missing.to_string_lossy(), &env);
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(cfg.hook_phase, DEFAULT_HOOK_PHASE);
        assert_eq!(cfg.real_runc, "/opt/runc");

        let explicit_dir = TempDir::new().unwrap();
        let explicit = write_env(&explicit_dir, "NEU_BOX_WORKER_URL=http://explicit:1\n");
        let (cfg, warn) = load_with_env(&explicit, &missing.to_string_lossy(), &env);
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(cfg.worker_url, "http://explicit:1");
    }

    #[test]
    fn broken_env_config_warns_without_fallback() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("absent.env");
        let missing_pkg = dir.path().join("absent.example");
        let env = MapEnv::new(&[(ENV_CONFIG_PATH, &missing.to_string_lossy())]);
        let (cfg, warn) = load_with_env("", &missing_pkg.to_string_lossy(), &env);
        let warn = warn.expect("warning");
        assert!(warn.contains(ENV_CONFIG_PATH), "{warn}");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn packaged_template_precedence_and_invalid_handler_fallback() {
        let dir = TempDir::new().unwrap();
        let packaged = write_env(
            &dir,
            "NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard\n",
        );
        let user_dir = TempDir::new().unwrap();
        let user = write_env(&user_dir, "NEU_BOX_CONFIG_VERSION=1\n");
        let (cfg, warn) = load_with_env(&user, &packaged, &MapEnv::new(&[]));
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(
            cfg.driver_handler,
            "/usr/libexec/neu-box/neu-box-ascend-guard"
        );

        let user_none = write_env(&user_dir, "NEU_BOX_DRIVER_HANDLER=none\n");
        let (cfg, _) = load_with_env(&user_none, &packaged, &MapEnv::new(&[]));
        assert_eq!(cfg.driver_handler, "none");

        let env = MapEnv::new(&[(ENV_DRIVER_HANDLER, "/opt/site/custom-guard")]);
        let (cfg, _) = load_with_env(&user, &packaged, &env);
        assert_eq!(cfg.driver_handler, "/opt/site/custom-guard");

        let user_bad = write_env(&user_dir, "NEU_BOX_DRIVER_HANDLER=relative/guard\n");
        let (cfg, warn) = load_with_env(&user_bad, &packaged, &MapEnv::new(&[]));
        assert!(warn.is_some());
        assert_eq!(
            cfg.driver_handler,
            "/usr/libexec/neu-box/neu-box-ascend-guard"
        );
    }

    #[test]
    fn driver_timeout_validation() {
        for (value, want, want_err) in [
            ("", 10, false),
            ("5", 5, false),
            ("300", 300, false),
            ("0", 10, true),
            ("-1", 10, true),
            ("301", 10, true),
            ("10s", 10, true),
        ] {
            let cfg = Config {
                driver_timeout: value.to_string(),
                ..Config::default()
            };
            let got = cfg.driver_timeout_duration();
            assert_eq!(got.is_err(), want_err, "{value:?}: {got:?}");
            if let Ok(duration) = got {
                assert_eq!(duration.as_secs() as i32, want);
            }
        }
        let dir = TempDir::new().unwrap();
        let file = write_env(&dir, "NEU_BOX_DRIVER_TIMEOUT=later\n");
        let missing = dir.path().join("absent.example");
        let (cfg, warn) = load_with_env(&file, &missing.to_string_lossy(), &MapEnv::new(&[]));
        assert!(warn.is_some());
        assert_eq!(cfg.driver_timeout, DEFAULT_DRIVER_TIMEOUT);
    }

    #[test]
    fn values_and_file_values_semantics() {
        let dir = TempDir::new().unwrap();
        let file = write_env(
            &dir,
            "NEU_BOX_VENDOR_KEY=\"/opt/vendor/hook\"   # comment\nNEU_BOX_OTHER_KEY=from-file\n",
        );
        let env = MapEnv::new(&[
            ("NEU_BOX_OTHER_KEY", "from-env"),
            ("NEU_BOX_SOMETHING", "kept"),
            ("OTHER_PREFIX", "ignored"),
        ]);
        let (values, warn) = values_with_env(&file, &env);
        assert!(warn.is_none());
        assert_eq!(values["NEU_BOX_VENDOR_KEY"], "/opt/vendor/hook");
        assert_eq!(values["NEU_BOX_OTHER_KEY"], "from-env");
        assert_eq!(values["NEU_BOX_SOMETHING"], "kept");
        assert!(!values.contains_key("OTHER_PREFIX"));

        let (file_only, _) = file_values_with_env(&file, &env);
        assert_eq!(file_only["NEU_BOX_OTHER_KEY"], "from-file");
        assert!(!file_only.contains_key("NEU_BOX_SOMETHING"));

        let env_empty = MapEnv::new(&[("NEU_BOX_OTHER_KEY", "")]);
        let (merged, _) = values_with_env(&file, &env_empty);
        assert_eq!(merged["NEU_BOX_OTHER_KEY"], "");

        let missing = dir.path().join("absent.env");
        let (values, warn) = file_values_with_env(&missing.to_string_lossy(), &MapEnv::new(&[]));
        assert!(warn.is_some());
        assert!(values.is_empty());
    }

    #[test]
    fn valid_driver_handler_rules() {
        assert!(valid_driver_handler(""));
        assert!(valid_driver_handler("none"));
        assert!(valid_driver_handler("/abs/path"));
        assert!(valid_driver_handler("  /abs  "));
        assert!(!valid_driver_handler("relative/guard"));
    }
}

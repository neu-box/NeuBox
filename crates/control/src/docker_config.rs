use crate::commands::run_output_timeout;
use crate::config::py_repr;
use crate::paths::NEUBOX_BIN;
use crate::runtime_config::discover_binary;
use anyhow::{Result, bail};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const RUNTIME_NAME: &str = "neu-box-runtime";
const RUNTIME_PATH: &str = "/usr/libexec/neu-box/neu-box-runtime";
const DOCKER_PATHS: &[&str] = &["/usr/bin/docker", "/usr/local/bin/docker", "/bin/docker"];
const DOCKERD_PATHS: &[&str] = &[
    "/usr/bin/dockerd",
    "/usr/local/bin/dockerd",
    "/usr/sbin/dockerd",
];

#[derive(Debug, Clone)]
pub struct DockerConfig {
    pub path: PathBuf,
    pub dockerd: String,
    pub docker: String,
    pub content: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct JsonVisitor;
        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = JsonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(JsonValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(JsonValue::Number(serde_json::Number::from(value)))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(JsonValue::Number(serde_json::Number::from(value)))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(JsonValue::Number)
                    .ok_or_else(|| E::custom("无效的 JSON 数字"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(JsonValue::String(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(JsonValue::String(value))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(JsonValue::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JsonValue::Null)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<JsonValue>()? {
                    values.push(value);
                }
                Ok(JsonValue::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut entries: Vec<(String, JsonValue)> = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if entries.iter().any(|(existing, _)| existing == &key) {
                        return Err(de::Error::custom(format!("重复的 JSON 键: {key}")));
                    }
                    let value = map.next_value::<JsonValue>()?;
                    entries.push((key, value));
                }
                Ok(JsonValue::Object(entries))
            }
        }
        deserializer.deserialize_any(JsonVisitor)
    }
}

impl JsonValue {
    fn as_object(&self) -> Option<&Vec<(String, JsonValue)>> {
        match self {
            JsonValue::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn as_object_mut(&mut self) -> Option<&mut Vec<(String, JsonValue)>> {
        match self {
            JsonValue::Object(entries) => Some(entries),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, value)| value)
    }

    fn set(&mut self, key: &str, value: JsonValue) {
        if let Some(entries) = self.as_object_mut() {
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k == key) {
                *existing = value;
            } else {
                entries.push((key.to_string(), value));
            }
        }
    }
}

fn write_json_string(value: &str, out: &mut String) {
    out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()));
}

fn serialize_json(value: &JsonValue, indent: usize, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(number) => out.push_str(&number.to_string()),
        JsonValue::String(text) => write_json_string(text, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (index, item) in items.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                serialize_json(item, indent + 2, out);
                if index + 1 != items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (index, (key, value)) in entries.iter().enumerate() {
                out.push_str(&" ".repeat(indent + 2));
                write_json_string(key, out);
                out.push_str(": ");
                serialize_json(value, indent + 2, out);
                if index + 1 != entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
    }
}

fn json_dumps(value: &JsonValue) -> String {
    let mut out = String::new();
    serialize_json(value, 0, &mut out);
    out
}

fn read_config(path: &Path) -> Result<JsonValue> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!("Docker 配置是符号链接，请先检查: {}", path.display());
    }
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{}".to_string(),
        Err(err) => bail!("读取 Docker 配置失败: {}: {err}", path.display()),
    };
    let value: JsonValue = match serde_json::from_str(&source) {
        Ok(value) => value,
        Err(err) => bail!("Docker 配置不是有效 JSON: {}: {err}", path.display()),
    };
    if !matches!(value, JsonValue::Object(_)) {
        bail!("Docker 配置顶层必须是 JSON 对象: {}", path.display());
    }
    Ok(value)
}

fn json_repr(value: &JsonValue) -> String {
    match value {
        JsonValue::Null => "None".to_string(),
        JsonValue::Bool(true) => "True".to_string(),
        JsonValue::Bool(false) => "False".to_string(),
        JsonValue::String(text) => py_repr(text),
        other => json_dumps(other),
    }
}

pub fn prepare_docker_config(path: &Path) -> Result<Option<DockerConfig>> {
    let docker = discover_binary("docker", DOCKER_PATHS);
    let dockerd = discover_binary("dockerd", DOCKERD_PATHS);
    if docker.is_none() && dockerd.is_none() {
        return Ok(None);
    }
    let (Some(docker), Some(dockerd)) = (docker, dockerd) else {
        bail!("Docker 安装不完整：需要 docker 和 dockerd 才能配置容器运行时");
    };
    let current = read_config(path)?;
    let default = current.get("default-runtime");
    let default_is_none = default.is_none() || matches!(default, Some(JsonValue::Null));
    let default_allowed = default_is_none
        || matches!(default, Some(JsonValue::String(text)) if text == "runc" || text == RUNTIME_NAME);
    if !default_allowed {
        bail!(
            "Docker 当前配置了其他默认运行时 {}；请先确认它与 neu-box-runtime 的调用链，再手动调整配置",
            default.map(json_repr).unwrap_or_else(|| "None".to_string())
        );
    }
    let runtimes = match current.get("runtimes") {
        None => JsonValue::Object(Vec::new()),
        Some(value) if matches!(value, JsonValue::Object(_)) => value.clone(),
        Some(_) => bail!("Docker 配置 runtimes 必须是 JSON 对象"),
    };
    let existing = match runtimes.get(RUNTIME_NAME) {
        None => JsonValue::Object(Vec::new()),
        Some(JsonValue::Object(_)) => runtimes.get(RUNTIME_NAME).unwrap().clone(),
        Some(_) => bail!("Docker 配置 runtimes.{RUNTIME_NAME} 必须是 JSON 对象"),
    };
    if matches!(default, Some(JsonValue::String(text)) if text == RUNTIME_NAME)
        && matches!(existing.get("path"), Some(JsonValue::String(text)) if text == RUNTIME_PATH)
    {
        return Ok(Some(DockerConfig {
            path: path.to_path_buf(),
            dockerd: dockerd.to_string_lossy().to_string(),
            docker: docker.to_string_lossy().to_string(),
            content: None,
        }));
    }
    let mut desired = current.clone();
    let mut desired_runtimes = runtimes;
    let mut desired_existing = existing;
    desired_existing.set("path", JsonValue::String(RUNTIME_PATH.to_string()));
    if let Some(entries) = desired_runtimes.as_object_mut() {
        if let Some((_, existing_value)) = entries.iter_mut().find(|(key, _)| key == RUNTIME_NAME) {
            *existing_value = desired_existing;
        } else {
            entries.push((RUNTIME_NAME.to_string(), desired_existing));
        }
    }
    desired.set("runtimes", desired_runtimes);
    desired.set(
        "default-runtime",
        JsonValue::String(RUNTIME_NAME.to_string()),
    );
    let content = format!("{}\n", json_dumps(&desired));
    Ok(Some(DockerConfig {
        path: path.to_path_buf(),
        dockerd: dockerd.to_string_lossy().to_string(),
        docker: docker.to_string_lossy().to_string(),
        content: Some(content),
    }))
}

fn write_validated(plan: &DockerConfig) -> Result<()> {
    let Some(content) = plan.content.as_ref() else {
        return Ok(());
    };
    let path = &plan.path;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".{file_name}."))
        .tempfile_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    temporary.flush()?;
    let mode = if path.exists() {
        fs::metadata(path)?.permissions().mode() & 0o777
    } else {
        0o644
    };
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    let checked = run_output_timeout(
        &plan.dockerd,
        &[
            "--validate",
            "--config-file",
            &temporary.path().to_string_lossy(),
        ],
        Duration::from_secs(20),
    )?;
    if !checked.status.success() {
        let stderr = String::from_utf8_lossy(&checked.stderr);
        let stdout = String::from_utf8_lossy(&checked.stdout);
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("Docker 拒绝新配置: {}", detail.trim());
    }
    if path.exists() {
        let mut backup = tempfile::Builder::new()
            .prefix(&format!("{file_name}.neubox.bak."))
            .tempfile_in(parent)?;
        let mut source = fs::File::open(path)?;
        let mut buffer = Vec::new();
        source.read_to_end(&mut buffer)?;
        backup.write_all(&buffer)?;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        backup
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        backup.as_file().sync_all()?;
        let (_, backup_path) = backup.keep().map_err(|err| err.error)?;
        println!("Docker 配置备份: {}", backup_path.display());
    }
    let _ = temporary.persist(path).map_err(|err| err.error)?;
    println!("已更新 Docker 配置: {}", path.display());
    Ok(())
}

fn live_default(plan: &DockerConfig) -> Result<Option<String>> {
    let output = run_output_timeout(
        &plan.docker,
        &["info", "--format", "{{.DefaultRuntime}}"],
        Duration::from_secs(15),
    )?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
    ))
}

fn runtime_active(plan: &DockerConfig) -> Result<bool> {
    if live_default(plan)?.as_deref() != Some(RUNTIME_NAME) {
        return Ok(false);
    }
    let output = run_output_timeout(
        &plan.docker,
        &["info", "--format", "{{json .Runtimes}}"],
        Duration::from_secs(15),
    )?;
    if !output.status.success() {
        return Ok(false);
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return Ok(false);
    };
    let Some(path) = value
        .get(RUNTIME_NAME)
        .and_then(|entry| entry.get("path"))
        .and_then(|path| path.as_str())
    else {
        return Ok(false);
    };
    Ok(path == RUNTIME_PATH)
}

pub fn verify_docker_ready(path: &Path) -> Result<()> {
    let current = read_config(path)?;
    if !matches!(current.get("default-runtime"), Some(JsonValue::String(text)) if text == RUNTIME_NAME)
    {
        return Ok(());
    }
    let plan = prepare_docker_config(path)?;
    let ready = match &plan {
        Some(plan) if plan.content.is_none() => runtime_active(plan)?,
        _ => false,
    };
    if !ready {
        bail!(
            "Docker 尚未加载 neu-box-runtime；先执行 sudo systemctl restart docker，确认 docker info --format '{{{{.DefaultRuntime}}}}'，然后再执行 sudo {} node resume",
            NEUBOX_BIN
        );
    }
    Ok(())
}

pub fn activate_docker_config(plan: Option<&DockerConfig>, restart: Option<bool>) -> Result<bool> {
    let Some(plan) = plan else {
        return Ok(true);
    };
    write_validated(plan)?;
    if plan.content.is_none() && runtime_active(plan)? {
        println!("Docker 已使用 neu-box-runtime，无需重启。");
        return Ok(true);
    }
    let restart = match restart {
        Some(value) => value,
        None => {
            let stdin_tty = unsafe { libc::isatty(libc::STDIN_FILENO) != 0 };
            if stdin_tty {
                use std::io::BufRead;
                print!("现在重启 Docker？运行中的容器可能停止 [y/N]: ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                match std::io::stdin().lock().read_line(&mut line) {
                    Ok(_) => {
                        let answer = line.trim().to_lowercase();
                        answer == "y" || answer == "yes"
                    }
                    Err(_) => false,
                }
            } else {
                false
            }
        }
    };
    if !restart {
        println!(
            "Docker 尚未加载 neu-box-runtime；Worker 保持暂停。完成维护后执行：\n  sudo systemctl restart docker\n  docker info --format '{{{{.DefaultRuntime}}}}'\n  sudo {} node resume",
            NEUBOX_BIN
        );
        return Ok(false);
    }
    println!("正在重启 Docker，等待命令返回。");
    crate::commands::run_checked("systemctl", &["restart", "docker"])?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !runtime_active(plan)? {
        if Instant::now() >= deadline {
            bail!(
                "Docker 重启后仍未使用 neu-box-runtime；Worker 保持暂停，请检查 docker.service 日志"
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(true)
}

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::{Map, Value};

pub const ANNOTATION_KEY: &str = "sandbox_cgroup";
pub const CONFIG_FILE_NAME: &str = "config.json";

pub const PHASES: [&str; 6] = [
    "prestart",
    "createRuntime",
    "createContainer",
    "startContainer",
    "poststart",
    "poststop",
];

pub fn valid_phase(phase: &str) -> bool {
    PHASES.contains(&phase)
}

#[derive(Debug, Clone)]
pub struct Document {
    pub path: String,
    pub fields: Map<String, Value>,
}

pub fn read_document(path: &str) -> Result<Document, String> {
    let raw = fs::read(path).map_err(|error| format!("读 {}：{}", path, error))?;
    parse_document(path, &raw)
}

pub fn parse_document(path: &str, raw: &[u8]) -> Result<Document, String> {
    let value: Value =
        serde_json::from_slice(raw).map_err(|error| format!("解析 {}：{}", path, error))?;
    match value {
        Value::Null => Err(format!("{} 的顶层不是 JSON 对象（是 null 或空内容）", path)),
        Value::Object(fields) => Ok(Document {
            path: path.to_string(),
            fields,
        }),
        _ => Err(format!("解析 {}：顶层不是 JSON 对象", path)),
    }
}

impl Document {
    pub fn annotations(&self) -> Result<BTreeMap<String, String>, String> {
        let mut annotations = BTreeMap::new();
        let raw = match self.fields.get("annotations") {
            Some(value) if !matches!(value, Value::Null) => value,
            _ => return Ok(annotations),
        };
        let Value::Object(object) = raw else {
            return Err(format!("解析 {} 的 annotations：不是 JSON 对象", self.path));
        };
        for (key, value) in object {
            match value {
                Value::String(text) => {
                    annotations.insert(key.clone(), text.clone());
                }
                Value::Null => {
                    annotations.insert(key.clone(), String::new());
                }
                _ => {
                    return Err(format!("解析 {} 的 annotations：不是字符串映射", self.path));
                }
            }
        }
        Ok(annotations)
    }

    pub fn sandbox(&self) -> Result<String, String> {
        let annotations = self.annotations()?;
        Ok(annotations.get(ANNOTATION_KEY).cloned().unwrap_or_default())
    }

    pub fn nested(&self, key: &str) -> Result<(Map<String, Value>, bool), String> {
        let Some(raw) = self.fields.get(key) else {
            return Ok((Map::new(), false));
        };
        if matches!(raw, Value::Null) {
            return Err(format!(
                "{} 的 {} 是 null，期望一个 JSON 对象",
                self.path, key
            ));
        }
        let Value::Object(fields) = raw else {
            return Err(format!("解析 {} 的 {}：不是 JSON 对象", self.path, key));
        };
        Ok((fields.clone(), true))
    }

    pub fn set_nested(&mut self, key: &str, fields: Map<String, Value>) -> Result<(), String> {
        self.fields.insert(key.to_string(), Value::Object(fields));
        Ok(())
    }

    pub fn hooks(&self) -> Result<Map<String, Value>, String> {
        let Some(raw) = self.fields.get("hooks") else {
            return Ok(Map::new());
        };
        if matches!(raw, Value::Null) {
            return Err(format!(
                "{} 的 hooks 是 null，期望一个 JSON 对象",
                self.path
            ));
        }
        let Value::Object(hooks) = raw else {
            return Err(format!("解析 {} 的 hooks：不是 JSON 对象", self.path));
        };
        Ok(hooks.clone())
    }

    pub fn phase_hooks(
        &self,
        hooks: &Map<String, Value>,
        phase: &str,
    ) -> Result<Vec<Value>, String> {
        let Some(raw) = hooks.get(phase) else {
            return Ok(Vec::new());
        };
        if matches!(raw, Value::Null) {
            return Err(format!(
                "{} 的 hooks.{} 是 null，期望一个数组",
                self.path, phase
            ));
        }
        let Value::Array(entries) = raw else {
            return Err(format!("解析 {} 的 hooks.{}：不是数组", self.path, phase));
        };
        Ok(entries.clone())
    }

    pub fn set_hooks(&mut self, hooks: Map<String, Value>) -> Result<(), String> {
        self.fields
            .insert("hooks".to_string(), Value::Object(hooks));
        Ok(())
    }

    pub fn save(&self) -> Result<(), String> {
        let value = Value::Object(self.fields.clone());
        let mut out = serde_json::to_string_pretty(&value)
            .map_err(|error| format!("序列化 {}：{}", self.path, error))?;
        out.push('\n');
        write_atomic(&self.path, out.as_bytes())
    }
}

pub fn hook_path(record: &Value) -> String {
    let Value::Object(fields) = record else {
        return String::new();
    };
    match fields.get("path") {
        Some(Value::String(path)) => path.clone(),
        _ => String::new(),
    }
}

pub fn hook_record(path: &str, args: &[String], timeout: i64) -> Result<Value, String> {
    let mut record = Map::new();
    record.insert("path".to_string(), Value::String(path.to_string()));
    let effective_args = if args.is_empty() {
        vec![base_name(path)]
    } else {
        args.to_vec()
    };
    if !effective_args.is_empty() {
        record.insert(
            "args".to_string(),
            Value::Array(effective_args.into_iter().map(Value::String).collect()),
        );
    }
    if timeout != 0 {
        record.insert(
            "timeout".to_string(),
            Value::Number(serde_json::Number::from(timeout)),
        );
    }
    Ok(Value::Object(record))
}

pub fn remove_hook(entries: &[Value], path: &str) -> (Vec<Value>, bool) {
    let mut kept = Vec::with_capacity(entries.len());
    let mut removed = false;
    for entry in entries {
        if hook_path(entry) == path {
            removed = true;
            continue;
        }
        kept.push(entry.clone());
    }
    (kept, removed)
}

pub fn write_atomic(path: &str, data: &[u8]) -> Result<(), String> {
    let target = Path::new(path);
    let dir = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let base = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let perm = fs::metadata(target)
        .map(|meta| fs::Permissions::from_mode(meta.permissions().mode() & 0o777))
        .unwrap_or_else(|_| fs::Permissions::from_mode(0o644));
    let mut temp = tempfile::Builder::new()
        .prefix(&format!(".{}.neu-box-", base))
        .tempfile_in(dir)
        .map_err(|error| error.to_string())?;
    temp.write_all(data).map_err(|error| error.to_string())?;
    temp.as_file()
        .set_permissions(perm)
        .map_err(|error| error.to_string())?;
    temp.persist(target)
        .map_err(|error| error.error.to_string())?;
    Ok(())
}

pub fn string_array(raw: &Value) -> Result<Vec<String>, String> {
    if matches!(raw, Value::Null) {
        return Ok(Vec::new());
    }
    let Value::Array(entries) = raw else {
        return Err("不是字符串数组".to_string());
    };
    let mut values = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Value::String(value) => values.push(value.clone()),
            Value::Null => values.push(String::new()),
            _ => return Err("不是字符串数组".to_string()),
        }
    }
    Ok(values)
}

pub fn trim_entries(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .collect()
}

pub fn base_name(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return "/".to_string();
    }
    let trimmed = &path[..end];
    match trimmed.rfind('/') {
        Some(index) => trimmed[index + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn parse_document_rejects_null_array_and_invalid() {
        assert!(parse_document("/p", b"null").is_err());
        assert!(parse_document("/p", b"[]").is_err());
        assert!(parse_document("/p", b"{").is_err());
        let raw = br#"{"annotations":{"sandbox_cgroup":"sbx"},"process":{"cwd":"/"}}"#;
        let doc = parse_document("/p", raw).unwrap();
        assert_eq!(doc.sandbox().unwrap(), "sbx");
        let annotations = doc.annotations().unwrap();
        assert_eq!(annotations.get("sandbox_cgroup").unwrap(), "sbx");
    }

    #[test]
    fn null_annotations_and_nested_null() {
        let doc =
            parse_document("/p", br#"{"annotations":null,"process":null,"hooks":null}"#).unwrap();
        assert!(doc.annotations().unwrap().is_empty());
        assert!(doc.nested("process").is_err());
        assert!(doc.hooks().is_err());
    }

    #[test]
    fn nested_and_hooks_preserve_other_fields() {
        let raw = json!({
            "process": {"cwd": "/", "args": ["sh"], "custom": {"nested": 1}},
            "hooks": {"prestart": [{"path": "/a", "args": ["a"], "timeout": 3}], "poststop": []},
            "unknown": {"keep": true}
        });
        let mut doc = parse_document("/p", &serde_json::to_vec(&raw).unwrap()).unwrap();
        let (mut process, found) = doc.nested("process").unwrap();
        assert!(found);
        process.insert("cwd".to_string(), Value::String("/work".to_string()));
        doc.set_nested("process", process).unwrap();
        let value = Value::Object(doc.fields.clone());
        assert_eq!(value["process"]["args"][0], "sh");
        assert_eq!(value["process"]["custom"]["nested"], 1);
        assert_eq!(value["unknown"]["keep"], true);
        let mut hooks = doc.hooks().unwrap();
        let prestart = doc.phase_hooks(&hooks, "prestart").unwrap();
        assert_eq!(prestart.len(), 1);
        assert_eq!(hook_path(&prestart[0]), "/a");
        let (kept, removed) = remove_hook(&prestart, "/a");
        assert!(removed && kept.is_empty());
        hooks.insert("prestart".to_string(), Value::Array(vec![]));
        doc.set_hooks(hooks).unwrap();
        assert_eq!(doc.hooks().unwrap()["poststop"], json!([]));
    }

    #[test]
    fn hook_record_defaults_and_write_atomic_preserves_mode() {
        let record = hook_record("/x/neu-box-hook", &[], 10).unwrap();
        assert_eq!(record["path"], "/x/neu-box-hook");
        assert_eq!(record["args"], json!(["neu-box-hook"]));
        assert_eq!(record["timeout"], 10);
        let no_timeout = hook_record("/x/hook", &["a".to_string()], 0).unwrap();
        assert!(no_timeout.get("timeout").is_none());

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let path_text = path.to_string_lossy().into_owned();
        write_atomic(&path_text, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn base_name_and_string_array_edge_cases() {
        assert_eq!(base_name(""), ".");
        assert_eq!(base_name("/"), "/");
        assert_eq!(base_name("/a/b/"), "b");
        assert_eq!(base_name("foo"), "foo");
        assert!(string_array(&json!(null)).unwrap().is_empty());
        assert_eq!(string_array(&json!(["a", null])).unwrap(), vec!["a", ""]);
        assert!(string_array(&json!(1)).is_err());
        assert_eq!(
            trim_entries(&[" a ".to_string(), "  ".to_string(), "b".to_string()]),
            vec!["a", "b"]
        );
    }
}

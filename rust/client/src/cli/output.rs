use std::io::Write;

use serde_json::Value;
use time::{OffsetDateTime, UtcOffset};

use crate::api;

use super::App;

pub(crate) struct OutputField {
    pub key: String,
    pub value: String,
}

impl OutputField {
    pub(crate) fn new(key: &str, value: &str) -> Self {
        Self {
            key: key.to_string(),
            value: value.to_string(),
        }
    }
}

impl<'a> App<'a> {
    pub(crate) fn worker_failure(&mut self, status: i32, raw: &[u8]) -> i32 {
        let (message, code) = api::error_details(status, raw);
        if self.json_output {
            let mut output = serde_json::Map::new();
            output.insert("error".to_string(), Value::String(message));
            output.insert("http_status".to_string(), Value::from(status));
            if !code.is_empty() {
                output.insert("code".to_string(), Value::String(code));
            }
            let _ = self.print_json_value(&Value::Object(output));
            return 1;
        }
        print_fields_to(
            &mut self.err_out,
            &[
                OutputField::new("error", &message),
                OutputField::new("http_status", &status.to_string()),
            ],
        );
        1
    }

    pub(crate) fn print_fields(&mut self, fields: &[OutputField]) {
        print_fields_to(&mut self.out, fields);
    }

    pub(crate) fn print_json(&mut self, raw: &[u8]) -> Result<(), String> {
        if raw.iter().all(|byte| byte.is_ascii_whitespace()) {
            let _ = self.out.write_all(b"{}\n");
            return Ok(());
        }
        match serde_json::from_slice::<Value>(raw) {
            Ok(mut value) => {
                normalize_go_json_value(&mut value);
                self.print_json_value(&value)
            }
            Err(error) => {
                let _ = self.out.write_all(raw);
                if raw.is_empty() || raw[raw.len() - 1] != b'\n' {
                    let _ = self.out.write_all(b"\n");
                }
                Err(error.to_string())
            }
        }
    }

    pub(crate) fn print_json_value(&mut self, value: &Value) -> Result<(), String> {
        let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
        let text = escape_unicode_line_separators(&text);
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.write_all(b"\n");
        Ok(())
    }
}

pub(crate) fn print_fields_to(writer: &mut dyn Write, fields: &[OutputField]) {
    let width = fields
        .iter()
        .map(|field| field.key.len())
        .max()
        .unwrap_or(0);
    for field in fields {
        let key = format!("{}:", field.key);
        let _ = writeln!(writer, "{:<width$} {}", key, field.value, width = width + 1);
    }
}

pub(crate) fn format_devices(devices: &[String]) -> String {
    if devices.is_empty() {
        "none".to_string()
    } else {
        devices.join(", ")
    }
}

pub(crate) fn format_cpu(cpu: i64) -> String {
    if cpu == 0 {
        "unlimited".to_string()
    } else {
        cpu.to_string()
    }
}

pub(crate) fn format_memory(memory: &str) -> String {
    if memory.is_empty() || memory == "0" {
        "unlimited".to_string()
    } else {
        memory.to_string()
    }
}

pub(crate) fn trim_crlf(value: &str) -> &str {
    value.trim_end_matches(['\r', '\n'])
}

pub(crate) fn go_quote(value: &str) -> String {
    format!("{:?}", value)
}

pub(crate) fn go_sprint_value(value: &Value) -> String {
    match value {
        Value::Null => "<nil>".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                value.to_string()
            } else if let Some(value) = number.as_u64() {
                value.to_string()
            } else {
                let value = number.as_f64().unwrap_or(0.0);
                if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
                    format!("{}", value as i64)
                } else {
                    format!("{}", value)
                }
            }
        }
        Value::String(value) => value.clone(),
        Value::Array(items) => {
            let rendered: Vec<String> = items.iter().map(go_sprint_value).collect();
            format!("[{}]", rendered.join(" "))
        }
        Value::Object(map) => {
            let mut items = Vec::new();
            for (key, item) in map {
                items.push(format!("{}:{}", key, go_sprint_value(item)));
            }
            format!("map[{}]", items.join(" "))
        }
    }
}

pub(crate) fn normalize_go_json_value(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if let Some(float) = number.as_f64()
                && !number.is_i64()
                && !number.is_u64()
                && float.fract() == 0.0
                && float.abs() <= 9_007_199_254_740_991.0
            {
                if let Some(integer) = serde_json::Number::from_f64(float) {
                    let _ = integer;
                }
                *number = serde_json::Number::from(float as i64);
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_go_json_value(item);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                normalize_go_json_value(item);
            }
        }
        _ => {}
    }
}

pub(crate) fn escape_unicode_line_separators(text: &str) -> String {
    text.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(crate) fn go_json_marshal_compact<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    let text = text
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    Ok(escape_unicode_line_separators(&text))
}

fn local_date_time(seconds: f64) -> OffsetDateTime {
    let timestamp = seconds.trunc() as i64;
    let utc = OffsetDateTime::from_unix_timestamp(timestamp).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    utc.to_offset(offset)
}

pub(crate) fn format_timestamp(seconds: f64) -> String {
    let datetime = local_date_time(seconds);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        datetime.year(),
        datetime.month() as u8,
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second()
    )
}

pub(crate) fn format_result_time(seconds: f64) -> String {
    let datetime = local_date_time(seconds);
    format!(
        "{:02}-{:02} {:02}:{:02}",
        datetime.month() as u8,
        datetime.day(),
        datetime.hour(),
        datetime.minute()
    )
}

pub(crate) fn nullable_string(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

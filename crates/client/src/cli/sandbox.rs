use serde::Deserialize;
use serde_json::Value;

use crate::api;

use super::App;
use super::options::null_default;
use super::output::{OutputField, format_cpu, format_devices, format_memory};

#[derive(Clone, Default, Deserialize, serde::Serialize)]
pub(crate) struct SandboxRecord {
    #[serde(default, deserialize_with = "null_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub owner: String,
    #[serde(default, deserialize_with = "null_default")]
    pub cpu: i64,
    #[serde(default, deserialize_with = "null_default")]
    pub mem: String,
    #[serde(default)]
    pub devices: Option<Vec<String>>,
    #[serde(default, deserialize_with = "null_default")]
    pub state: String,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct SandboxListResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub sandboxes: Vec<SandboxRecord>,
    #[allow(dead_code)]
    #[serde(default)]
    pub current_sandbox: Option<String>,
}

impl<'a> App<'a> {
    pub(crate) fn run_sandbox_list(&mut self, args: &[String]) -> i32 {
        if !args.is_empty() {
            return self.usage_error("用法: neubox list --sandboxes");
        }
        let (status, raw) = match self.worker.request("GET", "/sandbox/list", None, None) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if api::response_error(status, &raw).is_some() {
            return self.worker_failure(status, &raw);
        }
        let response: SandboxListResponse = match api::decode_json(&raw) {
            Ok(response) => response,
            Err(error) => return self.internal_error("invalid_worker_response", &error),
        };
        if self.json_output {
            let _ = self.print_json(&raw);
            return 0;
        }
        self.print_fields(&[OutputField::new(
            "count",
            &response.sandboxes.len().to_string(),
        )]);
        if response.sandboxes.is_empty() {
            return 0;
        }
        for sandbox in &response.sandboxes {
            let _ = std::io::Write::write_all(&mut self.out, b"\n");
            self.print_fields(&[
                OutputField::new("sandbox", &sandbox.name),
                OutputField::new("state", &sandbox.state),
                OutputField::new("owner", &sandbox.owner),
                OutputField::new(
                    "devices",
                    &format_devices(sandbox.devices.as_deref().unwrap_or(&[])),
                ),
                OutputField::new("cpu", &format_cpu(sandbox.cpu)),
                OutputField::new("memory", &format_memory(&sandbox.mem)),
            ]);
        }
        0
    }

    #[allow(dead_code)]
    pub(crate) fn sandbox_devices_for_value(devices: &[String]) -> Value {
        Value::Array(
            devices
                .iter()
                .map(|device| Value::String(device.clone()))
                .collect(),
        )
    }
}

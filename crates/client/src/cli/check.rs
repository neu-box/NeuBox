use serde::Deserialize;
use serde_json::Value;

use crate::api;

use super::App;
use super::options::null_default;
use super::output::{OutputField, go_sprint_value};

pub(crate) const REQUIRED_API_VERSION: i64 = 2;
pub(crate) const CLIENT_CAPABILITIES: [&str; 3] =
    ["tasks-v2", "sandbox-v2", "node-local-maintenance"];

#[derive(Default, Deserialize)]
struct HealthResponse {
    #[allow(dead_code)]
    #[serde(default, deserialize_with = "null_default")]
    status: String,
    #[serde(default, deserialize_with = "null_default")]
    role: String,
    #[serde(default)]
    api_version: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    version: String,
    #[serde(default, rename = "schema_version")]
    schema_version: Value,
}

impl<'a> App<'a> {
    pub(crate) fn run_check(&mut self, args: &[String]) -> i32 {
        if !args.is_empty() {
            return self.usage_error("用法: neubox check");
        }
        let (status, raw) = match self.worker.request("GET", "/healthz", None, None) {
            Ok(result) => result,
            Err(error) => return self.request_error(&error),
        };
        if status != 200 {
            return self.print_failure(&format!("Worker 健康检查失败（HTTP {}）", status));
        }
        let health: HealthResponse = match api::decode_json(&raw) {
            Ok(health) => health,
            Err(error) => {
                return self.internal_error(
                    "worker_health_invalid",
                    &format!("无法解析 Worker 健康检查结果：{}", error),
                );
            }
        };
        let api_version = match health.api_version {
            Some(version) => version.to_string(),
            None => "unknown".to_string(),
        };
        let compatible = health
            .api_version
            .map(|version| version >= REQUIRED_API_VERSION)
            .unwrap_or(false);
        if self.json_output {
            let mut schema = health.schema_version.clone();
            super::output::normalize_go_json_value(&mut schema);
            let value = serde_json::json!({
                "worker": health.role,
                "version": health.version,
                "schema": schema,
                "api_version": health.api_version,
                "compatible": compatible,
            });
            let _ = self.print_json_value(&value);
        } else {
            self.print_fields(&[
                OutputField::new("worker", &health.role),
                OutputField::new("version", &health.version),
                OutputField::new("schema", &go_sprint_value(&health.schema_version)),
                OutputField::new("api_version", &api_version),
                OutputField::new("compatible", &compatible.to_string()),
            ]);
        }
        if health.api_version.is_none() {
            self.print_error(
                "api_version_missing",
                "Worker 未提供任务接口版本信息。请升级 Worker",
            );
            return 1;
        }
        if health.api_version.unwrap() < REQUIRED_API_VERSION {
            self.print_error(
                "api_version_too_old",
                "Worker 版本与当前客户端不兼容。请升级 Worker 或使用匹配的客户端版本",
            );
            return 1;
        }
        0
    }

    fn print_failure(&mut self, message: &str) -> i32 {
        self.print_error("worker_health_failed", message);
        1
    }
}

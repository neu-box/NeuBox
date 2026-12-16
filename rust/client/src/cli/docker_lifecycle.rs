use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::api;

use super::App;
use super::docker::{DOCKER_RESTART_USAGE, DOCKER_STATUS_USAGE};
use super::options::null_default;
use super::output::{OutputField, format_cpu, format_devices, format_memory, go_quote};
use super::sandbox::SandboxRecord;

#[derive(Clone, Default)]
pub(crate) struct DockerContainerInfo {
    pub id: String,
    pub state_running: bool,
    pub state_status: String,
    pub annotations: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
struct RawDockerState {
    #[serde(default, rename = "Running", deserialize_with = "null_default")]
    running: bool,
    #[serde(default, rename = "Status", deserialize_with = "null_default")]
    status: String,
}

#[derive(Default, Deserialize)]
struct RawDockerHostConfig {
    #[serde(default, rename = "Annotations", deserialize_with = "null_default")]
    annotations: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
struct RawDockerContainerInfo {
    #[serde(default, rename = "Id", deserialize_with = "null_default")]
    id: String,
    #[serde(default, rename = "State", deserialize_with = "null_default")]
    state: RawDockerState,
    #[serde(default, rename = "HostConfig", deserialize_with = "null_default")]
    host_config: RawDockerHostConfig,
}

#[derive(Default, Deserialize)]
pub(crate) struct DockerBinding {
    #[serde(default)]
    pub sandbox_name: Option<String>,
    #[serde(default)]
    pub sandbox: Option<SandboxRecord>,
}

impl<'a> App<'a> {
    pub(crate) fn inspect_docker_container(
        &mut self,
        binary: &str,
        container: &str,
    ) -> Result<DockerContainerInfo, String> {
        let args = vec![
            "inspect".to_string(),
            "--format".to_string(),
            "{{json .}}".to_string(),
            container.to_string(),
        ];
        let raw = match (self.output_fn)(binary, &args) {
            Ok(raw) => raw,
            Err(error) => return Err(format!("docker inspect {} 失败: {}", container, error)),
        };
        let parsed: RawDockerContainerInfo = match serde_json::from_slice(&raw) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Err(format!(
                    "docker inspect {} 返回的不是合法 JSON: {}",
                    container, error
                ));
            }
        };
        if parsed.id.len() != 64 {
            return Err(format!("docker inspect {} 没有返回完整容器 ID", container));
        }
        Ok(DockerContainerInfo {
            id: parsed.id,
            state_running: parsed.state.running,
            state_status: parsed.state.status,
            annotations: parsed.host_config.annotations,
        })
    }

    fn lookup_docker_binding(&mut self, container_id: &str) -> Result<DockerBinding, String> {
        let query = vec![("container".to_string(), container_id.to_string())];
        let (status, raw) = self
            .worker
            .request("GET", "/sandbox/status", Some(&query), None)?;
        if let Some(error) = api::response_error(status, &raw) {
            return Err(error);
        }
        api::decode_json(&raw)
    }

    pub(crate) fn run_docker_status(&mut self, args: &[String]) -> i32 {
        if args.len() != 1 || args[0].starts_with('-') {
            return self.usage_error(&format!("用法: {}", DOCKER_STATUS_USAGE));
        }
        let binary = match (self.look_path)("docker") {
            Ok(path) => path,
            Err(_) => {
                self.print_error(
                    "docker_not_found",
                    "未找到 Docker CLI。请确认 Docker 已安装且 docker 命令位于 PATH 中",
                );
                return 1;
            }
        };
        let container = args[0].clone();
        let info = match self.inspect_docker_container(&binary, &container) {
            Ok(info) => info,
            Err(error) => return self.internal_error("docker_inspect_failed", &error),
        };
        let managed = info
            .annotations
            .get("sandbox_cgroup")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        let mut binding = DockerBinding::default();
        let mut binding_error: Option<String> = None;
        if info.state_running {
            match self.lookup_docker_binding(&info.id) {
                Ok(value) => binding = value,
                Err(error) => binding_error = Some(error),
            }
        }
        if self.json_output {
            let mut payload = serde_json::Map::new();
            payload.insert("container".to_string(), Value::String(container));
            payload.insert("container_id".to_string(), Value::String(info.id.clone()));
            payload.insert(
                "container_state".to_string(),
                Value::String(info.state_status.clone()),
            );
            payload.insert("managed".to_string(), Value::Bool(managed));
            payload.insert("sandbox".to_string(), Value::Null);
            payload.insert("devices".to_string(), Value::Null);
            let incomplete = if let Some(error) = &binding_error {
                payload.insert(
                    "authorization".to_string(),
                    Value::String("unknown".to_string()),
                );
                payload.insert("error".to_string(), Value::String(error.clone()));
                true
            } else if let (Some(sandbox_name), Some(sandbox)) =
                (&binding.sandbox_name, &binding.sandbox)
            {
                payload.insert(
                    "authorization".to_string(),
                    Value::String("bound".to_string()),
                );
                payload.insert("sandbox".to_string(), Value::String(sandbox_name.clone()));
                payload.insert(
                    "devices".to_string(),
                    match &sandbox.devices {
                        Some(devices) => Value::Array(
                            devices
                                .iter()
                                .map(|device| Value::String(device.clone()))
                                .collect(),
                        ),
                        None => Value::Null,
                    },
                );
                payload.insert(
                    "sandbox_state".to_string(),
                    Value::String(sandbox.state.clone()),
                );
                payload.insert("cpu".to_string(), Value::from(sandbox.cpu));
                payload.insert("memory".to_string(), Value::String(sandbox.mem.clone()));
                false
            } else if let Some(sandbox_name) = &binding.sandbox_name {
                payload.insert(
                    "authorization".to_string(),
                    Value::String("unknown".to_string()),
                );
                payload.insert("sandbox".to_string(), Value::String(sandbox_name.clone()));
                payload.insert(
                    "error".to_string(),
                    Value::String("容器授权信息不完整，请检查 Worker 状态".to_string()),
                );
                true
            } else {
                payload.insert(
                    "authorization".to_string(),
                    Value::String("none".to_string()),
                );
                false
            };
            let _ = self.print_json_value(&Value::Object(payload));
            return if incomplete { 1 } else { 0 };
        }
        let managed_text = if managed { "yes" } else { "no" };
        let mut fields = vec![
            OutputField::new("container", &container),
            OutputField::new("container_state", &info.state_status),
            OutputField::new("managed", managed_text),
        ];
        if let Some(error) = &binding_error {
            fields.push(OutputField::new("sandbox", "unknown"));
            fields.push(OutputField::new("devices", "unknown"));
            self.print_fields(&fields);
            self.print_error(
                "worker_request_failed",
                &format!("无法查询容器授权: {}", error),
            );
            return 1;
        }
        match &binding.sandbox_name {
            None => {
                fields.push(OutputField::new("sandbox", "none"));
                fields.push(OutputField::new("devices", "none"));
                self.print_fields(&fields);
                0
            }
            Some(sandbox_name) => {
                fields.push(OutputField::new("sandbox", sandbox_name));
                match &binding.sandbox {
                    None => {
                        fields.push(OutputField::new("devices", "unknown"));
                        self.print_fields(&fields);
                        self.print_warning(
                            "sandbox_record_missing",
                            "容器授权信息不完整，请检查 Worker 状态",
                        );
                        1
                    }
                    Some(sandbox) => {
                        fields.push(OutputField::new("state", &sandbox.state));
                        fields.push(OutputField::new(
                            "devices",
                            &format_devices(sandbox.devices.as_deref().unwrap_or(&[])),
                        ));
                        fields.push(OutputField::new("cpu", &format_cpu(sandbox.cpu)));
                        fields.push(OutputField::new("memory", &format_memory(&sandbox.mem)));
                        self.print_fields(&fields);
                        0
                    }
                }
            }
        }
    }

    pub(crate) fn run_docker_restart(&mut self, args: &[String]) -> i32 {
        if args.len() != 1 || args[0].starts_with('-') {
            return self.usage_error(&format!("用法: {}", DOCKER_RESTART_USAGE));
        }
        if (self.inside_container)() {
            return self.usage_error("请在宿主机终端中执行 neubox docker restart");
        }
        let binary = match (self.look_path)("docker") {
            Ok(path) => path,
            Err(_) => {
                self.print_error(
                    "docker_not_found",
                    "未找到 Docker CLI。请确认 Docker 已安装且 docker 命令位于 PATH 中",
                );
                return 1;
            }
        };
        let container = args[0].clone();
        let info = match self.inspect_docker_container(&binary, &container) {
            Ok(info) => info,
            Err(error) => return self.internal_error("docker_inspect_failed", &error),
        };
        if !info.state_running {
            return self.usage_error(&format!(
                "容器已经停止；请使用 neubox docker start {}",
                container
            ));
        }
        if info
            .annotations
            .get("sandbox_cgroup")
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
        {
            return self.usage_error(
                "该容器不受 Neu Box 管理，无法更换设备授权。请使用 neubox docker run 创建容器",
            );
        }
        let (_, code) = self.resolve_own_sandbox();
        if code != 0 {
            return code;
        }
        if let Err(error) = self.lookup_docker_binding(&info.id) {
            return self.internal_error("worker_request_failed", &error);
        }
        let stop_args = vec!["stop".to_string(), container.clone()];
        if let Err(error) = (self.output_fn)(&binary, &stop_args) {
            return self.internal_error("docker_stop_failed", &error);
        }
        let sandbox_name = match self.lend_sandbox_to(&info.id) {
            Ok(name) => name,
            Err(error) => {
                return self.internal_error(
                    "sandbox_not_lent",
                    &format!("容器已停止，但设备授权失败: {}", error),
                );
            }
        };
        let start_args = vec!["start".to_string(), container.clone()];
        if let Err(error) = (self.output_fn)(&binary, &start_args) {
            return self.internal_error("docker_start_failed", &error);
        }
        let binding = self.wait_start_binding(&info.id, &sandbox_name);
        let (bound, binding_error) = match binding {
            Ok(bound) => (bound, None),
            Err(error) => (false, Some(error)),
        };
        if !bound || binding_error.is_some() {
            let stop_result = (self.output_fn)(&binary, &stop_args);
            if let Err(error) = &stop_result {
                self.print_warning(
                    "docker_stop_failed",
                    &format!("设备授权未确认，停止容器失败：{}。容器可能仍在运行", error),
                );
            }
            if let Some(error) = binding_error {
                return self.internal_error(
                    "sandbox_binding_unknown",
                    &format!("重启后无法确认授权: {}", error),
                );
            }
            let mut message =
                "重启后无法确认容器的设备授权；请检查 Docker 和 Worker 状态".to_string();
            if stop_result.is_ok() {
                message.push_str("；容器已停止");
            } else {
                message.push_str("；容器可能仍在运行");
            }
            self.print_error("sandbox_not_bound", &message);
            return 1;
        }
        if self.json_output {
            let value = serde_json::json!({
                "container": container,
                "container_id": info.id,
                "sandbox": sandbox_name,
                "result": "restarted",
            });
            let _ = self.print_json_value(&value);
            return 0;
        }
        self.print_fields(&[
            OutputField::new("result", "restarted"),
            OutputField::new("container", &container),
            OutputField::new("sandbox", &sandbox_name),
        ]);
        0
    }
}

#[allow(dead_code)]
fn _keep_quote() -> String {
    go_quote("")
}

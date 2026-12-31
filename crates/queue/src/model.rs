use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn wall_now() -> f64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64(),
        Err(error) => -error.duration().as_secs_f64(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ShareMode {
    #[default]
    Exclusive,
    Shared,
}

impl ShareMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Shared => "shared",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "exclusive" => Some(Self::Exclusive),
            "shared" => Some(Self::Shared),
            _ => None,
        }
    }

    pub(crate) fn is_shared(self) -> bool {
        self == Self::Shared
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    Cancelled,
    IdleTimeout,
    Preempted,
}

impl StopReason {
    pub(crate) fn stop_code(self) -> u8 {
        match self {
            Self::Cancelled => 1,
            Self::IdleTimeout => 2,
            Self::Preempted => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TaskData {
    pub task_id: String,
    pub user_id: String,
    pub command: String,
    pub command_mode: String,
    pub command_argv: Option<Vec<String>>,
    pub share_mode: ShareMode,
    pub cpu: i64,
    pub mem: String,
    pub device_num: i64,
    pub device_ids: Vec<String>,
    pub target: Value,
    pub est_time: i64,
    pub priority: i64,
    pub devices: Vec<String>,
    pub status: String,
    pub position: i64,
    pub queue_position: Option<Value>,
    pub eta: Option<i64>,
    pub created_at: Option<f64>,
    pub started_at: Option<f64>,
    pub finished_at: Option<f64>,
    pub timeout_seconds: Option<f64>,
    pub effective_timeout_seconds: Option<f64>,
    pub timeout_metadata_version: i64,
    pub execution_started_at: Option<f64>,
    pub deadline_at: Option<f64>,
    pub execution_started_mono: Option<f64>,
    pub dispatch_seq: Option<i64>,
    pub returncode: Option<i64>,
    pub timed_out: bool,
    pub error: Option<String>,
    pub result: Option<Value>,
}

impl TaskData {
    pub(crate) fn created_at_or_zero(&self) -> f64 {
        self.created_at.unwrap_or(0.0)
    }

    pub(crate) fn window_timeout(&self) -> Option<f64> {
        let raw = self.effective_timeout_seconds.or(self.timeout_seconds)?;
        (raw > 0.0).then_some(raw)
    }

    pub(crate) fn sandbox_name(&self) -> String {
        sandbox_name(&self.user_id, &self.task_id)
    }

    pub(crate) fn sort_key(&self) -> (i64, f64, String) {
        (
            -self.priority,
            self.created_at_or_zero(),
            self.task_id.clone(),
        )
    }

    pub(crate) fn public(&self) -> Value {
        let target = public_execution_target(&self.target);
        let mode = if self.command_mode.is_empty() {
            "command".to_string()
        } else {
            self.command_mode.clone()
        };
        let mut object = Map::new();
        object.insert("task_id".into(), json!(self.task_id));
        object.insert("user_id".into(), json!(self.user_id));
        object.insert("command".into(), json!(self.command));
        object.insert("status".into(), json!(self.status));
        object.insert("mode".into(), json!(mode));
        object.insert("share_mode".into(), json!(self.share_mode.as_str()));
        object.insert("position".into(), json!(self.position));
        object.insert(
            "queue_position".into(),
            self.queue_position.clone().unwrap_or(Value::Null),
        );
        object.insert("priority".into(), json!(self.priority));
        object.insert("cpu".into(), json!(self.cpu));
        object.insert("est_time".into(), json!(self.est_time));
        object.insert("eta".into(), self.eta.map_or(Value::Null, |eta| json!(eta)));
        object.insert("mem".into(), json!(self.mem));
        object.insert("device_num".into(), json!(self.device_num));
        object.insert("device_ids".into(), json!(self.device_ids));
        object.insert("devices".into(), json!(self.devices));
        object.insert("target".into(), target);
        object.insert(
            "created_at".into(),
            self.created_at.map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "started_at".into(),
            self.started_at.map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "finished_at".into(),
            self.finished_at.map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "timeout_seconds".into(),
            self.timeout_seconds.map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "effective_timeout_seconds".into(),
            self.effective_timeout_seconds
                .map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "execution_started_at".into(),
            self.execution_started_at.map_or(Value::Null, |v| json!(v)),
        );
        object.insert(
            "deadline_at".into(),
            self.deadline_at.map_or(Value::Null, |v| json!(v)),
        );
        if self.status == "running" {
            object.insert("sandbox_name".into(), json!(self.sandbox_name()));
        }
        match mode.as_str() {
            "script" => {
                object.insert("script".into(), json!(self.command));
            }
            "argv" => {
                object.insert(
                    "command_argv".into(),
                    self.command_argv
                        .as_ref()
                        .map_or(Value::Null, |argv| json!(argv)),
                );
            }
            _ => {}
        }
        Value::Object(object)
    }

    pub(crate) fn task_public(&self) -> Value {
        let mut value = self.public();
        if let Value::Object(ref mut object) = value {
            object.insert("kind".into(), json!("task"));
            object.insert("id".into(), json!(self.task_id));
        }
        value
    }

    pub(crate) fn executor_json(&self) -> Value {
        let mut value = self.public();
        if let Value::Object(ref mut object) = value {
            // Executors need the full decoded target (env, mounts, workdir,
            // user, ...), while public API responses redact it.
            object.insert("target".into(), self.target.clone());
            object.insert(
                "command_argv".into(),
                self.command_argv
                    .as_ref()
                    .map_or(Value::Null, |argv| json!(argv)),
            );
            object.insert("result".into(), self.result.clone().unwrap_or(Value::Null));
        }
        value
    }
}

pub(crate) fn sandbox_name(owner: &str, identifier: &str) -> String {
    format!("sbx_{owner}_{identifier}.slice")
}

pub(crate) fn public_execution_target(target: &Value) -> Value {
    let object = target.as_object();
    let target_type = object
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("host");
    let mut result = Map::new();
    result.insert("type".into(), json!(target_type));
    if target_type == "docker" {
        let image = object
            .and_then(|value| value.get("image"))
            .and_then(Value::as_str)
            .unwrap_or("");
        result.insert("image".into(), json!(image));
    }
    Value::Object(result)
}

#[derive(Debug, Clone)]
pub(crate) struct SessionData {
    pub request_id: String,
    pub owner: String,
    pub pid: i64,
    pub device_num: i64,
    pub device_ids: Vec<String>,
    pub priority: i64,
    pub state: String,
    pub sandbox_name: Option<String>,
    pub devices: Vec<String>,
    pub code: Option<String>,
    pub requested_at: f64,
    pub acquired_at: Option<f64>,
    pub finished_at: Option<f64>,
}

impl SessionData {
    pub(crate) fn priority_created_key(&self) -> (i64, f64, String) {
        (-self.priority, self.requested_at, self.request_id.clone())
    }

    pub(crate) fn public(
        &self,
        position: i64,
        queue_position: Option<Value>,
        eta: Option<i64>,
    ) -> Value {
        let mut object = Map::new();
        object.insert("kind".into(), json!("acquire"));
        object.insert("id".into(), json!(self.request_id));
        object.insert("request_id".into(), json!(self.request_id));
        object.insert("user_id".into(), json!(self.owner));
        object.insert("status".into(), json!(self.state));
        object.insert("pid".into(), json!(self.pid));
        object.insert(
            "sandbox_name".into(),
            self.sandbox_name
                .as_ref()
                .map_or(Value::Null, |value| json!(value)),
        );
        object.insert("device_num".into(), json!(self.device_num));
        object.insert("device_ids".into(), json!(self.device_ids));
        object.insert("devices".into(), json!(self.devices));
        object.insert("priority".into(), json!(self.priority));
        object.insert(
            "code".into(),
            self.code.as_ref().map_or(Value::Null, |value| json!(value)),
        );
        object.insert("position".into(), json!(position));
        object.insert(
            "queue_position".into(),
            queue_position.unwrap_or(Value::Null),
        );
        object.insert("eta".into(), eta.map_or(Value::Null, |value| json!(value)));
        object.insert("created_at".into(), json!(self.requested_at));
        object.insert(
            "started_at".into(),
            self.acquired_at.map_or(Value::Null, |value| json!(value)),
        );
        object.insert(
            "finished_at".into(),
            self.finished_at.map_or(Value::Null, |value| json!(value)),
        );
        Value::Object(object)
    }
}

use anyhow::{Result, anyhow, bail};
use neubox_scheduler::window::WindowConfig;

use crate::idle::IdlePolicy;

pub(crate) const MAX_TASK_TIMEOUT_SECONDS: f64 = 10.0 * 365.0 * 24.0 * 60.0 * 60.0;

pub(crate) fn env_text(name: &str, default: &str) -> String {
    let raw = match std::env::var(name) {
        Ok(value) => value,
        Err(_) => default.to_string(),
    };
    let value = raw.trim();
    let value = value.trim_matches('"');
    let value = value.trim_matches('\'');
    value.to_string()
}

pub(crate) fn env_int(name: &str, default: i64) -> Result<i64> {
    let value = env_text(name, &default.to_string());
    value
        .parse::<i64>()
        .map_err(|_| anyhow!("{name} 必须是整数，实际为 {value:?}"))
}

pub(crate) fn env_float(name: &str, default: f64) -> Result<f64> {
    let value = env_text(name, &default.to_string());
    value
        .parse::<f64>()
        .map_err(|_| anyhow!("{name} 必须是数字，实际为 {value:?}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Window,
    Fifo,
    Preemptive,
}

impl Policy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Fifo => "fifo",
            Self::Preemptive => "preemptive",
        }
    }

    pub fn uses_priority(self) -> bool {
        self == Self::Window
    }
}

#[derive(Debug, Clone)]
pub(crate) struct QueueConfig {
    pub policy: Policy,
    pub max_completed_tasks: i64,
    pub recent_limit: i64,
    pub node_command_timeout: Option<f64>,
    pub window: WindowConfig,
    pub idle_policy: IdlePolicy,
}

impl QueueConfig {
    pub(crate) fn from_env() -> Result<Self> {
        let max_completed_tasks = env_int("NEU_BOX_COMMAND_MAX_COMPLETED", 200)?;
        let recent_limit = env_int("NEU_BOX_COMMAND_QUEUE_RECENT", 30)?;
        let timeout = env_int("NEU_BOX_COMMAND_TIMEOUT", 0)?;
        let node_command_timeout = (timeout > 0).then_some(timeout as f64);
        let idle_policy = IdlePolicy::from_env().map_err(|error| anyhow!(error))?;
        let policy = match env_text("NEU_BOX_SCHED_POLICY", "window").as_str() {
            "window" => Policy::Window,
            "fifo" => Policy::Fifo,
            "preemptive" => Policy::Preemptive,
            other => {
                bail!("NEU_BOX_SCHED_POLICY 必须是 window、fifo 或 preemptive，实际为 {other:?}")
            }
        };
        let window = if policy == Policy::Window {
            window_config_from_env()?
        } else {
            WindowConfig::default()
        };
        Ok(Self {
            policy,
            max_completed_tasks,
            recent_limit,
            node_command_timeout,
            window,
            idle_policy,
        })
    }
}

pub(crate) fn window_config_from_env() -> Result<WindowConfig> {
    let config = WindowConfig {
        initial: env_float("NEU_BOX_SCHED_WINDOW_INITIAL", 300.0)?,
        maximum: env_float("NEU_BOX_SCHED_WINDOW_MAX", 1200.0)?,
        growth: env_float("NEU_BOX_SCHED_WINDOW_GROWTH", 1.5)?,
        margin: env_float("NEU_BOX_SCHED_WINDOW_MARGIN", 30.0)?,
    };
    let values = [
        ("NEU_BOX_SCHED_WINDOW_INITIAL", config.initial),
        ("NEU_BOX_SCHED_WINDOW_MAX", config.maximum),
        ("NEU_BOX_SCHED_WINDOW_GROWTH", config.growth),
        ("NEU_BOX_SCHED_WINDOW_MARGIN", config.margin),
    ];
    for (name, value) in values {
        if !value.is_finite() {
            bail!("{name} 必须是有限数字");
        }
    }
    if config.initial <= 0.0 {
        bail!("NEU_BOX_SCHED_WINDOW_INITIAL 必须大于 0");
    }
    if config.maximum <= 0.0 {
        bail!("NEU_BOX_SCHED_WINDOW_MAX 必须大于 0");
    }
    if config.maximum < config.initial {
        bail!("NEU_BOX_SCHED_WINDOW_MAX 不能小于 NEU_BOX_SCHED_WINDOW_INITIAL");
    }
    if config.growth <= 1.0 {
        bail!("NEU_BOX_SCHED_WINDOW_GROWTH 必须大于 1");
    }
    if config.margin < 0.0 {
        bail!("NEU_BOX_SCHED_WINDOW_MARGIN 不能为负");
    }
    Ok(config)
}

pub(crate) fn parse_task_timeout(raw: Option<&serde_json::Value>) -> Result<Option<f64>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    if raw.is_boolean() || !(raw.is_number()) {
        return Err("timeout 必须是正数秒（不能是布尔值或字符串）".to_string());
    }
    let value = raw
        .as_f64()
        .ok_or_else(|| "timeout 必须是有限正数秒".to_string())?;
    parse_timeout_value(value)
}

pub(crate) fn parse_timeout_value(value: f64) -> Result<Option<f64>, String> {
    if !value.is_finite() || value <= 0.0 {
        return Err("timeout 必须是有限正数秒".to_string());
    }
    if value > MAX_TASK_TIMEOUT_SECONDS {
        return Err(format!("timeout 不能超过 {MAX_TASK_TIMEOUT_SECONDS} 秒"));
    }
    Ok(Some(value))
}

pub(crate) fn parse_optional_timeout_number(value: Option<f64>) -> Result<Option<f64>, String> {
    match value {
        None => Ok(None),
        Some(value) => parse_timeout_value(value),
    }
}

pub(crate) fn effective_task_timeout(
    requested: Option<f64>,
    node_cap: Option<f64>,
) -> Result<Option<f64>, String> {
    let requested = parse_optional_timeout_number(requested)?;
    let node_cap = parse_optional_timeout_number(node_cap)?;
    Ok(match (requested, node_cap) {
        (None, cap) => cap,
        (requested, None) => requested,
        (Some(requested), Some(cap)) => Some(requested.min(cap)),
    })
}

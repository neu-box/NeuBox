use serde_json::{Map, Value, json};
use std::collections::HashMap;

use crate::config::{MAX_TASK_TIMEOUT_SECONDS, env_text};

pub(crate) const TIMEOUT_ENV: &str = "NEU_BOX_TASK_IDLE_TIMEOUT";
pub(crate) const WARMUP_ENV: &str = "NEU_BOX_TASK_IDLE_WARMUP";
pub(crate) const SAMPLE_INTERVAL_ENV: &str = "NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL";
pub(crate) const WARNING_ENV: &str = "NEU_BOX_TASK_IDLE_WARNING";
pub(crate) const UTILIZATION_ENV: &str = "NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD";

pub(crate) const DEFAULT_TIMEOUT_SECONDS: f64 = 900.0;
pub(crate) const DEFAULT_WARMUP_SECONDS: f64 = 600.0;
pub(crate) const DEFAULT_SAMPLE_INTERVAL_SECONDS: f64 = 30.0;
pub(crate) const DEFAULT_WARNING_SECONDS: f64 = 300.0;
pub(crate) const DEFAULT_UTILIZATION_THRESHOLD_PERCENT: f64 = 1.0;
pub(crate) const OBSERVATION_GAP_MULTIPLIER: f64 = 3.0;
pub(crate) const MIN_SAMPLE_INTERVAL_SECONDS: f64 = 1.0;

pub(crate) const PHASE_WARMUP: &str = "warmup";
pub(crate) const PHASE_ACTIVE: &str = "active";
pub(crate) const PHASE_IDLE: &str = "idle";
pub(crate) const PHASE_WARNING: &str = "warning";
pub(crate) const PHASE_UNKNOWN: &str = "unknown";
pub(crate) const PHASE_TERMINATING: &str = "terminating";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IdlePolicy {
    pub enabled: bool,
    pub timeout_seconds: f64,
    pub warmup_seconds: f64,
    pub sample_interval_seconds: f64,
    pub warning_seconds: f64,
    pub utilization_threshold_percent: f64,
}

impl IdlePolicy {
    pub(crate) fn max_observation_gap_seconds(&self) -> f64 {
        self.sample_interval_seconds * OBSERVATION_GAP_MULTIPLIER
    }

    pub(crate) fn from_env() -> Result<Self, String> {
        let timeout = read_env_number(TIMEOUT_ENV, DEFAULT_TIMEOUT_SECONDS)?;
        let warmup = read_env_number(WARMUP_ENV, DEFAULT_WARMUP_SECONDS)?;
        let interval = read_env_number(SAMPLE_INTERVAL_ENV, DEFAULT_SAMPLE_INTERVAL_SECONDS)?;
        let warning = read_env_number(WARNING_ENV, DEFAULT_WARNING_SECONDS)?;
        let threshold = read_env_number(UTILIZATION_ENV, DEFAULT_UTILIZATION_THRESHOLD_PERCENT)?;

        let policy = Self {
            enabled: timeout > 0.0,
            timeout_seconds: timeout,
            warmup_seconds: warmup,
            sample_interval_seconds: interval,
            warning_seconds: warning,
            utilization_threshold_percent: threshold,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let Self {
            timeout_seconds: timeout,
            warmup_seconds: warmup,
            sample_interval_seconds: interval,
            warning_seconds: warning,
            utilization_threshold_percent: threshold,
            ..
        } = *self;
        if !(0.0..=MAX_TASK_TIMEOUT_SECONDS).contains(&timeout) {
            return Err(format!(
                "{TIMEOUT_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内（0 表示关闭），实际为 {timeout:?}"
            ));
        }
        if !(0.0..=MAX_TASK_TIMEOUT_SECONDS).contains(&warmup) {
            return Err(format!(
                "{WARMUP_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内，实际为 {warmup:?}"
            ));
        }
        if !(MIN_SAMPLE_INTERVAL_SECONDS..=MAX_TASK_TIMEOUT_SECONDS).contains(&interval) {
            return Err(format!(
                "{SAMPLE_INTERVAL_ENV} 必须在 {MIN_SAMPLE_INTERVAL_SECONDS}..{MAX_TASK_TIMEOUT_SECONDS} 秒内，实际为 {interval:?}"
            ));
        }
        if !(0.0..=MAX_TASK_TIMEOUT_SECONDS).contains(&warning) {
            return Err(format!(
                "{WARNING_ENV} 必须在 0..{MAX_TASK_TIMEOUT_SECONDS} 秒内，实际为 {warning:?}"
            ));
        }
        if !(0.0..=100.0).contains(&threshold) {
            return Err(format!(
                "{UTILIZATION_ENV} 必须在 0..100 百分比内，实际为 {threshold:?}"
            ));
        }
        if timeout > 0.0 {
            if warning > timeout {
                return Err(format!("{WARNING_ENV} 不能大于 {TIMEOUT_ENV}"));
            }
            if interval > timeout {
                return Err(format!("{SAMPLE_INTERVAL_ENV} 不能大于 {TIMEOUT_ENV}"));
            }
        }
        Ok(())
    }

    pub(crate) fn status(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "scope": "neu_box_tasks_with_allocated_devices",
            "timeout_seconds": self.timeout_seconds,
            "warmup_seconds": self.warmup_seconds,
            "sample_interval_seconds": self.sample_interval_seconds,
            "warning_seconds": self.warning_seconds,
            "utilization_threshold_percent": self.utilization_threshold_percent,
            "max_observation_gap_seconds": self.max_observation_gap_seconds(),
            "per_task_opt_out": false,
            "service_or_cpu_exemption": false,
        })
    }
}

fn read_env_number(name: &str, default: f64) -> Result<f64, String> {
    let raw = env_text(name, &default.to_string());
    let value = raw
        .parse::<f64>()
        .map_err(|_| format!("{name} 必须是有限数字，实际为 {raw:?}"))?;
    if !value.is_finite() {
        return Err(format!("{name} 必须是有限数字，实际为 {raw:?}"));
    }
    Ok(value)
}

#[derive(Debug, Clone)]
pub(crate) struct CardUtilization {
    pub known: bool,
    pub utilization_percent: Option<f64>,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct UtilizationSample {
    pub collected_mono: f64,
    pub collected_wall: f64,
    pub available: bool,
    pub cards: HashMap<String, CardUtilization>,
    pub reason: Option<String>,
}

impl UtilizationSample {
    pub(crate) fn from_backend_map(
        map: HashMap<String, f64>,
        collected_mono: f64,
        collected_wall: f64,
    ) -> Self {
        let mut cards = HashMap::new();
        for (device, raw) in map {
            if device.is_empty() {
                continue;
            }
            let valid = raw.is_finite() && (0.0..=100.0).contains(&raw);
            let (known, utilization_percent, reason) = if valid {
                (true, Some(raw), None)
            } else {
                (false, None, Some("utilization_unknown".to_string()))
            };
            cards.insert(
                device.clone(),
                CardUtilization {
                    known,
                    utilization_percent,
                    fingerprint: None,
                    reason,
                },
            );
        }
        Self {
            collected_mono,
            collected_wall,
            available: true,
            cards,
            reason: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IdleDecision {
    #[allow(dead_code)]
    pub phase: String,
    pub warning_started: bool,
    pub expired: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct IdleTracker {
    #[allow(dead_code)]
    pub task_id: String,
    pub execution_started_mono: f64,
    pub dispatch_seq: Option<i64>,
    pub sandbox_name: String,
    pub devices: Vec<String>,
    pub phase: String,
    pub idle_since_mono: Option<f64>,
    pub idle_since_wall: Option<f64>,
    pub last_sample_mono: Option<f64>,
    pub last_observation_wall: Option<f64>,
    pub last_activity_mono: Option<f64>,
    pub warning_emitted: bool,
    pub fingerprints: HashMap<String, Option<String>>,
    pub last_reason: Option<String>,
}

impl IdleTracker {
    pub(crate) fn new(
        task_id: String,
        execution_started_mono: f64,
        dispatch_seq: Option<i64>,
        sandbox_name: String,
        devices: Vec<String>,
    ) -> Self {
        Self {
            task_id,
            execution_started_mono,
            dispatch_seq,
            sandbox_name,
            devices,
            phase: PHASE_WARMUP.to_string(),
            idle_since_mono: None,
            idle_since_wall: None,
            last_sample_mono: None,
            last_observation_wall: None,
            last_activity_mono: None,
            warning_emitted: false,
            fingerprints: HashMap::new(),
            last_reason: None,
        }
    }

    pub(crate) fn matches(
        &self,
        execution_started_mono: f64,
        dispatch_seq: Option<i64>,
        sandbox_name: &str,
        devices: &[String],
    ) -> bool {
        self.execution_started_mono == execution_started_mono
            && self.dispatch_seq == dispatch_seq
            && self.sandbox_name == sandbox_name
            && self.devices == devices
    }

    fn reset(&mut self, phase: &str, reason: &str) {
        self.phase = phase.to_string();
        self.idle_since_mono = None;
        self.idle_since_wall = None;
        self.warning_emitted = false;
        self.last_reason = Some(reason.to_string());
    }

    pub(crate) fn invalidate(&mut self, reason: &str) {
        self.reset(PHASE_UNKNOWN, reason);
    }

    fn invalid(&mut self, reason: &str) -> IdleDecision {
        self.reset(PHASE_UNKNOWN, reason);
        IdleDecision {
            phase: PHASE_UNKNOWN.to_string(),
            warning_started: false,
            expired: false,
        }
    }

    fn remember_fingerprints(&mut self, sample: &UtilizationSample) {
        for device in &self.devices {
            let fingerprint = sample
                .cards
                .get(device)
                .and_then(|card| card.fingerprint.clone());
            if fingerprint.is_some() {
                self.fingerprints.insert(device.clone(), fingerprint);
            }
        }
    }

    fn card_replaced(&self, sample: &UtilizationSample) -> bool {
        for device in &self.devices {
            let Some(card) = sample.cards.get(device) else {
                continue;
            };
            let Some(fingerprint) = card.fingerprint.as_ref() else {
                continue;
            };
            if let Some(Some(previous)) = self.fingerprints.get(device)
                && previous != fingerprint
            {
                return true;
            }
        }
        false
    }

    pub(crate) fn observe(
        &mut self,
        now: f64,
        sample: &UtilizationSample,
        policy: &IdlePolicy,
    ) -> IdleDecision {
        if self.devices.is_empty() {
            return self.invalid("no_allocated_device");
        }
        if now < self.execution_started_mono {
            return self.invalid("clock_before_execution_start");
        }
        let sample_time = sample.collected_mono;
        if !sample_time.is_finite() {
            return self.invalid("invalid_sample_time");
        }
        if sample_time > now {
            return self.invalid("sample_from_future");
        }
        let previous_sample = self.last_sample_mono;
        if let Some(previous) = previous_sample
            && sample_time <= previous
        {
            return self.invalid("stale_sample");
        }
        let max_gap = policy.max_observation_gap_seconds();
        if now - sample_time > max_gap {
            return self.invalid("sample_too_old");
        }
        if let Some(previous) = previous_sample
            && sample_time - previous > max_gap
        {
            self.reset(PHASE_UNKNOWN, "sampling_gap");
        }

        self.last_sample_mono = Some(sample_time);
        self.last_observation_wall = Some(sample.collected_wall);

        let warmup_end = self.execution_started_mono + policy.warmup_seconds;
        if now < warmup_end {
            self.phase = PHASE_WARMUP.to_string();
            self.idle_since_mono = None;
            self.idle_since_wall = None;
            self.warning_emitted = false;
            self.last_reason = Some("warmup".to_string());
            self.remember_fingerprints(sample);
            return IdleDecision {
                phase: PHASE_WARMUP.to_string(),
                warning_started: false,
                expired: false,
            };
        }

        if !sample.available {
            let reason = sample
                .reason
                .clone()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "vendor_unavailable".to_string());
            return self.invalid(&reason);
        }

        let mut readings: Vec<CardUtilization> = Vec::new();
        for device in &self.devices {
            let Some(card) = sample.cards.get(device) else {
                return self.invalid("allocated_card_missing");
            };
            if !card.known || card.utilization_percent.is_none() {
                let reason = card
                    .reason
                    .clone()
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "utilization_unknown".to_string());
                return self.invalid(&reason);
            }
            readings.push(card.clone());
        }

        let replaced = self.card_replaced(sample);
        self.remember_fingerprints(sample);
        if replaced {
            return self.invalid("card_replaced");
        }

        if readings.iter().any(|card| {
            card.utilization_percent
                .is_some_and(|value| value > policy.utilization_threshold_percent)
        }) {
            self.reset(PHASE_ACTIVE, "activity");
            self.last_activity_mono = Some(now);
            return IdleDecision {
                phase: PHASE_ACTIVE.to_string(),
                warning_started: false,
                expired: false,
            };
        }

        if self.idle_since_mono.is_none() {
            self.idle_since_mono = Some(now);
            self.idle_since_wall = Some(sample.collected_wall);
            self.warning_emitted = false;
        }

        let elapsed = (now - self.idle_since_mono.unwrap_or(now)).max(0.0);
        if elapsed >= policy.timeout_seconds {
            self.phase = PHASE_TERMINATING.to_string();
            self.warning_emitted = true;
            self.last_reason = Some("idle_timeout".to_string());
            return IdleDecision {
                phase: PHASE_TERMINATING.to_string(),
                warning_started: false,
                expired: true,
            };
        }

        let warning_start = (policy.timeout_seconds - policy.warning_seconds).max(0.0);
        if policy.warning_seconds > 0.0 && elapsed >= warning_start {
            self.phase = PHASE_WARNING.to_string();
            self.last_reason = Some("idle_warning".to_string());
            let started = !self.warning_emitted;
            self.warning_emitted = true;
            return IdleDecision {
                phase: PHASE_WARNING.to_string(),
                warning_started: started,
                expired: false,
            };
        }

        self.phase = PHASE_IDLE.to_string();
        self.last_reason = Some("idle".to_string());
        IdleDecision {
            phase: PHASE_IDLE.to_string(),
            warning_started: false,
            expired: false,
        }
    }

    pub(crate) fn public(&self, policy: &IdlePolicy, now: f64) -> Value {
        let idle_seconds = self
            .idle_since_mono
            .map_or(0.0, |since| (now - since).max(0.0));
        let mut remaining = None;
        let mut expires_at = None;
        if self.idle_since_mono.is_some() {
            remaining = Some((policy.timeout_seconds - idle_seconds).max(0.0));
            if let Some(idle_since_wall) = self.idle_since_wall {
                expires_at = Some(idle_since_wall + policy.timeout_seconds);
            }
        }
        let warmup_remaining = (self.execution_started_mono + policy.warmup_seconds - now).max(0.0);
        let mut object = Map::new();
        object.insert("phase".into(), json!(self.phase));
        object.insert("observed_idle_seconds".into(), json!(round3(idle_seconds)));
        object.insert(
            "remaining_seconds".into(),
            remaining.map_or(Value::Null, |value| json!(round3(value))),
        );
        object.insert(
            "warmup_remaining_seconds".into(),
            json!(round3(warmup_remaining)),
        );
        object.insert("timeout_seconds".into(), json!(policy.timeout_seconds));
        object.insert("warning_seconds".into(), json!(policy.warning_seconds));
        object.insert(
            "sample_interval_seconds".into(),
            json!(policy.sample_interval_seconds),
        );
        object.insert(
            "utilization_threshold_percent".into(),
            json!(policy.utilization_threshold_percent),
        );
        object.insert(
            "last_observation_at".into(),
            self.last_observation_wall
                .map_or(Value::Null, |value| json!(value)),
        );
        object.insert(
            "idle_since_at".into(),
            self.idle_since_wall
                .map_or(Value::Null, |value| json!(value)),
        );
        object.insert(
            "expires_at".into(),
            expires_at.map_or(Value::Null, |value| json!(value)),
        );
        object.insert(
            "reason".into(),
            self.last_reason
                .as_ref()
                .map_or(Value::Null, |value| json!(value)),
        );
        Value::Object(object)
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

//! Apply validated node overrides between dispatch rounds, without restarting executors.
use crate::{
    Queue, State, TrialWindow,
    config::{Policy, window_config_from_env},
    model::StopReason,
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

impl State {
    pub(crate) fn apply_pending_policy(&mut self) {
        let Some((next, window)) = self.next_policy else {
            return;
        };
        // A returning borrower still needs the FIFO insertion order.
        if self
            .running
            .values()
            .any(|r| r.stop_reason == Some(StopReason::Preempted))
        {
            return;
        }
        self.next_policy = None;
        self.policy = next;
        self.trial_window = TrialWindow::new(window);
        for r in self.running.values_mut() {
            r.preemptible = false;
        }
        let mut items = std::mem::take(&mut self.pending_normal);
        items.append(&mut self.pending_high);
        items.sort_unstable_by_key(|p| p.enqueue_seq);
        (self.pending_high, self.pending_normal) = items
            .into_iter()
            .partition(|p| next.uses_priority() && p.task.priority != 0);
    }
}

impl Queue {
    pub fn runtime_settings(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({"policy":state.policy.name(), "pending_policy":state.next_policy.map(|p|p.0.name()),
            "idle":state.idle_policy.status(), "draining":state.draining})
    }

    /// The caller passes the full set of overrides and commits them before publication.
    pub fn configure(
        &self,
        settings: &Value,
        draining: Vec<String>,
        persist: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let next = match settings.get("policy") {
            None => self.config.policy,
            Some(p) => match p.as_str() {
                Some("window") => Policy::Window,
                Some("fifo") => Policy::Fifo,
                Some("preemptive") => Policy::Preemptive,
                _ => bail!("未知调度策略"),
            },
        };
        let window = if next == Policy::Window && self.config.policy != Policy::Window {
            window_config_from_env()?
        } else {
            self.config.window
        };
        let mut idle = self.config.idle_policy.clone();
        if let Some(values) = settings.get("idle") {
            for (key, value) in values
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("idle 必须是对象"))?
            {
                let field = match key.as_str() {
                    "timeout_seconds" => &mut idle.timeout_seconds,
                    "warmup_seconds" => &mut idle.warmup_seconds,
                    "sample_interval_seconds" => &mut idle.sample_interval_seconds,
                    "warning_seconds" => &mut idle.warning_seconds,
                    "utilization_threshold_percent" => &mut idle.utilization_threshold_percent,
                    _ => bail!("未知空闲回收参数 {key}"),
                };
                *field = value
                    .as_f64()
                    .ok_or_else(|| anyhow::anyhow!("{key} 必须为数值"))?;
            }
            idle.enabled = idle.timeout_seconds > 0.;
            idle.validate().map_err(anyhow::Error::msg)?;
        }
        ensure!(settings.is_object(), "配置必须为对象");
        let _round = self.round.lock().unwrap();
        persist()?;
        let mut state = self.state.lock().unwrap();
        state.draining = draining;
        state.next_policy = (state.policy != next).then_some((next, window));
        state.apply_pending_policy();
        if state.idle_policy != idle {
            state.idle_policy = idle;
            state.idle_epoch = state.idle_epoch.wrapping_add(1);
            state.idle_trackers.clear();
            if let Some(thread) = &state.watchdog {
                thread.unpark();
            }
        }
        drop(state);
        self.wake();
        Ok(())
    }

    /// Serialize privileged protection updates with the full probe/create round.
    pub fn between_rounds(&self, apply: impl FnOnce() -> Result<()>) -> Result<()> {
        let _round = self.round.lock().unwrap();
        apply()
    }
}

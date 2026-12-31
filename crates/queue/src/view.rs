use serde_json::{Map, Value, json};

use crate::Queue;
use crate::config::Policy;
use crate::model::{SessionData, StopReason, TaskData};

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn insert_idle(mut value: Value, idle: Option<Value>) -> Value {
    if let (Some(idle), Value::Object(object)) = (idle, &mut value) {
        object.insert("idle_watchdog".into(), idle);
    }
    value
}

#[allow(clippy::large_enum_variant)]
enum WaitingItem {
    Task(TaskData),
    Session(SessionData),
}

impl WaitingItem {
    fn priority(&self) -> i64 {
        match self {
            Self::Task(task) => task.priority,
            Self::Session(session) => session.priority,
        }
    }

    fn sort_key(&self) -> (i64, f64, String) {
        match self {
            Self::Task(task) => task.sort_key(),
            Self::Session(session) => session.priority_created_key(),
        }
    }
}

impl Queue {
    pub fn scheduler_status(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({
            "policy": self.config.policy.name(),
            "preemptible_tasks": state.running.values().filter(|r| r.preemptible && r.stop_reason.is_none() && !r.executor_finished).count(),
            "preempting_tasks": state.running.values().filter(|r| r.stop_reason == Some(StopReason::Preempted)).count(),
        })
    }

    fn insert_running_preemption(&self, value: &mut Value, task_id: &str) {
        if self.config.policy == Policy::Preemptive
            && let Some(r) = self.state.lock().unwrap().running.get(task_id)
        {
            value["preemptible"] =
                json!(r.preemptible && r.stop_reason.is_none() && !r.executor_finished);
            value["preempting"] = json!(r.stop_reason == Some(StopReason::Preempted));
            value["preempt_count"] = json!(r.preempt_count);
        }
    }

    fn insert_pending_preemption(&self, value: &mut Value, count: u8) {
        if self.config.policy == Policy::Preemptive {
            value["preemptible"] = json!(false);
            value["preempting"] = json!(false);
            value["preempt_count"] = json!(count);
        }
    }

    pub(crate) fn get_queue(
        &self,
        kind: Option<&str>,
        state_filter: Option<&str>,
    ) -> rusqlite::Result<Vec<Value>> {
        let active_tasks = self.db.get_queue_tasks()?;
        let active_sessions = self.db.list_active_sessions()?;
        let recent_tasks = self.db.get_recent_tasks(self.config.recent_limit)?;
        let recent_sessions = self.db.list_recent_sessions(self.config.recent_limit)?;

        let mut running_data = Vec::new();
        let mut queued_tasks = Vec::new();
        for task in active_tasks {
            if task.status == "running" {
                running_data.push(task);
            } else if task.status == "queued" {
                queued_tasks.push(task);
            }
        }

        let mut items: Vec<(Value, &'static str)> = Vec::new();
        for task in running_data {
            let idle = self.idle_status(&task.task_id);
            let mut value = insert_idle(task.task_public(), idle);
            self.insert_running_preemption(&mut value, &task.task_id);
            items.push((value, "task"));
        }
        let mut waiting_sessions = Vec::new();
        for session in active_sessions {
            if session.state == "active" {
                items.push((session.public(0, None, None), "acquire"));
            } else {
                waiting_sessions.push(session);
            }
        }

        let mut waiting: Vec<WaitingItem> =
            queued_tasks.into_iter().map(WaitingItem::Task).collect();
        waiting.extend(waiting_sessions.into_iter().map(WaitingItem::Session));
        // Use the scheduler's actual order even when the wall clock changes.
        let mut fifo = std::collections::HashMap::new();
        if !self.config.policy.uses_priority() {
            let state = self.state.lock().unwrap();
            for item in &state.pending_normal {
                fifo.insert(
                    item.task.task_id.clone(),
                    (item.enqueue_seq, item.preempt_count),
                );
            }
        }
        waiting.sort_by(|left, right| {
            let left_key = left.sort_key();
            let right_key = right.sort_key();
            let priority = if self.config.policy.uses_priority() {
                left_key.0.cmp(&right_key.0)
            } else {
                fifo.get(&left_key.2).cmp(&fifo.get(&right_key.2))
            };
            priority
                .then_with(|| {
                    left_key
                        .1
                        .partial_cmp(&right_key.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| left_key.2.cmp(&right_key.2))
        });
        let mut eta = 0_i64;
        let mut ranks: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        for (index, item) in waiting.into_iter().enumerate() {
            let position = (index + 1) as i64;
            let priority = item.priority();
            let rank = ranks
                .entry(if self.config.policy.uses_priority() {
                    priority
                } else {
                    0
                })
                .or_insert(0);
            *rank += 1;
            let queue_position = json!({"priority": priority, "rank": *rank});
            match item {
                WaitingItem::Task(mut task) => {
                    task.position = position;
                    task.queue_position = Some(queue_position);
                    task.eta = Some(eta);
                    eta += task.est_time;
                    let mut value = task.task_public();
                    if let Some(&(_, count)) = fifo.get(&task.task_id) {
                        self.insert_pending_preemption(&mut value, count);
                    }
                    items.push((value, "task"));
                }
                WaitingItem::Session(session) => {
                    items.push((
                        session.public(position, Some(queue_position), Some(eta)),
                        "acquire",
                    ));
                }
            }
        }

        let mut recent: Vec<(Value, &'static str, f64)> = Vec::new();
        for task in recent_tasks {
            let finished = task.finished_at.unwrap_or(0.0);
            recent.push((task.task_public(), "task", finished));
        }
        for session in recent_sessions {
            let finished = session.finished_at.unwrap_or(0.0);
            recent.push((session.public(0, None, None), "acquire", finished));
        }
        recent.sort_by(|left, right| {
            right
                .2
                .partial_cmp(&left.2)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if self.config.recent_limit >= 0 {
            let limit = usize::try_from(self.config.recent_limit).unwrap_or(usize::MAX);
            recent.truncate(limit);
        } else if let Ok(drop) = usize::try_from(-self.config.recent_limit) {
            if drop < recent.len() {
                recent.truncate(recent.len() - drop);
            } else {
                recent.clear();
            }
        }
        for (value, kind, _) in recent {
            items.push((value, kind));
        }

        let mut result = Vec::new();
        for (value, entry_kind) in items {
            if let Some(kind) = kind
                && entry_kind != kind
            {
                continue;
            }
            if let Some(state_filter) = state_filter {
                let status = value.get("status").and_then(Value::as_str).unwrap_or("");
                if status != state_filter {
                    continue;
                }
            }
            result.push(value);
        }
        Ok(result)
    }

    pub(crate) fn get_result(&self, task_id: &str) -> rusqlite::Result<Option<Value>> {
        let Some(task) = self.db.get_task(task_id)? else {
            return Ok(None);
        };
        let mut result = task.public();
        if let Value::Object(ref mut object) = result {
            object.insert(
                "result".into(),
                json!({
                    "returncode": task.returncode,
                    "timed_out": task.timed_out,
                    "error": task.error,
                }),
            );
        }
        let idle = self.idle_status(task_id);
        if let (Some(idle), Value::Object(object)) = (idle, &mut result) {
            object.insert("idle_watchdog".into(), idle);
        }
        if task.status == "running" {
            self.insert_running_preemption(&mut result, task_id);
        } else if task.status == "queued" && !self.config.policy.uses_priority() {
            let state = self.state.lock().unwrap();
            if let Some((index, item)) = state
                .pending_normal
                .iter()
                .enumerate()
                .find(|(_, item)| item.task.task_id == task_id)
            {
                result["position"] = json!(index + 1);
                result["queue_position"] = json!({"priority":task.priority, "rank":index+1});
                self.insert_pending_preemption(&mut result, item.preempt_count);
            }
        }
        Ok(Some(result))
    }

    pub(crate) fn position(&self, task_id: &str) -> i64 {
        let state = self.state.lock().unwrap();
        if !self.config.policy.uses_priority() {
            return state
                .pending_normal
                .iter()
                .position(|p| p.task.task_id == task_id)
                .map_or(0, |i| i as i64 + 1);
        }
        let mut waiting: Vec<&TaskData> = state
            .pending_high
            .iter()
            .chain(state.pending_normal.iter())
            .map(|item| &item.task)
            .collect();
        waiting.sort_by(|left, right| {
            let left_key = left.sort_key();
            let right_key = right.sort_key();
            left_key
                .0
                .cmp(&right_key.0)
                .then_with(|| {
                    left_key
                        .1
                        .partial_cmp(&right_key.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| left_key.2.cmp(&right_key.2))
        });
        for (index, task) in waiting.into_iter().enumerate() {
            if task.task_id == task_id {
                return (index + 1) as i64;
            }
        }
        0
    }

    pub(crate) fn priority_rank(&self, identifier: &str) -> Option<Value> {
        let state = self.state.lock().unwrap();
        if !self.config.policy.uses_priority() {
            return state
                .pending_normal
                .iter()
                .enumerate()
                .find(|(_, p)| p.task.task_id == identifier)
                .map(|(index, p)| json!({"priority": p.task.priority, "rank": index+1}));
        }
        let mut waiting: Vec<&TaskData> = state
            .pending_high
            .iter()
            .chain(state.pending_normal.iter())
            .map(|item| &item.task)
            .collect();
        waiting.sort_by(|left, right| {
            let left_key = left.sort_key();
            let right_key = right.sort_key();
            left_key
                .0
                .cmp(&right_key.0)
                .then_with(|| {
                    left_key
                        .1
                        .partial_cmp(&right_key.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| left_key.2.cmp(&right_key.2))
        });
        let mut ranks: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        for task in waiting {
            let rank = ranks.entry(task.priority).or_insert(0);
            *rank += 1;
            if task.task_id == identifier {
                return Some(json!({"priority": task.priority, "rank": *rank}));
            }
        }
        None
    }

    pub fn maintenance_status(&self) -> Value {
        self.reconcile_running_acquires();
        let (
            pending_tasks,
            running_tasks,
            running_acquires,
            dispatching,
            allocations_in_flight,
            mut errors,
            pause_in_progress,
            paused,
        ) = {
            let state = self.state.lock().unwrap();
            let pending_tasks = Queue::count_pending_tasks(&state);
            let running_tasks = state.running.len();
            let running_acquires = state.running_acquires.len();
            let mut errors = Map::new();
            for (key, value) in &state.maintenance_errors {
                errors.insert(key.clone(), json!(value));
            }
            (
                pending_tasks,
                running_tasks,
                running_acquires,
                state.dispatching,
                state.allocations_in_flight,
                Value::Object(errors),
                state.pause_in_progress,
                state.paused,
            )
        };
        let lifecycle = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.backend.lifecycle_status()
        })) {
            Ok(value) => value,
            Err(_) => {
                if let Value::Object(ref mut object) = errors {
                    object.insert("lifecycle".into(), json!("sandbox lifecycle status failed"));
                }
                Value::Null
            }
        };
        let residuals = lifecycle
            .as_object()
            .and_then(|object| object.get("residuals"))
            .is_some_and(python_truthy);
        let lifecycle_ok = !lifecycle.is_null() && !residuals;
        let errors_empty = errors.as_object().is_some_and(|object| object.is_empty());
        let quiet = paused
            && allocations_in_flight == 0
            && running_tasks == 0
            && running_acquires == 0
            && dispatching == 0
            && errors_empty
            && lifecycle_ok;
        let running_total = running_tasks + running_acquires;
        json!({
            "pending_tasks": pending_tasks,
            "pending_acquires": 0,
            "running_tasks": running_tasks,
            "running_acquires": running_acquires,
            "running_total": running_total,
            "running": running_total,
            "dispatching": dispatching,
            "maintenance_errors": errors,
            "pause_in_progress": pause_in_progress,
            "paused": paused,
            "allocations_in_flight": allocations_in_flight,
            "sandbox_lifecycle": lifecycle,
            "idle_watchdog": self.idle_policy_status(),
            "quiet": quiet,
        })
    }

    pub fn window_status(&self) -> Value {
        let state = self.state.lock().unwrap();
        state.trial_window.status()
    }
}

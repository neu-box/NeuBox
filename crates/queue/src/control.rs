use serde_json::{Value, json};

use crate::{AllocationGuard, Queue, model::StopReason, model::wall_now};

pub(crate) enum CancelError {
    Validation(String),
    Internal(String),
}

impl Queue {
    pub(crate) fn delete_tasks(&self, task_ids: &[String]) -> usize {
        let mut count = 0usize;
        for task_id in task_ids {
            let outcome = self.cancel("task", task_id, None);
            if let Ok(value) = outcome
                && value.get("status").and_then(Value::as_str) == Some("terminal")
            {
                self.delete_task_record(task_id);
            }
            count += 1;
        }
        self.wake();
        count
    }

    pub(crate) fn delete_task_record(&self, task_id: &str) {
        let _ = self.db.delete_task(task_id);
        crate::logs::remove_log(&self.logs_dir, task_id);
    }

    pub(crate) fn cancel(
        &self,
        kind: &str,
        identifier: &str,
        host_pid: Option<i64>,
    ) -> Result<Value, CancelError> {
        if kind != "task" && kind != "acquire" {
            return Err(CancelError::Validation(format!("未知的条目类型: {kind:?}")));
        }
        let _round = self.round.lock().unwrap();
        if kind == "acquire" {
            return Ok(self.cancel_acquire_locked(identifier, host_pid));
        }
        let (pending, running) = {
            let state = self.state.lock().unwrap();
            let pending = state
                .pending_high
                .iter()
                .chain(state.pending_normal.iter())
                .any(|item| item.task.task_id == identifier);
            let running = state.running.contains_key(identifier);
            (pending, running)
        };
        if pending {
            let mut state = self.state.lock().unwrap();
            state
                .pending_high
                .retain(|item| item.task.task_id != identifier);
            state
                .pending_normal
                .retain(|item| item.task.task_id != identifier);
            drop(state);
            self.db
                .update_task_result(
                    identifier,
                    "cancelled",
                    -1,
                    "",
                    "",
                    false,
                    Some("用户手动取消（排队中）"),
                    None,
                )
                .map_err(|error| CancelError::Internal(error.to_string()))?;
            self.wake();
            return Ok(json!({
                "status": "cancelled",
                "id": identifier,
                "kind": kind,
            }));
        }
        if running {
            let mut state = self.state.lock().unwrap();
            let notify = if let Some(task) = state.running.get_mut(identifier) {
                if task.stop_reason == Some(StopReason::Preempted) {
                    // The executor is stopping. A manual cancellation vetoes replay.
                    task.canceled = true;
                    task.stop_reason = Some(StopReason::Cancelled);
                } else if task.stop_reason.is_none() {
                    task.stop_reason = Some(StopReason::Cancelled);
                    task.canceled = true;
                    task.stop.store(
                        StopReason::Cancelled.stop_code(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                } else if task.stop.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    task.stop.store(
                        StopReason::Cancelled.stop_code(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                }
                true
            } else {
                false
            };
            drop(state);
            if notify {
                self.wake();
            }
            return Ok(json!({
                "status": "cancelling",
                "id": identifier,
                "kind": kind,
            }));
        }
        Ok(json!({
            "status": "terminal",
            "id": identifier,
            "kind": kind,
        }))
    }

    fn cancel_acquire_locked(&self, request_id: &str, host_pid: Option<i64>) -> Value {
        let sandbox_name = {
            let state = self.state.lock().unwrap();
            state
                .running_acquires
                .iter()
                .find(|(_name, record)| record.request_id == request_id)
                .map(|(name, _record)| name.clone())
        };
        let Some(sandbox_name) = sandbox_name else {
            return json!({
                "status": "unknown",
                "id": request_id,
                "kind": "acquire",
            });
        };
        self.reconcile_running_acquires();
        let still_present = {
            let state = self.state.lock().unwrap();
            state
                .running_acquires
                .get(&sandbox_name)
                .is_some_and(|record| record.request_id == request_id)
        };
        if !still_present {
            return json!({
                "status": "released",
                "id": request_id,
                "kind": "acquire",
                "sandbox_name": sandbox_name,
            });
        }
        let host_pid = host_pid
            .filter(|value| *value != 0)
            .and_then(|value| i32::try_from(value).ok());
        let _allocation = AllocationGuard::new(self);
        let released = self.backend.release_session(&sandbox_name, host_pid);
        match released {
            Ok(()) => {
                self.finish_released_acquire(&sandbox_name, "released");
                json!({
                    "status": "released",
                    "id": request_id,
                    "kind": "acquire",
                    "sandbox_name": sandbox_name,
                })
            }
            Err(_) => json!({
                "status": "release_failed",
                "id": request_id,
                "kind": "acquire",
                "sandbox_name": sandbox_name,
            }),
        }
    }

    fn finish_released_acquire(&self, sandbox_name: &str, code: &str) {
        let record = {
            let mut state = self.state.lock().unwrap();
            state.running_acquires.remove(sandbox_name)
        };
        if let Some(record) = record {
            let _ = self.db.update_session_state(
                &record.request_id,
                "released",
                None,
                None,
                Some(code),
                None,
                Some(wall_now()),
            );
            let _ = self
                .db
                .cleanup_old_sessions(self.config.max_completed_tasks);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn release_acquire(&self, sandbox_name: &str) -> Option<bool> {
        let _round = self.round.lock().unwrap();
        self.reconcile_running_acquires();
        let exists = {
            let state = self.state.lock().unwrap();
            state.running_acquires.contains_key(sandbox_name)
        };
        if !exists {
            return None;
        }
        let _allocation = AllocationGuard::new(self);
        match self.backend.release_session(sandbox_name, None) {
            Ok(()) => {
                self.finish_released_acquire(sandbox_name, "released");
                Some(true)
            }
            Err(_) => Some(false),
        }
    }

    pub(crate) fn reconcile_running_acquires(&self) {
        let snapshot: Vec<(String, String)> = {
            let state = self.state.lock().unwrap();
            state
                .running_acquires
                .iter()
                .map(|(name, record)| (name.clone(), record.request_id.clone()))
                .collect()
        };
        for (name, request_id) in snapshot {
            let exists = match self.db.get_sandbox(&name) {
                Ok(value) => value.is_some(),
                Err(_) => continue,
            };
            if exists {
                continue;
            }
            let removed = {
                let mut state = self.state.lock().unwrap();
                match state.running_acquires.get(&name) {
                    Some(record) if record.request_id == request_id => {
                        state.running_acquires.remove(&name);
                        true
                    }
                    _ => false,
                }
            };
            if removed {
                let _ = self.db.update_session_state(
                    &request_id,
                    "released",
                    None,
                    None,
                    Some("reaped"),
                    None,
                    Some(wall_now()),
                );
            }
        }
    }

    pub(crate) fn set_paused(&self, paused: bool, maintenance_request: bool) -> Value {
        {
            let _round = self.round.lock().unwrap();
            let mut state = self.state.lock().unwrap();
            if paused && maintenance_request {
                state.pause_in_progress = true;
            }
            state.paused = paused;
            // This port never creates interactive acquire sessions, so there
            // are no in-memory pending acquire requests to cancel here.
            if paused && !state.running_acquires.is_empty() {
                // Legacy active sessions keep running; they are drained by the
                // backend/reaper and tracked through maintenance_status.
            }
        }
        self.wake();
        self.maintenance_status()
    }

    pub(crate) fn maintenance_in_progress(&self) -> bool {
        self.state.lock().unwrap().pause_in_progress
    }
}

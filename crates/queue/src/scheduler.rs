use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

mod fifo;

use crate::config::Policy;
use crate::idle::{IdleTracker, PHASE_TERMINATING, UtilizationSample};
use crate::logs;
use crate::model::{ShareMode, StopReason, TaskData, wall_now};
use crate::window::{self, PendingView, RunningView};
use crate::{AllocationGuard, PendingTask, Queue, RunningTask, State};

#[derive(Debug, Clone, PartialEq)]
struct IdleGeneration {
    execution_started_mono: Option<f64>,
    dispatch_seq: Option<i64>,
    sandbox_name: String,
    devices: Vec<String>,
}

struct IdleRef {
    task_id: String,
    token: u64,
    generation: IdleGeneration,
}

enum PickOutcome {
    Entry(String),
    Backfill(String),
    None,
}

enum DispatchOutcome {
    Started,
    Deferred,
    Failed,
}

struct DispatchGuard<'a> {
    queue: &'a Queue,
}

impl<'a> DispatchGuard<'a> {
    fn new(queue: &'a Queue) -> Self {
        let mut state = queue.state.lock().unwrap();
        state.dispatching += 1;
        Self { queue }
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock().unwrap();
        state.dispatching = state.dispatching.saturating_sub(1);
        drop(state);
        self.queue.cv.notify_all();
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "panic".to_string()
    }
}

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

impl Queue {
    pub fn start(self: &Arc<Self>) {
        let should_start = {
            let mut state = self.state.lock().unwrap();
            if state.running_flag {
                false
            } else {
                state.running_flag = true;
                true
            }
        };
        if !should_start {
            return;
        }
        let scheduler_weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("task-queue-scheduler".to_string())
            .spawn(move || {
                Queue::scheduler_loop(scheduler_weak);
            });
        let weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("task-idle-watchdog".into())
            .spawn(move || {
                while let Some(queue) = weak.upgrade() {
                    let (interval, epoch) = {
                        let mut state = queue.state.lock().unwrap();
                        state.watchdog = Some(thread::current());
                        let idle = &state.idle_policy;
                        (
                            if idle.enabled {
                                idle.sample_interval_seconds
                            } else {
                                30.
                            },
                            state.idle_epoch,
                        )
                    };
                    drop(queue);
                    thread::park_timeout(Duration::from_secs_f64(interval));
                    let Some(queue) = weak.upgrade() else { break };
                    if queue.state.lock().unwrap().idle_epoch == epoch {
                        queue.run_idle_watchdog_once();
                    }
                }
            });
    }

    fn scheduler_loop(weak: Weak<Self>) {
        loop {
            let Some(queue) = weak.upgrade() else {
                break;
            };
            if !queue.state.lock().unwrap().running_flag {
                break;
            }
            let (outcome, dispatched_attempt) = {
                let _round = queue.round.lock().unwrap();
                let pick = queue.pick_round();
                let backfill = matches!(pick, PickOutcome::Backfill(_));
                match pick {
                    PickOutcome::Entry(task_id) | PickOutcome::Backfill(task_id) => {
                        let _dispatch_guard = DispatchGuard::new(&queue);
                        let outcome = queue.dispatch_task(&queue, &task_id, backfill);
                        (outcome, true)
                    }
                    PickOutcome::None => (DispatchOutcome::Deferred, false),
                }
            };

            let running_count = {
                let state = queue.state.lock().unwrap();
                state.running.len()
            };
            let timeout = if running_count > 0 {
                Duration::from_millis(50)
            } else if dispatched_attempt {
                match outcome {
                    DispatchOutcome::Deferred => Duration::from_millis(10),
                    DispatchOutcome::Started | DispatchOutcome::Failed => Duration::from_millis(50),
                }
            } else {
                Duration::from_millis(250)
            };
            let state = queue.state.lock().unwrap();
            let (_state, _) = queue.cv.wait_timeout(state, timeout).unwrap();
        }
    }

    fn pick_round(&self) -> PickOutcome {
        let policy = {
            let mut state = self.state.lock().unwrap();
            state.apply_pending_policy();
            if state.paused {
                return PickOutcome::None;
            }
            state.policy
        };
        let needs_probe = {
            let state = self.state.lock().unwrap();
            state
                .pending_high
                .iter()
                .chain(state.pending_normal.iter())
                .any(|item| !item.task.device_ids.is_empty() || item.task.device_num != 0)
        };
        let (free, managed, topology) = if needs_probe {
            let mut free = match catch_unwind(AssertUnwindSafe(|| self.backend.free())) {
                Ok(Ok(value)) => value,
                Ok(Err(_)) | Err(_) if policy != Policy::Window => {
                    return fifo::cpu_only(&self.state.lock().unwrap());
                }
                Ok(Err(_)) | Err(_) => Vec::new(),
            };
            let managed =
                catch_unwind(AssertUnwindSafe(|| self.backend.managed())).unwrap_or_default();
            let need_topology = {
                let state = self.state.lock().unwrap();
                needs_topology(&state, &free)
            };
            let topology = if !free.is_empty() && need_topology {
                catch_unwind(AssertUnwindSafe(|| self.backend.topology(&free))).unwrap_or_default()
            } else {
                HashMap::new()
            };
            let state = self.state.lock().unwrap();
            free.retain(|id| !state.draining.contains(id));
            let mut managed = managed;
            managed.retain(|id| !state.draining.contains(id));
            (free, managed, topology)
        } else {
            (Vec::new(), Vec::new(), HashMap::new())
        };

        match policy {
            Policy::Window => self.pick_window(free, managed, topology),
            Policy::Fifo | Policy::Preemptive => self.pick_fifo(&free, &managed),
        }
    }

    fn pick_window(
        &self,
        free: Vec<String>,
        managed: Vec<String>,
        topology: HashMap<String, i64>,
    ) -> PickOutcome {
        let mut state_guard = self.state.lock().unwrap();
        {
            let state = &mut *state_guard;
            let head_id = state
                .pending_high
                .first()
                .or_else(|| state.pending_normal.first())
                .map(|item| item.task.task_id.clone());
            state.trial_window.sync_head_id(head_id.as_deref());
            let (shared_used, exclusive_used) = snapshot_occupied(state);
            let head = state
                .pending_high
                .first()
                .or_else(|| state.pending_normal.first());
            if let Some(head) = head {
                let available = available_pool(&head.task, &free, &shared_used, &exclusive_used);
                if is_schedulable_task(&head.task, &available) {
                    return PickOutcome::Entry(head.task.task_id.clone());
                }
            }
        }
        let now = self.mono_now();
        let State {
            pending_high,
            pending_normal,
            running,
            running_acquires,
            trial_window,
            ..
        } = &mut *state_guard;
        let high_count = pending_high.len();
        let pending_items: Vec<&PendingTask> =
            pending_high.iter().chain(pending_normal.iter()).collect();
        let pending_views: Vec<PendingView<'_>> = pending_items
            .iter()
            .map(|item| PendingView {
                id: &item.task.task_id,
                device_ids: &item.task.device_ids,
                device_num: item.task.device_num,
                timeout: item.task.window_timeout(),
                enqueue_seq: Some(item.enqueue_seq),
                shared: item.task.share_mode.is_shared(),
            })
            .collect();
        let margin = trial_window.config.margin;
        let mut running_views: Vec<RunningView<'_>> =
            Vec::with_capacity(running.len() + running_acquires.len());
        for item in running.values() {
            let deadline = match (item.task.window_timeout(), item.task.execution_started_mono) {
                (Some(timeout), Some(started)) => Some(started + timeout + margin),
                _ => None,
            };
            running_views.push(RunningView {
                devices: &item.task.devices,
                deadline,
                dispatch_seq: Some(item.dispatch_seq),
                shared: item.task.share_mode.is_shared(),
            });
        }
        for item in running_acquires.values() {
            running_views.push(RunningView {
                devices: &item.devices,
                deadline: item.scheduled_release_deadline(margin),
                dispatch_seq: item.dispatch_seq(),
                shared: false,
            });
        }
        let chosen = trial_window.schedule_pick(
            &pending_views,
            &running_views,
            &free,
            &managed,
            now,
            high_count,
            &topology,
        );
        match chosen.and_then(|index| pending_items.get(index)) {
            Some(item) => PickOutcome::Entry(item.task.task_id.clone()),
            None => PickOutcome::None,
        }
    }

    fn dispatch_task(
        &self,
        self_arc: &Arc<Self>,
        task_id: &str,
        preemptible: bool,
    ) -> DispatchOutcome {
        let (task, policy) = {
            let state = self.state.lock().unwrap();
            (
                state
                    .pending_high
                    .iter()
                    .chain(state.pending_normal.iter())
                    .find(|item| item.task.task_id == task_id)
                    .map(|item| item.task.clone()),
                state.policy,
            )
        };
        let Some(task) = task else {
            return DispatchOutcome::Deferred;
        };
        let sandbox_name = task.sandbox_name();
        let devices = if !task.device_ids.is_empty() || task.device_num > 0 {
            let free = match catch_unwind(AssertUnwindSafe(|| self.backend.free())) {
                Ok(Ok(value)) => value,
                Ok(Err(_)) | Err(_) if policy != Policy::Window => {
                    return DispatchOutcome::Deferred;
                }
                Ok(Err(_)) | Err(_) => Vec::new(),
            };
            let mut reserved = Vec::new();
            let (shared_used, exclusive_used) = {
                let state = self.state.lock().unwrap();
                let (shared, exclusive) = snapshot_occupied(&state);
                // The second probe may see a release since the scheduling decision.
                if preemptible && let Some(head) = state.pending_normal.first() {
                    let pool = available_pool(&head.task, &free, &shared, &exclusive);
                    if is_schedulable_task(&head.task, &pool) {
                        return DispatchOutcome::Deferred;
                    }
                    reserved.clone_from(&head.task.device_ids);
                }
                (shared, exclusive)
            };
            let available = if preemptible {
                exclusive_pool(&free, &shared_used, &exclusive_used)
            } else {
                available_pool(&task, &free, &shared_used, &exclusive_used)
            };
            if !task.device_ids.is_empty() {
                if task
                    .device_ids
                    .iter()
                    .any(|device| !available.contains(device))
                {
                    return DispatchOutcome::Deferred;
                }
                task.device_ids.clone()
            } else {
                let Ok(count) = usize::try_from(task.device_num) else {
                    return DispatchOutcome::Deferred;
                };
                if available.len() < count {
                    return DispatchOutcome::Deferred;
                }
                let topology = catch_unwind(AssertUnwindSafe(|| self.backend.topology(&available)))
                    .unwrap_or_default();
                let selected = if preemptible {
                    fifo::select_backfill(count, &available, &reserved, &topology)
                } else {
                    window::select_automatic(task.device_num, &available, &topology)
                };
                if selected.len() < count {
                    return DispatchOutcome::Deferred;
                }
                selected
            }
        } else {
            Vec::new()
        };

        let create_result = {
            let _allocation = AllocationGuard::new(self);
            match catch_unwind(AssertUnwindSafe(|| {
                self.backend.create_with_sharing(
                    &sandbox_name,
                    task.cpu,
                    &task.mem,
                    &devices,
                    task.share_mode.is_shared(),
                )
            })) {
                Ok(result) => result,
                Err(payload) => Err(anyhow!("executor create panic: {}", panic_message(payload))),
            }
        };
        if let Err(error) = create_result {
            {
                let _allocation = AllocationGuard::new(self);
                let _ = catch_unwind(AssertUnwindSafe(|| self.backend.destroy(&sandbox_name)));
            }
            self.finish_start_failure(task_id, format!("sandbox 或执行器启动失败: {error}"));
            return DispatchOutcome::Failed;
        }

        let wall_start = wall_now();
        let stop = Arc::new(AtomicU8::new(0));
        let (executor_task, running_sandbox_name) = {
            let mut state = self.state.lock().unwrap();
            let Some(PendingTask {
                mut task,
                enqueue_seq,
                preempt_count,
            }) = remove_pending_task(&mut state, task_id)
            else {
                drop(state);
                let _allocation = AllocationGuard::new(self);
                let _ = catch_unwind(AssertUnwindSafe(|| self.backend.destroy(&sandbox_name)));
                return DispatchOutcome::Deferred;
            };
            task.status = "running".to_string();
            task.started_at = Some(wall_start);
            task.devices = devices.clone();
            let dispatch_seq = Queue::next_sequence(&mut state);
            task.dispatch_seq = Some(dispatch_seq);
            state.next_token += 1;
            let token = state.next_token;
            let executor_task = task.executor_json();
            let running_sandbox_name = task.sandbox_name();
            state.running.insert(
                task_id.to_string(),
                RunningTask {
                    enqueue_seq,
                    preempt_count,
                    preemptible,
                    token,
                    task,
                    dispatch_seq,
                    sandbox_name: running_sandbox_name.clone(),
                    stop: stop.clone(),
                    stop_reason: None,
                    canceled: false,
                    executor_finished: false,
                    idle_hard_kill_failed: false,
                    idle_action_scheduled: false,
                    idle_action_started: false,
                    idle_action_done: false,
                },
            );
            (executor_task, running_sandbox_name)
        };

        if let Err(error) =
            self.db
                .update_task_status(task_id, "running", Some(wall_start), Some(&devices))
        {
            let _allocation = AllocationGuard::new(self);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                self.backend.destroy(&running_sandbox_name)
            }));
            drop(_allocation);
            let message = format!("sandbox 或执行器启动失败: {error}");
            self.finish_start_failure(task_id, message);
            return DispatchOutcome::Failed;
        }

        let Some(log_path) = logs::log_path(&self.logs_dir, task_id) else {
            let _allocation = AllocationGuard::new(self);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                self.backend.destroy(&running_sandbox_name)
            }));
            drop(_allocation);
            self.finish_start_failure(task_id, "sandbox 或执行器启动失败: 非法任务 ID".to_string());
            return DispatchOutcome::Failed;
        };
        if preemptible {
            logs::append_log(
                &self.logs_dir,
                task_id,
                "\n[neu-box] 提前使用空闲卡，本次执行可被抢占。\n",
            );
        }
        let queue_clone = self_arc.clone();
        let backend = self.backend.clone();
        let stop_thread = stop.clone();
        let task_id_thread = task_id.to_string();
        let sandbox_thread = running_sandbox_name.clone();
        let started_queue = self_arc.clone();
        let started_id = task_id.to_string();
        let started = move || {
            started_queue.mark_execution_started(&started_id);
        };
        let spawn_result = thread::Builder::new()
            .name(format!("task-{task_id}"))
            .spawn(move || {
                let result = match catch_unwind(AssertUnwindSafe(|| {
                    backend.run(
                        &executor_task,
                        &sandbox_thread,
                        &log_path,
                        stop_thread.as_ref(),
                        &started,
                    )
                })) {
                    Ok(result) => result,
                    Err(payload) => Err(anyhow!("executor panic: {}", panic_message(payload))),
                };
                queue_clone.finish_execution(&task_id_thread, result);
            });
        if let Err(error) = spawn_result {
            {
                let _allocation = AllocationGuard::new(self);
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    self.backend.destroy(&running_sandbox_name)
                }));
            }
            self.finish_start_failure(task_id, format!("sandbox 或执行器启动失败: {error}"));
            return DispatchOutcome::Failed;
        }
        DispatchOutcome::Started
    }

    fn mark_execution_started(&self, task_id: &str) {
        let mono_start = self.mono_now();
        let wall_start = wall_now();
        let deadline_for_db = {
            let mut state = self.state.lock().unwrap();
            let State {
                running,
                idle_policy,
                idle_trackers,
                ..
            } = &mut *state;
            let Some(running) = running.get_mut(task_id) else {
                return;
            };
            let timeout = running.task.effective_timeout_seconds;
            let deadline = timeout.map(|timeout| wall_start + timeout);
            running.task.execution_started_mono = Some(mono_start);
            running.task.execution_started_at = Some(wall_start);
            running.task.deadline_at = deadline;
            if idle_policy.enabled && !running.task.devices.is_empty() && !task_id.is_empty() {
                idle_trackers.insert(
                    task_id.to_string(),
                    IdleTracker::new(
                        task_id.to_string(),
                        mono_start,
                        running.task.dispatch_seq,
                        running.sandbox_name.clone(),
                        running.task.devices.clone(),
                    ),
                );
            }
            deadline
        };
        if let Err(error) =
            self.db
                .update_task_execution_start(task_id, wall_start, deadline_for_db)
        {
            let mut state = self.state.lock().unwrap();
            state.maintenance_errors.insert(
                task_id.to_string(),
                format!("保存任务执行开始时间失败: {error}"),
            );
        }
    }

    fn finish_execution(&self, task_id: &str, backend_result: Result<Value>) {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(running) = state.running.get_mut(task_id) {
                running.executor_finished = true;
            }
            loop {
                let should_wait = state.running.get(task_id).is_some_and(|running| {
                    running.stop_reason == Some(StopReason::IdleTimeout)
                        && !running.idle_action_done
                });
                if !should_wait {
                    break;
                }
                let (next, _) = self
                    .cv
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap();
                state = next;
            }
        }
        let sandbox_name = {
            let state = self.state.lock().unwrap();
            state
                .running
                .get(task_id)
                .map(|running| running.sandbox_name.clone())
        };
        let cleanup_ok = if let Some(sandbox_name) = sandbox_name {
            let destroy_result = {
                let _allocation = AllocationGuard::new(self);
                catch_unwind(AssertUnwindSafe(|| self.backend.destroy(&sandbox_name)))
            };
            matches!(destroy_result, Ok(Ok(())))
        } else {
            false
        };

        let mut result_map = match backend_result {
            Ok(Value::Object(map)) => map,
            Ok(_) => Map::new(),
            Err(error) => {
                let mut map = Map::new();
                map.insert("returncode".into(), json!(-1));
                map.insert("timed_out".into(), json!(false));
                map.insert("error".into(), json!(format!("执行器异常: {error}")));
                map
            }
        };
        if cleanup_ok
            && result_map.get("error").and_then(Value::as_str) == Some("preempted")
            && result_map.get("timed_out") != Some(&Value::Bool(true))
        {
            match self.requeue_preempted(task_id) {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    result_map.insert(
                        "error".into(),
                        json!(format!("抢占后重新入队失败: {error}")),
                    );
                }
            }
        }
        let (stop_reason, idle_hard_kill_failed) = {
            let state = self.state.lock().unwrap();
            match state.running.get(task_id) {
                Some(running) => {
                    let reason = running
                        .stop_reason
                        .or_else(|| running.canceled.then_some(StopReason::Cancelled));
                    (reason, running.idle_hard_kill_failed)
                }
                None => (None, false),
            }
        };
        if stop_reason == Some(StopReason::Cancelled) {
            result_map.insert("timed_out".into(), json!(false));
            result_map.insert("error".into(), json!("用户手动取消"));
        } else if stop_reason == Some(StopReason::IdleTimeout) {
            let previous_error = result_map
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut error = "idle_timeout".to_string();
            if idle_hard_kill_failed || previous_error.contains("hard_kill_failed") {
                error.push_str(";hard_kill_failed");
            }
            result_map.insert("returncode".into(), json!(124));
            result_map.insert("timed_out".into(), json!(true));
            result_map.insert("error".into(), json!(error));
        }
        if stop_reason == Some(StopReason::IdleTimeout) && cleanup_ok {
            {
                let mut state = self.state.lock().unwrap();
                if state.running.contains_key(task_id) {
                    if let Some(running) = state.running.get_mut(task_id) {
                        running.idle_hard_kill_failed = false;
                    }
                    state.maintenance_errors.remove(task_id);
                }
            }
            let previous_error = result_map
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("");
            if previous_error.contains("hard_kill_failed") {
                result_map.insert("error".into(), json!("idle_timeout"));
            }
        }
        if !cleanup_ok {
            let previous_error = result_map
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cleanup_error = "sandbox_cleanup_failed";
            let error = if previous_error.is_empty() {
                cleanup_error.to_string()
            } else {
                format!("{previous_error}; {cleanup_error}")
            };
            result_map.insert("error".into(), json!(error));
        }

        let returncode_value = result_map.get("returncode").cloned().unwrap_or(Value::Null);
        let timed_out_value = result_map.get("timed_out").cloned().unwrap_or(Value::Null);
        let error_value = result_map.get("error").cloned().unwrap_or(Value::Null);
        let returncode_db = if returncode_value.is_null() {
            -1
        } else {
            returncode_value
                .as_i64()
                .or_else(|| returncode_value.as_f64().map(|value| value as i64))
                .unwrap_or(-1)
        };
        let timed_out_db = python_truthy(&timed_out_value);
        let error_db = match &error_value {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        };
        let is_zero = match &returncode_value {
            Value::Number(number) => number.as_f64() == Some(0.0),
            Value::Bool(value) => !*value,
            _ => false,
        };
        let status = if stop_reason == Some(StopReason::Cancelled) {
            "cancelled".to_string()
        } else if is_zero && !python_truthy(&timed_out_value) && !python_truthy(&error_value) {
            "completed".to_string()
        } else {
            "failed".to_string()
        };
        let finished_at = wall_now();
        let db_result = self
            .db
            .update_task_result(
                task_id,
                &status,
                returncode_db,
                "",
                "",
                timed_out_db,
                error_db.as_deref(),
                Some(finished_at),
            )
            .and_then(|_| {
                self.db
                    .cleanup_old_tasks(self.config.max_completed_tasks)
                    .map(|_| ())
            })
            .and_then(|_| {
                self.db
                    .cleanup_old_sessions(self.config.max_completed_tasks)
                    .map(|_| ())
            });
        if let Err(error) = db_result {
            let mut state = self.state.lock().unwrap();
            state
                .maintenance_errors
                .insert(task_id.to_string(), format!("保存任务结果失败: {error}"));
        }
        let result_value = Value::Object(result_map);
        {
            let mut state = self.state.lock().unwrap();
            if let Some(running) = state.running.get_mut(task_id) {
                running.task.status = status;
                running.task.finished_at = Some(finished_at);
                running.task.returncode = Some(returncode_db);
                running.task.timed_out = timed_out_db;
                running.task.error = error_db;
                running.task.result = Some(result_value);
            }
            state.running.remove(task_id);
            state.idle_trackers.remove(task_id);
        }
        self.wake();
    }

    fn finish_start_failure(&self, task_id: &str, error_message: String) {
        let canceled = {
            let state = self.state.lock().unwrap();
            state
                .running
                .get(task_id)
                .is_some_and(|running| running.canceled)
        };
        let status = if canceled { "cancelled" } else { "failed" };
        let error = if canceled {
            "用户手动取消".to_string()
        } else {
            error_message
        };
        if let Err(db_error) =
            self.db
                .update_task_result(task_id, status, -1, "", "", false, Some(&error), None)
        {
            let mut state = self.state.lock().unwrap();
            state
                .maintenance_errors
                .insert(task_id.to_string(), format!("保存任务结果失败: {db_error}"));
        }
        {
            let mut state = self.state.lock().unwrap();
            state
                .pending_high
                .retain(|item| item.task.task_id != task_id);
            state
                .pending_normal
                .retain(|item| item.task.task_id != task_id);
            state.running.remove(task_id);
            state.idle_trackers.remove(task_id);
        }
        self.wake();
    }

    fn run_idle_watchdog_once(self: &Arc<Self>) -> Option<Value> {
        let (policy, epoch) = {
            let state = self.state.lock().unwrap();
            (state.idle_policy.clone(), state.idle_epoch)
        };
        if !policy.enabled {
            return None;
        }
        let refs = self.idle_snapshot();
        if refs.is_empty() {
            return None;
        }
        let sample = match catch_unwind(AssertUnwindSafe(|| self.backend.utilization())) {
            Ok(Ok(map)) => {
                let collected_mono = self.mono_now();
                let collected_wall = wall_now();
                UtilizationSample::from_backend_map(map, collected_mono, collected_wall)
            }
            Ok(Err(_)) | Err(_) => {
                self.invalidate_idle_refs(&refs, "sampling_error");
                return Some(json!({
                    "sampled": false,
                    "processed": 0,
                    "warnings": [],
                    "expired": [],
                    "error": "sampling_error",
                }));
            }
        };
        let now = self.mono_now();
        let mut warnings: Vec<(String, Value)> = Vec::new();
        let mut expired: Vec<(String, IdleGeneration, Value)> = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            if epoch != state.idle_epoch {
                return None;
            }
            let State {
                running,
                idle_trackers,
                ..
            } = &mut *state;
            for item in &refs {
                let Some(task) = running.get(&item.task_id) else {
                    idle_trackers.remove(&item.task_id);
                    continue;
                };
                if task.token != item.token
                    || !idle_eligible(task)
                    || idle_generation(task) != item.generation
                    || idle_hard_deadline_passed(&task.task, now)
                {
                    idle_trackers.remove(&item.task_id);
                    continue;
                }
                let devices = task.task.devices.clone();
                let dispatch_seq = Some(task.dispatch_seq);
                let sandbox = task.sandbox_name.clone();
                let execution_started = task.task.execution_started_mono.unwrap_or(0.0);
                let exists_match = idle_trackers.get(&item.task_id).is_some_and(|tracker| {
                    tracker.matches(execution_started, dispatch_seq, &sandbox, &devices)
                });
                if !exists_match {
                    idle_trackers.insert(
                        item.task_id.clone(),
                        IdleTracker::new(
                            item.task_id.clone(),
                            execution_started,
                            dispatch_seq,
                            sandbox,
                            devices,
                        ),
                    );
                }
                let tracker = idle_trackers.get_mut(&item.task_id).unwrap();
                let decision = tracker.observe(now, &sample, &policy);
                if decision.warning_started {
                    warnings.push((item.task_id.clone(), tracker.public(&policy, now)));
                }
                if decision.expired {
                    expired.push((
                        item.task_id.clone(),
                        item.generation.clone(),
                        tracker.public(&policy, now),
                    ));
                }
            }
        }
        for (task_id, status) in &warnings {
            let threshold = status
                .get("utilization_threshold_percent")
                .and_then(Value::as_f64)
                .unwrap_or(policy.utilization_threshold_percent);
            let observed = status
                .get("observed_idle_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let remaining = status
                .get("remaining_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let message = format!(
                "\n[neu-box] 检测到分配的加速卡持续低利用率（<= {threshold}%），任务已空闲 {observed:.0} 秒，约 {remaining:.0} 秒后将由节点策略终止 (idle_timeout)。低利用率是回收策略判据，不代表进程已死亡；如有数据等待请及时保存。\n"
            );
            logs::append_log(&self.logs_dir, task_id, &message);
        }
        let expired_ids: Vec<String> = expired
            .iter()
            .map(|(task_id, _generation, _status)| task_id.clone())
            .collect();
        for (task_id, generation, status) in expired {
            if self.claim_idle_expiry(&task_id, &generation) {
                self.schedule_idle_expiry(&task_id);
                let timeout = status
                    .get("timeout_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(policy.timeout_seconds);
                let message = format!(
                    "\n[neu-box] 分配的加速卡持续空闲达到节点上限 {timeout:.0} 秒，按策略终止任务 (idle_timeout)。\n"
                );
                logs::append_log(&self.logs_dir, &task_id, &message);
            }
        }
        Some(json!({
            "sampled": true,
            "processed": refs.len(),
            "warnings": warnings.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            "expired": expired_ids,
        }))
    }

    fn idle_snapshot(&self) -> Vec<IdleRef> {
        let mut state = self.state.lock().unwrap();
        let State {
            running,
            idle_trackers,
            ..
        } = &mut *state;
        let mut refs = Vec::new();
        let mut current_ids = HashSet::new();
        for (task_id, task) in running.iter() {
            if !idle_eligible(task) {
                if idle_trackers.contains_key(task_id)
                    && task.stop_reason == Some(StopReason::IdleTimeout)
                {
                    current_ids.insert(task_id.clone());
                } else {
                    idle_trackers.remove(task_id);
                }
                continue;
            }
            current_ids.insert(task_id.clone());
            refs.push(IdleRef {
                task_id: task_id.clone(),
                token: task.token,
                generation: idle_generation(task),
            });
        }
        idle_trackers.retain(|task_id, _| current_ids.contains(task_id));
        refs
    }

    fn invalidate_idle_refs(&self, refs: &[IdleRef], reason: &str) {
        let mut state = self.state.lock().unwrap();
        let State {
            running,
            idle_trackers,
            ..
        } = &mut *state;
        for item in refs {
            let Some(task) = running.get(&item.task_id) else {
                continue;
            };
            if task.token != item.token {
                continue;
            }
            if task.stop_reason == Some(StopReason::IdleTimeout) {
                continue;
            }
            if !idle_eligible(task) {
                continue;
            }
            let execution_started = task.task.execution_started_mono.unwrap_or(0.0);
            let dispatch_seq = Some(task.dispatch_seq);
            if let Some(tracker) = idle_trackers.get_mut(&item.task_id)
                && tracker.matches(
                    execution_started,
                    dispatch_seq,
                    &task.sandbox_name,
                    &task.task.devices,
                )
            {
                tracker.invalidate(reason);
            }
        }
    }

    fn claim_idle_expiry(&self, task_id: &str, generation: &IdleGeneration) -> bool {
        let now = self.mono_now();
        let mut state = self.state.lock().unwrap();
        let policy = state.idle_policy.clone();
        let State {
            running,
            idle_trackers,
            ..
        } = &mut *state;
        let Some(task) = running.get_mut(task_id) else {
            return false;
        };
        if !idle_eligible(task)
            || idle_generation(task) != *generation
            || task.stop_reason.is_some()
            || task.canceled
            || idle_hard_deadline_passed(&task.task, now)
        {
            return false;
        }
        let Some(tracker) = idle_trackers.get_mut(task_id) else {
            return false;
        };
        let Some(idle_since) = tracker.idle_since_mono else {
            return false;
        };
        if now - idle_since < policy.timeout_seconds {
            return false;
        }
        let Some(last_sample) = tracker.last_sample_mono else {
            return false;
        };
        if now - last_sample > policy.max_observation_gap_seconds() {
            return false;
        }
        task.stop_reason = Some(StopReason::IdleTimeout);
        task.idle_action_scheduled = true;
        task.idle_action_done = false;
        task.stop
            .store(StopReason::IdleTimeout.stop_code(), Ordering::SeqCst);
        tracker.phase = PHASE_TERMINATING.to_string();
        tracker.last_reason = Some("idle_timeout".to_string());
        true
    }

    fn schedule_idle_expiry(self: &Arc<Self>, task_id: &str) {
        let should_spawn = {
            let mut state = self.state.lock().unwrap();
            let State { running, .. } = &mut *state;
            if let Some(task) = running.get_mut(task_id) {
                if task.idle_action_started || task.idle_action_done {
                    false
                } else {
                    task.idle_action_started = true;
                    true
                }
            } else {
                false
            }
        };
        if !should_spawn {
            return;
        }
        let queue = self.clone();
        let id = task_id.to_string();
        let spawn_result = thread::Builder::new()
            .name(format!("idle-expiry-{task_id}"))
            .spawn(move || {
                queue.run_idle_expiry_action(&id);
            });
        if spawn_result.is_err() {
            let mut state = self.state.lock().unwrap();
            if let Some(task) = state.running.get_mut(task_id) {
                task.idle_action_done = true;
            }
            drop(state);
            self.cv.notify_all();
        }
    }

    fn run_idle_expiry_action(&self, task_id: &str) {
        let sandbox_name = {
            let state = self.state.lock().unwrap();
            state.running.get(task_id).and_then(|task| {
                if task.stop_reason == Some(StopReason::IdleTimeout) && !task.canceled {
                    Some(task.sandbox_name.clone())
                } else {
                    None
                }
            })
        };
        if let Some(sandbox_name) = sandbox_name {
            let result = {
                let _allocation = AllocationGuard::new(self);
                catch_unwind(AssertUnwindSafe(|| self.backend.hard_kill(&sandbox_name)))
            };
            let hard_kill_ok = matches!(result, Ok(Ok(())));
            if !hard_kill_ok {
                {
                    let mut state = self.state.lock().unwrap();
                    if let Some(task) = state.running.get_mut(task_id) {
                        task.idle_hard_kill_failed = true;
                    }
                    state
                        .maintenance_errors
                        .insert(task_id.to_string(), "idle_hard_kill_failed".to_string());
                }
                logs::append_log(
                    &self.logs_dir,
                    task_id,
                    "\n[neu-box] 空闲终止未能确认任务 scope 已清空；设备分配保留，等待现有清理/收尸路径重试 (idle_timeout;hard_kill_failed)。\n",
                );
            }
        }
        {
            let mut state = self.state.lock().unwrap();
            if let Some(task) = state.running.get_mut(task_id) {
                task.idle_action_done = true;
            }
        }
        self.cv.notify_all();
    }
}

fn remove_pending_task(state: &mut State, task_id: &str) -> Option<PendingTask> {
    if let Some(index) = state
        .pending_high
        .iter()
        .position(|item| item.task.task_id == task_id)
    {
        return Some(state.pending_high.remove(index));
    }
    if let Some(index) = state
        .pending_normal
        .iter()
        .position(|item| item.task.task_id == task_id)
    {
        return Some(state.pending_normal.remove(index));
    }
    None
}

fn snapshot_occupied(state: &State) -> (HashSet<String>, HashSet<String>) {
    let mut shared_used = HashSet::new();
    let mut exclusive_used: HashSet<String> = state.draining.iter().cloned().collect();
    for item in state.running.values() {
        for device in &item.task.devices {
            match item.task.share_mode {
                ShareMode::Shared => {
                    shared_used.insert(device.clone());
                }
                ShareMode::Exclusive => {
                    exclusive_used.insert(device.clone());
                }
            }
        }
    }
    for item in state.running_acquires.values() {
        for device in &item.devices {
            exclusive_used.insert(device.clone());
        }
    }
    (shared_used, exclusive_used)
}

fn device_order_key(device: &str) -> (i64, String) {
    let minor = device
        .split(':')
        .nth(1)
        .and_then(|part| part.parse::<i64>().ok())
        .unwrap_or(i64::MAX);
    (minor, device.to_string())
}

fn sort_devices(devices: &mut [String]) {
    devices.sort_by_key(|device| device_order_key(device));
}

fn exclusive_pool(
    free: &[String],
    shared_used: &HashSet<String>,
    exclusive_used: &HashSet<String>,
) -> Vec<String> {
    let mut pool: Vec<String> = free
        .iter()
        .filter(|device| !shared_used.contains(*device) && !exclusive_used.contains(*device))
        .cloned()
        .collect();
    sort_devices(&mut pool);
    pool
}

fn shared_pool(
    free: &[String],
    shared_used: &HashSet<String>,
    exclusive_used: &HashSet<String>,
) -> Vec<String> {
    let mut unique = HashSet::new();
    for device in free {
        if !exclusive_used.contains(device) {
            unique.insert(device.clone());
        }
    }
    for device in shared_used {
        if !exclusive_used.contains(device) {
            unique.insert(device.clone());
        }
    }
    let mut pool: Vec<String> = unique.into_iter().collect();
    sort_devices(&mut pool);
    pool
}

fn available_pool(
    task: &TaskData,
    free: &[String],
    shared_used: &HashSet<String>,
    exclusive_used: &HashSet<String>,
) -> Vec<String> {
    match task.share_mode {
        ShareMode::Shared => shared_pool(free, shared_used, exclusive_used),
        ShareMode::Exclusive => exclusive_pool(free, shared_used, exclusive_used),
    }
}

fn is_schedulable_task(task: &TaskData, available: &[String]) -> bool {
    if !task.device_ids.is_empty() {
        return task
            .device_ids
            .iter()
            .all(|device| available.iter().any(|candidate| candidate == device));
    }
    task.device_num <= 0 || available.len() as i64 >= task.device_num
}

fn needs_topology(state: &State, free: &[String]) -> bool {
    if free.is_empty() || state.pending_high.is_empty() {
        return false;
    }
    let (shared_used, exclusive_used) = snapshot_occupied(state);
    let head = &state.pending_high[0];
    let head_available = available_pool(&head.task, free, &shared_used, &exclusive_used);
    if is_schedulable_task(&head.task, &head_available) {
        return false;
    }
    let mut reserved: HashSet<&str> = HashSet::new();
    for item in &state.pending_high {
        for device in &item.task.device_ids {
            reserved.insert(device.as_str());
        }
        if item.task.device_num > 0 && item.task.device_ids.is_empty() {
            return false;
        }
    }
    if !free.iter().any(|device| reserved.contains(device.as_str())) {
        return false;
    }
    for item in &state.pending_normal {
        let available = available_pool(&item.task, free, &shared_used, &exclusive_used);
        if !is_schedulable_task(&item.task, &available) {
            continue;
        }
        if !item.task.device_ids.is_empty()
            && item
                .task
                .device_ids
                .iter()
                .any(|device| reserved.contains(device.as_str()))
        {
            continue;
        }
        if item.task.device_num > 0 {
            return true;
        }
    }
    false
}

fn idle_generation(task: &RunningTask) -> IdleGeneration {
    IdleGeneration {
        execution_started_mono: task.task.execution_started_mono,
        dispatch_seq: Some(task.dispatch_seq),
        sandbox_name: task.sandbox_name.clone(),
        devices: task.task.devices.clone(),
    }
}

fn idle_eligible(task: &RunningTask) -> bool {
    task.task.status == "running"
        && task.task.execution_started_mono.is_some()
        && !task.task.devices.is_empty()
        && !task.canceled
        && task.stop_reason.is_none()
        && !task.executor_finished
}

fn idle_hard_deadline_passed(task: &TaskData, now: f64) -> bool {
    match (task.effective_timeout_seconds, task.execution_started_mono) {
        (Some(timeout), Some(started)) => now >= started + timeout,
        _ => false,
    }
}

//! NeuBox queue and task scheduler library.
#![allow(unused_crate_dependencies)]

pub mod backend;

mod config;
mod control;
mod db;
mod http;
mod identity;
mod idle;
mod logs;
mod model;
mod scheduler;
mod settings;
mod view;
mod window;

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use config::{QueueConfig, effective_task_timeout, parse_optional_timeout_number};
use db::Database;
use identity::IdentityError;
use idle::IdleTracker;
use model::{ShareMode, StopReason, TaskData, wall_now};
use window::TrialWindow;

pub(crate) struct State {
    pub policy: config::Policy,
    pub next_policy: Option<(config::Policy, neubox_scheduler::window::WindowConfig)>,
    pub idle_policy: idle::IdlePolicy,
    pub idle_epoch: u64,
    pub watchdog: Option<std::thread::Thread>,
    pub draining: Vec<String>,
    pub paused: bool,
    pub pause_in_progress: bool,
    pub running_flag: bool,
    pub pending_high: Vec<PendingTask>,
    pub pending_normal: Vec<PendingTask>,
    pub running: HashMap<String, RunningTask>,
    pub running_acquires: HashMap<String, RunningAcquire>,
    pub sequence: i64,
    pub dispatching: usize,
    pub allocations_in_flight: usize,
    pub maintenance_errors: HashMap<String, String>,
    pub idle_trackers: HashMap<String, IdleTracker>,
    pub trial_window: TrialWindow,
    pub next_token: u64,
    pub wake_generation: u64,
}

pub(crate) struct PendingTask {
    pub task: TaskData,
    pub enqueue_seq: i64,
    pub preempt_count: u8,
}

pub(crate) struct RunningTask {
    pub enqueue_seq: i64,
    pub preempt_count: u8,
    pub preemptible: bool,
    pub token: u64,
    pub task: TaskData,
    pub dispatch_seq: i64,
    pub sandbox_name: String,
    pub stop: Arc<AtomicU8>,
    pub stop_reason: Option<StopReason>,
    pub canceled: bool,
    pub executor_finished: bool,
    pub idle_hard_kill_failed: bool,
    pub idle_action_scheduled: bool,
    pub idle_action_started: bool,
    pub idle_action_done: bool,
}

#[derive(Clone)]
pub(crate) struct RunningAcquire {
    pub request_id: String,
    pub sandbox_name: String,
    pub devices: Vec<String>,
    pub dispatch_seq: Option<i64>,
}

impl RunningAcquire {
    pub(crate) fn dispatch_seq(&self) -> Option<i64> {
        self.dispatch_seq
    }

    pub(crate) fn scheduled_release_deadline(&self, _margin: f64) -> Option<f64> {
        None
    }
}

pub struct Queue {
    pub(crate) db: Database,
    pub(crate) logs_dir: PathBuf,
    pub(crate) backend: Arc<dyn backend::Backend>,
    pub(crate) config: QueueConfig,
    pub(crate) origin: Instant,
    pub(crate) state: Mutex<State>,
    pub(crate) round: Mutex<()>,
    pub(crate) cv: Condvar,
}

pub(crate) struct AllocationGuard<'a> {
    queue: &'a Queue,
}

impl<'a> AllocationGuard<'a> {
    pub(crate) fn new(queue: &'a Queue) -> Self {
        let mut state = queue.state.lock().unwrap();
        state.allocations_in_flight += 1;
        Self { queue }
    }
}

impl Drop for AllocationGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock().unwrap();
        state.allocations_in_flight = state.allocations_in_flight.saturating_sub(1);
        drop(state);
        self.queue.cv.notify_all();
    }
}

pub(crate) enum SubmitError {
    Validation(String),
    Root(String),
    Unknown(String),
    Paused,
    Database(rusqlite::Error),
}

pub(crate) struct SubmitTask {
    pub user_id: String,
    pub command: String,
    pub cpu: i64,
    pub mem: String,
    pub device_num: i64,
    pub device_ids: Vec<String>,
    pub target: Value,
    pub est_time: i64,
    pub priority: i64,
    pub command_mode: String,
    pub command_argv: Option<Vec<String>>,
    pub share_mode: ShareMode,
    pub timeout_seconds: Option<f64>,
}

impl Queue {
    pub fn new(
        db: &Path,
        logs: &Path,
        backend: Arc<dyn backend::Backend>,
        paused: bool,
    ) -> Result<Self> {
        let config = QueueConfig::from_env()?;
        let database = Database::new(db)?;
        std::fs::create_dir_all(logs)
            .with_context(|| format!("failed to create log directory {}", logs.display()))?;
        let trial_window = TrialWindow::new(config.window);
        let queue = Queue {
            db: database,
            logs_dir: logs.to_path_buf(),
            backend,
            config: config.clone(),
            origin: Instant::now(),
            state: Mutex::new(State {
                policy: config.policy,
                next_policy: None,
                idle_policy: config.idle_policy,
                idle_epoch: 0,
                watchdog: None,
                draining: Vec::new(),
                paused,
                pause_in_progress: false,
                running_flag: false,
                pending_high: Vec::new(),
                pending_normal: Vec::new(),
                running: HashMap::new(),
                running_acquires: HashMap::new(),
                sequence: 0,
                dispatching: 0,
                allocations_in_flight: 0,
                maintenance_errors: HashMap::new(),
                idle_trackers: HashMap::new(),
                trial_window,
                next_token: 0,
                wake_generation: 0,
            }),
            round: Mutex::new(()),
            cv: Condvar::new(),
        };
        queue.recover_orphaned()?;
        queue.recover_sessions();
        Ok(queue)
    }

    pub(crate) fn mono_now(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    pub(crate) fn next_sequence(state: &mut State) -> i64 {
        state.sequence += 1;
        state.sequence
    }

    pub(crate) fn enqueue_task(&self, state: &mut State, task: TaskData, priority: i64) {
        let sequence = Self::next_sequence(state);
        let item = PendingTask {
            task,
            enqueue_seq: sequence,
            preempt_count: 0,
        };
        if state.policy.uses_priority() && priority != 0 {
            state.pending_high.push(item);
        } else {
            state.pending_normal.push(item);
        }
    }

    pub(crate) fn wake(&self) {
        {
            let mut state = self.state.lock().unwrap();
            state.wake_generation = state.wake_generation.wrapping_add(1);
        }
        self.cv.notify_all();
    }

    fn recover_orphaned(&self) -> Result<()> {
        let tasks = self.db.get_queue_tasks()?;
        let mut recovered: Vec<TaskData> = Vec::new();
        for mut task in tasks {
            if task.status == "running" {
                self.db.update_task_result(
                    &task.task_id,
                    "failed",
                    -1,
                    "",
                    "",
                    false,
                    Some("Worker 可能在执行过程中重启"),
                    None,
                )?;
                let sandbox_name = task.sandbox_name();
                if let Err(error) = self.backend.destroy(&sandbox_name) {
                    let mut state = self.state.lock().unwrap();
                    state.maintenance_errors.insert(
                        sandbox_name.clone(),
                        format!("孤儿任务 sandbox 清理异常: {error}"),
                    );
                }
                continue;
            }
            if let Err(IdentityError::Root(message)) =
                identity::require_non_root_task_user(&task.user_id, false)
            {
                self.db.update_task_result(
                    &task.task_id,
                    "failed",
                    -1,
                    "",
                    "",
                    false,
                    Some(&message),
                    None,
                )?;
                continue;
            }
            if task.timeout_metadata_version < 1 {
                let requested = task.timeout_seconds;
                let effective = effective_task_timeout(requested, self.config.node_command_timeout)
                    .map_err(anyhow::Error::msg)?;
                let _ =
                    self.db
                        .update_task_timeout_metadata(&task.task_id, requested, effective, 1);
                task.timeout_seconds = requested;
                task.effective_timeout_seconds = effective;
                task.timeout_metadata_version = 1;
            }
            task.devices.clear();
            task.execution_started_mono = None;
            task.dispatch_seq = None;
            recovered.push(task);
        }
        recovered.sort_by(|left, right| {
            // Assign global sequence numbers before splitting the priority queues.
            left.created_at_or_zero()
                .partial_cmp(&right.created_at_or_zero())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.task_id.cmp(&right.task_id))
        });
        let mut state = self.state.lock().unwrap();
        for task in recovered {
            let priority = task.priority;
            self.enqueue_task(&mut state, task, priority);
        }
        Ok(())
    }

    fn recover_sessions(&self) {
        if self.db.close_interrupted_sessions().is_err() {
            return;
        }
        let Ok(sessions) = self.db.list_active_sessions() else {
            return;
        };
        let mut recovered = Vec::new();
        for session in sessions {
            if session.state != "active" {
                continue;
            }
            let Some(name) = session.sandbox_name.clone() else {
                continue;
            };
            if !name.is_empty() {
                match self.db.get_sandbox(&name) {
                    Ok(Some(_)) => {}
                    Ok(None) => continue,
                    Err(_) => break,
                }
            } else {
                continue;
            }
            recovered.push(RunningAcquire {
                request_id: session.request_id,
                sandbox_name: name,
                devices: session.devices,
                dispatch_seq: None,
            });
        }
        let mut state = self.state.lock().unwrap();
        for record in recovered {
            state
                .running_acquires
                .insert(record.sandbox_name.clone(), record);
        }
    }

    pub(crate) fn submit_task(
        &self,
        request: SubmitTask,
    ) -> std::result::Result<String, SubmitError> {
        if let Err(error) = identity::require_non_root_task_user(&request.user_id, false) {
            return Err(match error {
                IdentityError::Root(message) => SubmitError::Root(message),
                IdentityError::Unknown(message) => SubmitError::Unknown(message),
            });
        }
        let requested_timeout = parse_optional_timeout_number(request.timeout_seconds)
            .map_err(SubmitError::Validation)?;
        let effective_timeout =
            effective_task_timeout(requested_timeout, self.config.node_command_timeout)
                .map_err(SubmitError::Validation)?;
        if request.share_mode == ShareMode::Shared && effective_timeout.is_none() {
            return Err(SubmitError::Validation(
                "shared 任务必须提供有效的硬 timeout（timeout 或节点上限）".to_string(),
            ));
        }
        if !(0..=1).contains(&request.priority) {
            return Err(SubmitError::Validation(format!(
                "priority 只能是 0（普通）或 1（赶论文）: {}",
                request.priority
            )));
        }
        if !matches!(request.command_mode.as_str(), "command" | "script" | "argv") {
            return Err(SubmitError::Validation(format!(
                "不支持的任务执行模式: {:?}",
                request.command_mode
            )));
        }
        if request.command_mode == "argv"
            && request
                .command_argv
                .as_ref()
                .is_none_or(|argv| argv.is_empty())
        {
            return Err(SubmitError::Validation(
                "argv 任务必须提供 command_argv".to_string(),
            ));
        }
        let _round = self.round.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if state.paused {
            return Err(SubmitError::Paused);
        }
        let task_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let created_at = wall_now();
        let task = TaskData {
            task_id: task_id.clone(),
            user_id: request.user_id,
            command: request.command,
            command_mode: request.command_mode,
            command_argv: request.command_argv,
            share_mode: request.share_mode,
            cpu: request.cpu,
            mem: request.mem,
            device_num: request.device_num,
            device_ids: request.device_ids,
            target: request.target,
            est_time: request.est_time,
            priority: request.priority,
            devices: Vec::new(),
            status: "queued".to_string(),
            position: 0,
            queue_position: None,
            eta: None,
            created_at: Some(created_at),
            started_at: None,
            finished_at: None,
            timeout_seconds: requested_timeout,
            effective_timeout_seconds: effective_timeout,
            timeout_metadata_version: 1,
            execution_started_at: None,
            deadline_at: None,
            execution_started_mono: None,
            dispatch_seq: None,
            returncode: None,
            timed_out: false,
            error: None,
            result: None,
        };
        self.db.insert_task(&task).map_err(SubmitError::Database)?;
        let priority = task.priority;
        self.enqueue_task(&mut state, task, priority);
        drop(state);
        drop(_round);
        self.wake();
        Ok(task_id)
    }

    pub(crate) fn count_pending_tasks(state: &State) -> usize {
        state.pending_high.len() + state.pending_normal.len()
    }

    pub(crate) fn idle_status(&self, task_id: &str) -> Option<Value> {
        let state = self.state.lock().unwrap();
        let policy = &state.idle_policy;
        if !policy.enabled {
            return None;
        }
        let tracker = state.idle_trackers.get(task_id)?;
        Some(tracker.public(policy, self.mono_now()))
    }

    pub(crate) fn idle_policy_status(&self) -> Value {
        self.state.lock().unwrap().idle_policy.status()
    }
}

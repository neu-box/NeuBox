use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::cgroup;
use crate::containers::{
    ContainerIdentity, cgroup_of, identity_alive, parent_pid, process_start_time,
    runtime_container_identity, verify_identity,
};
use crate::db::{
    CONTAINER_ACTIVE, CONTAINER_DESTROYING, Db, SANDBOX_ACTIVE, SANDBOX_CREATING,
    SANDBOX_DESTROYING, SESSION_ACTIVE, SESSION_RELEASED, SandboxRow, TaskRow,
};
use crate::docker::ContainerInfo;
use crate::error::{DockerExecutorError, NativeError, docker_error};
use crate::host::{Platform, env_text};
use crate::intents::StartIntentStore;

pub(crate) const CONTAINER_EXIT_TIMEOUT: f64 = 30.0;
pub(crate) const CONTAINER_STOP_GRACE: u32 = 10;
pub(crate) const STARTUP_CONTAINER_STOP_TIMEOUT: f64 = 15.0;
pub(crate) const CONTAINER_START_GRACE: f64 = 60.0;
const DEFAULT_KILL_TIMEOUT: Duration = Duration::from_secs(10);
const DOCKER_TIMEOUT: Duration = Duration::from_secs(10);
const DOCKER_IDENTITY_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_HISTORY_KEEP: usize = 200;

struct LockState {
    owner: Option<ThreadId>,
    depth: usize,
}

pub(crate) struct ReentrantLock {
    state: Mutex<LockState>,
    condvar: Condvar,
}

impl ReentrantLock {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(LockState {
                owner: None,
                depth: 0,
            }),
            condvar: Condvar::new(),
        }
    }

    pub(crate) fn lock(&self) -> ReentrantGuard<'_> {
        let current = thread::current().id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(owner) = state.owner {
            if owner == current {
                state.depth += 1;
                return ReentrantGuard { lock: self };
            }
            state = self.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.owner = Some(current);
        state.depth = 1;
        ReentrantGuard { lock: self }
    }
}

pub(crate) struct ReentrantGuard<'a> {
    lock: &'a ReentrantLock,
}

impl Drop for ReentrantGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.depth = state.depth.saturating_sub(1);
        if state.depth == 0 {
            state.owner = None;
            self.lock.condvar.notify_one();
        }
    }
}

pub(crate) struct FdHandles {
    // The mount-namespace fd is a deliberate pin: it keeps ns.inum alive
    // while the registration exists, even though it is only closed on drop.
    #[allow(dead_code)]
    pub(crate) mnt_fd: OwnedFd,
    pub(crate) pid_fd: OwnedFd,
}

pub struct Isolation {
    pub(crate) db: Db,
    pub(crate) platform: Arc<Platform>,
    pub(crate) lock: ReentrantLock,
    pub(crate) lifecycle_lock: ReentrantLock,
    pub(crate) container_registration_lock: ReentrantLock,
    pub(crate) container_fds: Mutex<HashMap<i64, FdHandles>>,
    pub(crate) intents: StartIntentStore,
    pending_task_recovery: Mutex<HashMap<String, TaskRow>>,
    consumed_acquires: Mutex<HashSet<String>>,
    pub(crate) recovered_once: AtomicBool,
}

impl Isolation {
    pub(crate) fn from_parts(db_path: &Path, platform: Arc<Platform>) -> Self {
        let db = Db::new(db_path);
        let intents = StartIntentStore::new(platform.clock.clone(), 10.0);
        Self {
            db,
            platform,
            lock: ReentrantLock::new(),
            lifecycle_lock: ReentrantLock::new(),
            container_registration_lock: ReentrantLock::new(),
            container_fds: Mutex::new(HashMap::new()),
            intents,
            pending_task_recovery: Mutex::new(HashMap::new()),
            consumed_acquires: Mutex::new(HashSet::new()),
            recovered_once: AtomicBool::new(false),
        }
    }

    pub(crate) fn native_run(
        &self,
        args: &[String],
    ) -> Result<crate::error::NativeOutput, NativeError> {
        self.platform.native.run(args)
    }

    fn bind_container(&self, sandbox_name: &str, mount_namespace: i64) -> Result<()> {
        let args = vec![
            "bind-container".to_string(),
            sandbox_name.to_string(),
            mount_namespace.to_string(),
        ];
        match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => Ok(()),
            Ok(output) => Err(anyhow::Error::new(docker_error(
                "sandbox_container_bind_failed",
                format!(
                    "登记容器 mnt ns {mount_namespace} 到沙盒 {sandbox_name} 失败: {}",
                    output.stderr.trim()
                ),
            ))),
            Err(err) => Err(anyhow::Error::new(docker_error(
                "sandbox_container_bind_failed",
                format!("登记容器 mnt ns {mount_namespace} 到沙盒 {sandbox_name} 失败: {err}"),
            ))),
        }
    }

    fn unbind_container(&self, mount_namespace: i64) -> Result<()> {
        if mount_namespace == 0 {
            return Ok(());
        }
        let args = vec!["unbind-container".to_string(), mount_namespace.to_string()];
        match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => Ok(()),
            Ok(output) => Err(anyhow::Error::new(docker_error(
                "sandbox_container_unbind_failed",
                format!(
                    "删除容器登记 mnt ns {mount_namespace} 失败: {}",
                    output.stderr.trim()
                ),
            ))),
            Err(err) => Err(anyhow::Error::new(docker_error(
                "sandbox_container_unbind_failed",
                format!("删除容器登记 mnt ns {mount_namespace} 失败: {err}"),
            ))),
        }
    }

    fn native_state_exists(&self, name: &str) -> bool {
        self.platform.native_state_exists(name)
    }

    pub fn create(
        &self,
        name: &str,
        cpu: i64,
        mem: &str,
        devices: &[String],
        policy_args: &[String],
    ) -> Result<()> {
        let _lock = self.lock.lock();
        let existing = self.db.get_sandbox(name)?;
        if self.platform.cgroup_path(name).is_dir() {
            if let Some(existing) = existing {
                if existing.state == SANDBOX_DESTROYING {
                    eprintln!("沙盒 '{name}' 正在销毁，拒绝复用并等待 Reaper");
                    bail!("沙盒 '{name}' 正在销毁");
                }
                eprintln!("沙盒 '{name}' 已存在，跳过创建");
                return Ok(());
            }
            eprintln!("沙盒 '{name}' 存在但没有 DB 记录，拒绝复用");
            bail!("沙盒 '{name}' 存在但没有 DB 记录");
        }
        if let Some(existing) = existing {
            if existing.state == SANDBOX_DESTROYING {
                eprintln!("沙盒 '{name}' 已在销毁，拒绝复用并等待 Reaper");
                bail!("沙盒 '{name}' 已在销毁");
            }
            self.destroy(name)
                .with_context(|| format!("沙盒 '{name}' 的旧记录无法清理，拒绝复用"))?;
        }

        let cgroup_path = self.platform.cgroup_path(name);
        self.db.insert_sandbox(
            name,
            cpu,
            mem,
            devices,
            &cgroup_path.to_string_lossy(),
            self.platform.clock.now(),
        )?;
        eprintln!("创建沙盒 '{name}' (cpu={cpu}, mem={mem}, devices={devices:?})");
        let mut args: Vec<String> = policy_args.to_vec();
        args.push("create".to_string());
        args.push(name.to_string());
        args.push(cpu.to_string());
        args.push(mem.to_string());
        args.extend(devices.iter().cloned());

        let failed_detail = match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => None,
            Ok(output) => Some(output.stderr.trim().to_string()),
            Err(err) => Some(err.to_string()),
        };
        if let Some(detail) = failed_detail {
            eprintln!("创建沙盒 '{name}' 失败: {detail}");
            if let Err(err) = self.destroy(name) {
                eprintln!("创建失败后的 sandbox '{name}' 回收异常: {err:#}");
            }
            bail!("创建沙盒 '{name}' 失败: {detail}");
        }
        eprintln!("沙盒 '{name}' native 创建成功，等待首次 join");
        Ok(())
    }

    fn join_inner(&self, name: &str, pid: i32, borrowed: bool) -> Result<()> {
        let _lock = self.lock.lock();
        let record = self.db.get_sandbox(name)?;
        let Some(record) = record else {
            bail!("加入失败: 沙盒 '{name}' 不在 DB 中");
        };
        if record.state == SANDBOX_DESTROYING {
            bail!("加入失败: 沙盒 '{name}' 正在销毁");
        }
        let origin = if borrowed {
            cgroup_of(&self.platform, i64::from(pid))
        } else {
            String::new()
        };
        let args = vec!["join".to_string(), name.to_string(), pid.to_string()];
        match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => {}
            Ok(output) => {
                bail!("加入 PID {pid} 到 '{name}' 失败: {}", output.stderr.trim());
            }
            Err(err) => bail!("加入 PID {pid} 到 '{name}' 失败: {err}"),
        }
        if !origin.is_empty() {
            self.db.set_sandbox_origin(name, i64::from(pid), &origin)?;
        }
        let pids = match cgroup::read_snapshot(&self.platform, name) {
            Ok(Some((pids, _))) => pids,
            Ok(None) => Vec::new(),
            Err(err) => {
                eprintln!("读取沙盒 '{name}' PID 快照失败，暂存 PID {pid}: {err}");
                vec![i64::from(pid)]
            }
        };
        self.db.update_sandbox_pids(name, &pids)?;
        self.db.prune_sandbox_origins(name, &pids)?;
        if record.state == SANDBOX_CREATING && !self.db.activate_sandbox(name, &pids)? {
            bail!("加入成功但 sandbox '{name}' 无法切换为 ACTIVE");
        }
        eprintln!("PID {pid} 已加入沙盒 '{name}'");
        Ok(())
    }

    pub fn join(&self, name: &str, pid: i32) -> Result<()> {
        self.join_inner(name, pid, false)
    }

    fn to_socket_reference(record: &crate::db::ContainerRow) -> String {
        if !record.container_id.is_empty() {
            record.container_id.clone()
        } else {
            record.container_ref.clone()
        }
    }

    fn hard_kill_registered_containers(&self, name: &str) -> Result<bool> {
        let records: Vec<_> = self
            .containers_of(name, true)?
            .into_iter()
            .filter(|record| !record.container_id.is_empty() || !record.container_ref.is_empty())
            .collect();
        if records.is_empty() {
            return Ok(true);
        }
        let mut ok = true;
        for record in records {
            let reference = Self::to_socket_reference(&record);
            let info = match self.platform.docker.inspect(&reference, DOCKER_TIMEOUT) {
                Ok(info) => info,
                Err(err) if err.is_not_found() => continue,
                Err(err) => {
                    eprintln!("读取容器 {reference} 失败: {err}");
                    ok = false;
                    continue;
                }
            };
            if info.running == Some(false) {
                continue;
            }
            match self
                .platform
                .docker
                .kill(&reference, "SIGKILL", DOCKER_TIMEOUT)
            {
                Ok(()) => {}
                Err(err) if err.is_not_found() => continue,
                Err(err) => {
                    eprintln!("硬杀容器 {reference} 未成功: {err}");
                }
            }
            match self.platform.docker.inspect(&reference, DOCKER_TIMEOUT) {
                Ok(after) if after.running == Some(false) => {}
                Ok(_) => {
                    eprintln!("硬杀容器 {reference} 后仍未确认停止");
                    ok = false;
                }
                Err(err) => {
                    if !err.is_not_found() {
                        eprintln!("刷新容器 {reference} 状态失败: {err}");
                    }
                    eprintln!("硬杀容器 {reference} 后仍未确认停止");
                    ok = false;
                }
            }
        }
        Ok(ok)
    }

    fn hard_kill_processes(&self, name: &str) -> Result<()> {
        cgroup::hard_kill(&self.platform, name, DEFAULT_KILL_TIMEOUT)
    }

    pub fn hard_kill(&self, name: &str) -> Result<()> {
        let (process_result, container_result) = thread::scope(|scope| {
            let process_handle = scope.spawn(|| self.hard_kill_processes(name));
            let container_handle = scope.spawn(|| self.hard_kill_registered_containers(name));
            let process_result = process_handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("cgroup hard kill thread panicked")));
            let container_result = container_handle
                .join()
                .unwrap_or_else(|_| Err(anyhow!("container hard kill thread panicked")));
            (process_result, container_result)
        });
        let mut ok = true;
        if let Err(err) = process_result {
            eprintln!("硬杀沙盒 {name} 的进程失败: {err:#}");
            ok = false;
        }
        match container_result {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("硬杀沙盒 {name} 的容器未全部完成");
                ok = false;
            }
            Err(err) => {
                eprintln!("硬杀沙盒 {name} 的容器失败: {err:#}");
                ok = false;
            }
        }
        if ok {
            Ok(())
        } else {
            bail!("硬杀沙盒 '{name}' 未全部完成")
        }
    }

    pub fn destroy(&self, name: &str) -> Result<()> {
        let record = {
            let _lock = self.lock.lock();
            let _lifecycle = self.lifecycle_lock.lock();
            let record = self.db.get_sandbox(name)?;
            if !self.platform.cgroup_path(name).is_dir()
                && record.is_none()
                && !self.native_state_exists(name)
            {
                return Ok(());
            }
            self.db.mark_sandbox_destroying(name)?;
            record
        };

        self.retire_containers_of(name).map_err(|err| {
            eprintln!("销毁沙盒 '{name}' 前收容器失败（沙盒保持 DESTROYING 待重试）: {err}");
            err
        })?;

        let _lock = self.lock.lock();
        let _lifecycle = self.lifecycle_lock.lock();
        let current_record = self.db.get_sandbox(name)?;
        let generation = |value: Option<&SandboxRow>| value.and_then(|row| row.created_at);
        if generation(current_record.as_ref()) != generation(record.as_ref()) {
            eprintln!("沙盒 '{name}' 在收容器期间已被销毁或重建，跳过 native 清理");
            return Ok(());
        }

        self.return_borrowed_pids(name)?;

        let args = vec!["destroy".to_string(), name.to_string()];
        match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => {}
            Ok(output) => {
                eprintln!("销毁沙盒 '{name}' 失败: {}", output.stderr.trim());
                bail!("销毁沙盒 '{name}' 失败: {}", output.stderr.trim());
            }
            Err(err) => {
                eprintln!("销毁沙盒 '{name}' 执行失败: {err}");
                bail!("销毁沙盒 '{name}' 执行失败: {err}");
            }
        }
        if self.platform.cgroup_path(name).is_dir() {
            eprintln!("沙盒 '{name}' cgroup 目录未清除，保留 DB 记录等待重试");
            bail!("沙盒 '{name}' cgroup 目录未清除");
        }
        self.db.delete_containers_of_sandbox(name)?;
        self.db.delete_sandbox(name)?;
        eprintln!("沙盒 '{name}' 已销毁");
        Ok(())
    }

    pub fn release_container(&self, mount_namespace: u64) -> Result<()> {
        self.release_container_inner(mount_namespace as i64, None, None, None, None)
    }

    pub(crate) fn release_container_inner(
        &self,
        mount_namespace: i64,
        expected_sandbox_name: Option<&str>,
        expected_container_id: Option<&str>,
        expected_init_host_pid: Option<i64>,
        expected_init_start_time: Option<i64>,
    ) -> Result<()> {
        let _lock = self.lock.lock();
        let _registration = self.container_registration_lock.lock();
        if mount_namespace == 0 {
            return Ok(());
        }
        let record = self.db.get_container(mount_namespace)?;
        if let Some(record) = record {
            if let Some(expected) = expected_sandbox_name
                && record.sandbox_name != expected
            {
                return Ok(());
            }
            if let Some(expected) = expected_container_id
                && record.container_id != expected
            {
                return Ok(());
            }
            if let Some(expected) = expected_init_host_pid
                && record.init_host_pid != expected
            {
                return Ok(());
            }
            if let Some(expected) = expected_init_start_time
                && record.init_start_time != expected
            {
                return Ok(());
            }
            self.unbind_container(mount_namespace)?;
            self.db.delete_container(mount_namespace)?;
        }
        self.close_container_handles(mount_namespace);
        Ok(())
    }

    fn close_container_handles(&self, mount_namespace: i64) {
        let _lock = self.lock.lock();
        let handles = {
            let mut fds = self
                .container_fds
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            fds.remove(&mount_namespace)
        };
        drop(handles);
    }

    fn fd_readable(&self, raw_fd: i32) -> bool {
        self.platform.poller.readable(raw_fd)
    }

    pub(crate) fn container_alive(&self, record: &crate::db::ContainerRow) -> bool {
        let fd = {
            let fds = self
                .container_fds
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            fds.get(&record.mount_namespace)
                .map(|handles| handles.pid_fd.as_raw_fd())
        };
        if let Some(raw_fd) = fd {
            return !self.fd_readable(raw_fd);
        }
        identity_alive(
            &self.platform,
            record.init_host_pid,
            record.init_start_time,
            record.mount_namespace as u64,
        )
    }

    pub(crate) fn containers_of(
        &self,
        sandbox_name: &str,
        alive_only: bool,
    ) -> Result<Vec<crate::db::ContainerRow>> {
        let records = self.db.list_containers(Some(sandbox_name))?;
        if !alive_only {
            return Ok(records);
        }
        Ok(records
            .into_iter()
            .filter(|record| self.container_alive(record))
            .collect())
    }

    fn stop_container(&self, container_ref: &str) -> bool {
        match self.platform.docker.inspect(container_ref, DOCKER_TIMEOUT) {
            Ok(_) => {}
            Err(err) if err.is_not_found() => return true,
            Err(err) if err.code() == "docker_unavailable" => {
                eprintln!("停容器 {container_ref} 失败（docker 不可用）: {err}");
                return false;
            }
            Err(err) => {
                eprintln!("取容器 {container_ref} 失败: {err}");
                return false;
            }
        }
        let stop_timeout = Duration::from_secs(u64::from(CONTAINER_STOP_GRACE) + 15);
        match self
            .platform
            .docker
            .stop(container_ref, CONTAINER_STOP_GRACE, stop_timeout)
        {
            Ok(()) => true,
            Err(err) if err.is_not_found() => true,
            Err(stop_err) => {
                eprintln!("停容器 {container_ref} 失败，改用 kill: {stop_err}");
                match self
                    .platform
                    .docker
                    .kill(container_ref, "SIGKILL", DOCKER_TIMEOUT)
                {
                    Ok(()) => true,
                    Err(err) if err.is_not_found() => true,
                    Err(err) => {
                        eprintln!("kill 容器 {container_ref} 失败: {err}");
                        false
                    }
                }
            }
        }
    }

    fn parse_docker_timestamp(value: &str) -> Option<f64> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(parsed) =
            time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
        {
            return Some(parsed.unix_timestamp_nanos() as f64 / 1_000_000_000.0);
        }
        trimmed
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
    }

    fn container_starting(&self, container: &ContainerInfo) -> bool {
        let Some(created) = container.created.as_deref() else {
            return false;
        };
        let Some(timestamp) = Self::parse_docker_timestamp(created) else {
            return false;
        };
        self.platform.clock.now() - timestamp < CONTAINER_START_GRACE
    }

    fn remove_docker_containers_for_sandbox(
        &self,
        sandbox_name: &str,
        keep_refs: &HashSet<String>,
    ) -> Result<Option<usize>> {
        let record = self.db.get_sandbox(sandbox_name)?;
        let records = self.db.list_containers(Some(sandbox_name))?;
        if record.is_some() && records.is_empty() {
            return Ok(Some(0));
        }
        let label_filter = format!("neu-box.sandbox={sandbox_name}");
        let containers = match self
            .platform
            .docker
            .list(Some(&label_filter), DOCKER_TIMEOUT)
        {
            Ok(containers) => containers,
            Err(err) => {
                if err.code() == "docker_unavailable" {
                    eprintln!("恢复时无法连接 Docker，保留 sandbox {sandbox_name} 等待重试: {err}");
                } else {
                    eprintln!("恢复时扫描 sandbox {sandbox_name} 的 Docker 容器失败: {err}");
                }
                return Ok(None);
            }
        };
        let mut stopped = 0usize;
        let mut failed = false;
        let mut starting = false;
        for container in containers {
            let reference = if !container.id.is_empty() {
                container.id.clone()
            } else {
                container.name.clone()
            };
            if keep_refs.contains(&container.id) || keep_refs.contains(&container.name) {
                continue;
            }
            if self.container_starting(&container) {
                starting = true;
                eprintln!("sandbox {sandbox_name} 的容器 {reference} 仍在启动窗口内，延后销毁");
                continue;
            }
            if container.status == "running" {
                if !self.stop_container(&reference) {
                    failed = true;
                } else {
                    stopped += 1;
                }
            }
        }
        if failed || starting {
            Ok(None)
        } else {
            Ok(Some(stopped))
        }
    }

    fn reap_orphan_labelled_containers(&self) -> Result<Option<usize>> {
        self.db.ensure_connections_ready()?;
        let containers = match self
            .platform
            .docker
            .list(Some("neu-box.sandbox"), DOCKER_TIMEOUT)
        {
            Ok(containers) => containers,
            Err(err) => {
                if err.code() == "docker_unavailable" {
                    eprintln!("清扫无主容器时无法连接 Docker，下一轮重试: {err}");
                } else {
                    eprintln!("清扫无主容器时列出 Docker 容器失败: {err}");
                }
                return Ok(None);
            }
        };
        let mut stopped = 0usize;
        let mut incomplete = false;
        for container in containers {
            let Some(label) = container
                .labels
                .get("neu-box.sandbox")
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
            else {
                incomplete = true;
                eprintln!(
                    "容器 {} 带 label 却读不出沙盒名，跳过清扫",
                    if container.id.is_empty() {
                        &container.name
                    } else {
                        &container.id
                    }
                );
                continue;
            };
            match self.db.get_sandbox(label) {
                Ok(Some(_)) => continue,
                Ok(None) => {}
                Err(err) => {
                    eprintln!("清扫无主容器时读取沙盒 {label} 失败: {err}");
                    incomplete = true;
                    continue;
                }
            }
            if self.container_starting(&container) {
                incomplete = true;
                eprintln!(
                    "无主容器 {}（原沙盒 {label}）仍在启动窗口内，延后清扫",
                    if container.id.is_empty() {
                        &container.name
                    } else {
                        &container.id
                    }
                );
                continue;
            }
            if container.status != "running" {
                continue;
            }
            let reference = if !container.id.is_empty() {
                container.id.clone()
            } else {
                container.name.clone()
            };
            if !self.stop_container(&reference) {
                incomplete = true;
                continue;
            }
            stopped += 1;
            eprintln!("停掉无主容器 {reference}（原沙盒 {label}，记录已不存在；容器保留）");
        }
        if incomplete {
            Ok(None)
        } else {
            Ok(Some(stopped))
        }
    }

    fn await_container_exit(
        &self,
        records: &[crate::db::ContainerRow],
    ) -> Result<(), DockerExecutorError> {
        let deadline = self.platform.clock.monotonic() + CONTAINER_EXIT_TIMEOUT;
        loop {
            let pending: Vec<&crate::db::ContainerRow> = records
                .iter()
                .filter(|record| self.container_alive(record))
                .collect();
            if pending.is_empty() {
                return Ok(());
            }
            let remaining = deadline - self.platform.clock.monotonic();
            if remaining <= 0.0 {
                let mut namespaces: Vec<i64> = pending
                    .iter()
                    .map(|record| record.mount_namespace)
                    .collect();
                namespaces.sort_unstable();
                return Err(docker_error(
                    "docker_container_exit_timeout",
                    format!(
                        "容器未在 {:.0}s 内退出，沙盒保持原状等待重试: {:?}",
                        CONTAINER_EXIT_TIMEOUT, namespaces
                    ),
                ));
            }
            let mut fds = Vec::new();
            {
                let handles = self
                    .container_fds
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                for record in &pending {
                    if let Some(handle) = handles.get(&record.mount_namespace) {
                        fds.push(handle.pid_fd.as_raw_fd());
                    }
                }
            }
            if !fds.is_empty() {
                let wait_for =
                    Duration::from_secs_f64(remaining.min(1.0)).max(Duration::from_millis(1));
                match self.platform.poller.wait(&fds, wait_for) {
                    Ok(0) => {
                        let left = deadline - self.platform.clock.monotonic();
                        if left > 0.0 {
                            self.platform
                                .clock
                                .sleep(Duration::from_secs_f64(left.min(0.2)));
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!("等待容器退出事件失败: {err}");
                        let left = deadline - self.platform.clock.monotonic();
                        if left > 0.0 {
                            self.platform
                                .clock
                                .sleep(Duration::from_secs_f64(left.min(0.2)));
                        }
                    }
                }
            } else {
                self.platform
                    .clock
                    .sleep(Duration::from_secs_f64(remaining.min(0.2)));
            }
        }
    }

    fn retire_containers_of(&self, sandbox_name: &str) -> Result<()> {
        let records = self.db.list_containers(Some(sandbox_name))?;
        let keep_refs: HashSet<String> = records
            .iter()
            .flat_map(|record| [record.container_ref.clone(), record.container_id.clone()])
            .filter(|value| !value.is_empty())
            .collect();
        if self
            .remove_docker_containers_for_sandbox(sandbox_name, &keep_refs)?
            .is_none()
        {
            return Err(anyhow::Error::new(docker_error(
                "docker_container_cleanup_failed",
                format!(
                    "无法完整扫描或清理 sandbox {sandbox_name} 的 Docker 容器（含仍在启动窗口内的容器）"
                ),
            )));
        }
        if records.is_empty() {
            return Ok(());
        }
        for record in &records {
            self.unbind_container(record.mount_namespace)?;
        }
        let await_result = thread::scope(|scope| {
            let handles: Vec<_> = records
                .iter()
                .map(|record| {
                    let reference = record.container_ref.clone();
                    scope.spawn(move || {
                        let _ = self.stop_container(&reference);
                    })
                })
                .collect();
            let await_result = self.await_container_exit(&records);
            for handle in handles {
                let _ = handle.join();
            }
            await_result
        });
        if let Err(err) = await_result {
            return Err(anyhow::Error::new(err));
        }
        for record in records {
            self.db.delete_container(record.mount_namespace)?;
            self.close_container_handles(record.mount_namespace);
        }
        Ok(())
    }

    fn return_borrowed_pids(&self, sandbox_name: &str) -> Result<()> {
        let Some(record) = self.db.get_sandbox(sandbox_name)? else {
            return Ok(());
        };
        let origins = record.origins.clone();
        if origins.is_empty() {
            return Ok(());
        }
        let stored_pids = record.pids();
        let pids = match cgroup::read_snapshot(&self.platform, sandbox_name) {
            Ok(Some((pids, _))) => {
                self.db.update_sandbox_pids(sandbox_name, &pids)?;
                pids
            }
            Ok(None) => stored_pids,
            Err(err) => {
                eprintln!("读取沙盒 '{sandbox_name}' 的进程快照失败，按 DB 记录迁回: {err}");
                stored_pids
            }
        };
        for pid in pids {
            if let Some(origin) = origins.get(&pid.to_string())
                && !origin.is_empty()
                && cgroup::move_pid(&self.platform, pid, origin)
            {
                eprintln!("PID {pid} 已从沙盒 '{sandbox_name}' 迁回 {origin}");
            }
        }
        Ok(())
    }

    pub(crate) fn evacuate_caller(&self, sandbox_name: &str, pid: i64) -> bool {
        if pid <= 1 {
            return false;
        }
        let record = match self.db.get_sandbox(sandbox_name) {
            Ok(Some(record)) => record,
            Ok(None) => return false,
            Err(err) => {
                eprintln!("读取沙盒 '{sandbox_name}' 失败: {err}");
                return false;
            }
        };
        if record.origins.is_empty() {
            return false;
        }
        let snapshot = match cgroup::read_snapshot(&self.platform, sandbox_name) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return false,
            Err(err) => {
                eprintln!(
                    "释放前读取沙盒 '{sandbox_name}' 的进程快照失败，不搬调用方 {pid}: {err}"
                );
                return false;
            }
        };
        if !snapshot.0.contains(&pid) {
            return false;
        }
        let destination = if let Some(value) = record.origins.get(&pid.to_string()) {
            Some(value.clone())
        } else {
            let parent = parent_pid(&self.platform, pid);
            if parent > 0 {
                record.origins.get(&parent.to_string()).cloned()
            } else {
                None
            }
        };
        let Some(destination) = destination else {
            eprintln!(
                "调用方 PID {pid} 在沙盒 '{sandbox_name}' 里，但它和父进程都没有 origin，不搬（会被销毁流程收掉）"
            );
            return false;
        };
        if !cgroup::move_pid(&self.platform, pid, &destination) {
            eprintln!("把调用方 PID {pid} 从沙盒 '{sandbox_name}' 搬回 {destination} 失败");
            return false;
        }
        eprintln!(
            "调用方 PID {pid} 已从沙盒 '{sandbox_name}' 搬回 {destination}（它自己发起的 release）"
        );
        true
    }

    fn wait_container_stopped(&self, record: &crate::db::ContainerRow, timeout: f64) -> bool {
        let deadline = self.platform.clock.monotonic() + timeout;
        loop {
            if !self.container_alive(record) {
                return true;
            }
            if self.platform.clock.monotonic() >= deadline {
                return false;
            }
            self.platform.clock.sleep(Duration::from_millis(250));
        }
    }

    pub(crate) fn reconcile_containers(&self) -> Result<usize> {
        let mut removed = 0usize;
        for record in self.db.list_containers(None)? {
            if self.container_alive(&record) {
                continue;
            }
            match self.release_container_inner(record.mount_namespace, None, None, None, None) {
                Ok(()) => {
                    removed += 1;
                    eprintln!(
                        "回收容器归属: {} (mnt ns {}, 沙盒 {})",
                        record.container_ref, record.mount_namespace, record.sandbox_name
                    );
                }
                Err(err) => {
                    eprintln!(
                        "回收容器归属失败，保留记录等待重试: mnt ns {}: {err:#}",
                        record.mount_namespace
                    );
                }
            }
        }
        Ok(removed)
    }

    pub(crate) fn retire_containers_on_startup(&self) -> Result<usize> {
        let mut retired = 0usize;
        for record in self.db.list_containers(None)? {
            if self.container_alive(&record) {
                if !self.stop_container(&record.container_ref) {
                    eprintln!(
                        "重启对账: 容器 {} 的 stop 没做成（dockerd 不可用？），保留登记等下一轮",
                        record.container_ref
                    );
                    continue;
                }
                if !self.wait_container_stopped(&record, STARTUP_CONTAINER_STOP_TIMEOUT) {
                    eprintln!(
                        "重启对账: 容器 {} 没在 {:.0}s 内停下，保留登记等下一轮",
                        record.container_ref, STARTUP_CONTAINER_STOP_TIMEOUT
                    );
                    continue;
                }
            }
            match self.release_container_inner(record.mount_namespace, None, None, None, None) {
                Ok(()) => {
                    retired += 1;
                    eprintln!(
                        "重启对账: 撤掉容器归属 {} (mnt ns {}, 沙盒 {})",
                        record.container_ref, record.mount_namespace, record.sandbox_name
                    );
                }
                Err(err) => {
                    eprintln!(
                        "重启对账: 撤容器归属失败，保留记录等待重试: mnt ns {}: {err:#}",
                        record.mount_namespace
                    );
                }
            }
        }
        Ok(retired)
    }

    pub fn recover(&self) -> Result<()> {
        self.db.ensure_connections_ready()?;
        let running_task_names: HashMap<String, TaskRow> = match self.db.list_running_tasks() {
            Ok(tasks) => tasks
                .into_iter()
                .map(|task| (format!("sbx_{}_{}.slice", task.user_id, task.task_id), task))
                .collect(),
            Err(err) => {
                eprintln!("恢复时读取 running task 失败，保留 sandbox 待重试: {err:#}");
                HashMap::new()
            }
        };
        let record_list = self.db.list_sandboxes()?;
        let names: Vec<String> = record_list
            .iter()
            .map(|record| record.name.clone())
            .collect();
        let records: HashMap<String, SandboxRow> = record_list
            .into_iter()
            .map(|record| (record.name.clone(), record))
            .collect();
        for name in &names {
            let record = records.get(name);
            if let Some(task) = running_task_names.get(name) {
                eprintln!("恢复: 清理 Worker 崩溃遗留的命令 sandbox '{name}'");
                let keep_refs = HashSet::new();
                match self.remove_docker_containers_for_sandbox(name, &keep_refs) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        eprintln!(
                            "恢复: sandbox '{name}' 的 Docker 容器未能完整回收，保留记录等待重试"
                        );
                        self.pending_task_recovery
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name.clone(), task.clone());
                        continue;
                    }
                    Err(err) => {
                        eprintln!(
                            "恢复: sandbox '{name}' 的 Docker 容器未能完整回收，保留记录等待重试: {err:#}"
                        );
                        self.pending_task_recovery
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(name.clone(), task.clone());
                        continue;
                    }
                }
                if let Err(err) = self.destroy(name) {
                    eprintln!(
                        "恢复: 命令 sandbox '{name}' 清理失败，保留记录等待 Reaper 重试: {err:#}"
                    );
                }
                continue;
            }
            if let Some(record) = record
                && record.state == SANDBOX_CREATING
            {
                if self.platform.cgroup_path(name).is_dir() {
                    match cgroup::read_snapshot(&self.platform, name) {
                        Err(err) => {
                            eprintln!("恢复: 读取 sandbox '{name}' 状态失败: {err}");
                            continue;
                        }
                        Ok(None) => {
                            if let Err(err) = self.destroy(name) {
                                eprintln!(
                                    "恢复: CREATING sandbox '{name}' 清理失败，保留记录等待 Reaper 重试: {err:#}"
                                );
                            }
                            continue;
                        }
                        Ok(Some((_pids, populated))) => {
                            if !populated {
                                eprintln!("恢复: 空 CREATING sandbox '{name}'，清理记录");
                                if let Err(err) = self.destroy(name) {
                                    eprintln!(
                                        "恢复: sandbox '{name}' 清理失败，保留记录等待 Reaper 重试: {err:#}"
                                    );
                                }
                            } else {
                                match self.db.activate_sandbox(name, &_pids) {
                                    Ok(true) => {
                                        eprintln!(
                                            "恢复: populated sandbox '{name}' 从 CREATING 接管为 ACTIVE"
                                        );
                                    }
                                    Ok(false) => {
                                        eprintln!(
                                            "恢复: sandbox '{name}' 激活状态写入失败，保留记录等待重试"
                                        );
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "恢复: sandbox '{name}' 激活状态写入失败，保留记录等待重试: {err:#}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                } else {
                    eprintln!("恢复: CREATING sandbox '{name}' 的 cgroup 已不存在，清理记录");
                    if let Err(err) = self.destroy(name) {
                        eprintln!(
                            "恢复: sandbox '{name}' 清理失败，保留记录等待 Reaper 重试: {err:#}"
                        );
                    }
                }
                continue;
            }
            if !self.platform.cgroup_path(name).is_dir() {
                eprintln!("恢复: 沙盒 '{name}' 的 cgroup 已不存在，清理设备预留");
                if let Err(err) = self.destroy(name) {
                    eprintln!("恢复: 沙盒 '{name}' 清理失败，保留记录等待 Reaper 重试: {err:#}");
                }
            } else {
                eprintln!("恢复: 沙盒 '{name}' 仍存活");
            }
        }
        let orphans = self.reap_orphan_labelled_containers()?;
        if let Some(count) = orphans
            && count > 0
        {
            eprintln!("恢复: 收掉 {count} 个无主容器");
        }
        self.reconcile_containers()?;
        self.retire_containers_on_startup()?;
        let now = self.platform.clock.now();
        let closed = self.db.close_interrupted_sessions(now)?;
        if closed > 0 {
            eprintln!("恢复: 标记 {closed} 条中断的 acquire 会话");
        }
        let cleaned_sessions = self.db.cleanup_old_sessions(SESSION_HISTORY_KEEP)?;
        if cleaned_sessions > 0 {
            eprintln!("恢复: 清理 {cleaned_sessions} 条旧 acquire 会话");
        }
        self.recovered_once.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn list_sandboxes_via_native(&self, strict: bool) -> Vec<String> {
        let filesystem_names = || -> Vec<String> {
            let mut names = std::collections::BTreeSet::new();
            let Ok(entries) = std::fs::read_dir(&self.platform.cgroup_root) else {
                return Vec::new();
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if !file_type.is_dir() {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(text) = file_name.to_str() else {
                    continue;
                };
                let Some(candidate) = text.strip_prefix("sandbox_") else {
                    continue;
                };
                if candidate.starts_with("sbx_") && candidate.ends_with(".slice") {
                    names.insert(candidate.to_string());
                }
            }
            names.into_iter().collect()
        };
        let args = vec!["list".to_string()];
        match self.native_run(&args) {
            Ok(output) if output.returncode == 0 => {
                let mut names: std::collections::BTreeSet<String> = output
                    .stdout
                    .trim()
                    .split('\n')
                    .filter(|line| !line.is_empty() && *line != "(无)")
                    .map(|line| line.to_string())
                    .collect();
                for name in filesystem_names() {
                    names.insert(name);
                }
                names.into_iter().collect()
            }
            Ok(output) => {
                eprintln!("native sandbox list 失败: {}", output.stderr.trim());
                let _ = strict;
                filesystem_names()
            }
            Err(err) => {
                eprintln!("native sandbox list 执行失败: {err}");
                let _ = strict;
                filesystem_names()
            }
        }
    }

    pub(crate) fn list_sandboxes(&self) -> Result<Vec<String>> {
        Ok(self
            .db
            .list_sandboxes()?
            .into_iter()
            .map(|record| record.name)
            .collect())
    }

    pub fn lifecycle_status(&self) -> Value {
        let records = match self.db.list_sandboxes() {
            Ok(records) => records,
            Err(err) => {
                eprintln!("读取沙盒状态失败: {err:#}");
                return Value::Null;
            }
        };
        let db_names: HashSet<String> = records.iter().map(|record| record.name.clone()).collect();
        let fs_names: HashSet<String> = self.list_sandboxes_via_native(false).into_iter().collect();
        let mut residuals: Vec<String> = db_names.union(&fs_names).cloned().collect();
        residuals.sort();
        let mut active = 0u64;
        let mut creating = 0u64;
        let mut destroying = 0u64;
        for record in &records {
            match record.state.as_str() {
                SANDBOX_ACTIVE => active += 1,
                SANDBOX_CREATING => creating += 1,
                SANDBOX_DESTROYING => destroying += 1,
                _ => {}
            }
        }
        json!({
            "active": active,
            "creating": creating,
            "destroying": destroying,
            "residuals": residuals,
        })
    }

    fn read_reaper_interval(&self) -> Result<u64> {
        let raw = env_text("NEU_BOX_SANDBOX_REAPER_INTERVAL", "30");
        let parsed: i64 = raw.parse().with_context(|| {
            format!("NEU_BOX_SANDBOX_REAPER_INTERVAL 必须是整数，实际为 {raw:?}")
        })?;
        Ok((parsed.max(1)) as u64)
    }

    pub fn reap(&self) -> Result<()> {
        self.db.ensure_connections_ready()?;
        let interval = self.read_reaper_interval()?;
        let mut cleaned = 0usize;
        {
            let _lock = self.lock.lock();
            let sandbox_names = self.list_sandboxes()?;
            let pending_names: Vec<String> = self
                .pending_task_recovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .cloned()
                .collect();
            for name in pending_names {
                if !sandbox_names.contains(&name) {
                    self.pending_task_recovery
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&name);
                    continue;
                }
                let keep_refs = HashSet::new();
                match self.remove_docker_containers_for_sandbox(&name, &keep_refs) {
                    Ok(Some(_)) => {}
                    _ => continue,
                }
                match self.destroy(&name) {
                    Ok(()) => {
                        self.pending_task_recovery
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&name);
                        cleaned += 1;
                    }
                    Err(err) => {
                        eprintln!("恢复重试: 清理 sandbox '{name}' 失败: {err:#}");
                    }
                }
            }

            for name in &sandbox_names {
                let Some(record) = self.db.get_sandbox(name)? else {
                    continue;
                };
                if record.state == SANDBOX_DESTROYING {
                    if self.destroy(name).is_ok() {
                        cleaned += 1;
                    }
                    continue;
                }
                if record.state == SANDBOX_CREATING {
                    continue;
                }
                if !self.containers_of(name, true)?.is_empty() {
                    continue;
                }
                let snapshot = match cgroup::read_snapshot(&self.platform, name) {
                    Ok(snapshot) => snapshot,
                    Err(err) => {
                        eprintln!("收尸无法读取沙盒 '{name}' 的 cgroup 状态，将重试: {err}");
                        continue;
                    }
                };
                let Some((pids, populated)) = snapshot else {
                    eprintln!("清理残留沙盒记录 '{name}' (cgroup 已不存在)");
                    if self.destroy(name).is_ok() {
                        cleaned += 1;
                    }
                    continue;
                };
                if record.pids() != pids {
                    self.db.update_sandbox_pids(name, &pids)?;
                }
                if populated {
                    continue;
                }
                let created_at = record.created_at.unwrap_or(0.0);
                if self.platform.clock.now() - created_at < interval as f64 {
                    continue;
                }
                match cgroup::read_snapshot(&self.platform, name) {
                    Ok(Some((confirmed_pids, confirmed_populated))) => {
                        if confirmed_pids != pids {
                            self.db.update_sandbox_pids(name, &confirmed_pids)?;
                        }
                        if confirmed_populated {
                            continue;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        eprintln!("收尸二次确认沙盒 '{name}' 失败，将重试: {err}");
                        continue;
                    }
                }
                eprintln!("清理空沙盒 '{name}' (cgroup 层级无进程)");
                if self.destroy(name).is_ok() {
                    cleaned += 1;
                }
            }

            let db_names: HashSet<String> = self.list_sandboxes()?.into_iter().collect();
            let fs_names: HashSet<String> =
                self.list_sandboxes_via_native(false).into_iter().collect();
            let mut orphans: Vec<String> = fs_names.difference(&db_names).cloned().collect();
            orphans.sort();
            let mut orphan_cleaned = Vec::new();
            for name in &orphans {
                eprintln!("清理文件系统孤儿沙盒 '{name}' (DB 无记录)");
                if self.destroy(name).is_ok() {
                    cleaned += 1;
                    orphan_cleaned.push(name.clone());
                }
            }
            if !orphans.is_empty() {
                let remaining: Vec<String> = orphans
                    .iter()
                    .filter(|name| !orphan_cleaned.contains(name))
                    .cloned()
                    .collect();
                eprintln!("文件系统孤儿清理完成: 成功={orphan_cleaned:?}, 待重试={remaining:?}");
            }
        }
        let orphans = self.reap_orphan_labelled_containers()?;
        if let Some(count) = orphans
            && count > 0
        {
            eprintln!("收尸: 收掉 {count} 个无主容器");
        }
        cleaned += self.reconcile_containers()?;
        eprintln!("本轮收尸完成: 清理={cleaned}");
        Ok(())
    }

    fn open_container_handles(
        &self,
        init_host_pid: i64,
    ) -> Result<(OwnedFd, u64, OwnedFd), DockerExecutorError> {
        let path = self.platform.proc_pid_path(init_host_pid, "ns/mnt");
        let file = File::open(&path).map_err(|err| {
            docker_error(
                "docker_container_pid_invalid",
                format!("无法打开容器 PID {init_host_pid} 的 mount namespace: {err}"),
            )
        })?;
        let metadata = file.metadata().map_err(|err| {
            docker_error(
                "docker_container_pid_invalid",
                format!("无法监听容器 PID {init_host_pid}: {err}"),
            )
        })?;
        use std::os::unix::fs::MetadataExt;
        let mount_namespace = metadata.ino();
        let pid_fd = self.platform.pidfd.open(init_host_pid).map_err(|err| {
            docker_error(
                "docker_container_pid_invalid",
                format!("无法监听容器 PID {init_host_pid}: {err}"),
            )
        })?;
        let mnt_fd: OwnedFd = file.into();
        Ok((mnt_fd, mount_namespace, pid_fd))
    }

    pub(crate) fn register_runtime_container(
        &self,
        sandbox_name: &str,
        identity: &ContainerIdentity,
    ) -> Result<(crate::db::ContainerRow, bool)> {
        let _lock = self.lock.lock();
        let _lifecycle = self.lifecycle_lock.lock();
        let _registration = self.container_registration_lock.lock();
        let sandbox = self.db.get_sandbox(sandbox_name)?;
        let Some(sandbox) = sandbox else {
            return Err(anyhow::Error::new(docker_error(
                "sandbox_not_found",
                format!("沙盒 {sandbox_name} 不存在"),
            )));
        };
        if sandbox.state == SANDBOX_DESTROYING {
            return Err(anyhow::Error::new(docker_error(
                "sandbox_not_active",
                format!("沙盒 {sandbox_name} 当前不可用"),
            )));
        }
        if sandbox.state == SANDBOX_CREATING {
            self.promote_on_registration(sandbox_name, &sandbox)?;
        }
        let existing = self.db.get_container(identity.mount_namespace as i64)?;
        if let Some(existing) = existing {
            if existing.container_id == identity.container_id {
                if existing.sandbox_name != sandbox_name {
                    eprintln!(
                        "容器 {}（mnt ns {}）已绑在沙盒 '{}'，忽略本次登记报上来的 '{}'",
                        identity.container_ref,
                        identity.mount_namespace,
                        existing.sandbox_name,
                        sandbox_name
                    );
                }
                return Ok((existing, false));
            }
            return Err(anyhow::Error::new(docker_error(
                "docker_container_registered_elsewhere",
                format!(
                    "容器 mnt ns {} 已登记在沙盒 {}",
                    identity.mount_namespace, existing.sandbox_name
                ),
            )));
        }
        let record = self.register_container_if_free(sandbox_name, identity)?;
        Ok((record, true))
    }

    fn promote_on_registration(&self, sandbox_name: &str, sandbox: &SandboxRow) -> Result<()> {
        let pids = sandbox.pids();
        if self.db.activate_sandbox(sandbox_name, &pids)? {
            eprintln!("沙盒 '{sandbox_name}' 由容器登记推入 ACTIVE（登记即 join）");
            return Ok(());
        }
        let current = self.db.get_sandbox(sandbox_name)?;
        if current.as_ref().map(|row| row.state.as_str()) == Some(SANDBOX_ACTIVE) {
            return Ok(());
        }
        Err(anyhow::Error::new(docker_error(
            "sandbox_not_active",
            format!("沙盒 {sandbox_name} 当前不可用"),
        )))
    }

    fn register_container_if_free(
        &self,
        sandbox_name: &str,
        identity: &ContainerIdentity,
    ) -> Result<crate::db::ContainerRow> {
        let _lock = self.lock.lock();
        let _registration = self.container_registration_lock.lock();
        let sandbox = self.db.get_sandbox(sandbox_name)?;
        if sandbox
            .as_ref()
            .map(|row| row.state == SANDBOX_DESTROYING)
            .unwrap_or(true)
        {
            return Err(anyhow::Error::new(docker_error(
                "sandbox_not_active",
                format!("沙盒 {sandbox_name} 当前不可用"),
            )));
        }
        if let Some(existing) = self.db.get_container(identity.mount_namespace as i64)? {
            let code = if existing.sandbox_name != sandbox_name {
                "docker_container_registered_elsewhere"
            } else {
                "docker_container_already_registered"
            };
            return Err(anyhow::Error::new(docker_error(
                code,
                format!(
                    "容器 mnt ns {} 已登记在沙盒 {}",
                    identity.mount_namespace, existing.sandbox_name
                ),
            )));
        }
        self.register_container(sandbox_name, identity)
    }

    pub(crate) fn register_container(
        &self,
        sandbox_name: &str,
        identity: &ContainerIdentity,
    ) -> Result<crate::db::ContainerRow> {
        let (mnt_fd, mount_namespace, pid_fd) = self
            .open_container_handles(identity.init_host_pid)
            .map_err(anyhow::Error::new)?;
        let bind_result = (|| -> Result<()> {
            verify_identity(&self.platform, identity).map_err(anyhow::Error::new)?;
            if mount_namespace != identity.mount_namespace {
                return Err(anyhow::Error::new(docker_error(
                    "docker_container_changed",
                    format!(
                        "容器 {} 的 mount namespace 在登记前后发生变化: {} != {}",
                        identity.container_ref, mount_namespace, identity.mount_namespace
                    ),
                )));
            }
            let write_ns = mount_namespace as i64;
            let rename = identity.mount_namespace as i64;
            self.bind_container(sandbox_name, write_ns.max(rename))?;
            Ok(())
        })();
        if let Err(err) = bind_result {
            drop(pid_fd);
            drop(mnt_fd);
            return Err(err);
        }
        let created_at = self.platform.clock.now();
        if let Err(err) = self.db.insert_container(
            mount_namespace as i64,
            &identity.container_ref,
            &identity.container_id,
            identity.init_host_pid,
            identity.init_start_time,
            sandbox_name,
            created_at,
        ) {
            eprintln!("容器归属落库失败，撤销 BPF 登记: {err:#}");
            if let Err(unbind_err) = self.unbind_container(mount_namespace as i64) {
                eprintln!("撤销 BPF 登记失败: {unbind_err:#}");
            }
            drop(pid_fd);
            drop(mnt_fd);
            return Err(err);
        }
        {
            let _lock = self.lock.lock();
            let previous = {
                let mut fds = self
                    .container_fds
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                fds.insert(mount_namespace as i64, FdHandles { mnt_fd, pid_fd })
            };
            drop(previous);
        }
        eprintln!(
            "容器 {} (PID {}, mnt ns {}) 已登记到沙盒 '{sandbox_name}'",
            identity.container_ref, identity.init_host_pid, mount_namespace
        );
        Ok(crate::db::ContainerRow {
            mount_namespace: mount_namespace as i64,
            container_ref: identity.container_ref.clone(),
            container_id: identity.container_id.clone(),
            init_host_pid: identity.init_host_pid,
            init_start_time: identity.init_start_time,
            sandbox_name: sandbox_name.to_string(),
            state: CONTAINER_ACTIVE.to_string(),
            created_at,
        })
    }

    pub(crate) fn live_registration(
        &self,
        record: &crate::db::ContainerRow,
    ) -> Result<bool, DockerExecutorError> {
        if self.container_alive(record) {
            return Ok(true);
        }
        let namespace = record.mount_namespace;
        {
            let fds = self
                .container_fds
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if fds.contains_key(&namespace) {
                return Ok(false);
            }
        }
        let pid = record.init_host_pid;
        match process_start_time(&self.platform, pid) {
            Ok(start_time) if start_time == record.init_start_time => {}
            Ok(_) => return Ok(false),
            Err(err) => {
                if std::fs::metadata(self.platform.proc_root.join(pid.to_string())).is_err() {
                    return Ok(false);
                }
                return Err(err);
            }
        }
        match crate::containers::mount_namespace_of(&self.platform, pid) {
            Ok(current) => Ok(current == namespace as u64),
            Err(crate::containers::ProcReadError::Docker(err)) => {
                if std::fs::metadata(self.platform.proc_root.join(pid.to_string())).is_err() {
                    Ok(false)
                } else {
                    Err(err)
                }
            }
            Err(crate::containers::ProcReadError::Io(err)) => {
                if std::fs::metadata(self.platform.proc_root.join(pid.to_string())).is_err() {
                    Ok(false)
                } else {
                    Err(docker_error(
                        "docker_container_pid_invalid",
                        format!("无法读取 PID {pid} 的 mount namespace: {err}"),
                    ))
                }
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn container_identity_for_test(
        &self,
        reference: &str,
    ) -> Result<ContainerIdentity, DockerExecutorError> {
        crate::containers::container_identity(&self.platform, reference, DOCKER_IDENTITY_TIMEOUT)
    }

    #[allow(dead_code)]
    pub(crate) fn runtime_container_identity(
        &self,
        container_id: &str,
        host_pid: i64,
    ) -> Result<ContainerIdentity, DockerExecutorError> {
        runtime_container_identity(&self.platform, container_id, host_pid)
    }

    pub(crate) fn same_registration(
        record: Option<&crate::db::ContainerRow>,
        identity: &ContainerIdentity,
        sandbox_name: &str,
    ) -> bool {
        let Some(record) = record else {
            return false;
        };
        record.sandbox_name == sandbox_name
            && record.container_id == identity.container_id
            && record.mount_namespace == identity.mount_namespace as i64
            && record.init_host_pid == identity.init_host_pid
            && record.init_start_time == identity.init_start_time
    }

    pub(crate) fn mark_acquire_consumed(&self, request_id: &str) -> bool {
        let mut consumed = self
            .consumed_acquires
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if consumed.contains(request_id) {
            return false;
        }
        consumed.insert(request_id.to_string());
        true
    }

    pub(crate) fn session_release(&self, sandbox_name: &str) -> Result<()> {
        let now = self.platform.clock.now();
        self.db.release_sessions_of_sandbox(sandbox_name, now)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn container_exit_timeout() -> f64 {
        CONTAINER_EXIT_TIMEOUT
    }

    #[allow(dead_code)]
    pub(crate) fn container_stop_grace() -> u32 {
        CONTAINER_STOP_GRACE
    }

    #[allow(dead_code)]
    pub(crate) fn container_start_grace() -> f64 {
        CONTAINER_START_GRACE
    }

    #[allow(dead_code)]
    pub(crate) fn session_active_constant() -> &'static str {
        SESSION_ACTIVE
    }

    #[allow(dead_code)]
    pub(crate) fn session_released_constant() -> &'static str {
        SESSION_RELEASED
    }

    #[allow(dead_code)]
    pub(crate) fn container_destroying_constant() -> &'static str {
        CONTAINER_DESTROYING
    }
}

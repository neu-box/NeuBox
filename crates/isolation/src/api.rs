use std::fs;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::containers::runtime_container_identity;
use crate::db::ContainerRow;
use crate::error::DockerExecutorError;
use crate::intents::{ClaimState, START_INTENT_TTL};
use crate::lifecycle::Isolation;

const RETIRED_TERMINAL_CODE: &str = "interactive_terminal_removed";
const RETIRED_TERMINAL_MESSAGE: &str = "交互终端沙盒入口已移除，不再为任意 PID 新建或加入沙盒。请在 Worker 节点提交命令任务：neubox submit --wait --device-num N -- <command>；多步命令可用 neubox submit --script FILE|-。";

#[derive(Debug, Clone)]
struct IntentFields {
    username: String,
    container_id: String,
    pid: i64,
}

fn get_value<'a>(source: &'a Value, key: &str) -> Option<&'a Value> {
    source.as_object().and_then(|object| object.get(key))
}

fn value_to_python_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(false) => String::new(),
        Value::Bool(true) => "True".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            if items.is_empty() {
                String::new()
            } else {
                serde_json::to_string(items).unwrap_or_default()
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                String::new()
            } else {
                serde_json::to_string(map).unwrap_or_default()
            }
        }
    }
}

fn str_field(value: Option<&Value>, trim: bool) -> String {
    let raw = match value {
        None => String::new(),
        Some(Value::Null) => String::new(),
        Some(value) => {
            let text = value_to_python_string(value);
            // Python's `value or ""` treats false/0/empty as empty.
            match value {
                Value::Bool(false) => String::new(),
                Value::Number(number) if number.as_f64() == Some(0.0) => String::new(),
                Value::String(text) if text.is_empty() => String::new(),
                _ => text,
            }
        }
    };
    if trim { raw.trim().to_string() } else { raw }
}

fn parse_int_string(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (sign, rest) = match trimmed.as_bytes()[0] {
        b'+' => (1i64, &trimmed[1..]),
        b'-' => (-1i64, &trimmed[1..]),
        _ => (1i64, trimmed),
    };
    if rest.is_empty() {
        return None;
    }
    let mut digits = String::new();
    let mut previous_underscore = false;
    for ch in rest.chars() {
        if ch == '_' {
            if digits.is_empty() || previous_underscore {
                return None;
            }
            previous_underscore = true;
            continue;
        }
        if !ch.is_ascii_digit() {
            return None;
        }
        previous_underscore = false;
        digits.push(ch);
    }
    if digits.is_empty() || previous_underscore {
        return None;
    }
    digits.parse::<i64>().ok().map(|value| value * sign)
}

fn parse_python_int(value: &Value) -> Option<i64> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Some(value)
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).ok()
            } else {
                let value = number.as_f64()?;
                if !value.is_finite() {
                    return None;
                }
                Some(value.trunc() as i64)
            }
        }
        Value::String(text) => parse_int_string(text),
        _ => None,
    }
}

fn verify_pid_owner(isolation: &Isolation, pid: i64, username: &str) -> bool {
    if pid <= 0 {
        return false;
    }
    let path = isolation.platform.proc_pid_path(pid, "status");
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    for line in contents.lines() {
        if line.starts_with("Uid:") {
            let Some(raw_uid) = line.split_whitespace().nth(1) else {
                return false;
            };
            let Ok(real_uid) = raw_uid.parse::<u32>() else {
                return false;
            };
            if real_uid == 0 {
                return true;
            }
            return isolation
                .platform
                .uid_lookup
                .uid_for_user(username)
                .map(|uid| uid == real_uid)
                .unwrap_or(false);
        }
    }
    false
}

fn find_sandbox_for_pid(isolation: &Isolation, pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let path = isolation.platform.proc_pid_path(pid, "cgroup");
    let contents = fs::read_to_string(path).ok()?;
    for line in contents.lines() {
        if line.contains("sandbox_") {
            let stripped = line.trim();
            let leaf = stripped.rsplit('/').next().unwrap_or(stripped);
            return Some(leaf.strip_prefix("sandbox_").unwrap_or(leaf).to_string());
        }
    }
    None
}

fn sandbox_owner(name: &str) -> String {
    let Some(payload) = name.strip_prefix("sbx_") else {
        return String::new();
    };
    let payload = payload.strip_suffix(".slice").unwrap_or(payload);
    payload
        .rsplit_once('_')
        .map(|(owner, _)| owner.to_string())
        .unwrap_or_default()
}

fn docker_error_status(code: &str) -> u16 {
    match code {
        "docker_container_not_found" => 404,
        "docker_unavailable" | "docker_sdk_unavailable" => 503,
        "docker_container_changed"
        | "docker_container_not_running"
        | "docker_container_registered_elsewhere"
        | "docker_container_already_registered"
        | "sandbox_not_active" => 409,
        "docker_container_state_failed" => 503,
        "sandbox_container_bind_failed" | "sandbox_container_unbind_failed" => 500,
        _ => 400,
    }
}

fn docker_error_response(err: &DockerExecutorError) -> (u16, Value) {
    (
        docker_error_status(err.code()),
        json!({"error": err.message, "code": err.code}),
    )
}

fn runtime_error_response(err: &DockerExecutorError) -> (u16, Value) {
    if err.code() == "sandbox_not_found" {
        (404, json!({"error": err.message, "code": err.code}))
    } else {
        (409, json!({"error": err.message, "code": err.code}))
    }
}

impl Isolation {
    fn intent_request_fields(
        &self,
        username_value: Option<&Value>,
        container_id_value: Option<&Value>,
        pid_value: Option<&Value>,
    ) -> Result<IntentFields, (u16, Value)> {
        let username = str_field(username_value, true);
        let container_id = str_field(container_id_value, true).to_ascii_lowercase();
        if username.is_empty() || container_id.is_empty() {
            return Err((400, json!({"error": "username 和 container_id 为必填参数"})));
        }
        let valid_container_id = container_id.len() == 64
            && container_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !valid_container_id {
            return Err((
                400,
                json!({"error": "container_id 必须是 64 位十六进制容器 ID"}),
            ));
        }
        let pid = pid_value.and_then(parse_python_int);
        let Some(pid) = pid else {
            return Err((400, json!({"error": "pid 必须为正整数"})));
        };
        if pid <= 0 {
            return Err((400, json!({"error": "pid 必须为正整数"})));
        }
        if !verify_pid_owner(self, pid, &username) {
            return Err((
                409,
                json!({
                    "error": format!("PID {pid} 不属于用户 {username}，或进程不存在"),
                    "code": "pid_owner_mismatch",
                }),
            ));
        }
        Ok(IntentFields {
            username,
            container_id,
            pid,
        })
    }

    fn sandbox_name_from_annotation(&self, value: &str) -> Result<Option<String>> {
        let name = value.trim();
        if name.is_empty() {
            return Ok(None);
        }
        if self.db.get_sandbox(name)?.is_some() {
            Ok(Some(name.to_string()))
        } else {
            Ok(None)
        }
    }

    fn lend_sandbox_for_start(&self, body: &Value) -> Result<(u16, Value)> {
        let fields = match self.intent_request_fields(
            get_value(body, "username"),
            get_value(body, "container_id"),
            get_value(body, "pid"),
        ) {
            Ok(fields) => fields,
            Err(response) => return Ok(response),
        };
        let IntentFields {
            username,
            container_id,
            pid,
        } = fields;

        let Some(sandbox_name) = find_sandbox_for_pid(self, pid) else {
            return Ok((
                409,
                json!({
                    "error": format!("PID {pid} 不在任何沙盒中；请先在本 shell 执行 neubox acquire"),
                    "code": "not_in_sandbox",
                }),
            ));
        };
        if sandbox_owner(&sandbox_name) != username {
            return Ok((
                409,
                json!({
                    "error": format!("沙盒 {sandbox_name} 不属于用户 {username}"),
                    "code": "sandbox_owner_mismatch",
                }),
            ));
        }
        let _registration = self.intents.registration(&container_id);
        let _lock = self.lock.lock();
        let _container_registration = self.container_registration_lock.lock();
        let sandbox = self.db.get_sandbox(&sandbox_name)?;
        let sandbox = match sandbox {
            Some(sandbox) if sandbox.state != "DESTROYING" => sandbox,
            _ => {
                return Ok((
                    409,
                    json!({
                        "error": format!("沙盒 {sandbox_name} 当前不可用"),
                        "code": "sandbox_not_active",
                    }),
                ));
            }
        };
        let _ = sandbox;
        let check_result: Result<std::result::Result<(), (u16, Value)>> = (|| {
            for record in self.db.list_containers(None)? {
                if record.container_id != container_id {
                    continue;
                }
                match self.live_registration(&record) {
                    Ok(true) => {
                        return Ok(Err((
                            409,
                            json!({
                                "error": "容器仍在运行并持有现有沙盒授权；请先停止它",
                                "code": "container_still_bound",
                            }),
                        )));
                    }
                    Ok(false) => {}
                    Err(err) => return Err(anyhow::Error::new(err)),
                }
                self.release_container_inner(
                    record.mount_namespace,
                    None,
                    Some(&container_id),
                    Some(record.init_host_pid),
                    Some(record.init_start_time),
                )?;
            }
            Ok(Ok(()))
        })();
        match check_result {
            Ok(Ok(())) => {}
            Ok(Err(response)) => return Ok(response),
            Err(err) => {
                eprintln!("无法确认容器 {container_id} 的旧登记是否仍存活: {err:#}");
                return Ok((
                    409,
                    json!({
                        "error": "无法确认容器旧授权状态，暂不发放启动借条",
                        "code": "container_binding_unknown",
                    }),
                ));
            }
        }
        let lent = self
            .intents
            .lend(&container_id, &username, &sandbox_name, Some(pid));
        let Some(lent) = lent else {
            return Ok((
                409,
                json!({
                    "error": "容器已有未完成或尚未确认的启动借条",
                    "code": "start_intent_busy",
                }),
            ));
        };
        eprintln!(
            "已记录 start 借条：容器 {container_id}（属主 {username}）→ 沙盒 '{sandbox_name}'，{:.0}s 内有效",
            START_INTENT_TTL
        );
        Ok((
            200,
            json!({
                "container_id": lent.container_id,
                "sandbox_name": lent.sandbox_name,
                "owner": lent.owner,
                "state": "pending",
                "expires_in": START_INTENT_TTL,
            }),
        ))
    }

    fn start_intent_state(&self, query: &Value) -> Result<(u16, Value)> {
        let fields = match self.intent_request_fields(
            get_value(query, "username"),
            get_value(query, "container_id"),
            get_value(query, "pid"),
        ) {
            Ok(fields) => fields,
            Err(response) => return Ok(response),
        };
        let IntentFields {
            username,
            container_id,
            pid,
        } = fields;
        let entry = self.intents.acknowledge(&container_id, &username, pid);
        let (sandbox_name, state) = match entry {
            Some(entry) => (
                Some(entry.sandbox_name),
                Some(if entry.consumed_at.is_some() {
                    "consumed"
                } else {
                    "pending"
                }),
            ),
            None => (None, None),
        };
        Ok((
            200,
            json!({
                "container_id": container_id,
                "sandbox_name": sandbox_name,
                "owner": username,
                "state": state,
                "expires_in": START_INTENT_TTL,
            }),
        ))
    }

    fn register_response(
        record: &ContainerRow,
        identity: &crate::containers::ContainerIdentity,
        created: bool,
    ) -> (u16, Value) {
        (
            if created { 201 } else { 200 },
            json!({
                "sandbox_name": record.sandbox_name,
                "container_id": record.container_id,
                "mount_namespace": record.mount_namespace,
                "container_cgroup": identity.container_cgroup,
                "status": if created { "registered" } else { "already_registered" },
            }),
        )
    }

    fn register_with_intent(
        &self,
        body: &Value,
        container_id: &str,
        host_pid: i64,
        sandbox_value: &str,
    ) -> Result<(u16, Value)> {
        let owner = sandbox_owner(sandbox_value);
        let (claim_state, entry) = self.intents.claim_state(container_id, &owner);
        match claim_state {
            ClaimState::Busy => {
                return Ok((
                    409,
                    json!({
                        "error": "该容器的启动借条正在被另一次登记处理",
                        "code": "start_intent_busy",
                    }),
                ));
            }
            ClaimState::OwnerMismatch => {
                return Ok((
                    409,
                    json!({
                        "error": "该容器存在其他属主的启动借条，不能使用旧 annotation 登记",
                        "code": "start_intent_owner_mismatch",
                    }),
                ));
            }
            _ => {}
        }
        let claim = if claim_state == ClaimState::Claimed {
            entry.clone()
        } else {
            None
        };
        let mut completed = false;
        let outcome = (|| -> Result<(u16, Value)> {
            let sandbox_name = if let Some(entry) = &entry {
                match self.sandbox_name_from_annotation(&entry.sandbox_name)? {
                    Some(name) => name,
                    None => {
                        return Ok((
                            409,
                            json!({
                                "error": format!("start 借条里的沙盒 {} 已不可用", entry.sandbox_name),
                                "code": "sandbox_not_active",
                            }),
                        ));
                    }
                }
            } else {
                match self.sandbox_name_from_annotation(sandbox_value)? {
                    Some(name) => name,
                    None => {
                        return Ok((
                            404,
                            json!({
                                "error": "sandbox_cgroup 未匹配到 Worker 沙盒",
                                "code": "sandbox_not_found",
                            }),
                        ));
                    }
                }
            };
            if claim.is_some() {
                eprintln!(
                    "容器 {container_id} 按 start 借条绑到沙盒 '{sandbox_name}'（annotation 指向 '{sandbox_value}'）"
                );
            }
            let identity = match runtime_container_identity(&self.platform, container_id, host_pid)
            {
                Ok(identity) => identity,
                Err(err) => return Ok(runtime_error_response(&err)),
            };
            if let Some(supplied) = get_value(body, "container_cgroup").filter(|v| !v.is_null())
                && value_to_python_string(supplied) != identity.container_cgroup
            {
                return Ok((
                    409,
                    json!({
                        "error": "container_cgroup 与实际值不一致",
                        "code": "runtime_identity_changed",
                    }),
                ));
            }
            if let Some(supplied) = get_value(body, "mount_namespace").filter(|v| !v.is_null()) {
                let supplied_mnt = parse_python_int(supplied);
                let matches = supplied_mnt
                    .map(|value| value >= 0 && value as u64 == identity.mount_namespace)
                    .unwrap_or(false);
                if !matches {
                    return Ok((
                        409,
                        json!({
                            "error": "mount_namespace 与实际值不一致",
                            "code": "runtime_identity_changed",
                        }),
                    ));
                }
            }
            if claim_state == ClaimState::Consumed {
                let _lock = self.lock.lock();
                let _registration = self.container_registration_lock.lock();
                let record = self.db.get_container(identity.mount_namespace as i64)?;
                let sandbox = self.db.get_sandbox(&sandbox_name)?;
                if let Some(record) = record
                    && record.state == "ACTIVE"
                    && sandbox
                        .as_ref()
                        .map(|row| row.state != "DESTROYING")
                        .unwrap_or(false)
                    && Self::same_registration(Some(&record), &identity, &sandbox_name)
                {
                    return Ok(Self::register_response(&record, &identity, false));
                }
                return Ok((
                    409,
                    json!({
                        "error": "启动借条已被其他容器运行消费",
                        "code": "start_intent_changed",
                    }),
                ));
            }
            let (record, created) = match self.register_runtime_container(&sandbox_name, &identity)
            {
                Ok(value) => value,
                Err(err) => {
                    if let Some(docker_err) = err.downcast_ref::<DockerExecutorError>() {
                        return Ok(runtime_error_response(docker_err));
                    }
                    return Err(err);
                }
            };
            if claim.is_some()
                && !created
                && (record.state != "ACTIVE"
                    || !Self::same_registration(Some(&record), &identity, &sandbox_name))
            {
                return Ok((
                    409,
                    json!({
                        "error": "容器已登记到另一沙盒或另一运行实例",
                        "code": "docker_container_registered_elsewhere",
                    }),
                ));
            }
            if let Some(claim) = &claim {
                if !self.intents.complete(container_id, &owner, claim.sequence) {
                    if created {
                        let rollback = (|| -> Result<()> {
                            self.release_container_inner(
                                identity.mount_namespace as i64,
                                Some(&sandbox_name),
                                Some(&identity.container_id),
                                Some(identity.init_host_pid),
                                Some(identity.init_start_time),
                            )?;
                            let remaining =
                                self.db.get_container(identity.mount_namespace as i64)?;
                            if Self::same_registration(remaining.as_ref(), &identity, &sandbox_name)
                            {
                                bail!("本次登记仍存在");
                            }
                            Ok(())
                        })();
                        if let Err(err) = rollback {
                            eprintln!("start 借条失效后回滚容器 {container_id} 授权失败: {err:#}");
                            return Ok((
                                500,
                                json!({
                                    "error": "启动借条失效，容器授权回滚失败",
                                    "code": "start_intent_rollback_failed",
                                }),
                            ));
                        }
                    }
                    return Ok((
                        409,
                        json!({
                            "error": "登记期间启动借条已失效或被另一次启动替换",
                            "code": "start_intent_changed",
                        }),
                    ));
                }
                completed = true;
            }
            Ok(Self::register_response(&record, &identity, created))
        })();
        if claim.is_some()
            && !completed
            && let Some(claim) = &claim
        {
            self.intents.abort(container_id, &owner, claim.sequence);
        }
        outcome
    }

    fn register_runtime_container_http(&self, body: &Value) -> Result<(u16, Value)> {
        let container_id = str_field(get_value(body, "container_id"), true);
        let sandbox_value = str_field(get_value(body, "sandbox_cgroup"), true);
        if container_id.is_empty() || sandbox_value.is_empty() {
            return Ok((
                400,
                json!({"error": "container_id 和 sandbox_cgroup 为必填参数"}),
            ));
        }
        let host_pid = get_value(body, "host_pid").and_then(parse_python_int);
        let Some(host_pid) = host_pid else {
            return Ok((400, json!({"error": "host_pid 必须为正整数"})));
        };
        if host_pid <= 0 {
            return Ok((400, json!({"error": "host_pid 必须为正整数"})));
        }
        let _registration = self.intents.registration(&container_id);
        self.register_with_intent(body, &container_id, host_pid, &sandbox_value)
    }

    fn retired_terminal_response() -> (u16, Value) {
        (
            410,
            json!({
                "error": RETIRED_TERMINAL_MESSAGE,
                "code": RETIRED_TERMINAL_CODE,
            }),
        )
    }

    fn acquire_status(&self, request_id: &str) -> Result<(u16, Value)> {
        let Some(session) = self.db.get_session(request_id)? else {
            return Ok((404, json!({"error": "acquire 请求不存在"})));
        };
        let queued_body = || {
            json!({
                "request_id": session.request_id,
                "status": "queued",
                "owner": session.owner,
                "pid": session.pid,
                "device_num": session.device_num,
                "device_ids": session.device_ids,
                "priority": session.priority,
                "requested_at": session.requested_at,
            })
        };
        if session.state == "queued" || session.state == "allocating" {
            return Ok((202, queued_body()));
        }
        if matches!(
            session.state.as_str(),
            "failed" | "cancelled" | "interrupted" | "active" | "released"
        ) {
            if !self.mark_acquire_consumed(request_id) {
                return Ok((404, json!({"error": "acquire 请求不存在"})));
            }
            if matches!(
                session.state.as_str(),
                "failed" | "cancelled" | "interrupted"
            ) {
                let code = session
                    .code
                    .clone()
                    .unwrap_or_else(|| "sandbox_acquire_failed".to_string());
                let error_message = code.clone();
                if code.starts_with("docker_") {
                    let docker_err = DockerExecutorError::new(&code, error_message);
                    return Ok(docker_error_response(&docker_err));
                }
                return Ok((
                    409,
                    json!({
                        "request_id": session.request_id,
                        "status": "failed",
                        "owner": session.owner,
                        "pid": session.pid,
                        "device_num": session.device_num,
                        "device_ids": session.device_ids,
                        "priority": session.priority,
                        "sandbox_name": session.sandbox_name,
                        "devices": session.devices,
                        "error": error_message,
                        "code": code,
                        "requested_at": session.requested_at,
                        "acquired_at": session.acquired_at,
                        "finished_at": session.finished_at,
                    }),
                ));
            }
            // active / released: completed acquire result, consumed once.
            return Ok((
                201,
                json!({
                    "request_id": session.request_id,
                    "owner": session.owner,
                    "pid": session.pid,
                    "sandbox_name": session.sandbox_name,
                    "device_num": session.device_num,
                    "device_ids": session.device_ids,
                    "devices": session.devices,
                    "acquired_at": session.acquired_at,
                }),
            ));
        }
        Ok((202, queued_body()))
    }

    fn release_sandbox_http(&self, body: &Value) -> Result<(u16, Value)> {
        let sandbox_name = str_field(get_value(body, "sandbox_name"), true);
        if sandbox_name.is_empty() {
            return Ok((400, json!({"error": "sandbox_name 为必填参数"})));
        }
        if let Some(host_pid_value) = get_value(body, "host_pid").filter(|v| !v.is_null()) {
            let Some(caller_pid) = parse_python_int(host_pid_value) else {
                return Ok((400, json!({"error": "host_pid 必须是整数"})));
            };
            self.evacuate_caller(&sandbox_name, caller_pid);
        }
        match self.destroy(&sandbox_name) {
            Ok(()) => {
                if let Err(err) = self.session_release(&sandbox_name) {
                    eprintln!("释放沙盒 '{sandbox_name}' 时更新 acquire 会话失败: {err:#}");
                }
                eprintln!("沙盒 '{sandbox_name}' 已手动释放");
                Ok((
                    200,
                    json!({
                        "message": format!("沙盒 {sandbox_name} 已销毁"),
                        "sandbox_name": sandbox_name,
                    }),
                ))
            }
            Err(err) => {
                eprintln!("沙盒 '{sandbox_name}' 销毁失败: {err:#}");
                Ok((
                    500,
                    json!({
                        "error": format!("沙盒 {sandbox_name} 销毁失败"),
                        "sandbox_name": sandbox_name,
                    }),
                ))
            }
        }
    }

    fn sandbox_status(&self, query: &Value) -> Result<(u16, Value)> {
        let container_ref = str_field(get_value(query, "container"), true);

        let name: Option<String> = if !container_ref.is_empty() {
            let mut found = None;
            for row in self.db.list_containers(None)? {
                if row.container_ref == container_ref || row.container_id == container_ref {
                    found = Some(row.sandbox_name);
                    break;
                }
            }
            let Some(found) = found else {
                return Ok((200, json!({"sandbox_name": null, "sandbox": null})));
            };
            Some(found)
        } else {
            let pid_value = get_value(query, "pid");
            if pid_value.is_none() || pid_value.map(Value::is_null).unwrap_or(false) {
                return Ok((400, json!({"error": "pid 为必填参数"})));
            }
            let pid = pid_value.and_then(parse_python_int);
            let Some(pid) = pid else {
                return Ok((400, json!({"error": "pid 必须为正整数"})));
            };
            if pid <= 0 {
                return Ok((400, json!({"error": "pid 必须为正整数"})));
            }
            let Some(found) = find_sandbox_for_pid(self, pid) else {
                return Ok((200, json!({"sandbox_name": null, "sandbox": null})));
            };
            Some(found)
        };
        let name = name.unwrap_or_default();
        let record = self.db.get_sandbox(&name)?;
        let sandbox = if let Some(record) = record {
            let device_paths = self.platform.device_paths()?;
            json!({
                "name": name,
                "owner": sandbox_owner(&name),
                "cpu": record.cpu,
                "mem": record.mem,
                "devices": record.devices,
                "created_at": record.created_at,
                "state": record.state,
                "device_paths": device_paths,
            })
        } else {
            Value::Null
        };
        Ok((200, json!({"sandbox_name": name, "sandbox": sandbox})))
    }

    fn sandbox_list(&self, query: &Value) -> Result<(u16, Value)> {
        let username = str_field(get_value(query, "username"), true);
        let mut sandboxes = Vec::new();
        for record in self.db.list_sandboxes()? {
            if !username.is_empty() && !record.name.starts_with(&format!("sbx_{username}_")) {
                continue;
            }
            sandboxes.push(json!({
                "name": record.name,
                "owner": sandbox_owner(&record.name),
                "cpu": record.cpu,
                "mem": record.mem,
                "devices": record.devices,
                "created_at": record.created_at,
                "pids": record.pids,
                "state": record.state,
            }));
        }
        Ok((200, json!({"sandboxes": sandboxes})))
    }

    pub fn http(&self, method: &str, path: &str, query: &Value, body: &Value) -> (u16, Value) {
        let method_upper = method.to_ascii_uppercase();
        let result: Result<(u16, Value)> = match path {
            "/container/intent" => match method_upper.as_str() {
                "POST" => self.lend_sandbox_for_start(body),
                "GET" => self.start_intent_state(query),
                _ => Ok((405, json!({"error": "Method Not Allowed"}))),
            },
            "/container/register" => {
                if method_upper == "POST" {
                    self.register_runtime_container_http(body)
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            "/sandbox/acquire" | "/sandbox/join" => {
                if method_upper == "POST" {
                    Ok(Self::retired_terminal_response())
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            "/sandbox/release" => {
                if method_upper == "POST" {
                    self.release_sandbox_http(body)
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            "/sandbox/status" => {
                if method_upper == "GET" {
                    self.sandbox_status(query)
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            "/sandbox/list" => {
                if method_upper == "GET" {
                    self.sandbox_list(query)
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            other if other.starts_with("/sandbox/acquire/") => {
                let request_id = &other["/sandbox/acquire/".len()..];
                if method_upper == "GET" && !request_id.is_empty() {
                    self.acquire_status(request_id)
                } else if request_id.is_empty() {
                    Ok((404, json!({"error": "not found"})))
                } else {
                    Ok((405, json!({"error": "Method Not Allowed"})))
                }
            }
            _ => Ok((404, json!({"error": "not found"}))),
        };
        match result {
            Ok(response) => response,
            Err(err) => {
                if let Some(docker_err) = err.downcast_ref::<DockerExecutorError>() {
                    docker_error_response(docker_err)
                } else {
                    eprintln!("HTTP 处理失败: {err:#}");
                    (500, json!({"error": err.to_string()}))
                }
            }
        }
    }
}

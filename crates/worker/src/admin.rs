//! Node-local settings. A saved target is distinct from the verified BPF map.
//! Each single-key change is journaled so a crash cannot silently adopt an unrelated map.
use crate::{Node, Queue, variable};
use anyhow::{Context, Result, bail, ensure};
use neubox_devices::Devices;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize, Deserialize)]
struct Settings {
    revision: u64,
    overrides: Value,
    pool: Option<Pool>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Pool {
    mode: String,
    #[serde(default)]
    restoring: bool,
    target: Vec<String>,
    active: Vec<String>,
    transition: Option<Vec<String>>,
}
impl Pool {
    fn ready_changes(&self, idle: &[String]) -> Vec<String> {
        let mut ready = self.pending();
        ready.retain(|id| idle.contains(id));
        // Add first where possible. At capacity only confirmed idle removals free slots.
        let additions = ready.iter().filter(|id| self.target.contains(id)).count();
        let room = Devices::MAX_PROTECTED - self.active.len();
        if additions > room {
            let removals = ready.len() - additions;
            ready.reverse();
            let slots_after_removal = room + removals;
            ready.truncate(removals + slots_after_removal);
        }
        ready
    }

    fn pending(&self) -> Vec<String> {
        self.target
            .iter()
            .filter(|id| !self.active.contains(id))
            .chain(self.active.iter().filter(|id| !self.target.contains(id)))
            .cloned()
            .collect()
    }
}
impl Settings {
    fn pending(&self) -> Vec<String> {
        self.pool.as_ref().map(Pool::pending).unwrap_or_default()
    }
    fn finish_reset(&mut self) {
        if self
            .pool
            .as_ref()
            .is_some_and(|p| p.restoring && p.transition.is_none() && p.pending().is_empty())
        {
            self.pool = None;
        }
    }
    fn read(path: &Path) -> Result<Self> {
        match std::fs::File::open(path) {
            Ok(file) => Ok(serde_json::from_reader(file).context("读取节点配置失败")?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                revision: 0,
                overrides: json!({}),
                pool: None,
            }),
            Err(err) => Err(err.into()),
        }
    }

    fn write(&self, path: &Path) -> Result<()> {
        // Commit the journal before touching the map. A crash must leave a complete JSON file.
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(temp.as_file(), self)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
}

pub struct Admin {
    path: PathBuf,
    state: Mutex<Settings>,
    operation: Mutex<()>,
    key: Option<hmac::Key>,
    notify: SyncSender<()>,
    receiver: Mutex<Option<mpsc::Receiver<()>>>,
    last_error: Mutex<Option<String>>,
}
fn env_mode() -> &'static str {
    match variable("NEU_BOX_PROTECTED_DEVICES") {
        None => "off",
        Some(v) if v.eq_ignore_ascii_case("auto") => "auto",
        _ => "manual",
    }
}
fn minors(ids: &[String]) -> Vec<i64> {
    ids.iter()
        .filter_map(|id| id.split_once(':')?.1.parse().ok())
        .collect()
}
fn new_pool(dev: &Devices, raw: Option<&Value>) -> Result<Pool> {
    let active = dev.protected()?;
    let (mode, target) = match raw {
        // Reuse the original auto selection if startup already cached it.
        None => (env_mode(), dev.startup_pool()?),
        Some(Value::String(mode)) if mode == "off" => ("off", Vec::new()),
        Some(Value::Array(_)) => {
            let ids: Vec<i64> = serde_json::from_value(raw.unwrap().clone())?;
            ensure!(!ids.is_empty(), "手动模式至少选择一张卡");
            ("manual", dev.resolve_pool(&ids)?)
        }
        Some(Value::String(mode)) if mode == "auto" => {
            let mut cards = dev.managed();
            ensure!(!cards.is_empty(), "没有受管设备");
            let idle = dev.verified_idle()?;
            cards.sort_by_key(|d| (!active.contains(d), !idle.contains(d)));
            cards.truncate(cards.len().div_ceil(2));
            ("auto", dev.resolve_pool(&minors(&cards))?)
        }
        _ => bail!("protected_devices 必须为 auto、off 或物理卡号数组"),
    };
    Ok(Pool {
        mode: mode.into(),
        restoring: raw.is_none(),
        target,
        active,
        transition: None,
    })
}

impl Admin {
    pub fn new(db: &Path, dev: &Devices) -> Result<Self> {
        let key = if let Some(path) = variable("NEU_BOX_ADMIN_KEY_FILE") {
            let secret = std::fs::read_to_string(path).context("无法读取节点管理密钥")?;
            ensure!(secret.trim().len() >= 32, "节点管理密钥至少需 32 字节");
            Some(hmac::Key::new(hmac::HMAC_SHA256, secret.trim().as_bytes()))
        } else {
            None
        };
        let mut path = db.as_os_str().to_owned();
        path.push(".settings.json");
        let path = PathBuf::from(path);
        let mut settings = Settings::read(&path)?;
        if let Some(pool) = &mut settings.pool {
            ensure!(
                dev.resolve_pool(&minors(&pool.target))? == pool.target,
                "保护卡设备映射发生变化"
            );
            if let Some(next) = pool.transition.take() {
                // A reboot can also remove all pins. In that case load the last confirmed set.
                if Path::new("/sys/fs/bpf/sandbox_maps/protected_devices").try_exists()? {
                    let observed = dev.pinned_pool()?;
                    ensure!(
                        same_set(&observed, &pool.active) || same_set(&observed, &next),
                        "保护池与变更记录不符"
                    );
                    pool.active = observed;
                }
            }
            dev.set_active_pool(pool.active.clone())?;
        }
        let (notify, rx) = mpsc::sync_channel(1);
        Ok(Self {
            path,
            state: Mutex::new(settings),
            operation: Mutex::new(()),
            key,
            notify,
            receiver: Mutex::new(Some(rx)),
            last_error: Mutex::default(),
        })
    }
    pub fn authenticate(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        time: &str,
        signature: &str,
    ) -> bool {
        let Some(key) = &self.key else { return false };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if !time.parse::<u64>().is_ok_and(|t| t.abs_diff(now) <= 60)
            || signature.len() != 64
            || !signature.is_ascii()
        {
            return false;
        }
        let Ok(bytes) = (0..64)
            .step_by(2)
            .map(|i| u8::from_str_radix(&signature[i..i + 2], 16))
            .collect::<Result<Vec<_>, _>>()
        else {
            return false;
        };
        let mut data = format!("{method}\n{path}\n{time}\n").into_bytes();
        data.extend_from_slice(body);
        hmac::verify(key, &data, &bytes).is_ok()
    }

    pub fn start(&self, node: Arc<Node>, queue: Arc<Queue>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        // load_bpf has now checked any recovered single-key transition.
        if state.pool.is_some() {
            state.finish_reset();
            state.write(&self.path)?;
        }
        if state.revision != 0 {
            queue.configure(&state.overrides, state.pending(), || Ok(()))?;
        }
        if self.key.is_none() && state.pool.is_none() {
            return Ok(());
        }
        let rx = self.receiver.lock().unwrap().take().unwrap();
        let weak = Arc::downgrade(&node);
        let q = Arc::downgrade(&queue);
        std::thread::Builder::new()
            .name("node-protection".into())
            .spawn(move || {
                loop {
                    let _ = rx.recv_timeout(Duration::from_secs(15));
                    let (Some(node), Some(queue)) = (weak.upgrade(), q.upgrade()) else {
                        break;
                    };
                    let result = node.admin.reconcile(&node.devices, &queue);
                    *node.admin.last_error.lock().unwrap() = result.err().map(|e| {
                        eprintln!("保护卡变更未完成: {e:#}");
                        "保护卡检查或应用失败，将自动重试".to_string()
                    });
                }
            })?;
        self.wake();
        Ok(())
    }

    pub fn wake(&self) {
        let _ = self.notify.try_send(());
    }

    pub fn summary(&self, dev: &Devices) -> Result<Value> {
        let state = self.state.lock().unwrap();
        let active = match &state.pool {
            Some(p) => p.active.clone(),
            None => dev.protected()?,
        };
        let mode = state
            .pool
            .as_ref()
            .map(|p| p.mode.as_str())
            .unwrap_or_else(|| env_mode());
        let target = state.pool.as_ref().map(|p| &p.target).unwrap_or(&active);
        Ok(
            json!({"revision":state.revision,"mode":mode,"active":minors(&active),"target":minors(target),
            "pending":minors(&state.pending()),"error":*self.last_error.lock().unwrap()}),
        )
    }

    fn update(&self, dev: &Devices, queue: &Queue, body: &Value, reset: bool) -> Result<()> {
        let _op = self
            .operation
            .try_lock()
            .map_err(|_| anyhow::anyhow!("节点正在更新，请稍后重试"))?;
        let mut next = self.state.lock().unwrap().clone();
        ensure!(
            next.pool.as_ref().is_none_or(|p| p.transition.is_none()),
            "上次保护卡操作正在核验，请稍后重试"
        );
        ensure!(
            body["revision"].as_u64() == Some(next.revision),
            "配置已变化，请刷新后重试"
        );
        if reset {
            next.overrides = json!({});
            if next.pool.is_some() {
                next.pool = Some(new_pool(dev, None)?);
            }
        } else {
            for (key, value) in body.as_object().context("需要 JSON 对象")? {
                match key.as_str() {
                    "revision" => {}
                    "policy" => next.overrides["policy"] = value.clone(),
                    "idle" => {
                        if next.overrides.get("idle").is_none() {
                            next.overrides["idle"] = json!({});
                        }
                        for (k, v) in value.as_object().context("idle 必须是对象")? {
                            next.overrides["idle"][k] = v.clone();
                        }
                    }
                    "protected_devices" => next.pool = Some(new_pool(dev, Some(value))?),
                    _ => bail!("未知配置字段 {key}"),
                }
            }
        }
        next.finish_reset();
        next.revision += 1;
        queue.configure(&next.overrides, next.pending(), || next.write(&self.path))?;
        *self.state.lock().unwrap() = next;
        self.wake();
        Ok(())
    }

    pub fn handle(
        &self,
        dev: &Devices,
        queue: &Queue,
        method: &str,
        path: &str,
        body: &Value,
    ) -> (u16, Value) {
        match (method, path) {
            ("GET", "/admin/config") => {}
            ("PATCH", "/admin/config") | ("POST", "/admin/config/reset") => {
                if let Err(err) = self.update(dev, queue, body, method == "POST") {
                    return (400, json!({"error":err.to_string()}));
                }
            }
            _ => return (405, json!({"error":"不支持的管理操作"})),
        }
        let Ok(pool) = self.summary(dev) else {
            return (503, json!({"error":"保护卡状态不可用"}));
        };
        let cards = dev.managed();
        let topo = dev.topology(&cards);
        let devices: Vec<_> = cards
            .iter()
            .map(|d| {
                let id = d.split_once(':').and_then(|(_, m)| m.parse::<i64>().ok());
                json!({"id":id, "numa":topo.get(d)})
            })
            .collect();
        let mut response = queue.runtime_settings();
        response["protection"] = pool;
        response["devices"] = json!(devices);
        (200, response)
    }

    fn reconcile(&self, dev: &Devices, queue: &Queue) -> Result<()> {
        // Device probes may block on vendor tools. Heartbeats only read the published snapshot.
        let _op = self.operation.lock().unwrap();
        let mut state = self.state.lock().unwrap().clone();
        let result = self.apply_changes(&mut state, dev, queue);
        *self.state.lock().unwrap() = state;
        result
    }

    fn apply_changes(&self, state: &mut Settings, dev: &Devices, queue: &Queue) -> Result<()> {
        let Some(pool) = &state.pool else {
            return Ok(());
        };
        if pool.transition.is_some() {
            self.recover(state, dev, queue)?;
        }
        if state.pending().is_empty() {
            return Ok(());
        }
        let idle = dev.verified_idle()?;
        for id in state.pool.as_ref().unwrap().ready_changes(&idle) {
            let pool = state.pool.as_ref().unwrap();
            let add = pool.target.contains(&id);
            let mut next = pool.active.clone();
            if add {
                next.push(id.clone());
            } else {
                next.retain(|x| x != &id);
            }
            ensure!(dev.resolve_pool(&minors(&next))? == next, "设备映射已变化");
            state.pool.as_mut().unwrap().transition = Some(next.clone());
            state.write(&self.path)?;
            let result = queue.between_rounds(|| {
                dev.change_protection(&id, add)?;
                dev.set_active_pool(next.clone())
            });
            if let Err(err) = result {
                self.recover(state, dev, queue)?;
                return Err(err);
            }
            self.confirm(state, dev, queue, next)?;
        }
        Ok(())
    }

    fn recover(&self, state: &mut Settings, dev: &Devices, queue: &Queue) -> Result<()> {
        let observed = dev.pinned_pool()?;
        let pool = state.pool.as_ref().unwrap();
        ensure!(
            same_set(&observed, &pool.active)
                || pool
                    .transition
                    .as_ref()
                    .is_some_and(|v| same_set(v, &observed)),
            "保护卡与变更记录不符"
        );
        queue.between_rounds(|| dev.set_active_pool(observed.clone()))?;
        self.confirm(state, dev, queue, observed)
    }

    fn confirm(
        &self,
        state: &mut Settings,
        dev: &Devices,
        queue: &Queue,
        next: Vec<String>,
    ) -> Result<()> {
        let mut confirmed = state.clone();
        let pool = confirmed.pool.as_mut().unwrap();
        if let Some(id) = next.iter().find(|id| !pool.active.contains(id)) {
            // Existing descriptors are not revoked by BPF. Undo a raced addition.
            if !dev.verified_idle().is_ok_and(|idle| idle.contains(id)) {
                queue.between_rounds(|| {
                    dev.change_protection(id, false)?;
                    dev.set_active_pool(pool.active.clone())
                })?;
                pool.transition = None;
                confirmed.write(&self.path)?;
                *state = confirmed;
                bail!("保护变更后设备空闲状态不确定");
            }
        }
        pool.active = next;
        pool.transition = None;
        confirmed.finish_reset();
        queue.configure(&confirmed.overrides, confirmed.pending(), || {
            confirmed.write(&self.path)
        })?;
        *state = confirmed;
        Ok(())
    }
}
fn same_set(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().all(|id| b.contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_pool_only_swaps_idle_devices() {
        let mut pool = Pool {
            mode: "manual".into(),
            restoring: false,
            transition: None,
            active: (0..16).map(|i| format!("195:{i}")).collect(),
            target: (2..18).map(|i| format!("195:{i}")).collect(),
        };
        let mut idle = vec!["195:16".into(), "195:17".into()];
        assert!(pool.ready_changes(&idle).is_empty());
        idle.push("195:0".into());
        let ready = pool.ready_changes(&idle);
        assert_eq!(ready.len(), 2);
        assert_eq!(ready[0], "195:0");
        assert!(pool.target.contains(&ready[1]));
        pool.target = pool.active.clone();
        assert!(pool.ready_changes(&idle).is_empty());
    }

    #[test]
    fn settings_journal_preserves_pending_changes_and_releases_reset() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("worker.db.settings.json");
        let mut settings = Settings::read(&file)?;
        assert!(!file.exists());
        assert_eq!(settings.revision, 0);
        settings.revision = 1;
        settings.overrides = json!({"policy":"fifo","idle":{"timeout_seconds":0}});
        settings.pool = Some(Pool {
            mode: "manual".into(),
            restoring: true,
            active: vec!["195:1".into()],
            target: vec!["195:2".into()],
            transition: Some(vec!["195:1".into(), "195:2".into()]),
        });
        settings.write(&file)?;
        let mut loaded = Settings::read(&file)?;
        assert_eq!(loaded.revision, 1);
        assert_eq!(loaded.overrides, settings.overrides);
        assert_eq!(loaded.pending(), ["195:2", "195:1"]);
        loaded.finish_reset();
        let pool = loaded.pool.as_mut().unwrap();
        assert!(pool.transition.is_some());
        pool.transition = None;
        pool.active = pool.target.clone();
        loaded.finish_reset();
        assert!(loaded.pool.is_none());
        loaded.write(&file)?;
        assert!(Settings::read(&file)?.pool.is_none());
        std::fs::write(&file, "{")?;
        assert!(Settings::read(&file).is_err());
        Ok(())
    }

    #[test]
    fn management_signature_binds_method_path_timestamp_and_body() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = temp.path().join("worker.db");
        let mut admin = Admin::new(&db, &Devices::new(&db)?)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[7; 32]);
        let signature = |t: u64| {
            let message = format!("PATCH\n/admin/config\n{t}\n{{}}");
            hmac::sign(&key, message.as_bytes())
                .as_ref()
                .iter()
                .map(|v| format!("{v:02x}"))
                .collect::<String>()
        };
        let time = now.to_string();
        let sig = signature(now);
        admin.key = None;
        assert!(!admin.authenticate("PATCH", "/admin/config", b"{}", &time, &sig));
        admin.key = Some(key.clone());
        assert!(admin.authenticate("PATCH", "/admin/config", b"{}", &time, &sig));
        assert!(!admin.authenticate("GET", "/admin/config", b"{}", &time, &sig));
        assert!(!admin.authenticate("PATCH", "/admin/config/reset", b"{}", &time, &sig));
        assert!(!admin.authenticate("PATCH", "/admin/config", b"{ }", &time, &sig));
        assert!(!admin.authenticate(
            "PATCH",
            "/admin/config",
            b"{}",
            &(now - 65).to_string(),
            &signature(now - 65)
        ));
        Ok(())
    }
}

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::system::{EnvProvider, Fs, Metrics, Runner, env_text, expand_user_path};

#[derive(Clone, Debug)]
pub(crate) struct Roots {
    pub dev_root: PathBuf,
    pub proc_root: PathBuf,
    pub sys_root: PathBuf,
    pub cgroup_root: PathBuf,
    pub state_dir: PathBuf,
    pub packaged_default: PathBuf,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            dev_root: PathBuf::from("/dev"),
            proc_root: PathBuf::from("/proc"),
            sys_root: PathBuf::from("/sys"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            state_dir: PathBuf::from("/run/neu-box/sandbox-state"),
            packaged_default: PathBuf::from("/usr/share/neu-box/worker.env.example"),
        }
    }
}

impl Roots {
    pub(crate) fn from_env(env: &dyn EnvProvider) -> Self {
        let mut roots = Self::default();
        let override_path = |name: &str, default: PathBuf| -> PathBuf {
            let raw = env_text(env, name, "");
            if raw.is_empty() {
                default
            } else {
                expand_user_path(&raw, env)
            }
        };
        roots.dev_root = override_path("NEU_BOX_DEV_ROOT", roots.dev_root);
        roots.proc_root = override_path("NEU_BOX_PROC_ROOT", roots.proc_root);
        roots.sys_root = override_path("NEU_BOX_SYS_ROOT", roots.sys_root);
        roots.cgroup_root = override_path("NEU_BOX_CGROUP_ROOT", roots.cgroup_root);
        roots.state_dir = override_path("NEU_BOX_SANDBOX_STATE_DIR", roots.state_dir);
        roots
    }
}

#[derive(Default)]
pub(crate) struct TelemetryState {
    pub snapshot: Option<Value>,
    pub snapshot_at: Option<Instant>,
    pub collecting: bool,
}

pub(crate) struct Context {
    pub cfg: Roots,
    pub fs: Arc<dyn Fs>,
    pub env: Arc<dyn EnvProvider>,
    pub runner: Arc<dyn Runner>,
    pub metrics: Arc<dyn Metrics>,
    pub db_path: PathBuf,
    pub private_library_dirs: Option<Vec<String>>,
    pub numa_cache: Mutex<HashMap<String, i64>>,
    pub vendor_cache: Mutex<Option<HashMap<String, String>>>,
    pub runtime_pool: Mutex<Option<Vec<String>>>,
    pub auto_cache: Mutex<Option<Vec<String>>>,
    pub telemetry: Mutex<TelemetryState>,
    pub telemetry_cv: Condvar,
}

impl Context {
    pub(crate) fn new(
        db_path: &Path,
        cfg: Roots,
        fs: Arc<dyn Fs>,
        env: Arc<dyn EnvProvider>,
        runner: Arc<dyn Runner>,
        metrics: Arc<dyn Metrics>,
        private_library_dirs: Option<Vec<String>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            fs,
            env,
            runner,
            metrics,
            db_path: db_path.to_path_buf(),
            private_library_dirs,
            numa_cache: Mutex::new(HashMap::new()),
            vendor_cache: Mutex::new(None),
            runtime_pool: Mutex::new(None),
            auto_cache: Mutex::new(None),
            telemetry: Mutex::new(TelemetryState::default()),
            telemetry_cv: Condvar::new(),
        })
    }
}

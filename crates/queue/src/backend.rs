//! Boundary between the task scheduler and the node's privileged operations.
use anyhow::Result;
use serde_json::Value;
use std::{collections::HashMap, path::Path, sync::atomic::AtomicU8};

pub trait Backend: Send + Sync {
    fn managed(&self) -> Vec<String>;
    fn free(&self) -> Result<Vec<String>>;
    fn topology(&self, devices: &[String]) -> HashMap<String, i64>;
    fn normalize_target(&self, raw: &Value) -> Result<Value>;
    fn create(&self, name: &str, cpu: i64, mem: &str, devices: &[String]) -> Result<()>;
    /// Create a task sandbox.  Backends that need to distinguish shared-card
    /// membership may override this; the default preserves legacy behavior.
    fn create_with_sharing(
        &self,
        name: &str,
        cpu: i64,
        mem: &str,
        devices: &[String],
        shared: bool,
    ) -> Result<()> {
        let _ = shared;
        self.create(name, cpu, mem, devices)
    }
    fn destroy(&self, name: &str) -> Result<()>;
    fn hard_kill(&self, name: &str) -> Result<()>;
    fn lifecycle_status(&self) -> Value;
    fn release_session(&self, name: &str, host_pid: Option<i32>) -> Result<()>;
    /// Fresh per-card utilization percentages keyed by "major:minor".
    /// Missing or uncertain measurements MUST NOT count as idle.
    fn utilization(&self) -> Result<HashMap<String, f64>>;
    /// 0 = running, 1 = cancelled, 2 = idle timeout, 3 = preempt.
    /// Only an interrupted attempt acknowledges code 3 with error="preempted".
    /// The executor enforces its hard execution deadline. The queue owns cleanup.
    fn run(
        &self,
        task: &Value,
        name: &str,
        log: &Path,
        stop: &AtomicU8,
        started: &(dyn Fn() + Sync),
    ) -> Result<Value>;
}

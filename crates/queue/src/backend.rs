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
    fn destroy(&self, name: &str) -> Result<()>;
    fn hard_kill(&self, name: &str) -> Result<()>;
    fn lifecycle_status(&self) -> Value;
    fn release_session(&self, name: &str, host_pid: Option<i32>) -> Result<()>;
    /// Fresh per-card utilization percentages keyed by "major:minor".
    /// Missing or uncertain measurements MUST NOT count as idle.
    fn utilization(&self) -> Result<HashMap<String, f64>>;
    /// 0 = running, 1 = cancelled, 2 = idle timeout. The executor enforces its
    /// hard execution deadline. Queue owns the lifecycle including destruction.
    fn run(
        &self,
        task: &Value,
        name: &str,
        log: &Path,
        stop: &AtomicU8,
        started: &(dyn Fn() + Sync),
    ) -> Result<Value>;
}

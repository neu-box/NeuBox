#![allow(unused_crate_dependencies)]

mod api;
mod cgroup;
mod containers;
mod db;
mod docker;
mod error;
mod host;
mod intents;
mod lifecycle;
mod native;

use std::path::Path;
use std::sync::Arc;

pub use lifecycle::Isolation;

impl Isolation {
    /// Construct a lazy isolation handle bound to the supplied SQLite database.
    pub fn new(db: &Path) -> anyhow::Result<Self> {
        let platform = Arc::new(host::Platform::production());
        Ok(Self::from_parts(db, platform))
    }

    /// Construct a lazy isolation handle with an integrator-supplied device
    /// path discovery callback. The callback is invoked only when a status
    /// query resolves an existing sandbox record, and discovery errors fail
    /// closed.
    pub fn with_device_paths(
        db: &Path,
        paths: impl Fn() -> anyhow::Result<Vec<String>> + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let provider: host::DevicePathsProvider = Arc::new(paths);
        let platform = Arc::new(host::Platform::production_with_device_paths(Some(provider)));
        Ok(Self::from_parts(db, platform))
    }

    /// Test-only constructor using isolated cgroup and native-state roots.
    ///
    /// Available only with debug assertions; callers supply their own mock
    /// native helper and Unix socket independently.
    #[cfg(debug_assertions)]
    pub fn with_test_roots(
        db: &Path,
        paths: impl Fn() -> anyhow::Result<Vec<String>> + Send + Sync + 'static,
        root: &Path,
    ) -> anyhow::Result<Self> {
        let provider: host::DevicePathsProvider = Arc::new(paths);
        let mut platform = host::Platform::production_with_device_paths(Some(provider));
        platform.cgroup_root = root.join("cgroups");
        platform.native_state_dir = root.join("sandbox-state");
        Ok(Self::from_parts(db, Arc::new(platform)))
    }
}

#[cfg(test)]
mod tests;

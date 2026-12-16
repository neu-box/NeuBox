use crate::config::pause_marker_path;
use anyhow::Result;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

pub fn mark_paused() -> Result<PathBuf> {
    let marker = pause_marker_path();
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    if !marker.exists() {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&marker)?;
    }
    let _ = fs::set_permissions(&marker, fs::Permissions::from_mode(0o600));
    Ok(marker)
}

pub fn clear_pause_marker() -> Result<()> {
    let marker = pause_marker_path();
    match fs::remove_file(&marker) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

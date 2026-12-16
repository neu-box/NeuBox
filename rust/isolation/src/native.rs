use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

use crate::error::{NativeError, NativeOutput};
use crate::host::{NativeBackend, lexically_normalize};

const NATIVE_PRIVATE_LIBRARY_DIR: &str = "/usr/libexec/neu-box/lib";

pub(crate) struct NativeProcess {
    executable: PathBuf,
    timeout: Duration,
    private_dirs: Vec<PathBuf>,
}

impl NativeProcess {
    pub(crate) fn new(executable: PathBuf, timeout: Duration) -> Self {
        let mut private_dirs = vec![normalize_library_path(Path::new(
            NATIVE_PRIVATE_LIBRARY_DIR,
        ))];
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            private_dirs.push(normalize_library_path(&parent.join("_internal")));
        }
        Self {
            executable,
            timeout,
            private_dirs,
        }
    }

    fn build_args(&self, args: &[String]) -> Vec<String> {
        let mut command_args = Vec::new();
        if let Some(parent) = self.executable.parent() {
            let object_path = parent.join("device_block.o");
            if object_path.is_file() {
                command_args.push("--bpf-object".to_string());
                command_args.push(object_path.to_string_lossy().to_string());
            }
        }
        command_args.extend(args.iter().cloned());
        command_args
    }

    fn apply_environment(&self, command: &mut Command) {
        if let Some(value) = std::env::var_os("LD_LIBRARY_PATH") {
            let original = value.to_string_lossy();
            if let Some(cleaned) = sanitize_library_path(&original, &self.private_dirs) {
                match cleaned {
                    Some(text) => {
                        command.env("LD_LIBRARY_PATH", text);
                    }
                    None => {
                        command.env_remove("LD_LIBRARY_PATH");
                    }
                }
            }
        }
    }
}

impl NativeBackend for NativeProcess {
    fn run(&self, args: &[String]) -> Result<NativeOutput, NativeError> {
        let mut command = Command::new(&self.executable);
        command.args(self.build_args(args));
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        self.apply_environment(&mut command);

        let mut child = command.spawn().map_err(NativeError::Spawn)?;
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| NativeError::Io(std::io::Error::other("missing child stdout pipe")))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| NativeError::Io(std::io::Error::other("missing child stderr pipe")))?;

        let (wait_result, stdout_result, stderr_result) = std::thread::scope(|scope| {
            let stdout_handle = scope.spawn(move || {
                let mut pipe = stdout_pipe;
                let mut data = Vec::new();
                pipe.read_to_end(&mut data).map(|_| data)
            });
            let stderr_handle = scope.spawn(move || {
                let mut pipe = stderr_pipe;
                let mut data = Vec::new();
                pipe.read_to_end(&mut data).map(|_| data)
            });
            let wait_result = match child.wait_timeout(self.timeout) {
                Ok(Some(status)) => Ok(status),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(NativeError::Timeout)
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(NativeError::Io(err))
                }
            };
            let stdout_result = stdout_handle
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stdout reader panicked")))
                .map_err(NativeError::Io);
            let stderr_result = stderr_handle
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stderr reader panicked")))
                .map_err(NativeError::Io);
            (wait_result, stdout_result, stderr_result)
        });

        let status = wait_result?;
        let stdout_bytes = stdout_result?;
        let stderr_bytes = stderr_result?;
        let returncode = status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(1));
        Ok(NativeOutput {
            returncode,
            stdout: String::from_utf8_lossy(&stdout_bytes).to_string(),
            stderr: String::from_utf8_lossy(&stderr_bytes).to_string(),
        })
    }
}

fn normalize_library_path(path: &Path) -> PathBuf {
    let expanded = if let Some(text) = path.to_str() {
        crate::host::expand_tilde(text)
    } else {
        path.to_path_buf()
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    std::fs::canonicalize(&absolute).unwrap_or_else(|_| lexically_normalize(&absolute))
}

fn is_private_entry(entry: &str, private_dirs: &[PathBuf]) -> bool {
    if entry.is_empty() {
        return false;
    }
    let resolved = normalize_library_path(Path::new(entry));
    let resolved_bytes = resolved.as_os_str().as_bytes();
    for directory in private_dirs {
        let dir_bytes = directory.as_os_str().as_bytes();
        if resolved_bytes == dir_bytes {
            return true;
        }
        if resolved_bytes.len() > dir_bytes.len()
            && resolved_bytes.starts_with(dir_bytes)
            && resolved_bytes[dir_bytes.len()] == b'/'
        {
            return true;
        }
    }
    false
}

fn sanitize_library_path(value: &str, private_dirs: &[PathBuf]) -> Option<Option<String>> {
    let entries: Vec<&str> = value.split(':').collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| !is_private_entry(entry, private_dirs))
        .collect();
    if kept == entries {
        return None;
    }
    if kept.is_empty() {
        Some(None)
    } else {
        Some(Some(kept.join(":")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_drops_private_entries_and_preserves_order_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir_all(&private).unwrap();
        let private = normalize_library_path(&private);
        let value = format!(
            "/usr/lib:{}:{}:/opt/lib:",
            private.display(),
            private.join("sub").display()
        );
        let cleaned = sanitize_library_path(&value, std::slice::from_ref(&private))
            .expect("changed")
            .expect("kept entries");
        assert_eq!(cleaned, "/usr/lib:/opt/lib:");
    }

    #[test]
    fn sanitize_removes_variable_when_all_entries_private() {
        let dir = tempfile::tempdir().unwrap();
        let private = normalize_library_path(dir.path());
        let value = format!("{}:{}", private.display(), private.join("child").display());
        let cleaned =
            sanitize_library_path(&value, std::slice::from_ref(&private)).expect("changed");
        assert_eq!(cleaned, None);
    }

    #[test]
    fn sanitize_keeps_unrelated_value_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let private = normalize_library_path(dir.path());
        let result = sanitize_library_path("/usr/local/lib:", std::slice::from_ref(&private));
        assert!(result.is_none());
    }

    #[test]
    fn absolute_resolved_expands_relative_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::host::absolute_resolved(dir.path());
        assert!(path.is_absolute());
        assert_eq!(path, std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn build_args_prepends_bpf_object_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("neu-box-sandbox");
        let object = dir.path().join("device_block.o");
        std::fs::write(&object, b"inert").unwrap();
        let runner = NativeProcess::new(exe, Duration::from_secs(1));
        let args = runner.build_args(&["create".to_string(), "sbx".to_string()]);
        assert_eq!(args[0], "--bpf-object");
        assert_eq!(args[1], object.to_string_lossy());
        assert_eq!(args[2], "create");
        assert_eq!(args[3], "sbx");
    }
}

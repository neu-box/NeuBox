use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::dockerargs;

use super::StartedCommand;

pub(crate) fn default_environ() -> Vec<String> {
    dockerargs::process_env()
}

pub(crate) fn default_look_path(file: &str) -> Result<String, String> {
    dockerargs::default_look_path(file)
}

pub(crate) fn default_exec(path: &str, argv: &[String], env: &[String]) -> Result<(), String> {
    dockerargs::default_exec(path, argv, env)
}

pub(crate) fn default_probe(path: &str, args: &[String]) -> Result<Vec<u8>, String> {
    let output = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("exit status {}", output.status));
    }
    Ok(output.stdout)
}

pub(crate) fn default_output(path: &str, args: &[String]) -> Result<Vec<u8>, String> {
    let output = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("exit status {}", output.status));
    }
    Ok(output.stdout)
}

pub(crate) fn default_run(path: &str, argv: &[String], env: &[String]) -> Result<i32, String> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(path);
    if argv.len() > 1 {
        command.args(&argv[1..]);
    }
    if let Some(first) = argv.first() {
        command.arg0(first);
    }
    for entry in env {
        if let Some((key, value)) = entry.split_once('=') {
            command.env(key, value);
        } else {
            command.env_remove(entry);
        }
    }
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = command.status().map_err(|error| error.to_string())?;
    Ok(status.code().unwrap_or(-1))
}

pub(crate) fn default_start(
    path: &str,
    argv: &[String],
    env: &[String],
) -> Result<Box<dyn StartedCommand>, String> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(path);
    if argv.len() > 1 {
        command.args(&argv[1..]);
    }
    if let Some(first) = argv.first() {
        command.arg0(first);
    }
    for entry in env {
        if let Some((key, value)) = entry.split_once('=') {
            command.env(key, value);
        } else {
            command.env_remove(entry);
        }
    }
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let child = command.spawn().map_err(|error| error.to_string())?;
    let pid = child.id();
    Ok(Box::new(StartedOsCommand {
        pid,
        child: Mutex::new(Some(child)),
    }))
}

struct StartedOsCommand {
    pid: u32,
    child: Mutex<Option<std::process::Child>>,
}

impl StartedCommand for StartedOsCommand {
    fn wait(&self) -> Result<i32, String> {
        let mut child = self
            .child
            .lock()
            .map_err(|_| "child lock poisoned".to_string())?
            .take()
            .ok_or_else(|| "child already waited".to_string())?;
        let status = child.wait().map_err(|error| error.to_string())?;
        Ok(status.code().unwrap_or(-1))
    }

    fn kill(&self) -> Result<(), String> {
        let result = unsafe { libc::kill(self.pid as i32, libc::SIGKILL) };
        if result == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(error.to_string());
        }
        Ok(())
    }
}

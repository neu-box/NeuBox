use std::fmt;

/// Error raised by the container/Docker side of the isolation runtime.
///
/// The `code` is part of the wire contract returned by the HTTP endpoints.
#[derive(Debug, Clone)]
pub(crate) struct DockerExecutorError {
    pub(crate) message: String,
    pub(crate) code: String,
}

impl DockerExecutorError {
    pub(crate) fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: code.to_string(),
        }
    }

    pub(crate) fn code(&self) -> &str {
        &self.code
    }

    pub(crate) fn is_not_found(&self) -> bool {
        self.code == "docker_container_not_found"
    }
}

impl fmt::Display for DockerExecutorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DockerExecutorError {}

pub(crate) fn docker_error(code: &str, message: impl Into<String>) -> DockerExecutorError {
    DockerExecutorError::new(code, message)
}

#[derive(Debug, Clone)]
pub(crate) struct NativeOutput {
    pub(crate) returncode: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

#[derive(Debug)]
pub(crate) enum NativeError {
    Spawn(std::io::Error),
    Io(std::io::Error),
    Timeout,
}

impl fmt::Display for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NativeError::Spawn(e) => write!(f, "failed to start native helper: {e}"),
            NativeError::Io(e) => write!(f, "native helper I/O failed: {e}"),
            NativeError::Timeout => f.write_str("native helper timed out"),
        }
    }
}

impl std::error::Error for NativeError {}

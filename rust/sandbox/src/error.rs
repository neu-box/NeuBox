use std::ffi::CStr;
use std::fmt;
use std::io;

#[derive(Debug, Clone)]
pub enum SandboxError {
    InvalidArgument(String),
    Runtime(String),
    System { errno: i32, operation: String },
    ReloadRequired(String),
}

impl SandboxError {
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::InvalidArgument(message.into())
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    pub fn system(errno: i32, operation: impl Into<String>) -> Self {
        Self::System {
            errno,
            operation: operation.into(),
        }
    }

    pub fn reload_required(detail: impl AsRef<str>) -> Self {
        Self::ReloadRequired(format!(
            "{}；需要先执行 neubox node pause，再执行 neubox node setup 重新加载 BPF",
            detail.as_ref()
        ))
    }

    #[allow(dead_code)]
    pub fn is_reload_required(&self) -> bool {
        matches!(self, Self::ReloadRequired(_))
    }

    pub fn from_io(operation: &str, error: io::Error) -> Self {
        match error.raw_os_error() {
            Some(errno) => Self::system(errno, operation.to_string()),
            None => Self::runtime(format!("{operation}: {error}")),
        }
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(message)
            | Self::Runtime(message)
            | Self::ReloadRequired(message) => formatter.write_str(message),
            Self::System { errno, operation } => {
                let pointer = unsafe { crate::sys::strerror(*errno) };
                if pointer.is_null() {
                    write!(formatter, "{operation}: Unknown error {errno}")
                } else {
                    let text = unsafe { CStr::from_ptr(pointer) }.to_string_lossy();
                    write!(formatter, "{operation}: {text}")
                }
            }
        }
    }
}

impl std::error::Error for SandboxError {}

pub fn errno_now() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub fn system_from_errno(errno: i32, operation: impl Into<String>) -> SandboxError {
    SandboxError::system(errno, operation)
}

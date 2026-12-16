mod ascend;
mod bridge;
mod dynamic;
mod model;
mod nvidia;
mod system;

use crate::model::{COLLECTOR_VERSION, QueryOutput, go_quote};
use libc::{c_int, c_void};
use std::ffi::CStr;
use std::io::{self, Write};
use std::path::Path;

struct ParsedArgs {
    vendor: String,
    details: bool,
    version: bool,
    help: bool,
}

fn parse_vendor(args: &[String]) -> ParsedArgs {
    let env_details = std::env::var("NEU_BOX_DEVICE_INFO_DETAILS")
        .map(|value| value.trim() == "1")
        .unwrap_or(false);
    let mut details = env_details;
    let mut version = false;
    let mut help = false;
    let mut inferred = system::env_or("NEU_BOX_TELEMETRY_VENDOR", "");
    if inferred.is_empty() {
        let arg0 = std::env::args_os()
            .next()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let base = Path::new(&arg0)
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if base.contains("npu") || base.contains("ascend") {
            inferred = "ascend".to_string();
        } else {
            inferred = "nvidia".to_string();
        }
    }
    let mut vendor = inferred.clone();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--details" {
            details = true;
        } else if arg == "--version" {
            version = true;
        } else if arg == "--help" || arg == "-h" {
            help = true;
        } else if arg == "--self-check" {
            vendor = "__self_check__".to_string();
        } else if arg == "--vendor" && index + 1 < args.len() {
            index += 1;
            vendor = args[index].to_lowercase();
        } else if let Some(value) = arg.strip_prefix("--vendor=") {
            vendor = value.to_lowercase();
        } else if arg == "nvidia" || arg == "gpu" || arg == "nvml" {
            vendor = "nvidia".to_string();
        } else if arg == "ascend" || arg == "npu" || arg == "dcmi" {
            vendor = "ascend".to_string();
        } else if arg.starts_with('-') {
            // Unknown flags are ignored for forward-compatible thin wrappers;
            // the protocol is selected only by vendor/details env/argv.
        } else if vendor == inferred {
            let lower = arg.to_lowercase();
            if lower == "nvidia" || lower == "gpu" {
                vendor = "nvidia".to_string();
            } else if lower == "ascend" || lower == "npu" {
                vendor = "ascend".to_string();
            }
        }
        index += 1;
    }
    match vendor.as_str() {
        "nvidia" | "gpu" | "nvml" => vendor = "nvidia".to_string(),
        "ascend" | "npu" | "dcmi" => vendor = "ascend".to_string(),
        _ => {}
    }
    ParsedArgs {
        vendor,
        details,
        version,
        help,
    }
}

fn print_stdout(text: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn write_all_fd(fd: c_int, mut data: &[u8]) {
    while !data.is_empty() {
        let written = unsafe {
            libc::write(
                fd,
                data.as_ptr() as *const c_void,
                data.len() as libc::size_t,
            )
        };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            let detail = error
                .raw_os_error()
                .map(|errno| unsafe {
                    CStr::from_ptr(libc::strerror(errno))
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_else(|| error.to_string());
            eprintln!("neu-box-telemetry: write stdout: {detail}");
            std::process::exit(1);
        }
        if written == 0 {
            eprintln!("neu-box-telemetry: write stdout: short write");
            std::process::exit(1);
        }
        data = &data[written as usize..];
    }
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    let parsed = parse_vendor(&args);
    if parsed.version {
        print_stdout(&format!("neu-box-telemetry {COLLECTOR_VERSION}\n"));
        return;
    }
    if parsed.help {
        print_stdout(
            "Usage: neu-box-telemetry [nvidia|ascend] [--details] [--version]\n\
             Read-only direct NVML/DCMI collector. Driver libraries are loaded with dlopen.\n",
        );
        return;
    }
    if parsed.vendor == "__self_check__" {
        print_stdout(&format!(
            "neu-box-telemetry {COLLECTOR_VERSION} self-check ok\n"
        ));
        return;
    }

    // Reserve the real stdout for the single JSON document. Vendor driver
    // libraries may write diagnostics directly to fd 1; dup the original stdout
    // for our JSON and redirect fd 1 to stderr before any dlopen/query call.
    let mut saved_stdout: c_int = -1;
    unsafe {
        let fd = libc::dup(libc::STDOUT_FILENO);
        if fd >= 0 {
            if libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) >= 0 {
                saved_stdout = fd;
            } else {
                libc::close(fd);
            }
        }
    }

    let output = match parsed.vendor.as_str() {
        "nvidia" => QueryOutput::Nvidia(nvidia::query_nvidia(parsed.details)),
        "ascend" => QueryOutput::Ascend(ascend::query_ascend(parsed.details)),
        other => {
            eprintln!("neu-box-telemetry: unsupported vendor {}", go_quote(other));
            std::process::exit(2);
        }
    };
    let mut payload = match serde_json::to_vec(&output) {
        Ok(encoded) => encoded,
        Err(error) => {
            eprintln!("neu-box-telemetry: encode output: {error}");
            std::process::exit(1);
        }
    };
    payload.push(b'\n');
    let fd = if saved_stdout >= 0 {
        saved_stdout
    } else {
        libc::STDOUT_FILENO
    };
    write_all_fd(fd, &payload);
    if saved_stdout >= 0 {
        unsafe {
            libc::close(saved_stdout);
        }
    }
}

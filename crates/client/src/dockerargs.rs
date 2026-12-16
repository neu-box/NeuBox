use std::path::PathBuf;

use libc;

const ANNOTATION_KEY: &str = "sandbox_cgroup";

pub fn build_docker_args(annotation: &str, passthrough: &[String]) -> Vec<String> {
    let mut arguments = Vec::with_capacity(passthrough.len() + 3);
    arguments.push("run".to_string());
    if !annotation.trim().is_empty() {
        arguments.push("--annotation".to_string());
        arguments.push(format!("{}={}", ANNOTATION_KEY, annotation));
    }
    arguments.extend(passthrough.iter().cloned());
    arguments
}

// The package keeps one helper for path operations that follow Go's
// filepath.Join/Clean semantics rather than PathBuf::push semantics.
pub fn join_path(base: &str, relative: &str) -> String {
    if base.is_empty() {
        return clean_path(relative);
    }
    if relative.is_empty() {
        return clean_path(base);
    }
    clean_path(&format!("{}/{}", base, relative))
}

pub fn clean_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if let Some(last) = parts.last()
                && *last != ".."
            {
                parts.pop();
                continue;
            }
            if !absolute {
                parts.push("..");
            }
            continue;
        }
        parts.push(part);
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{}", joined)
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

pub fn path_is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

pub fn path_extension(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let dot = name.rfind('.')?;
    Some(name[dot..].to_string())
}

pub fn absolute_path(path: &str) -> Result<String, String> {
    if path_is_absolute(path) {
        return Ok(clean_path(path));
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let cwd = cwd.to_string_lossy();
    Ok(join_path(&cwd, path))
}

pub fn default_look_path(file: &str) -> Result<String, String> {
    if file.contains('/') {
        return check_executable(file);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path) {
        let candidate = if directory.as_os_str().is_empty() {
            PathBuf::from(file)
        } else {
            directory.join(file)
        };
        let rendered = candidate.to_string_lossy().to_string();
        if check_executable(&rendered).is_ok() {
            return Ok(rendered);
        }
    }
    Err(format!("executable file not found in $PATH: {}", file))
}

fn check_executable(path: &str) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if metadata.is_dir() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(format!("{} is not executable", path));
    }
    Ok(path.to_string())
}

pub fn default_exec(path: &str, argv: &[String], env: &[String]) -> Result<(), String> {
    use std::ffi::CString;
    let c_path = CString::new(path).map_err(|error| error.to_string())?;
    let c_argv = argv
        .iter()
        .map(|item| CString::new(item.as_str()).map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let c_env = env
        .iter()
        .map(|item| CString::new(item.as_str()).map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|item| item.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|item| item.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());
    let result = unsafe { libc::execve(c_path.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr()) };
    if result == -1 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

pub fn process_env() -> Vec<String> {
    std::env::vars()
        .map(|(key, value)| format!("{}={}", key, value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_docker_args_injects_annotation() {
        let passthrough = vec![
            "--rm".to_string(),
            "-it".to_string(),
            "ubuntu".to_string(),
            "bash".to_string(),
        ];
        assert_eq!(
            build_docker_args("sbx_yuxd_12345.slice", &passthrough),
            vec![
                "run",
                "--annotation",
                "sandbox_cgroup=sbx_yuxd_12345.slice",
                "--rm",
                "-it",
                "ubuntu",
                "bash"
            ]
        );
    }

    #[test]
    fn build_docker_args_passes_through_and_never_adds_runtime() {
        let passthrough = vec![
            "--".to_string(),
            "--sandbox".to_string(),
            "--annotation".to_string(),
            "sandbox_cgroup=user".to_string(),
            "--rm".to_string(),
            "ubuntu".to_string(),
        ];
        let got = build_docker_args("sbx_a.slice", &passthrough);
        let mut want = vec![
            "run".to_string(),
            "--annotation".to_string(),
            "sandbox_cgroup=sbx_a.slice".to_string(),
        ];
        want.extend(passthrough.clone());
        assert_eq!(got, want);
        assert!(!got.iter().any(|item| item == "--runtime"));
    }

    #[test]
    fn build_docker_args_without_annotation_injects_nothing() {
        assert_eq!(
            build_docker_args("", &["--rm".to_string(), "ubuntu".to_string()]),
            vec!["run", "--rm", "ubuntu"]
        );
        assert_eq!(
            build_docker_args("sbx_a.slice", &[]),
            vec!["run", "--annotation", "sandbox_cgroup=sbx_a.slice"]
        );
    }

    #[test]
    fn path_helpers_match_go_behavior() {
        assert_eq!(join_path("/home/a", "b/../c"), "/home/a/c");
        assert_eq!(join_path("/a", "/b"), "/a/b");
        assert_eq!(clean_path("/"), "/");
        assert_eq!(clean_path(""), ".");
        assert_eq!(path_extension("/x/foo.RPM"), Some(".RPM".to_string()));
        assert_eq!(path_extension("/x/foo.tar.gz"), Some(".gz".to_string()));
    }
}

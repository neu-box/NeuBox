use std::path::{Component, Path, PathBuf};

pub(crate) const NATIVE_PRIVATE_LIBRARY_DIR: &str = "/usr/libexec/neu-box/lib";
pub(crate) const LD_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => result.push("/"),
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    result.push("..");
                }
            }
            Component::Normal(name) => result.push(name),
        }
    }
    if result.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        result
    }
}

fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn normalized(path: &str) -> PathBuf {
    let expanded = expand_user(path);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(expanded.clone()))
            .unwrap_or(expanded)
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut prefix = absolute.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(&prefix) {
            let mut result = canonical;
            for item in tail.iter().rev() {
                result.push(item);
            }
            return lexical_normalize(&result);
        }
        match prefix.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !prefix.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    lexical_normalize(&absolute)
}

fn private_library_dirs() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from(NATIVE_PRIVATE_LIBRARY_DIR)];
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.join("_internal"));
    }
    let mut unique: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let normalized = normalized(&candidate.to_string_lossy());
        if !unique.contains(&normalized) {
            unique.push(normalized);
        }
    }
    unique
}

fn is_private(entry: &str, private_dirs: &[PathBuf]) -> bool {
    let resolved = normalized(entry);
    for directory in private_dirs {
        if resolved == *directory || resolved.starts_with(directory) {
            return true;
        }
    }
    false
}

pub(crate) fn sanitize_ld_library_path(value: &str) -> Option<String> {
    let private_dirs = private_library_dirs();
    let entries: Vec<&str> = value.split(':').collect();
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| entry.is_empty() || !is_private(entry, &private_dirs))
        .collect();
    if kept == entries {
        return Some(value.to_string());
    }
    if kept.is_empty() {
        return None;
    }
    Some(kept.join(":"))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_private_entries_only() {
        let cleaned =
            sanitize_ld_library_path(&format!("foo:{}:bar", NATIVE_PRIVATE_LIBRARY_DIR)).unwrap();
        assert_eq!(cleaned, "foo:bar");
        assert_eq!(sanitize_ld_library_path("/tmp"), Some("/tmp".to_string()));
        assert_eq!(sanitize_ld_library_path(NATIVE_PRIVATE_LIBRARY_DIR), None);
        assert_eq!(sanitize_ld_library_path(""), Some(String::new()));
        assert_eq!(
            sanitize_ld_library_path(&format!("{}::/tmp", NATIVE_PRIVATE_LIBRARY_DIR)),
            Some(":/tmp".to_string())
        );
    }
}

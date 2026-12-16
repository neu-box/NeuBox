use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct DeviceNode {
    pub path: String,
    pub id: i64,
    pub major: u32,
    pub minor: i64,
    pub is_char: bool,
}

pub fn scan_device_nodes(root: &str, prefix: &str) -> Vec<DeviceNode> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut raw_entries: Vec<_> = match entries.collect::<Result<Vec<_>, _>>() {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    raw_entries.sort_by_key(|entry| entry.file_name());
    let mut nodes = Vec::new();
    for entry in raw_entries {
        let raw_name = entry.file_name();
        let name = raw_name.to_string_lossy().into_owned();
        let remainder = match name.strip_prefix(prefix) {
            Some(remainder) => remainder,
            None => continue,
        };
        if remainder.is_empty() || !remainder.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let id = match remainder.parse::<i64>() {
            Ok(id) if id >= 0 => id,
            _ => continue,
        };
        let path_buf: PathBuf = Path::new(root).join(&name);
        let metadata = match fs::metadata(&path_buf) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            continue;
        }
        let path = path_buf.to_string_lossy().into_owned();
        let mut node = DeviceNode {
            path,
            id,
            major: 0,
            minor: id,
            is_char: false,
        };
        let mode = metadata.mode();
        if (mode & libc::S_IFMT) == libc::S_IFCHR {
            node.is_char = true;
            let rdev = metadata.rdev();
            node.major = device_major(rdev);
            node.minor = i64::from(device_minor(rdev));
        }
        nodes.push(node);
    }
    nodes.sort_by(|left, right| {
        left.minor
            .cmp(&right.minor)
            .then_with(|| left.id.cmp(&right.id))
    });
    nodes
}

pub fn device_major(rdev: u64) -> u32 {
    (((rdev >> 8) & 0xfff) | ((rdev >> 32) & 0xffff_f000)) as u32
}

pub fn device_minor(rdev: u64) -> u32 {
    ((rdev & 0xff) | ((rdev >> 12) & 0xffff_ff00)) as u32
}

pub fn normalize_bdf(value: &str) -> String {
    let mut text = value.trim().to_lowercase();
    if text.is_empty() {
        return String::new();
    }
    while let Some(rest) = text.strip_prefix("00000000:") {
        text = rest.to_string();
    }
    if let Some(rest) = text.strip_prefix("0000:") {
        text = rest.to_string();
    }
    text
}

#[derive(Clone, Debug)]
pub struct ProcGPU {
    pub minor: i64,
    pub bdf: String,
    pub uuid: String,
    pub path: String,
}

pub fn parse_proc_gpu_information(path: &str) -> (i64, String) {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(_) => return (-1, String::new()),
    };
    let mut minor: i64 = -1;
    let mut uuid = String::new();
    let mut start = 0usize;
    let length = data.len();
    while start < length {
        let mut index = start;
        while index < length && data[index] != b'\n' {
            index += 1;
        }
        let mut end = index;
        if end - start >= 64 * 1024 {
            return (-1, String::new());
        }
        if end > start && data[end - 1] == b'\r' {
            end -= 1;
        }
        let raw = &data[start..end];
        let line = String::from_utf8_lossy(raw);
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Device Minor:") {
            let value = value.trim();
            if let Ok(parsed) = value.parse::<i64>()
                && parsed >= 0
            {
                minor = parsed;
            }
        } else if let Some(value) = line.strip_prefix("GPU UUID:") {
            uuid = value.trim().to_string();
        }
        if index == length {
            break;
        }
        start = index + 1;
    }
    if minor < 0 {
        return (-1, String::new());
    }
    (minor, uuid)
}

pub fn scan_nvidia_procfs(root: &str) -> Vec<ProcGPU> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut raw_entries: Vec<_> = match entries.collect::<Result<Vec<_>, _>>() {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    raw_entries.sort_by_key(|entry| entry.file_name());
    let mut records = Vec::new();
    for entry in raw_entries {
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let info_path = Path::new(root)
            .join(&name)
            .join("information")
            .to_string_lossy()
            .into_owned();
        let (minor, uuid) = parse_proc_gpu_information(&info_path);
        if minor < 0 {
            continue;
        }
        records.push(ProcGPU {
            minor,
            bdf: normalize_bdf(&name),
            uuid,
            path: info_path,
        });
    }
    records.sort_by(|left, right| {
        left.minor
            .cmp(&right.minor)
            .then_with(|| left.bdf.cmp(&right.bdf))
    });
    records
}

fn parse_go_float(raw: &str) -> Option<f64> {
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "nan" | "+nan" | "-nan" => Some(f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        _ => raw.parse::<f64>().ok(),
    }
}

pub fn idle_memory_threshold_mb() -> f64 {
    let raw = std::env::var("IDLE_MEM_MB").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 200.0;
    }
    match parse_go_float(trimmed) {
        Some(value) if value < 0.0 => 200.0,
        Some(value) => value,
        None => 200.0,
    }
}

pub fn env_or(key: &str, fallback: &str) -> String {
    if let Ok(value) = std::env::var(key) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    fallback.to_string()
}

pub fn sysfs_root() -> String {
    env_or("NEU_BOX_SYSFS_ROOT", "/sys")
}

// sysfsBDFForNode attempts explicit sysfs links for a device node; missing or
// broken links stay unknown rather than falling back to card order.
pub fn sysfs_bdf_for_node(node: &DeviceNode) -> String {
    let root = sysfs_root();
    let mut candidates = Vec::new();
    if node.is_char {
        candidates.push(
            Path::new(&root)
                .join("dev")
                .join("char")
                .join(format!("{}:{}", node.major, node.minor))
                .join("device"),
        );
    }
    candidates.push(
        Path::new(&root)
            .join("class")
            .join("davinci")
            .join(format!("davinci{}", node.id))
            .join("device"),
    );
    for candidate in candidates {
        let resolved = match fs::canonicalize(&candidate) {
            Ok(resolved) => resolved,
            Err(_) => continue,
        };
        let base = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let canonical = normalize_bdf(base);
        if !canonical.is_empty() && canonical.contains(':') {
            return canonical;
        }
    }
    String::new()
}

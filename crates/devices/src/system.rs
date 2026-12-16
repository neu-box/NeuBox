use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use wait_timeout::ChildExt;

pub(crate) const NATIVE_PRIVATE_LIBRARY_DIR: &str = "/usr/libexec/neu-box/lib";
const LD_LIBRARY_PATH: &str = "LD_LIBRARY_PATH";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatInfo {
    pub mode: u32,
    pub rdev: u64,
    pub ino: u64,
}

impl StatInfo {
    pub(crate) fn is_char(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFCHR
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub(crate) fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }
}

pub(crate) trait Fs: Send + Sync {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<String>>;
    fn stat(&self, path: &Path) -> io::Result<StatInfo>;
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;
}

pub(crate) struct RealFs;

impl Fs for RealFs {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn stat(&self, path: &Path) -> io::Result<StatInfo> {
        let metadata = fs::metadata(path)?;
        Ok(StatInfo {
            mode: metadata.mode(),
            rdev: metadata.rdev(),
            ino: metadata.ino(),
        })
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }
}

pub(crate) trait EnvProvider: Send + Sync {
    fn get(&self, name: &str) -> Option<String>;
    fn vars(&self) -> HashMap<String, String>;
}

pub(crate) struct RealEnv;

impl EnvProvider for RealEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn vars(&self) -> HashMap<String, String> {
        std::env::vars_os()
            .filter_map(|(key, value)| {
                Some((
                    key.into_string().ok()?,
                    value.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CommandOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) enum RunError {
    Io(String),
    Timeout,
}

pub(crate) trait Runner: Send + Sync {
    fn run(
        &self,
        program: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        timeout: Duration,
    ) -> Result<CommandOutput, RunError>;
}

pub(crate) struct RealRunner;

impl Runner for RealRunner {
    fn run(
        &self,
        program: &Path,
        args: &[String],
        env: &HashMap<String, String>,
        timeout: Duration,
    ) -> Result<CommandOutput, RunError> {
        let mut child = Command::new(program)
            .args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|exc| RunError::Io(exc.to_string()))?;

        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| RunError::Io("无法捕获标准输出".to_string()))?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| RunError::Io("无法捕获标准错误".to_string()))?;
        let stdout_reader = std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut data);
            data
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut data);
            data
        });

        let waited = match child.wait_timeout(timeout) {
            Ok(value) => value,
            Err(exc) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(RunError::Io(exc.to_string()));
            }
        };
        if waited.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(RunError::Timeout);
        }
        let exit = waited.expect("checked above");
        let status = match exit.code() {
            Some(code) => code,
            None => {
                use std::os::unix::process::ExitStatusExt;
                -exit.signal().unwrap_or(0)
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        Ok(CommandOutput {
            status,
            stdout,
            stderr,
        })
    }
}

pub(crate) trait Metrics: Send + Sync {
    fn cpu_info(&self) -> (i64, f64);
    fn mem_info(&self) -> (i64, i64);
}

pub(crate) struct ProcMetrics {
    pub fs: Arc<dyn Fs>,
    pub proc_root: PathBuf,
}

impl ProcMetrics {
    fn read_stat(&self) -> Option<(u64, u64)> {
        let raw = self.fs.read(&self.proc_root.join("stat")).ok()?;
        let text = String::from_utf8(raw).ok()?;
        let line = text.lines().find(|line| line.starts_with("cpu "))?;
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5 {
            return None;
        }
        let mut values = Vec::new();
        for field in fields.iter().skip(1).take(8) {
            values.push(field.parse::<u64>().ok()?);
        }
        let total: u64 = values.iter().sum();
        let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
        Some((total, idle))
    }
}

impl Metrics for ProcMetrics {
    fn cpu_info(&self) -> (i64, f64) {
        let total_cpu = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        let total_cpu = if total_cpu > 0 { total_cpu as i64 } else { 0 };
        let (total1, idle1) = self.read_stat().unwrap_or((0, 0));
        std::thread::sleep(Duration::from_millis(50));
        let (total2, idle2) = self.read_stat().unwrap_or((0, 0));
        let usage = if total2 > total1 && idle2 >= idle1 {
            let delta_total = (total2 - total1) as f64;
            let delta_idle = (idle2 - idle1) as f64;
            ((delta_total - delta_idle) / delta_total * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        (total_cpu, (100.0 - usage).max(0.0))
    }

    fn mem_info(&self) -> (i64, i64) {
        let Ok(raw) = self.fs.read(&self.proc_root.join("meminfo")) else {
            return (0, 0);
        };
        let Ok(text) = String::from_utf8(raw) else {
            return (0, 0);
        };
        let mut total_kb: Option<i64> = None;
        let mut available_kb: Option<i64> = None;
        let mut free_kb: Option<i64> = None;
        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            let value = rest
                .split_whitespace()
                .next()
                .and_then(|token| token.parse::<i64>().ok());
            match key {
                "MemTotal" => total_kb = value,
                "MemAvailable" => available_kb = value,
                "MemFree" => free_kb = value,
                _ => {}
            }
        }
        let total = total_kb.unwrap_or(0).max(0) * 1024;
        let available = available_kb.or(free_kb).unwrap_or(0).max(0) * 1024;
        (total, available)
    }
}

pub(crate) fn strip_env_text(raw: &str) -> String {
    let value = raw.trim().trim_matches('"').trim_matches('\'');
    value.to_string()
}

pub(crate) fn env_text(env: &dyn EnvProvider, name: &str, default: &str) -> String {
    match env.get(name) {
        Some(value) => strip_env_text(&value),
        None => strip_env_text(default),
    }
}

pub(crate) fn expand_user_path(value: &str, env: &dyn EnvProvider) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = env.get("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if value == "~"
        && let Some(home) = env.get("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(value)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normal.pop() {
                    normal.push("..");
                }
            }
            other => normal.push(other.as_os_str()),
        }
    }
    normal
}

pub(crate) fn resolve_path(value: &str, env: &dyn EnvProvider) -> PathBuf {
    let expanded = expand_user_path(value, env);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    lexical_normalize(&absolute)
}

pub(crate) fn config_path(
    env: &dyn EnvProvider,
    fs: &dyn Fs,
    name: &str,
    default: &str,
) -> PathBuf {
    let value = env_text(env, name, "");
    let raw = if value.is_empty() { default } else { &value };
    let path = resolve_path(raw, env);
    fs.canonicalize(&path).unwrap_or(path)
}

fn os_normalize(path: &str, env: &dyn EnvProvider, fs: &dyn Fs) -> String {
    let expanded = expand_user_path(path, env);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    let normalized = lexical_normalize(&absolute);
    let resolved = fs.canonicalize(&normalized).unwrap_or(normalized);
    resolved.to_string_lossy().into_owned()
}

pub(crate) fn private_library_dirs() -> Vec<String> {
    let mut candidates = vec![NATIVE_PRIVATE_LIBRARY_DIR.to_string()];
    if let Ok(executable) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&executable).unwrap_or(executable);
        if let Some(parent) = resolved.parent() {
            candidates.push(parent.join("_internal").to_string_lossy().into_owned());
        }
    }
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

fn is_private(entry: &str, private_dirs: &[String], env: &dyn EnvProvider, fs: &dyn Fs) -> bool {
    let resolved = os_normalize(entry, env, fs);
    for directory in private_dirs {
        let private = os_normalize(directory, env, fs);
        let prefix = format!("{private}{}", std::path::MAIN_SEPARATOR);
        if resolved == private || resolved.starts_with(&prefix) {
            return true;
        }
    }
    false
}

pub(crate) fn sanitize_execution_environment(
    environment: &HashMap<String, String>,
    env: &dyn EnvProvider,
    private_dirs: Option<&[String]>,
    fs: &dyn Fs,
) -> HashMap<String, String> {
    let mut result = environment.clone();
    let Some(original) = result.get(LD_LIBRARY_PATH).cloned() else {
        return result;
    };
    let entries: Vec<&str> = original.split(':').collect();
    let computed;
    let directories: &[String] = match private_dirs {
        Some(directories) => directories,
        None => {
            computed = private_library_dirs();
            &computed
        }
    };
    let kept: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| entry.is_empty() || !is_private(entry, directories, env, fs))
        .collect();
    if kept == entries {
        return result;
    }
    let cleaned = kept.join(":");
    if !kept.is_empty() {
        result.insert(LD_LIBRARY_PATH.to_string(), cleaned);
    } else {
        result.remove(LD_LIBRARY_PATH);
    }
    result
}

#[cfg(test)]
pub(crate) fn encode_dev(major: u64, minor: u64) -> u64 {
    ((major & 0xffff_f000) << 32)
        | ((major & 0x0000_0fff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0x0000_00ff)
}

pub(crate) fn dev_major(rdev: u64) -> u32 {
    libc::major(rdev as libc::dev_t)
}

pub(crate) fn dev_minor(rdev: u64) -> u32 {
    libc::minor(rdev as libc::dev_t)
}

pub(crate) fn wall_time() -> f64 {
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    nanos as f64 / 1_000_000_000.0
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Clone)]
    enum Node {
        Dir { ino: u64 },
        File { data: Vec<u8>, ino: u64 },
        Char { rdev: u64, ino: u64 },
        Symlink { target: PathBuf },
    }

    pub(crate) struct FakeFs {
        nodes: Mutex<BTreeMap<PathBuf, Node>>,
        next_ino: Mutex<u64>,
        fail_read_dir: Mutex<Option<PathBuf>>,
    }

    impl FakeFs {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                nodes: Mutex::new(BTreeMap::new()),
                next_ino: Mutex::new(100),
                fail_read_dir: Mutex::new(None),
            })
        }

        pub(crate) fn next_ino(&self) -> u64 {
            let mut guard = self.next_ino.lock().unwrap();
            let value = *guard;
            *guard += 1;
            value
        }

        fn ensure_parent(&self, path: &Path) {
            let mut guard = self.nodes.lock().unwrap();
            if path == Path::new("/") {
                return;
            }
            let mut current = PathBuf::new();
            for component in path.components() {
                current.push(component.as_os_str());
                if current == path {
                    break;
                }
                if !guard.contains_key(&current) {
                    let ino = self.next_ino();
                    guard.insert(current.clone(), Node::Dir { ino });
                }
            }
        }

        pub(crate) fn add_dir(&self, path: impl AsRef<Path>) {
            let path = path.as_ref().to_path_buf();
            self.ensure_parent(&path);
            let ino = self.next_ino();
            self.nodes.lock().unwrap().insert(path, Node::Dir { ino });
        }

        pub(crate) fn add_file(&self, path: impl AsRef<Path>, data: impl Into<Vec<u8>>) {
            let path = path.as_ref().to_path_buf();
            self.ensure_parent(&path);
            let ino = self.next_ino();
            self.nodes.lock().unwrap().insert(
                path,
                Node::File {
                    data: data.into(),
                    ino,
                },
            );
        }

        pub(crate) fn add_char(&self, path: impl AsRef<Path>, major: u64, minor: u64) {
            let path = path.as_ref().to_path_buf();
            self.ensure_parent(&path);
            let ino = self.next_ino();
            self.nodes.lock().unwrap().insert(
                path,
                Node::Char {
                    rdev: encode_dev(major, minor),
                    ino,
                },
            );
        }

        pub(crate) fn add_symlink(&self, path: impl AsRef<Path>, target: impl AsRef<Path>) {
            let path = path.as_ref().to_path_buf();
            self.ensure_parent(&path);
            self.nodes.lock().unwrap().insert(
                path,
                Node::Symlink {
                    target: target.as_ref().to_path_buf(),
                },
            );
        }

        pub(crate) fn set_dir_ino(&self, path: impl AsRef<Path>, ino: u64) {
            let path = path.as_ref().to_path_buf();
            self.ensure_parent(&path);
            self.nodes.lock().unwrap().insert(path, Node::Dir { ino });
        }

        pub(crate) fn fail_read_dir(&self, path: impl AsRef<Path>) {
            *self.fail_read_dir.lock().unwrap() = Some(path.as_ref().to_path_buf());
        }
    }

    impl Fs for FakeFs {
        fn read_dir(&self, path: &Path) -> io::Result<Vec<String>> {
            if let Some(fail) = self.fail_read_dir.lock().unwrap().as_ref()
                && fail == path
            {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "fake"));
            }
            let nodes = self.nodes.lock().unwrap();
            match nodes.get(path) {
                Some(Node::Dir { .. }) => {}
                Some(_) => {
                    return Err(io::Error::new(io::ErrorKind::NotADirectory, "not dir"));
                }
                None => return Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
            }
            let mut names = Vec::new();
            for key in nodes.keys() {
                if key.parent() == Some(path)
                    && let Some(name) = key.file_name()
                {
                    names.push(name.to_string_lossy().into_owned());
                }
            }
            names.sort();
            Ok(names)
        }

        fn stat(&self, path: &Path) -> io::Result<StatInfo> {
            let nodes = self.nodes.lock().unwrap();
            fn lookup(
                nodes: &BTreeMap<PathBuf, Node>,
                path: &Path,
                depth: usize,
            ) -> io::Result<(u32, u64, u64)> {
                if depth > 16 {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "loop"));
                }
                let Some(node) = nodes.get(path) else {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "not found"));
                };
                match node {
                    Node::Dir { ino } => Ok((libc::S_IFDIR | 0o755, 0, *ino)),
                    Node::File { ino, .. } => Ok((libc::S_IFREG | 0o644, 0, *ino)),
                    Node::Char { rdev, ino } => Ok((libc::S_IFCHR | 0o600, *rdev, *ino)),
                    Node::Symlink { target, .. } => {
                        if target.is_absolute() {
                            lookup(nodes, target, depth + 1)
                        } else {
                            let base = path.parent().unwrap_or(Path::new("/"));
                            lookup(nodes, &base.join(target), depth + 1)
                        }
                    }
                }
            }
            let (mode, rdev, ino) = lookup(&nodes, path, 0)?;
            Ok(StatInfo { mode, rdev, ino })
        }

        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            let nodes = self.nodes.lock().unwrap();
            fn resolve(
                nodes: &BTreeMap<PathBuf, Node>,
                path: &Path,
                depth: usize,
            ) -> io::Result<PathBuf> {
                if depth > 32 {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "loop"));
                }
                let normalized = lexical_normalize(path);
                let mut current = PathBuf::from("/");
                for component in normalized.components() {
                    match component {
                        Component::RootDir => {}
                        Component::CurDir => {}
                        Component::ParentDir => {
                            current.pop();
                        }
                        Component::Normal(name) => {
                            current.push(name);
                            if let Some(Node::Symlink { target, .. }) = nodes.get(&current) {
                                let joined = if target.is_absolute() {
                                    target.clone()
                                } else {
                                    let base =
                                        current.parent().unwrap_or(Path::new("/")).to_path_buf();
                                    base.join(target)
                                };
                                current = resolve(nodes, &joined, depth + 1)?;
                            } else if !nodes.contains_key(&current) {
                                return Err(io::Error::new(io::ErrorKind::NotFound, "not found"));
                            }
                        }
                        Component::Prefix(_) => {}
                    }
                }
                Ok(current)
            }
            resolve(&nodes, path, 0)
        }

        fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
            let nodes = self.nodes.lock().unwrap();
            fn resolve(
                nodes: &BTreeMap<PathBuf, Node>,
                path: &Path,
                depth: usize,
            ) -> io::Result<Vec<u8>> {
                if depth > 16 {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "loop"));
                }
                match nodes.get(path) {
                    Some(Node::File { data, .. }) => Ok(data.clone()),
                    Some(Node::Symlink { target, .. }) => {
                        let joined = if target.is_absolute() {
                            target.clone()
                        } else {
                            path.parent().unwrap_or(Path::new("/")).join(target)
                        };
                        resolve(nodes, &joined, depth + 1)
                    }
                    Some(Node::Dir { .. }) => {
                        Err(io::Error::new(io::ErrorKind::IsADirectory, "dir"))
                    }
                    Some(Node::Char { .. }) => {
                        Err(io::Error::new(io::ErrorKind::InvalidInput, "char"))
                    }
                    None => Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
                }
            }
            resolve(&nodes, path, 0)
        }
    }

    pub(crate) struct FakeEnv {
        pub values: Mutex<HashMap<String, String>>,
    }

    impl FakeEnv {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                values: Mutex::new(HashMap::new()),
            })
        }

        pub(crate) fn set(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
        }

        pub(crate) fn remove(&self, key: &str) {
            self.values.lock().unwrap().remove(key);
        }
    }

    impl EnvProvider for FakeEnv {
        fn get(&self, name: &str) -> Option<String> {
            self.values.lock().unwrap().get(name).cloned()
        }

        fn vars(&self) -> HashMap<String, String> {
            self.values.lock().unwrap().clone()
        }
    }

    #[derive(Clone, Debug)]
    struct RunCall {
        program: PathBuf,
        args: Vec<String>,
        env: HashMap<String, String>,
        timeout: Duration,
    }

    pub(crate) enum FakeRun {
        Output {
            status: i32,
            stdout: String,
            stderr: String,
        },
        Error(RunError),
    }

    pub(crate) type CallRecord = (PathBuf, Vec<String>, HashMap<String, String>, Duration);

    pub(crate) struct FakeRunner {
        calls: Mutex<Vec<RunCall>>,
        responses: Mutex<Vec<FakeRun>>,
    }

    impl FakeRunner {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn push_output(&self, status: i32, stdout: &str, stderr: &str) {
            self.responses.lock().unwrap().push(FakeRun::Output {
                status,
                stdout: stdout.to_string(),
                stderr: stderr.to_string(),
            });
        }

        pub(crate) fn push_error(&self, error: RunError) {
            self.responses.lock().unwrap().push(FakeRun::Error(error));
        }

        pub(crate) fn calls(&self) -> Vec<CallRecord> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|call| {
                    (
                        call.program.clone(),
                        call.args.clone(),
                        call.env.clone(),
                        call.timeout,
                    )
                })
                .collect()
        }

        pub(crate) fn clear(&self) {
            self.calls.lock().unwrap().clear();
            self.responses.lock().unwrap().clear();
        }
    }

    impl Runner for FakeRunner {
        fn run(
            &self,
            program: &Path,
            args: &[String],
            env: &HashMap<String, String>,
            timeout: Duration,
        ) -> Result<CommandOutput, RunError> {
            self.calls.lock().unwrap().push(RunCall {
                program: program.to_path_buf(),
                args: args.to_vec(),
                env: env.clone(),
                timeout,
            });
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                return Err(RunError::Io("no fake response".to_string()));
            }
            match responses.remove(0) {
                FakeRun::Output {
                    status,
                    stdout,
                    stderr,
                } => Ok(CommandOutput {
                    status,
                    stdout: stdout.into_bytes(),
                    stderr: stderr.into_bytes(),
                }),
                FakeRun::Error(error) => Err(error),
            }
        }
    }

    pub(crate) struct FakeMetrics {
        pub cpu: std::sync::Mutex<(i64, f64)>,
        pub mem: std::sync::Mutex<(i64, i64)>,
    }

    impl FakeMetrics {
        pub(crate) fn new(
            cpu_total: i64,
            cpu_idle: f64,
            mem_total: i64,
            mem_idle: i64,
        ) -> Arc<Self> {
            Arc::new(Self {
                cpu: std::sync::Mutex::new((cpu_total, cpu_idle)),
                mem: std::sync::Mutex::new((mem_total, mem_idle)),
            })
        }
    }

    impl Metrics for FakeMetrics {
        fn cpu_info(&self) -> (i64, f64) {
            *self.cpu.lock().unwrap()
        }

        fn mem_info(&self) -> (i64, i64) {
            *self.mem.lock().unwrap()
        }
    }
}

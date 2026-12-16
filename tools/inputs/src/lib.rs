//! Manage the pinned, project-local materials for the portable release build.
//!
//! The repository tracks the small lock file and this tool. Large input archives
//! (SQLite, libbpf) and builder images live in the ignored project cache
//! (`build/portable-cache`). Three workflows are supported:
//!
//! * `prepare` - explicitly online: download missing pinned archives into the
//!   project cache, verify their SHA256, and optionally pull the pinned builder
//!   image.
//! * `verify` - offline: check that every material the build needs is present
//!   and hash-correct. It never downloads anything, so a missing material fails
//!   the build instead of silently fetching a different version.
//! * `export` / `import` - move the materials (including a saved builder image)
//!   to/from another machine as one offline bundle.
//!
//! The container entry script reads the cache through a `links-<arch>` directory
//! with relative symlinks, so the same paths work inside the mounted container.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const ARCHES: [&str; 2] = ["arm64", "amd64"];
const CONTEXT_FILES: [&str; 2] = ["Dockerfile.bullseye", "versions.lock.json"];

#[derive(Debug)]
pub enum Error {
    Input(String),
    Command(String),
    Io(String),
}

impl Error {
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Input(_) | Error::Io(_) => 2,
            Error::Command(_) => 1,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Input(message) | Error::Command(message) | Error::Io(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io(error.to_string())
    }
}

pub fn repo_root() -> PathBuf {
    if let Some(root) = std::env::var_os("NEUBOX_PROJECT_ROOT") {
        return PathBuf::from(root);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn expand_tilde(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if (text == "~" || text.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        let mut expanded = PathBuf::from(home);
        if text.len() > 1 {
            expanded.push(&text[2..]);
        }
        return expanded;
    }
    path.to_path_buf()
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut output = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => output.push(prefix.as_os_str()),
            Component::RootDir => output.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                output.pop();
            }
            Component::Normal(value) => output.push(value),
        }
    }
    if output.as_os_str().is_empty() {
        output.push(".");
    }
    output
}

pub fn resolve_path(path: &Path) -> Result<PathBuf, Error> {
    let expanded = expand_tilde(path);
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    };
    if let Ok(canonical) = fs::canonicalize(&absolute) {
        return Ok(canonical);
    }
    let normalized = normalize_lexical(&absolute);
    if let Ok(canonical) = fs::canonicalize(&normalized) {
        return Ok(canonical);
    }
    let mut suffix: Vec<OsString> = Vec::new();
    let mut current = normalized.as_path();
    while fs::symlink_metadata(current).is_err() {
        let Some(name) = current.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    let mut base = fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
    for name in suffix.iter().rev() {
        base.push(name);
    }
    Ok(normalize_lexical(&base))
}

pub fn host_arch() -> Result<String, Error> {
    let machine = std::env::consts::ARCH.to_ascii_lowercase();
    match machine.as_str() {
        "aarch64" | "arm64" => Ok("arm64".to_string()),
        "x86_64" | "amd64" => Ok("amd64".to_string()),
        other => Err(Error::Input(format!("unsupported architecture: {other}"))),
    }
}

fn check_arch(arch: &str) -> Result<(), Error> {
    if ARCHES.contains(&arch) {
        Ok(())
    } else {
        Err(Error::Input(format!("unsupported architecture: {arch}")))
    }
}

fn json_str<'a>(data: &'a Value, section: &str, key: &str) -> Result<&'a str, Error> {
    data.get(section)
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Input(format!("input lock is missing {section}.{key}")))
}

pub fn load_lock(path: &Path) -> Result<Value, Error> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::Input(format!(
                "missing input lock: {}",
                path.display()
            )));
        }
        Err(error) => {
            return Err(Error::Input(format!(
                "cannot read input lock {}: {error}",
                path.display()
            )));
        }
    };
    let data: Value = serde_json::from_str(&text)
        .map_err(|error| Error::Input(format!("invalid input lock {}: {error}", path.display())))?;
    if !data.is_object() {
        return Err(Error::Input(format!(
            "invalid input lock {}: expected an object",
            path.display()
        )));
    }
    for (section, key) in [
        ("libbpf", "sha256"),
        ("sqlite", "sha256"),
        ("builder", "digest"),
        ("builder", "image"),
    ] {
        json_str(&data, section, key)?;
    }
    Ok(data)
}

pub fn lock_digest(path: &Path) -> Result<String, Error> {
    Ok(sha256_file(path)?)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut stream = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

pub fn image_ref(lock: &Value) -> Result<String, Error> {
    let image = json_str(lock, "builder", "image")?;
    let digest = json_str(lock, "builder", "digest")?;
    Ok(format!("{image}@{digest}"))
}

pub fn sqlite_version(lock: &Value) -> Result<String, Error> {
    Ok(json_str(lock, "sqlite", "version")?.to_string())
}

#[derive(Debug, Clone)]
pub struct Material {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub kind: String,
}

fn libbpf_entry(lock: &Value) -> Result<Material, Error> {
    let version = json_str(lock, "libbpf", "version")?;
    Ok(Material {
        name: format!("libbpf-{version}.tar.gz"),
        url: json_str(lock, "libbpf", "url")?.to_string(),
        sha256: json_str(lock, "libbpf", "sha256")?.to_string(),
        kind: "libbpf".to_string(),
    })
}

fn sqlite_entry(lock: &Value) -> Result<Material, Error> {
    let url = json_str(lock, "sqlite", "url")?;
    let archive = lock
        .get("sqlite")
        .and_then(|value| value.get("archive"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let name = match archive {
        Some(value) => value.to_string(),
        None => url.rsplit('/').next().unwrap_or("").to_string(),
    };
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(Error::Input(
            "SQLite lock must name the exact archive basename".to_string(),
        ));
    }
    Ok(Material {
        name,
        url: url.to_string(),
        sha256: json_str(lock, "sqlite", "sha256")?.to_string(),
        kind: "sqlite".to_string(),
    })
}

pub fn required_materials(lock: &Value, arch: &str) -> Result<Vec<Material>, Error> {
    check_arch(arch)?;
    Ok(vec![libbpf_entry(lock)?, sqlite_entry(lock)?])
}

pub fn cache_file(cache: &Path, material: &Material) -> PathBuf {
    cache
        .join("archives")
        .join(&material.sha256)
        .join(&material.name)
}

fn check_material(path: &Path, material: &Material) -> Result<(), Error> {
    if !path.is_file() {
        return Err(Error::Input(format!(
            "missing pinned {} input {}: {}",
            material.kind,
            material.name,
            path.display()
        )));
    }
    let observed = sha256_file(path)?;
    if observed != material.sha256 {
        return Err(Error::Input(format!(
            "SHA256 mismatch for {}: expected {}, got {observed}",
            material.name, material.sha256
        )));
    }
    Ok(())
}

pub fn link_dir(cache: &Path, arch: &str) -> PathBuf {
    cache.join(format!("links-{arch}"))
}

pub fn materialize_links(cache: &Path, lock: &Value, arch: &str) -> Result<PathBuf, Error> {
    let directory = link_dir(cache, arch);
    fs::create_dir_all(&directory)?;
    for material in required_materials(lock, arch)? {
        let source = cache_file(cache, &material);
        check_material(&source, &material)?;
        let link = directory.join(&material.name);
        let relative = Path::new("..")
            .join("archives")
            .join(&material.sha256)
            .join(&material.name);
        if let Ok(metadata) = fs::symlink_metadata(&link) {
            if metadata.file_type().is_symlink() || metadata.is_file() {
                fs::remove_file(&link)?;
            } else if metadata.is_dir() {
                return Err(Error::Io(format!(
                    "cannot replace link directory: {}",
                    link.display()
                )));
            }
        } else if link.exists() {
            fs::remove_file(&link)?;
        }
        std::os::unix::fs::symlink(&relative, &link)?;
    }
    Ok(directory)
}

fn temporary_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .map(OsString::from)
        .unwrap_or_default();
    name.push(".part");
    destination.with_file_name(name)
}

fn download(url: &str, destination: &Path) -> Result<(), Error> {
    println!("fetch: {url}");
    let _ = io::stdout().flush();
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let status = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(destination)
        .arg(url)
        .status()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !status.success() {
        return Err(Error::Io(format!(
            "failed to fetch {url}: curl exited with {status}"
        )));
    }
    Ok(())
}

pub fn prepare(cache: &Path, lock: &Path, arch: &str, with_image: bool) -> Result<(), Error> {
    let data = load_lock(lock)?;
    fs::create_dir_all(cache)?;
    for material in required_materials(&data, arch)? {
        let destination = cache_file(cache, &material);
        if destination.is_file() {
            check_material(&destination, &material)?;
            println!("ok: {}", destination.display());
            continue;
        }
        let temporary = temporary_path(&destination);
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
        let result = (|| -> Result<(), Error> {
            download(&material.url, &temporary)?;
            let observed = sha256_file(&temporary)?;
            if observed != material.sha256 {
                return Err(Error::Input(format!(
                    "downloaded {} has SHA256 {observed}, expected {}",
                    material.name, material.sha256
                )));
            }
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&temporary, &destination)?;
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        result?;
        println!("ok: {}", destination.display());
    }
    materialize_links(cache, &data, arch)?;
    if with_image {
        let reference = image_ref(&data)?;
        run_stream(&["docker".to_string(), "pull".to_string(), reference.clone()])?;
        run_stream(&[
            "docker".to_string(),
            "image".to_string(),
            "inspect".to_string(),
            reference,
        ])?;
    }
    Ok(())
}

pub fn verify(
    cache: &Path,
    lock: &Path,
    arch: &str,
    require_base_image: bool,
) -> Result<Vec<PathBuf>, Error> {
    let data = load_lock(lock)?;
    let mut present = Vec::new();
    for material in required_materials(&data, arch)? {
        let path = cache_file(cache, &material);
        check_material(&path, &material)?;
        present.push(path);
    }
    materialize_links(cache, &data, arch)?;
    if require_base_image {
        let reference = image_ref(&data)?;
        run_quiet(
            &[
                "docker".to_string(),
                "image".to_string(),
                "inspect".to_string(),
                reference,
            ],
            "pinned base image is not present locally; run `neubox-inputs prepare --with-image` or import an offline bundle",
        )?;
    }
    Ok(present)
}

fn run_stream(command: &[String]) -> Result<(), Error> {
    println!("+ {}", command.join(" "));
    let Some(program) = command.first() else {
        return Err(Error::Io("empty command".to_string()));
    };
    let status = Command::new(program)
        .args(&command[1..])
        .status()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !status.success() {
        return Err(Error::Command(format!(
            "command failed: {}",
            command.join(" ")
        )));
    }
    Ok(())
}

fn capture(command: &[String]) -> Result<String, Error> {
    let Some(program) = command.first() else {
        return Err(Error::Io("empty command".to_string()));
    };
    let output = Command::new(program)
        .args(&command[1..])
        .output()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !output.status.success() {
        return Err(Error::Command(format!(
            "command failed: {}",
            command.join(" ")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_quiet(command: &[String], message: &str) -> Result<(), Error> {
    let Some(program) = command.first() else {
        return Err(Error::Io("empty command".to_string()));
    };
    let output = Command::new(program)
        .args(&command[1..])
        .output()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !output.status.success() {
        let raw = if !output.stderr.is_empty() {
            &output.stderr
        } else {
            &output.stdout
        };
        let detail = String::from_utf8_lossy(raw).trim().to_string();
        return Err(Error::Input(if detail.is_empty() {
            message.to_string()
        } else {
            format!("{message}: {detail}")
        }));
    }
    Ok(())
}

fn python_repr_string(value: Option<&str>) -> String {
    match value {
        None => "None".to_string(),
        Some(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[derive(Debug)]
pub struct Provenance {
    pub image: String,
    pub id: Value,
    pub labels: Value,
}

fn validate_image_inspect(
    image: &str,
    arch: &str,
    lock_path: &Path,
    data: &Value,
    output: &str,
) -> Result<Provenance, Error> {
    let expected_lock = lock_digest(lock_path)?;
    let expected_base = image_ref(data)?;
    let images: Value = serde_json::from_str(output).map_err(|_| {
        Error::Input(format!(
            "docker image inspect returned invalid JSON for {image}"
        ))
    })?;
    let image_data = images
        .as_array()
        .and_then(|items| items.first())
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::Input(format!(
                "docker image inspect returned no image for {image}"
            ))
        })?;
    let labels = image_data
        .get("Config")
        .and_then(Value::as_object)
        .and_then(|config| config.get("Labels"))
        .and_then(Value::as_object);
    let label =
        |key: &str| -> Option<&str> { labels.and_then(|map| map.get(key)).and_then(Value::as_str) };
    let architecture = image_data.get("Architecture").and_then(Value::as_str);
    let os = image_data.get("Os").and_then(Value::as_str);
    let checks = [
        ("architecture", architecture, arch),
        ("os", os, "linux"),
        (
            "org.neubox.portable.schema",
            label("org.neubox.portable.schema"),
            "1",
        ),
        (
            "org.neubox.portable.lock-sha256",
            label("org.neubox.portable.lock-sha256"),
            expected_lock.as_str(),
        ),
        (
            "org.neubox.portable.base-image",
            label("org.neubox.portable.base-image"),
            expected_base.as_str(),
        ),
    ];
    let mut failures = Vec::new();
    for (name, observed, expected) in checks {
        if observed != Some(expected) {
            failures.push(format!(
                "{name}: got {}, expected {}",
                python_repr_string(observed),
                python_repr_string(Some(expected))
            ));
        }
    }
    if !failures.is_empty() {
        return Err(Error::Input(format!(
            "builder image '{image}' does not match the pinned lock:\n  {}\nRebuild with --prepare (online) or import the matching offline bundle; an arbitrary preexisting tag is not trusted.",
            failures.join("\n  ")
        )));
    }
    Ok(Provenance {
        image: image.to_string(),
        id: image_data.get("Id").cloned().unwrap_or(Value::Null),
        labels: Value::Object(labels.cloned().unwrap_or_default()),
    })
}

pub fn validate_image(image: &str, arch: &str, lock_path: &Path) -> Result<Provenance, Error> {
    let data = load_lock(lock_path)?;
    let output = capture(&[
        "docker".to_string(),
        "image".to_string(),
        "inspect".to_string(),
        image.to_string(),
    ])?;
    validate_image_inspect(image, arch, lock_path, &data, &output)
}

fn registry_inventory(root: &Path) -> Result<BTreeMap<String, String>, Error> {
    let mut files = BTreeMap::new();
    let canonical_root = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(files),
        Err(error) => return Err(Error::Io(error.to_string())),
    };
    if !canonical_root.is_dir() {
        return Ok(files);
    }

    let index_root = root.join("index");
    match fs::symlink_metadata(&index_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::Input(
                "unexpected link in the public Cargo cache".to_string(),
            ));
        }
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = fs::read_dir(&index_root)?.collect::<io::Result<Vec<_>>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with("index.crates.io-") {
                    continue;
                }
                let directory = entry.path();
                let metadata = fs::symlink_metadata(&directory)?;
                if metadata.file_type().is_symlink() {
                    return Err(Error::Input(
                        "unexpected link in the public Cargo cache".to_string(),
                    ));
                }
                if !metadata.is_dir() {
                    continue;
                }
                let config = directory.join("config.json");
                if let Ok(config_metadata) = fs::symlink_metadata(&config) {
                    if config_metadata.file_type().is_symlink() {
                        return Err(Error::Input(
                            "unexpected link in the public Cargo cache".to_string(),
                        ));
                    }
                    if config_metadata.is_file() {
                        record_registry_file(root, &canonical_root, &config, &mut files)?;
                    }
                }
                let cache_dir = directory.join(".cache");
                if let Ok(cache_metadata) = fs::symlink_metadata(&cache_dir) {
                    if cache_metadata.file_type().is_symlink() {
                        return Err(Error::Input(
                            "unexpected link in the public Cargo cache".to_string(),
                        ));
                    }
                    if cache_metadata.is_dir() {
                        walk_registry_tree(root, &canonical_root, &cache_dir, &mut files)?;
                    }
                }
            }
        }
        _ => {}
    }

    let cache_root = root.join("cache");
    match fs::symlink_metadata(&cache_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::Input(
                "unexpected link in the public Cargo cache".to_string(),
            ));
        }
        Ok(metadata) if metadata.is_dir() => {
            let mut entries = fs::read_dir(&cache_root)?.collect::<io::Result<Vec<_>>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with("index.crates.io-") {
                    continue;
                }
                let directory = entry.path();
                let metadata = fs::symlink_metadata(&directory)?;
                if metadata.file_type().is_symlink() {
                    return Err(Error::Input(
                        "unexpected link in the public Cargo cache".to_string(),
                    ));
                }
                if !metadata.is_dir() {
                    continue;
                }
                let mut children = fs::read_dir(&directory)?.collect::<io::Result<Vec<_>>>()?;
                children.sort_by_key(|child| child.file_name());
                for child in children {
                    if !child.file_name().to_string_lossy().ends_with(".crate") {
                        continue;
                    }
                    let path = child.path();
                    let metadata = fs::symlink_metadata(&path)?;
                    if metadata.file_type().is_symlink() {
                        return Err(Error::Input(
                            "unexpected link in the public Cargo cache".to_string(),
                        ));
                    }
                    if metadata.is_file() {
                        record_registry_file(root, &canonical_root, &path, &mut files)?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(files)
}

fn walk_registry_tree(
    root: &Path,
    canonical_root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, String>,
) -> Result<(), Error> {
    let mut entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Input(
                "unexpected link in the public Cargo cache".to_string(),
            ));
        }
        if metadata.is_dir() {
            walk_registry_tree(root, canonical_root, &path, files)?;
        } else if metadata.is_file() {
            record_registry_file(root, canonical_root, &path, files)?;
        }
    }
    Ok(())
}

fn record_registry_file(
    root: &Path,
    canonical_root: &Path,
    path: &Path,
    files: &mut BTreeMap<String, String>,
) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Input(
            "unexpected link in the public Cargo cache".to_string(),
        ));
    }
    let resolved = fs::canonicalize(path)?;
    if !resolved.starts_with(canonical_root) || resolved == canonical_root {
        return Err(Error::Input(
            "unexpected link in the public Cargo cache".to_string(),
        ));
    }
    let relative = path
        .strip_prefix(root)
        .map_err(|_| Error::Input("unexpected link in the public Cargo cache".to_string()))?;
    let key = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    files.insert(key, sha256_file(path)?);
    Ok(())
}

fn invalid_registry_destination() -> Error {
    Error::Input("invalid Cargo registry destination".to_string())
}

fn copy_registry(
    source: &Path,
    target: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), Error> {
    fs::create_dir_all(target)?;
    let canonical_target = fs::canonicalize(target)?;
    for relative in files.keys() {
        let parts: Vec<&str> = relative.split('/').collect();
        if parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
        {
            return Err(invalid_registry_destination());
        }
        let relative_path: PathBuf = parts.iter().collect();
        let destination = target.join(&relative_path);
        let mut current = target.to_path_buf();
        for part in &parts {
            current.push(part);
            if let Ok(metadata) = fs::symlink_metadata(&current)
                && metadata.file_type().is_symlink()
            {
                return Err(invalid_registry_destination());
            }
        }
        let parent = destination
            .parent()
            .ok_or_else(invalid_registry_destination)?;
        fs::create_dir_all(parent)?;
        let canonical_parent = fs::canonicalize(parent)?;
        if !canonical_parent.starts_with(&canonical_target) {
            return Err(invalid_registry_destination());
        }
        if let Ok(metadata) = fs::symlink_metadata(&destination)
            && metadata.file_type().is_symlink()
        {
            return Err(invalid_registry_destination());
        }
        let source_path = source.join(&relative_path);
        fs::copy(&source_path, &destination)?;
    }
    Ok(())
}

pub fn export_bundle(
    cache: &Path,
    lock: &Path,
    arch: &str,
    output: &Path,
    builder_image: Option<&str>,
) -> Result<PathBuf, Error> {
    let data = load_lock(lock)?;
    verify(cache, lock, arch, false)?;
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = tempfile::Builder::new()
        .prefix("neubox-offline-")
        .tempdir()
        .map_err(|error| Error::Io(error.to_string()))?;
    let staging = temporary.path().join("portable-materials");
    fs::create_dir_all(staging.join("archives"))?;
    fs::copy(lock, staging.join("versions.lock.json"))?;
    let materials = required_materials(&data, arch)?;
    for material in &materials {
        let source = cache_file(cache, material);
        let destination = staging
            .join("archives")
            .join(&material.sha256)
            .join(&material.name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, &destination)?;
    }

    let mut manifest = Map::new();
    manifest.insert("schema".to_string(), json!(1));
    manifest.insert("architecture".to_string(), json!(arch));
    manifest.insert(
        "glibc".to_string(),
        json!(json_str(&data, "baseline", "glibc")?),
    );
    let lock_sha = lock_digest(lock)?;
    manifest.insert("lock_sha256".to_string(), json!(lock_sha));
    let archives: Vec<Value> = materials
        .iter()
        .map(|material| {
            json!({
                "name": material.name,
                "sha256": material.sha256,
            })
        })
        .collect();
    manifest.insert("archives".to_string(), Value::Array(archives));

    let registry = cache.join(format!("cargo-{arch}")).join("registry");
    let files = registry_inventory(&registry)?;
    if !files.is_empty() {
        let cargo_lock_path = repo_root().join("Cargo.lock");
        let mut cargo = Map::new();
        cargo.insert(
            "lock_sha256".to_string(),
            json!(lock_digest(&cargo_lock_path)?),
        );
        let files_value = Value::Object(
            files
                .iter()
                .map(|(name, hash)| (name.clone(), Value::String(hash.clone())))
                .collect(),
        );
        cargo.insert("files".to_string(), files_value);
        manifest.insert("cargo".to_string(), Value::Object(cargo));
        copy_registry(&registry, &staging.join("registry"), &files)?;
    }

    if let Some(image) = builder_image {
        let provenance = validate_image(image, arch, lock)?;
        let image_archive = staging.join("builder-image.tar");
        run_stream(&[
            "docker".to_string(),
            "save".to_string(),
            "-o".to_string(),
            image_archive.to_string_lossy().into_owned(),
            image.to_string(),
        ])?;
        let mut builder = Map::new();
        builder.insert("tag".to_string(), json!(image));
        builder.insert("id".to_string(), provenance.id.clone());
        builder.insert("archive".to_string(), json!("builder-image.tar"));
        builder.insert("sha256".to_string(), json!(sha256_file(&image_archive)?));
        builder.insert("architecture".to_string(), json!(arch));
        builder.insert(
            "lock_sha256".to_string(),
            manifest.get("lock_sha256").cloned().unwrap_or(Value::Null),
        );
        builder.insert("base_image".to_string(), json!(image_ref(&data)?));
        manifest.insert("builder_image".to_string(), Value::Object(builder));
    }

    let manifest_text = serde_json::to_string_pretty(&Value::Object(manifest))
        .map_err(|error| Error::Io(error.to_string()))?;
    fs::write(staging.join("manifest.json"), format!("{manifest_text}\n"))?;
    let status = Command::new("tar")
        .arg("-cf")
        .arg(output)
        .arg("-C")
        .arg(temporary.path())
        .arg("portable-materials")
        .status()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !status.success() {
        return Err(Error::Command(format!(
            "failed to create offline bundle: {}",
            output.display()
        )));
    }
    println!("{}", output.display());
    Ok(output.to_path_buf())
}

fn parse_tar_listing_line(line: &str) -> Option<(char, String)> {
    let kind = line.chars().next()?;
    let mut rest = line;
    for _ in 0..5 {
        rest = rest.trim_start_matches(' ');
        let separator = rest.find(' ')?;
        rest = &rest[separator..];
    }
    let name = rest.strip_prefix(' ').unwrap_or(rest);
    Some((kind, name.to_string()))
}

fn tar_member_name(kind: char, raw: &str) -> &str {
    match kind {
        'l' => raw.split_once(" -> ").map(|(name, _)| name).unwrap_or(raw),
        'h' => raw
            .split_once(" link to ")
            .map(|(name, _)| name)
            .unwrap_or(raw),
        _ => raw,
    }
}

fn member_path_escapes(name: &str) -> bool {
    if name.is_empty() || Path::new(name).is_absolute() {
        return true;
    }
    let mut depth: i32 = 0;
    for component in name.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => depth += 1,
        }
    }
    false
}

fn list_tar_entries(archive: &Path) -> Result<Vec<(char, String)>, Error> {
    let output = Command::new("tar")
        .args([
            "--full-time",
            "--numeric-owner",
            "--quoting-style=escape",
            "-tvf",
        ])
        .arg(archive)
        .env("LC_ALL", "C")
        .output()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::Command(if detail.is_empty() {
            format!("failed to list bundle archive: {}", archive.display())
        } else {
            format!(
                "failed to list bundle archive {}: {detail}",
                archive.display()
            )
        }));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let (kind, name) = parse_tar_listing_line(line).ok_or_else(|| {
            Error::Input(format!(
                "offline bundle contains an invalid member entry: {line}"
            ))
        })?;
        entries.push((kind, name));
    }
    Ok(entries)
}

pub fn safe_extract(archive: &Path, destination: &Path) -> Result<(), Error> {
    fs::create_dir_all(destination)?;
    for (kind, raw_name) in list_tar_entries(archive)? {
        let name = tar_member_name(kind, &raw_name).to_string();
        if member_path_escapes(&name) {
            return Err(Error::Input(format!(
                "offline bundle contains an unsafe path: {name}"
            )));
        }
        match kind {
            '-' | 'd' => {}
            'l' | 'h' => {
                return Err(Error::Input(format!(
                    "offline bundle contains a link: {name}"
                )));
            }
            'c' | 'b' => {
                return Err(Error::Input(format!(
                    "offline bundle contains a device node: {name}"
                )));
            }
            _ => {
                return Err(Error::Input(format!(
                    "offline bundle contains an unsafe member type: {name}"
                )));
            }
        }
    }
    let status = Command::new("tar")
        .args(["--no-same-owner", "--no-same-permissions", "-xf"])
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .status()
        .map_err(|error| Error::Io(error.to_string()))?;
    if !status.success() {
        return Err(Error::Command(format!(
            "failed to extract bundle archive: {}",
            archive.display()
        )));
    }
    Ok(())
}

fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), Error> {
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error.to_string())),
    };
    if metadata.file_type().is_symlink() {
        return Err(Error::Input(format!(
            "offline bundle contains a link: {}",
            directory.display()
        )));
    }
    if metadata.is_file() {
        files.push(directory.to_path_buf());
        return Ok(());
    }
    if !metadata.is_dir() {
        return Ok(());
    }
    let mut entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Input(format!(
                "offline bundle contains a link: {}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            collect_files(&path, files)?;
        } else if metadata.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn bundle_member(root: &Path, relative: &str, description: &str) -> Result<PathBuf, Error> {
    if relative.is_empty() || Path::new(relative).is_absolute() {
        return Err(Error::Input(format!(
            "offline bundle {description} path is absolute or empty"
        )));
    }
    let candidate = resolve_path(&root.join(relative))?;
    let root_resolved = resolve_path(root)?;
    if !candidate.starts_with(&root_resolved) {
        return Err(Error::Input(format!(
            "offline bundle {description} escapes the bundle: {relative}"
        )));
    }
    if !candidate.is_file() {
        return Err(Error::Input(format!(
            "offline bundle is missing {description}: {relative}"
        )));
    }
    Ok(candidate)
}

fn cargo_files_match(files: &BTreeMap<String, String>, manifest: &Map<String, Value>) -> bool {
    if files.len() != manifest.len() {
        return false;
    }
    files.iter().all(|(name, hash)| {
        manifest
            .get(name)
            .and_then(Value::as_str)
            .map(|value| value == hash)
            .unwrap_or(false)
    })
}

pub fn import_bundle(cache: &Path, bundle: &Path, load_image: bool) -> Result<(), Error> {
    if !bundle.is_file() {
        return Err(Error::Input(format!(
            "offline bundle does not exist: {}",
            bundle.display()
        )));
    }
    let temporary = tempfile::Builder::new()
        .prefix("neubox-import-")
        .tempdir()
        .map_err(|error| Error::Io(error.to_string()))?;
    safe_extract(bundle, temporary.path())?;
    let root = temporary.path().join("portable-materials");
    let manifest_path = root.join("manifest.json");
    if !manifest_path.is_file() {
        return Err(Error::Input(
            "offline bundle is missing portable-materials/manifest.json".to_string(),
        ));
    }
    let manifest_text = fs::read_to_string(&manifest_path)?;
    let manifest: Value = serde_json::from_str(&manifest_text)
        .map_err(|error| Error::Input(format!("invalid offline bundle manifest: {error}")))?;
    let manifest_object = manifest.as_object().ok_or_else(|| {
        Error::Input("invalid offline bundle manifest: expected an object".to_string())
    })?;

    let bundled_lock = root.join("versions.lock.json");
    if bundled_lock.is_file()
        && let Some(expected_lock) = manifest_object
            .get("lock_sha256")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    {
        let observed = sha256_file(&bundled_lock)?;
        if observed != expected_lock {
            return Err(Error::Input(format!(
                "offline bundle lock file does not match its manifest: {observed} != {expected_lock}"
            )));
        }
    }

    let mut expected_hashes = BTreeSet::new();
    match manifest_object.get("archives") {
        None => {}
        Some(Value::Array(entries)) => {
            for entry in entries {
                let sha = entry.get("sha256").and_then(Value::as_str).ok_or_else(|| {
                    Error::Input("offline bundle manifest archive is missing sha256".to_string())
                })?;
                expected_hashes.insert(sha.to_string());
            }
        }
        Some(_) => {
            return Err(Error::Input(
                "invalid offline bundle manifest archives".to_string(),
            ));
        }
    }

    let mut archive_paths = Vec::new();
    collect_files(&root.join("archives"), &mut archive_paths)?;
    for path in archive_paths {
        let digest = path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !expected_hashes.contains(&digest) {
            return Err(Error::Input(format!(
                "offline bundle contains an unexpected archive: {file_name}"
            )));
        }
        let observed = sha256_file(&path)?;
        if observed != digest {
            return Err(Error::Input(format!(
                "offline bundle archive {file_name} has SHA256 {observed}, expected {digest}"
            )));
        }
        let destination = cache.join("archives").join(&digest).join(&file_name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&path, &destination)?;
        println!("imported: {}", destination.display());
    }

    let arch = manifest_object
        .get("architecture")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !ARCHES.contains(&arch) {
        return Err(Error::Input(
            "invalid offline bundle architecture".to_string(),
        ));
    }

    if let Some(cargo_value) = manifest_object.get("cargo")
        && truthy(cargo_value)
    {
        let cargo = cargo_value
            .as_object()
            .ok_or_else(|| Error::Input("offline Cargo registry SHA256 mismatch".to_string()))?;
        let expected_cargo_lock = cargo
            .get("lock_sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Input("offline Cargo registry SHA256 mismatch".to_string()))?;
        let cargo_lock_path = repo_root().join("Cargo.lock");
        if expected_cargo_lock != lock_digest(&cargo_lock_path)? {
            return Err(Error::Input(
                "offline bundle Cargo.lock does not match this checkout".to_string(),
            ));
        }
        let files = registry_inventory(&root.join("registry"))?;
        let manifest_files = cargo.get("files").and_then(Value::as_object);
        let matches = manifest_files
            .map(|files_map| cargo_files_match(&files, files_map))
            .unwrap_or(false);
        if !matches {
            return Err(Error::Input(
                "offline Cargo registry SHA256 mismatch".to_string(),
            ));
        }
        copy_registry(
            &root.join("registry"),
            &cache.join(format!("cargo-{arch}")).join("registry"),
            &files,
        )?;
    }

    let image_value = manifest_object.get("builder_image");
    if image_value.map(truthy).unwrap_or(false) && load_image {
        let image = image_value
            .and_then(Value::as_object)
            .ok_or_else(|| Error::Input("offline bundle builder image is invalid".to_string()))?;
        let archive_relative = image.get("archive").and_then(Value::as_str).unwrap_or("");
        let archive = bundle_member(&root, archive_relative, "builder image archive")?;
        let expected_sha = image
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                Error::Input(
                    "offline bundle builder image has no SHA256 in the manifest".to_string(),
                )
            })?;
        let observed = sha256_file(&archive)?;
        if observed != expected_sha {
            return Err(Error::Input(format!(
                "offline bundle builder image archive has SHA256 {observed}, expected {expected_sha}"
            )));
        }
        let image_arch = match image.get("architecture") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value.as_str()),
            Some(other) => {
                return Err(Error::Input(format!(
                    "offline bundle builder image architecture does not match the bundle: {other} != '{arch}'"
                )));
            }
        };
        if !(image_arch.is_none() || image_arch == Some(arch)) {
            let value = image_arch.unwrap_or_default();
            return Err(Error::Input(format!(
                "offline bundle builder image architecture does not match the bundle: '{value}' != '{arch}'"
            )));
        }
        run_stream(&[
            "docker".to_string(),
            "load".to_string(),
            "-i".to_string(),
            archive.to_string_lossy().into_owned(),
        ])?;
        let tag = image
            .get("tag")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Input("offline bundle builder image has no tag".to_string()))?;
        if let Some(expected_id_value) = image.get("id")
            && truthy(expected_id_value)
        {
            let expected_id = expected_id_value.as_str().unwrap_or("");
            let observed_id = capture(&[
                "docker".to_string(),
                "image".to_string(),
                "inspect".to_string(),
                "--format".to_string(),
                "{{.Id}}".to_string(),
                tag.to_string(),
            ])?
            .trim()
            .to_string();
            if observed_id != expected_id {
                return Err(Error::Input(format!(
                    "offline bundle builder image ID does not match the manifest: {observed_id} != {expected_id}"
                )));
            }
        }
        if !bundled_lock.is_file() {
            return Err(Error::Input(
                "offline bundle builder image has no versions.lock.json; cannot verify its provenance"
                    .to_string(),
            ));
        }
        validate_image(tag, arch, &bundled_lock)?;
    }

    if bundled_lock.is_file() {
        let bundled_data = load_lock(&bundled_lock)?;
        materialize_links(cache, &bundled_data, arch)?;
    }
    Ok(())
}

pub fn create_docker_context(destination: &Path) -> Result<PathBuf, Error> {
    let source_dir = repo_root().join("deploy").join("container");
    create_docker_context_from(&source_dir, destination)
}

pub fn create_docker_context_from(source_dir: &Path, destination: &Path) -> Result<PathBuf, Error> {
    let resolved = resolve_path(destination)?;
    if resolved.exists() {
        fs::remove_dir_all(&resolved)?;
    }
    fs::create_dir_all(&resolved)?;
    for name in CONTEXT_FILES {
        let source = source_dir.join(name);
        if !source.is_file() {
            return Err(Error::Input(format!(
                "missing container recipe file: {}",
                source.display()
            )));
        }
        let target_name = if name == "Dockerfile.bullseye" {
            "Dockerfile"
        } else {
            name
        };
        let target = resolved.join(target_name);
        fs::copy(&source, &target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TarEntry<'a> {
        name: &'a str,
        kind: u8,
        content: &'a [u8],
        link: &'a str,
    }

    fn write_tar(path: &Path, entries: &[TarEntry<'_>]) {
        let mut archive = Vec::new();
        for entry in entries {
            let mut header = [0u8; 512];
            let name = entry.name.as_bytes();
            let copy_len = name.len().min(100);
            header[..copy_len].copy_from_slice(&name[..copy_len]);
            let mode = if entry.kind == b'5' {
                b"0000755\0"
            } else {
                b"0000644\0"
            };
            header[100..108].copy_from_slice(mode);
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size = if entry.kind == b'0' {
                entry.content.len()
            } else {
                0
            };
            let size_text = format!("{size:011o}\0");
            header[124..136].copy_from_slice(size_text.as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].copy_from_slice(b"        ");
            header[156] = entry.kind;
            let link = entry.link.as_bytes();
            let link_len = link.len().min(100);
            header[157..157 + link_len].copy_from_slice(&link[..link_len]);
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
            let checksum_text = format!("{checksum:06o}\0 ");
            header[148..156].copy_from_slice(checksum_text.as_bytes());
            archive.extend_from_slice(&header);
            if entry.kind == b'0' && !entry.content.is_empty() {
                archive.extend_from_slice(entry.content);
                let padding = (512 - (entry.content.len() % 512)) % 512;
                archive.extend(std::iter::repeat_n(0u8, padding));
            }
        }
        archive.extend(std::iter::repeat_n(0u8, 1024));
        let mut file = File::create(path).unwrap();
        file.write_all(&archive).unwrap();
    }

    fn fixture_lock(
        dir: &Path,
        libbpf_bytes: &[u8],
        sqlite_bytes: &[u8],
    ) -> (PathBuf, String, String) {
        let libbpf_sha = {
            let mut hasher = Sha256::new();
            hasher.update(libbpf_bytes);
            let bytes = hasher.finalize();
            let mut hex = String::new();
            for b in bytes {
                let _ = write!(&mut hex, "{b:02x}");
            }
            hex
        };
        let sqlite_sha = {
            let mut hasher = Sha256::new();
            hasher.update(sqlite_bytes);
            let bytes = hasher.finalize();
            let mut hex = String::new();
            for b in bytes {
                let _ = write!(&mut hex, "{b:02x}");
            }
            hex
        };
        let lock = json!({
            "schema": 1,
            "baseline": {"glibc": "2.31", "distribution": "Debian 11 (bullseye)"},
            "builder": {
                "image": "example.invalid/builder:test",
                "digest": "sha256:deadbeef",
                "glibc": "2.31"
            },
            "libbpf": {
                "version": "1.8.0",
                "url": "https://example.invalid/libbpf-1.8.0.tar.gz",
                "sha256": libbpf_sha
            },
            "sqlite": {
                "version": "3.55.0",
                "archive": "sqlite-autoconf-3550000.tar.gz",
                "url": "https://example.invalid/sqlite-autoconf-3550000.tar.gz",
                "sha256": sqlite_sha
            }
        });
        let lock_path = dir.join("versions.lock.json");
        fs::write(
            &lock_path,
            serde_json::to_string_pretty(&lock).unwrap() + "\n",
        )
        .unwrap();
        (lock_path, libbpf_sha, sqlite_sha)
    }

    fn prepared_fixture(dir: &Path) -> (PathBuf, PathBuf, Value) {
        let libbpf_bytes = b"libbpf fixture payload";
        let sqlite_bytes = b"sqlite fixture payload";
        let (lock_path, libbpf_sha, sqlite_sha) = fixture_lock(dir, libbpf_bytes, sqlite_bytes);
        let cache = dir.join("cache");
        for (sha, name, bytes) in [
            (&libbpf_sha, "libbpf-1.8.0.tar.gz", &libbpf_bytes[..]),
            (
                &sqlite_sha,
                "sqlite-autoconf-3550000.tar.gz",
                &sqlite_bytes[..],
            ),
        ] {
            let path = cache.join("archives").join(sha).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        let data = load_lock(&lock_path).unwrap();
        (lock_path, cache, data)
    }

    #[test]
    fn lock_accepts_builder_and_describes_show_values() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, _, _) = fixture_lock(temp.path(), b"a", b"b");
        let data = load_lock(&lock_path).unwrap();
        assert_eq!(
            image_ref(&data).unwrap(),
            "example.invalid/builder:test@sha256:deadbeef"
        );
        assert_eq!(sqlite_version(&data).unwrap(), "3.55.0");
        let materials = required_materials(&data, "arm64").unwrap();
        assert_eq!(materials[0].name, "libbpf-1.8.0.tar.gz");
        assert_eq!(materials[1].name, "sqlite-autoconf-3550000.tar.gz");
    }

    #[test]
    fn missing_builder_digest_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, _, _) = fixture_lock(temp.path(), b"a", b"b");
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
        value["builder"].as_object_mut().unwrap().remove("digest");
        fs::write(&lock_path, serde_json::to_string(&value).unwrap()).unwrap();
        let error = load_lock(&lock_path).unwrap_err();
        assert!(error.to_string().contains("builder.digest"));
    }

    #[test]
    fn verify_and_materialize_links() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, cache, data) = prepared_fixture(temp.path());
        let present = verify(&cache, &lock_path, "amd64", false).unwrap();
        assert_eq!(present.len(), 2);
        let links = materialize_links(&cache, &data, "amd64").unwrap();
        let link = links.join("libbpf-1.8.0.tar.gz");
        let target = fs::read_link(&link).unwrap();
        assert_eq!(
            target,
            Path::new("../archives")
                .join(data["libbpf"]["sha256"].as_str().unwrap())
                .join("libbpf-1.8.0.tar.gz")
        );
        assert_eq!(fs::read(&link).unwrap(), b"libbpf fixture payload");
    }

    #[test]
    fn verify_rejects_corrupted_material() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, cache, data) = prepared_fixture(temp.path());
        let material = &required_materials(&data, "amd64").unwrap()[0];
        fs::write(cache_file(&cache, material), b"tampered").unwrap();
        let error = verify(&cache, &lock_path, "amd64", false).unwrap_err();
        assert!(error.to_string().contains("SHA256 mismatch"));
    }

    #[test]
    fn prepare_reuses_existing_materials_offline() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, cache, _) = prepared_fixture(temp.path());
        prepare(&cache, &lock_path, "amd64", false).unwrap();
        let links = link_dir(&cache, "amd64");
        assert!(links.join("sqlite-autoconf-3550000.tar.gz").is_symlink());
    }

    #[test]
    fn context_contains_only_recipe_and_lock() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("container");
        let destination = temp.path().join("context");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Dockerfile.bullseye"), b"FROM scratch\n").unwrap();
        fs::write(source.join("versions.lock.json"), b"{}\n").unwrap();
        fs::write(source.join("install_python.py"), b"not copied").unwrap();
        fs::write(source.join("python-requirements.lock"), b"not copied").unwrap();
        let result = create_docker_context_from(&source, &destination).unwrap();
        assert_eq!(result, destination);
        let mut names: Vec<String> = fs::read_dir(&destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["Dockerfile", "versions.lock.json"]);
        assert_eq!(
            fs::read(destination.join("Dockerfile")).unwrap(),
            b"FROM scratch\n"
        );
        assert_eq!(
            fs::metadata(destination.join("Dockerfile"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[test]
    fn image_inspect_provenance_checks_labels() {
        let temp = tempfile::tempdir().unwrap();
        let (lock_path, _, _) = fixture_lock(temp.path(), b"a", b"b");
        let data = load_lock(&lock_path).unwrap();
        let lock_sha = lock_digest(&lock_path).unwrap();
        let base = image_ref(&data).unwrap();
        let inspect = json!([{
            "Id": "sha256:abc",
            "Architecture": "amd64",
            "Os": "linux",
            "Config": {"Labels": {
                "org.neubox.portable.schema": "1",
                "org.neubox.portable.lock-sha256": lock_sha,
                "org.neubox.portable.base-image": base
            }}
        }]);
        let provenance =
            validate_image_inspect("img", "amd64", &lock_path, &data, &inspect.to_string())
                .unwrap();
        assert_eq!(provenance.id, json!("sha256:abc"));

        let mut bad = inspect.clone();
        bad[0]["Architecture"] = json!("arm64");
        let error = validate_image_inspect("img", "amd64", &lock_path, &data, &bad.to_string())
            .unwrap_err();
        assert!(error.to_string().contains("architecture"));
        assert!(error.to_string().contains("amd64"));
    }

    #[test]
    fn safe_extract_rejects_traversal_absolute_links_and_devices() {
        let temp = tempfile::tempdir().unwrap();
        let cases = [
            (
                TarEntry {
                    name: "../escape",
                    kind: b'0',
                    content: b"x",
                    link: "",
                },
                "unsafe path",
            ),
            (
                TarEntry {
                    name: "/absolute",
                    kind: b'0',
                    content: b"x",
                    link: "",
                },
                "unsafe path",
            ),
            (
                TarEntry {
                    name: "a/b/../../../escape",
                    kind: b'0',
                    content: b"x",
                    link: "",
                },
                "unsafe path",
            ),
            (
                TarEntry {
                    name: "portable-materials/link",
                    kind: b'2',
                    content: b"",
                    link: "../target",
                },
                "link",
            ),
            (
                TarEntry {
                    name: "portable-materials/hard",
                    kind: b'1',
                    content: b"",
                    link: "portable-materials/file",
                },
                "link",
            ),
            (
                TarEntry {
                    name: "portable-materials/dev",
                    kind: b'3',
                    content: b"",
                    link: "",
                },
                "device node",
            ),
        ];
        for (index, (entry, expected)) in cases.into_iter().enumerate() {
            let archive = temp.path().join(format!("unsafe-{index}.tar"));
            write_tar(&archive, &[entry]);
            let destination = temp.path().join(format!("out-{index}"));
            let error = safe_extract(&archive, &destination).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "unexpected error: {error}"
            );
            assert!(!temp.path().join("escape").exists());
        }
    }

    #[test]
    fn safe_extract_accepts_regular_and_directory_members() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("safe.tar");
        write_tar(
            &archive,
            &[
                TarEntry {
                    name: "portable-materials/",
                    kind: b'5',
                    content: b"",
                    link: "",
                },
                TarEntry {
                    name: "portable-materials/file.txt",
                    kind: b'0',
                    content: b"hello",
                    link: "",
                },
            ],
        );
        let destination = temp.path().join("out");
        safe_extract(&archive, &destination).unwrap();
        assert_eq!(
            fs::read(destination.join("portable-materials/file.txt")).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn unsafe_import_bundle_is_rejected_before_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("bundle.tar");
        write_tar(
            &archive,
            &[TarEntry {
                name: "../escape",
                kind: b'0',
                content: b"bad",
                link: "",
            }],
        );
        let cache = temp.path().join("cache");
        let error = import_bundle(&cache, &archive, true).unwrap_err();
        assert!(error.to_string().contains("unsafe path"));
    }

    #[test]
    fn export_import_roundtrip_excludes_credentials_and_unpacked_sources() {
        let temp = tempfile::tempdir().unwrap();
        let libbpf_bytes = b"libbpf payload";
        let sqlite_bytes = b"sqlite payload";
        let (lock_path, libbpf_sha, sqlite_sha) =
            fixture_lock(temp.path(), libbpf_bytes, sqlite_bytes);
        assert!(lock_path.is_file());
        let cache = temp.path().join("cache");
        for (sha, name, bytes) in [
            (&libbpf_sha, "libbpf-1.8.0.tar.gz", &libbpf_bytes[..]),
            (
                &sqlite_sha,
                "sqlite-autoconf-3550000.tar.gz",
                &sqlite_bytes[..],
            ),
        ] {
            let path = cache.join("archives").join(sha).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        let registry = cache.join("cargo-amd64").join("registry");
        let index_dir = registry
            .join("index")
            .join("index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(index_dir.join(".cache/se/rd")).unwrap();
        fs::write(index_dir.join("config.json"), b"{\"dl\":\"x\"}\n").unwrap();
        fs::write(index_dir.join(".cache/se/rd/serde"), b"serde-index").unwrap();
        let crate_dir = registry
            .join("cache")
            .join("index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(crate_dir.join("serde-1.0.0.crate"), b"crate-bytes").unwrap();
        fs::write(registry.join("credentials.toml"), b"secret-token").unwrap();
        fs::write(cache.join("cargo-amd64").join("config.toml"), b"secret").unwrap();
        fs::write(
            registry
                .join("index")
                .join("index.crates.io-1949cf8c6b5b557f")
                .join("config.json"),
            b"{\"dl\":\"x\"}\n",
        )
        .unwrap();
        let unpacked = registry
            .join("src")
            .join("index.crates.io-1949cf8c6b5b557f")
            .join("serde-1.0.0");
        fs::create_dir_all(&unpacked).unwrap();
        fs::write(unpacked.join("lib.rs"), b"unpacked source").unwrap();

        let bundle = temp.path().join("bundle.tar");
        export_bundle(&cache, &lock_path, "amd64", &bundle, None).unwrap();

        let extracted = temp.path().join("inspect");
        fs::create_dir_all(&extracted).unwrap();
        safe_extract(&bundle, &extracted).unwrap();
        let manifest_text =
            fs::read_to_string(extracted.join("portable-materials/manifest.json")).unwrap();
        assert!(!manifest_text.contains("secret-token"));
        assert!(!manifest_text.contains("unpacked source"));
        let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
        let cargo_files = manifest["cargo"]["files"].as_object().unwrap();
        assert_eq!(cargo_files.len(), 3);
        assert!(
            cargo_files
                .keys()
                .all(|key| !key.contains("credentials") && !key.contains("/src/"))
        );

        let imported_cache = temp.path().join("imported-cache");
        import_bundle(&imported_cache, &bundle, true).unwrap();
        for (sha, name) in [
            (&libbpf_sha, "libbpf-1.8.0.tar.gz"),
            (&sqlite_sha, "sqlite-autoconf-3550000.tar.gz"),
        ] {
            assert!(
                imported_cache
                    .join("archives")
                    .join(sha)
                    .join(name)
                    .is_file()
            );
        }
        let imported_registry = imported_cache
            .join("cargo-amd64")
            .join("registry")
            .join("index")
            .join("index.crates.io-1949cf8c6b5b557f");
        assert_eq!(
            fs::read(imported_registry.join("config.json")).unwrap(),
            b"{\"dl\":\"x\"}\n"
        );
        assert_eq!(
            fs::read(imported_registry.join(".cache/se/rd/serde")).unwrap(),
            b"serde-index"
        );
        let imported_crate = imported_cache
            .join("cargo-amd64")
            .join("registry")
            .join("cache")
            .join("index.crates.io-1949cf8c6b5b557f")
            .join("serde-1.0.0.crate");
        assert_eq!(fs::read(imported_crate).unwrap(), b"crate-bytes");
        assert!(
            !imported_cache
                .join("cargo-amd64")
                .join("registry")
                .join("credentials.toml")
                .exists()
        );
        assert!(
            link_dir(&imported_cache, "amd64")
                .join("libbpf-1.8.0.tar.gz")
                .is_symlink()
        );
    }

    #[test]
    fn registry_inventory_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let registry = temp.path().join("registry");
        let crate_dir = registry
            .join("cache")
            .join("index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(&crate_dir).unwrap();
        std::os::unix::fs::symlink(
            temp.path().join("elsewhere.crate"),
            crate_dir.join("bad.crate"),
        )
        .unwrap();
        let error = registry_inventory(&registry).unwrap_err();
        assert!(error.to_string().contains("unexpected link"));
    }

    #[test]
    fn import_rejects_bad_lock_digest_and_unexpected_archive() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle.tar");
        let staging = temp.path().join("stage");
        let root = staging.join("portable-materials");
        fs::create_dir_all(root.join("archives/deadbeef")).unwrap();
        fs::write(root.join("versions.lock.json"), b"{}\n").unwrap();
        fs::write(root.join("archives/deadbeef/foo.tar.gz"), b"bad").unwrap();
        fs::write(
            root.join("manifest.json"),
            json!({
                "schema": 1,
                "architecture": "amd64",
                "lock_sha256": "00",
                "archives": [{"name": "foo.tar.gz", "sha256": "deadbeef"}]
            })
            .to_string(),
        )
        .unwrap();
        let status = Command::new("tar")
            .arg("-cf")
            .arg(&bundle)
            .arg("-C")
            .arg(&staging)
            .arg("portable-materials")
            .status()
            .unwrap();
        assert!(status.success());
        let cache = temp.path().join("cache");
        let error = import_bundle(&cache, &bundle, true).unwrap_err();
        assert!(error.to_string().contains("lock file does not match"));
    }
}

//! Build one RPM/DEB profile from first-party Cargo targets and the BPF object.
mod packages;
mod payload;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ARCH: &str = env::consts::ARCH;
const USAGE: &str = "neubox-build [--format rpm|deb] [--profile nvidia|ascend]
    [--output-dir DIR] [--release ID] [--source-only]
    [--libbpf static|dynamic|auto] [--libbpf-static-lib PATH]
    [--libbpf-license-dir DIR] [--libbpf-uapi-dir DIR] [--libbpf-version VERSION]
    [--library-search-dir DIR ...] [--sqlite-version VERSION]
    [--target-glibc 2.31] [--target-glibcxx VERSION] [--allow-incompatible-glibc]
Defaults to RPM, NVIDIA, static libbpf and the pinned SQLite version.
Only the current architecture is built. No system installation or upload.";

#[derive(Debug)]
struct Options {
    format: String,
    profile: String,
    release: String,
    output: PathBuf,
    source_only: bool,
    static_lib: Option<PathBuf>,
    uapi: Option<PathBuf>,
    sqlite: String,
    policy: Value,
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("cannot run {command:?}"))?;
    ensure!(status.success(), "{command:?} exited with {status}");
    Ok(())
}

fn capture(cmd: &mut Command) -> Result<String> {
    let output = cmd
        .output()
        .with_context(|| format!("cannot run {cmd:?}"))?;
    ensure!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn pkg_config(option: &str) -> Result<String> {
    capture(Command::new("pkg-config").args([option, "libbpf"]))
}

fn release_id() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z.{}",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let lock: Value =
            serde_json::from_str(include_str!("../../../deploy/container/versions.lock.json"))?;
        let pinned = lock["sqlite"]["version"]
            .as_str()
            .context("missing SQLite pin")?;
        let mut sqlite = pinned.to_owned();
        let mut format = "rpm".to_owned();
        let mut profile = "nvidia".to_owned();
        let mut release = release_id();
        let mut dest = None;
        let mut link = "static".to_owned();
        let mut static_lib = None;
        let mut uapi = None;
        let mut license_dir = None;
        let mut lib_version = env::var("NEU_BOX_LIBBPF_VERSION").ok();
        let mut search = Vec::<PathBuf>::new();
        let mut glibc = "2.31".to_owned();
        let mut glibcxx = None;
        let (mut allow, mut source_only) = (false, false);
        let mut it = args.into_iter();
        while let Some(arg) = it.next() {
            let mut value = || {
                it.next()
                    .with_context(|| format!("missing value for {arg}"))
            };
            match arg.as_str() {
                "--format" => format = value()?,
                "--profile" => profile = value()?,
                "--release" => release = value()?,
                "--output-dir" => dest = Some(PathBuf::from(value()?)),
                "--libbpf" => link = value()?,
                "--libbpf-static-lib" | "--static-libbpf" => {
                    static_lib = Some(PathBuf::from(value()?))
                }
                "--libbpf-uapi-dir" => uapi = Some(PathBuf::from(value()?)),
                "--libbpf-version" => lib_version = Some(value()?),
                "--libbpf-license-dir" => license_dir = Some(PathBuf::from(value()?)),
                "--library-search-dir" => search.push(PathBuf::from(value()?)),
                "--target-glibc" => glibc = value()?,
                "--target-glibcxx" => glibcxx = Some(value()?),
                "--sqlite-version" => sqlite = value()?,
                "--source-only" => source_only = true,
                "--allow-incompatible-glibc" => allow = true,
                _ => bail!("unknown argument {arg}\n{USAGE}"),
            }
        }
        ensure!(
            matches!(format.as_str(), "rpm" | "deb")
                && matches!(profile.as_str(), "ascend" | "nvidia"),
            "{USAGE}"
        );
        ensure!(
            !source_only || format == "rpm",
            "--source-only requires rpm"
        );
        ensure!(matches!(ARCH, "aarch64" | "x86_64"), "unsupported machine");
        ensure!(
            regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9.+~]*$")?.is_match(&release),
            "invalid release id"
        );
        let number = regex::Regex::new(r"^[0-9]+(\.[0-9]+){1,2}$")?;
        ensure!(
            number.is_match(&glibc) && glibcxx.as_ref().is_none_or(|s| number.is_match(s)),
            "invalid ABI version"
        );
        ensure!(sqlite == pinned, "expected pinned SQLite {pinned}");
        ensure!(
            matches!(link.as_str(), "auto" | "static" | "dynamic"),
            "invalid --libbpf"
        );
        if link != "dynamic" {
            if static_lib.is_none() {
                static_lib = pkg_config("--variable=libdir")
                    .ok()
                    .map(|d| PathBuf::from(d).join("libbpf.a"))
                    .filter(|p| p.is_file());
            }
            if static_lib.is_none() && link == "auto" {
                link = "dynamic".into();
            } else {
                link = "static".into();
            }
        }
        if link == "static" {
            let lib = static_lib
                .as_deref()
                .context("static libbpf.a required")?
                .canonicalize()?;
            ensure!(lib.is_file(), "invalid libbpf archive");
            let prefix = lib
                .parent()
                .and_then(Path::parent)
                .context("invalid libbpf path")?;
            let licenses = license_dir.get_or_insert_with(|| prefix.join("licenses"));
            ensure!(
                licenses.is_dir(),
                "--libbpf-license-dir required for static builds"
            );
            static_lib = Some(lib);
        } else {
            ensure!(
                static_lib.is_none(),
                "--libbpf dynamic conflicts with a static archive"
            );
        }
        if lib_version.is_none() {
            lib_version = pkg_config("--modversion").ok();
        }
        if let Some(prefix) = env::var_os("NEU_BOX_SQLITE_PREFIX") {
            search.insert(0, PathBuf::from(prefix).join("lib"));
        }
        let output = dest.unwrap_or_else(|| Path::new("dist").join(&format));
        let policy = json!({"machine":ARCH,"target_glibc":glibc,"target_glibcxx":glibcxx,
            "libbpf_link":link,"search_dirs":search,"allow_incompatible_glibc":allow,
            "static_libbpf_license_dir":license_dir,"static_libbpf_version":lib_version,
            "require_static_libbpf_licenses":link=="static"});
        Ok(Self {
            format,
            profile,
            release,
            output,
            source_only,
            static_lib,
            uapi,
            sqlite,
            policy,
        })
    }
}

fn compile(opt: &Options, build: &Path) -> Result<PathBuf> {
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "build",
            "--release",
            "--locked",
            "--offline",
            "--no-default-features",
            "--bins",
        ])
        .arg("--target-dir")
        .arg(build.join("cargo"));
    for component in [
        "worker",
        "client",
        "runtime",
        "sandbox",
        "telemetry",
        "acceptance",
    ] {
        cargo.arg("-p").arg(format!("neubox-{component}"));
    }
    if let Some(archive) = &opt.static_lib {
        cargo.env("LIBBPF_STATIC_LIB", archive);
    } else {
        cargo.env_remove("LIBBPF_STATIC_LIB");
    }
    if let Some(dir) = env::var_os("NEU_BOX_SQLITE_PREFIX") {
        let prefix = PathBuf::from(dir);
        cargo
            .env("SQLITE3_NO_PKG_CONFIG", "1")
            .env("SQLITE3_LIB_DIR", prefix.join("lib"))
            .env("SQLITE3_INCLUDE_DIR", prefix.join("include"));
    }
    run(&mut cargo)?;
    let mut make = Command::new("make");
    make.args(["-C", "native/sandbox"])
        .arg(format!("BUILD_DIR={}", build.display()));
    if let Some(dir) = &opt.uapi {
        ensure!(dir.join("linux").is_dir(), "invalid UAPI include directory");
        make.env("C_INCLUDE_PATH", dir.canonicalize()?);
    }
    run(make.args(["bpf", "test-bpf"]))?;
    Ok(build.join("cargo/release"))
}

fn main() -> Result<()> {
    if env::args().any(|arg| arg == "--help" || arg == "-h") {
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{USAGE}");
        return Ok(());
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    env::set_current_dir(&root)?;
    let opt = Options::parse(env::args().skip(1))?;
    let build = root.join("build/release");
    fs::create_dir_all(&build)?;
    fs::create_dir_all(&opt.output)?;
    let binaries = compile(&opt, &build)?;
    let work = tempfile::Builder::new()
        .prefix("package-")
        .tempdir_in(&build)?;
    let source = work.path().join(format!("neubox-{VERSION}"));
    let fsroot = source.join("rootfs");
    let portable = payload::assemble(&opt, &binaries, &build.join("device_block.o"), &fsroot)?;
    if let Some(output) = env::var_os("NEUBOX_CLI_SMOKE_DIR") {
        // Preserve relative RUNPATHs for an optional host-side namespace check.
        let snapshot = PathBuf::from(output);
        fs::create_dir(&snapshot)?;
        for dir in ["lib", "neuboxd"] {
            let src = fsroot.join("usr/libexec/neu-box").join(dir);
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                let mode = if dir == "lib" { 0o644 } else { 0o755 };
                payload::install(
                    entry.path(),
                    &snapshot.join(dir).join(entry.file_name()),
                    mode,
                )?;
            }
        }
        payload::install(
            fsroot.join("usr/local/bin/neubox"),
            &snapshot.join("neubox"),
            0o755,
        )?;
    }
    packages::publish(&opt, &portable, work.path(), &source)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &[&str]) -> Result<Options> {
        Options::parse(args.iter().map(|s| s.to_string()))
    }
    #[test]
    fn invalid_inputs_are_rejected_before_build() {
        for args in [
            &["--release", "../file"][..],
            &["--release", "%{lua}"],
            &["--profile", "wrong"],
            &["--sqlite-version", "3.34.1"],
            &["--format", "deb", "--source-only"],
            &["--target-glibc", "x"],
            &["--invalid"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
    #[test]
    fn default_build_ids_are_unique() {
        let a = parse(&["--libbpf", "dynamic"]).unwrap();
        assert_eq!(a.profile, "nvidia");
        assert_eq!(a.format, "rpm");
        assert_ne!(a.release, release_id());
    }
}

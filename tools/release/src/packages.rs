use super::*;
use payload::install;
use std::io::Write;

fn save(src: &Path, dst: &Path) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dst.parent().context("output directory")?)?;
    std::io::copy(&mut fs::File::open(src)?, &mut tmp)?;
    tmp.as_file()
        .set_permissions(src.metadata()?.permissions())?;
    tmp.persist(dst)?;
    println!("{}", dst.display());
    Ok(())
}

fn spec(opt: &Options, release: &str, private: &Value) -> Result<String> {
    let mut names = Vec::new();
    let allowed = regex::Regex::new(r"^[A-Za-z0-9_+.-]+$")?;
    for name in private.as_array().context("missing private library list")? {
        let name = name.as_str().context("invalid soname")?;
        ensure!(allowed.is_match(name), "invalid soname");
        names.push(name.replace('.', r"\.").replace('+', r"\+"));
    }
    let exclude = if names.is_empty() {
        "__neu_box_no_private_sonames__".to_owned()
    } else {
        format!(r"^({})(\(|$)", names.join("|")).replace('\\', r"\\")
    };
    let mut spec = String::new();
    for (name, value) in [
        ("version", VERSION),
        ("release", release),
        ("profile", &opt.profile),
        (
            "glibc_baseline",
            opt.policy["target_glibc"].as_str().context("glibc")?,
        ),
        ("private_sonames", &exclude),
    ] {
        spec.push_str(&format!("%global neu_box_{name} {value}\n"));
    }
    spec.push_str(include_str!("../../../deploy/rpm/neubox.spec"));
    Ok(spec)
}

fn rpm(
    opt: &Options,
    report: &Value,
    release: &str,
    work: &Path,
    src: &Path,
) -> Result<Option<PathBuf>> {
    for dir in ["BUILD", "SOURCES", "SPECS", "RPMS", "SRPMS", "BUILDROOT"] {
        fs::create_dir(work.join(dir))?;
    }
    install("LICENSE", &src.join("LICENSE"), 0o644)?;
    install("docs/deployment.md", &src.join("DEPLOYMENT.md"), 0o644)?;
    let name = format!("neubox-{}-{VERSION}-{release}", opt.profile);
    let archive = work.join("SOURCES").join(format!("{name}.tar.gz"));
    let specfile = work
        .join("SPECS")
        .join(format!("neubox-{}.spec", opt.profile));
    fs::write(&specfile, spec(opt, release, &report["private_sonames"])?)?;
    run(Command::new("tar")
        .current_dir(work)
        .args([
            "--sort=name",
            "--owner=0",
            "--group=0",
            "--mtime=@0",
            "-czf",
        ])
        .arg(&archive)
        .arg(format!("neubox-{VERSION}")))?;
    if opt.source_only {
        for file in [archive, specfile] {
            save(&file, &opt.output.join(file.file_name().unwrap()))?;
        }
        return Ok(None);
    }
    run(Command::new("rpmbuild")
        .args(["-bb", "--define"])
        .arg(format!("_topdir {}", work.display()))
        .arg(specfile))?;
    let file = work.join(format!("RPMS/{ARCH}/neubox-{VERSION}-{release}.{ARCH}.rpm"));
    let info = capture(
        Command::new("rpm")
            .args(["-qp", "--qf", "%{NAME} %{VERSION}-%{RELEASE} %{ARCH}"])
            .arg(&file),
    )?;
    ensure!(
        info == format!("neubox {VERSION}-{release} {ARCH}"),
        "unexpected RPM fields {info}"
    );
    let deps = capture(Command::new("rpm").args(["-qp", "--requires"]).arg(&file))?;
    for name in report["private_sonames"]
        .as_array()
        .context("invalid private libraries")?
    {
        let name = name.as_str().context("invalid soname")?;
        ensure!(
            !deps
                .lines()
                .any(|line| line.split('(').next() == Some(name)),
            "RPM requires private library {name}"
        );
    }
    Ok(Some(file))
}

fn deb_arch() -> &'static str {
    if ARCH == "aarch64" { "arm64" } else { "amd64" }
}

fn deb_control(opt: &Options, release: &str, portable: bool) -> Result<String> {
    let baseline = opt.policy["target_glibc"].as_str().context("glibc")?;
    let extra = if opt.static_lib.is_none() {
        ", libbpf1 (>= 1:1.0.0)"
    } else {
        ""
    };
    let arch = deb_arch();
    let portable = if portable { "yes" } else { "no" };
    Ok(format!(
        "Package: neubox
Version: {VERSION}-{release}
Section: utils
Priority: optional
Architecture: {arch}
Maintainer: Neu Box contributors <noreply@neu-box.local>
Depends: libc6 (>= {baseline}), systemd{extra}
X-Neu-Box-Glibc-Baseline: {baseline}
X-Neu-Box-Portable: {portable}
X-Neu-Box-Private-Libraries: /usr/libexec/neu-box/lib
Homepage: https://github.com/neu-box/NeuBox
Description: NeuBox Worker, client, and OCI runtime
 Schedules accelerator jobs and enforces per-task device isolation.
"
    ))
}

fn deb(opt: &Options, release: &str, portable: bool, work: &Path, root: &Path) -> Result<PathBuf> {
    let meta = root.join("DEBIAN");
    let docs = root.join("usr/share/doc/neubox");
    install("LICENSE", &docs.join("copyright"), 0o644)?;
    install("docs/deployment.md", &docs.join("DEPLOYMENT.md"), 0o644)?;
    for file in ["preinst", "postinst", "prerm", "postrm"] {
        install(
            Path::new("deploy/deb/maintainer").join(file),
            &meta.join(file),
            0o755,
        )?;
    }
    fs::write(meta.join("conffiles"), "/etc/neu-box/worker.env\n")?;
    fs::write(meta.join("control"), deb_control(opt, release, portable)?)?;
    let mut sums = fs::File::create(meta.join("md5sums"))?;
    let list = capture(Command::new("find").current_dir(root).args([
        ".",
        "-type",
        "f",
        "!",
        "-path",
        "./DEBIAN/*",
        "-print",
    ]))?;
    let mut files: Vec<_> = list.lines().collect();
    files.sort_unstable();
    for file in files {
        let line = capture(
            Command::new("md5sum")
                .current_dir(root)
                .arg("--")
                .arg(file.trim_start_matches("./")),
        )?;
        writeln!(sums, "{line}")?;
    }
    let package = work.join("neubox.deb");
    let epoch = env::var("SOURCE_DATE_EPOCH")
        .unwrap_or_else(|_| "0".to_string())
        .parse::<u64>()?;
    run(Command::new("dpkg-deb")
        .args(["--build", "--root-owner-group", "-Zxz", "-z9"])
        .env("SOURCE_DATE_EPOCH", epoch.to_string())
        .arg(root)
        .arg(&package))?;
    for (key, expected) in [
        ("Package", "neubox"),
        ("Version", &format!("{VERSION}-{release}")),
        ("Architecture", deb_arch()),
    ] {
        let value = capture(
            Command::new("dpkg-deb")
                .arg("--field")
                .arg(&package)
                .arg(key),
        )?;
        ensure!(value == expected, "invalid DEB field {key}: {value}");
    }
    Ok(package)
}

pub fn publish(opt: &Options, report: &Value, work: &Path, src: &Path) -> Result<()> {
    let release = payload::release(opt, report)?;
    let portable = report["portable"] == true;
    let (artifact, name, alias) = if opt.format == "rpm" {
        let Some(file) = rpm(opt, report, &release, work, src)? else {
            return Ok(());
        };
        (
            file,
            format!("neubox-{}-{VERSION}-{release}.{ARCH}.rpm", opt.profile),
            format!("neubox-{}-latest.{ARCH}.rpm", opt.profile),
        )
    } else {
        let file = deb(opt, &release, portable, work, &src.join("rootfs"))?;
        (
            file,
            format!(
                "neubox-{}_{VERSION}-{release}_{}.deb",
                opt.profile,
                deb_arch()
            ),
            format!("neubox-{}-latest_{}.deb", opt.profile, deb_arch()),
        )
    };
    save(&artifact, &opt.output.join(name))?;
    if portable {
        save(&artifact, &opt.output.join(alias))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Options {
        Options::parse(
            [
                "--libbpf",
                "dynamic",
                "--profile",
                "ascend",
                "--release",
                "10",
            ]
            .map(String::from),
        )
        .unwrap()
    }
    #[test]
    fn spec_binds_profile_and_private_dependencies() {
        let opt = fixture();
        let body = spec(&opt, "10", &json!(["libsqlite3.so.0"])).unwrap();
        assert!(body.contains("%global neu_box_profile ascend"));
        assert!(body.contains(r"libsqlite3\\.so\\.0"));
        assert!(spec(&opt, "10", &json!(["%bad"])).is_err());
    }
    #[test]
    fn incompatible_abi_never_keeps_normal_release() {
        let mut opt = fixture();
        let report = json!({"portable":false});
        assert!(payload::release(&opt, &report).is_err());
        opt.policy["allow_incompatible_glibc"] = json!(true);
        assert_eq!(payload::release(&opt, &report).unwrap(), "10.unportable");
        assert_eq!(
            payload::release(&opt, &json!({"portable":true})).unwrap(),
            "10"
        );
    }
    #[test]
    fn deb_metadata_distinguishes_libbpf() {
        let mut opt = fixture();
        assert!(deb_control(&opt, "10", true).unwrap().contains("libbpf1"));
        opt.static_lib = Some("libbpf.a".into());
        let control = deb_control(&opt, "10", true).unwrap();
        assert!(!control.contains("libbpf1"));
        assert!(control.contains("libc6 (>= 2.31), systemd"));
    }
}

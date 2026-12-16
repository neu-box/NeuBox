use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

const PRIVATE: &str = "usr/libexec/neu-box";
const SHARE: &str = "usr/share/neu-box";
pub(crate) fn install(src: impl AsRef<Path>, dst: &Path, mode: u32) -> Result<()> {
    let src = src.as_ref();
    ensure!(
        src.symlink_metadata()?.is_file(),
        "expected regular file {}",
        src.display()
    );
    fs::create_dir_all(dst.parent().context("missing parent")?)?;
    fs::copy(src, dst).with_context(|| format!("install {}", src.display()))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn probe(bin: &Path, args: &[&str]) -> Result<Value> {
    let result = capture(
        Command::new(bin)
            .args(args)
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("LD_PRELOAD")
            .env("NEU_BOX_CONFIG", "/dev/null"),
    )?;
    Ok(serde_json::from_str(&result)?)
}

fn check_bpf(path: &Path) -> Result<()> {
    let header = fs::read(path)?;
    ensure!(
        header.len() >= 64
            && header.starts_with(b"\x7fELF\x02\x01")
            && header[16..20] == [1, 0, 247, 0],
        "expected little-endian EM_BPF relocatable ELF"
    );
    let sections = capture(Command::new("readelf").args(["-SW"]).arg(path))?;
    for s in [".maps", ".rodata", "cgroup/dev"] {
        ensure!(sections.contains(s), "missing BPF section {s}");
    }
    Ok(())
}

fn programs(root: &Path, dir: &Path, bpf: &Path) -> Result<()> {
    let private = root.join(PRIVATE);
    let shared = root.join(SHARE);
    install(
        dir.join("neubox"),
        &root.join("usr/local/bin/neubox"),
        0o755,
    )?;
    install(dir.join("neuboxd"), &private.join("neuboxd/neuboxd"), 0o755)?;
    install(
        dir.join("neu-box-deployment-tests"),
        &private.join("tests/neu-box-deployment-tests"),
        0o755,
    )?;
    for name in [
        "neu-box-runtime",
        "neu-box-hook",
        "neu-box-ascend-guard",
        "neu-box-nvidia-guard",
        "neu-box-telemetry",
        "neu-box-sandbox",
    ] {
        let exe = private.join(name);
        install(dir.join(name), &exe, 0o755)?;
        if name.ends_with("-guard") {
            let output = Command::new(&exe)
                .env("NEU_BOX_CONFIG", "/dev/null")
                .stdin(Stdio::null())
                .output()?;
            ensure!(
                !output.status.success() && output.stdout.is_empty(),
                "{name} accepted an invalid request"
            );
        }
    }
    check_bpf(bpf)?;
    install(bpf, &private.join("device_block.o"), 0o644)?;
    for script in ["gpu_info.sh", "npu_info.sh"] {
        install(
            Path::new("deploy/info").join(script),
            &shared.join("info").join(script),
            0o755,
        )?;
    }
    install(
        "deploy/systemd/neuboxd.service",
        &root.join("usr/lib/systemd/system/neuboxd.service"),
        0o644,
    )?;
    fs::create_dir_all(root.join("var/lib/neu-box/worker"))?;
    fs::set_permissions(
        root.join("var/lib/neu-box/worker"),
        fs::Permissions::from_mode(0o750),
    )?;
    Ok(())
}

fn defaults(root: &Path, profile: &str) -> Result<()> {
    let source = Path::new("deploy/config").join(profile);
    for file in ["runtime.env.example", "worker.env.example"] {
        install(source.join(file), &root.join(SHARE).join(file), 0o644)?;
    }
    install(
        source.join("worker.env.example"),
        &root.join("etc/neu-box/worker.env"),
        0o640,
    )
}

pub fn release(opt: &Options, portable: &Value) -> Result<String> {
    Ok(
        if portable["portable"]
            .as_bool()
            .context("missing portability verdict")?
        {
            opt.release.clone()
        } else {
            ensure!(
                opt.policy["allow_incompatible_glibc"] == true,
                "incompatible ABI"
            );
            neubox_portable::mark_unportable_release(&opt.release)
        },
    )
}

/// Check the resolved payload for both package formats. A development host may
/// have the accelerator driver installed, but its libraries belong to that host.
fn check_private_payload(directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            check_private_payload(&entry.path())?;
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let private_driver = [
            "libnvidia-ml.so",
            "libcuda.so",
            "libdcmi.so",
            "libdrvdcmi.so",
            "libdrvdsmi",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix));
        ensure!(!private_driver, "host driver included in package: {name}");
        ensure!(
            !name.starts_with("libpython")
                && !name.starts_with("python3")
                && ![".py", ".pyc", ".go"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix)),
            "legacy payload in package: {name}"
        );
    }
    Ok(())
}

pub fn assemble(opt: &Options, dir: &Path, bpf: &Path, root: &Path) -> Result<Value> {
    programs(root, dir, bpf)?;
    defaults(root, &opt.profile)?;
    let portable = neubox_portable::assemble(root, &opt.policy)?;
    check_private_payload(&root.join(PRIVATE))?;
    let release = release(opt, &portable)?;
    let bin = root.join(PRIVATE);
    let worker = bin.join("neuboxd");
    let daemon = probe(
        &worker.join("neuboxd"),
        &["__node_maintenance__", "self-check", "--json"],
    )?;
    let cli = probe(&root.join("usr/local/bin/neubox"), &["--json", "version"])?;
    ensure!(
        daemon["role"] == "worker"
            && daemon["api_version"] == 2
            && cli["api_version"] == 2
            && daemon["maintenance_mode"] == "embedded"
            && daemon["sqlite_version"] == opt.sqlite,
        "Worker/CLI contract failed"
    );
    run(Command::new(bin.join("tests/neu-box-deployment-tests"))
        .arg("--self-check")
        .env_remove("LD_LIBRARY_PATH")
        .env_remove("LD_PRELOAD"))?;
    neubox_sqlite_gate::verify_worker_runtime(&worker, &opt.sqlite)?;
    let mut migrations = Vec::new();
    for entry in fs::read_dir("crates/control/migrations")? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "sql") {
            migrations.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    migrations.sort();
    let schema = migrations.len();
    ensure!(
        schema > 0
            && migrations
                .iter()
                .enumerate()
                .all(|(i, n)| n.starts_with(&format!("{:04}_", i + 1)))
            && daemon["schema_version"] == schema,
        "invalid migration inventory"
    );
    let mut baseline = neubox_portable::metadata_for_manifest(&portable);
    baseline["sqlite"] = json!({"version":opt.sqlite,"abi":"libsqlite3.so.0"});
    let manifest = json!({
        "component":"neubox", "package":"neubox", "config_profile":opt.profile,
        "bundled_components":["worker","client","runtime","telemetry"],
        "version":VERSION,"worker_version":daemon["version"],"client_version":cli["version"],
        "release":release, "api_version":2, "schema_version":schema, "migrations":migrations,
        "compatibility":{"api_version":2,"schema_version":schema,"architecture":ARCH,
            "capabilities":["tasks-v2","sandbox-v2","containers-v2","node-local-maintenance","driver-handler","direct-driver-telemetry"],
            "runtime_abi":{"oci_runtime_spec":"1.0","hook_phase":"createRuntime","driver_handler_protocol":1}},
        "driver_handlers":{"neu-box-ascend-guard":"/usr/libexec/neu-box/neu-box-ascend-guard",
            "neu-box-nvidia-guard":"/usr/libexec/neu-box/neu-box-nvidia-guard"},
        "telemetry_collector":{"path":"/usr/libexec/neu-box/neu-box-telemetry","vendors":["nvidia","ascend"],
            "libraries":"host-dlopen-only","wrappers":{"nvidia":"/usr/share/neu-box/info/gpu_info.sh","ascend":"/usr/share/neu-box/info/npu_info.sh"}},
        "entrypoints":{"client":"/usr/local/bin/neubox","daemon":"/usr/libexec/neu-box/neuboxd/neuboxd","node_maintenance":"__node_maintenance__"},
        "runtime_baseline":baseline,
        "upgrade":"node-update"
    });
    fs::write(
        root.join(SHARE).join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(portable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_rejects_host_drivers_and_old_interpreted_payloads() {
        for name in [
            "libcuda.so.1",
            "libnvidia-ml.so",
            "libdrvdsmi_host.so",
            "libdcmi.so",
            "old.pyc",
            "libpython3.so",
        ] {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join("lib")).unwrap();
            fs::write(root.path().join("lib/libsqlite3.so.0"), []).unwrap();
            check_private_payload(root.path()).unwrap();
            fs::write(root.path().join("lib").join(name), []).unwrap();
            assert!(check_private_payload(root.path()).is_err());
        }
    }

    #[test]
    fn profiles_install_consistent_files() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let code = fs::read_to_string(repo.join("deploy/rpm/neubox.spec")).unwrap();
        assert!(code.contains("%config(noreplace)"));
        for profile in ["nvidia", "ascend"] {
            let dir = tempfile::tempdir().unwrap();
            let config = repo.join("deploy/config").join(profile);
            defaults(dir.path(), config.to_str().unwrap()).unwrap();
            let path = dir.path().join("etc/neu-box/worker.env");
            assert_eq!(
                fs::read(&path).unwrap(),
                fs::read(dir.path().join(SHARE).join("worker.env.example")).unwrap()
            );
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o640
            );
            assert!(!dir.path().join("etc/neu-box/runtime.env").exists());
        }
    }
}

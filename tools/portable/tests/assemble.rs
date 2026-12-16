use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use neubox_portable::{
    LICENSE_DIR, METADATA_PATH, PRIVATE_LIBRARY_DIR, assemble, expected_machine,
    metadata_for_manifest,
};
use serde_json::json;
use tempfile::TempDir;

fn machine_number() -> u16 {
    if expected_machine(None).unwrap() == "AArch64" {
        183
    } else {
        62
    }
}

struct ElfFixture<'a> {
    needed: Vec<&'a str>,
    runpath: Vec<&'a str>,
    soname: Option<&'a str>,
    versions: Vec<&'a str>,
    machine: u16,
    automation: u16,
    pie: bool,
}

impl<'a> Default for ElfFixture<'a> {
    fn default() -> Self {
        Self {
            needed: Vec::new(),
            runpath: Vec::new(),
            soname: None,
            versions: Vec::new(),
            machine: machine_number(),
            automation: 3,
            pie: true,
        }
    }
}

fn push_u16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(bytes: &mut Vec<u8>, value: u64) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn add_string(strings: &mut Vec<u8>, value: &str) -> u32 {
    let offset = strings.len() as u32;
    strings.extend_from_slice(value.as_bytes());
    strings.push(0);
    offset
}

fn build_elf(fixture: &ElfFixture<'_>) -> Vec<u8> {
    let mut strings = vec![0u8];
    let needed_offsets: Vec<u32> = fixture
        .needed
        .iter()
        .map(|value| add_string(&mut strings, value))
        .collect();
    let soname_offset = fixture.soname.map(|value| add_string(&mut strings, value));
    let runpath_offset = if fixture.runpath.is_empty() {
        None
    } else {
        Some(add_string(&mut strings, &fixture.runpath.join(":")))
    };
    let version_offsets: Vec<u32> = fixture
        .versions
        .iter()
        .map(|value| add_string(&mut strings, value))
        .collect();
    let file_offset = (!fixture.versions.is_empty()).then(|| add_string(&mut strings, "libc.so.6"));

    let mut verneed = Vec::new();
    if !fixture.versions.is_empty() {
        push_u16(&mut verneed, 1);
        push_u16(&mut verneed, fixture.versions.len() as u16);
        push_u32(&mut verneed, file_offset.unwrap_or(0));
        push_u32(&mut verneed, 16);
        push_u32(&mut verneed, 0);
        for (index, name_offset) in version_offsets.iter().enumerate() {
            push_u32(&mut verneed, 0);
            push_u16(&mut verneed, 0);
            push_u16(&mut verneed, (index + 1) as u16);
            push_u32(&mut verneed, *name_offset);
            push_u32(
                &mut verneed,
                if index + 1 == version_offsets.len() {
                    0
                } else {
                    16
                },
            );
        }
    }

    let mut dynamic_entry_count = 0usize;
    dynamic_entry_count += needed_offsets.len();
    dynamic_entry_count += usize::from(soname_offset.is_some());
    dynamic_entry_count += usize::from(runpath_offset.is_some());
    dynamic_entry_count += 2; // DT_STRTAB, DT_STRSZ
    dynamic_entry_count += usize::from(fixture.pie);
    dynamic_entry_count += if fixture.versions.is_empty() { 0 } else { 2 };
    dynamic_entry_count += 1; // DT_NULL

    let base_address: u64 = 0x1000;
    let header_size = 64usize;
    let program_header_size = 56usize;
    let program_header_count = 2usize;
    let dynamic_offset = header_size + program_header_size * program_header_count;
    let dynamic_size = dynamic_entry_count * 16;
    let strtab_offset = dynamic_offset + dynamic_size;
    let verneed_offset = strtab_offset + strings.len();
    let total_size = verneed_offset + verneed.len();

    let mut bytes = Vec::with_capacity(total_size);
    bytes.extend_from_slice(b"\x7fELF");
    bytes.push(2); // ELFCLASS64
    bytes.push(1); // ELFDATA2LSB
    bytes.push(1); // EV_CURRENT
    bytes.push(0); // ELFOSABI_NONE
    bytes.extend_from_slice(&[0u8; 8]);
    push_u16(&mut bytes, fixture.automation);
    push_u16(&mut bytes, fixture.machine);
    push_u32(&mut bytes, 1);
    push_u64(&mut bytes, 0);
    push_u64(&mut bytes, header_size as u64);
    push_u64(&mut bytes, 0);
    push_u32(&mut bytes, 0);
    push_u16(&mut bytes, header_size as u16);
    push_u16(&mut bytes, program_header_size as u16);
    push_u16(&mut bytes, program_header_count as u16);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);
    push_u16(&mut bytes, 0);

    // PT_LOAD
    push_u32(&mut bytes, 1);
    push_u32(&mut bytes, 5);
    push_u64(&mut bytes, 0);
    push_u64(&mut bytes, base_address);
    push_u64(&mut bytes, base_address);
    push_u64(&mut bytes, total_size as u64);
    push_u64(&mut bytes, total_size as u64);
    push_u64(&mut bytes, 0x1000);
    // PT_DYNAMIC
    push_u32(&mut bytes, 2);
    push_u32(&mut bytes, 6);
    push_u64(&mut bytes, dynamic_offset as u64);
    push_u64(&mut bytes, base_address + dynamic_offset as u64);
    push_u64(&mut bytes, base_address + dynamic_offset as u64);
    push_u64(&mut bytes, dynamic_size as u64);
    push_u64(&mut bytes, dynamic_size as u64);
    push_u64(&mut bytes, 8);

    assert_eq!(bytes.len(), dynamic_offset);
    for offset in &needed_offsets {
        push_u64(&mut bytes, 1);
        push_u64(&mut bytes, u64::from(*offset));
    }
    if let Some(offset) = soname_offset {
        push_u64(&mut bytes, 14);
        push_u64(&mut bytes, u64::from(offset));
    }
    if let Some(offset) = runpath_offset {
        push_u64(&mut bytes, 29);
        push_u64(&mut bytes, u64::from(offset));
    }
    push_u64(&mut bytes, 5);
    push_u64(&mut bytes, base_address + strtab_offset as u64);
    push_u64(&mut bytes, 10);
    push_u64(&mut bytes, strings.len() as u64);
    if fixture.pie {
        push_u64(&mut bytes, 0x6ffffffb);
        push_u64(&mut bytes, 0x0800_0000);
    }
    if !fixture.versions.is_empty() {
        push_u64(&mut bytes, 0x6ffffffe);
        push_u64(&mut bytes, base_address + verneed_offset as u64);
        push_u64(&mut bytes, 0x6fffffff);
        push_u64(&mut bytes, 1);
    }
    push_u64(&mut bytes, 0);
    push_u64(&mut bytes, 0);
    assert_eq!(bytes.len(), strtab_offset);
    bytes.extend_from_slice(&strings);
    assert_eq!(bytes.len(), verneed_offset);
    bytes.extend_from_slice(&verneed);
    assert_eq!(bytes.len(), total_size);
    bytes
}

fn write_elf(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn sandbox_path(rootfs: &Path) -> PathBuf {
    rootfs.join("usr/libexec/neu-box/neu-box-sandbox")
}

fn make_rootfs(temp: &TempDir, sandbox: &ElfFixture<'_>) -> PathBuf {
    let rootfs = temp.path().join("rootfs");
    write_elf(&sandbox_path(&rootfs), &build_elf(sandbox));
    rootfs
}

#[test]
fn assemble_copies_closure_metadata_and_static_libbpf_licenses() {
    let temp = TempDir::new().unwrap();
    let rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            needed: vec!["libc.so.6", "libfoo.so.1"],
            runpath: vec!["$ORIGIN/lib"],
            versions: vec!["GLIBC_2.17"],
            ..Default::default()
        },
    );
    let search = temp.path().join("search");
    write_elf(
        &search.join("libfoo.so.1"),
        &build_elf(&ElfFixture {
            needed: vec!["libc.so.6", "libbar.so.1"],
            runpath: vec!["$ORIGIN"],
            soname: Some("libfoo.so.1"),
            versions: vec!["GLIBC_2.17"],
            ..Default::default()
        }),
    );
    write_elf(
        &search.join("libbar.so.1"),
        &build_elf(&ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN"],
            soname: Some("libbar.so.1"),
            versions: vec!["GLIBC_2.17"],
            ..Default::default()
        }),
    );
    // Symlinks in the payload must not be followed or treated as payload ELFs.
    symlink(
        "neu-box-sandbox",
        rootfs.join("usr/libexec/neu-box/neu-box-symlink"),
    )
    .unwrap();

    let notices = temp.path().join("licenses");
    fs::create_dir_all(&notices).unwrap();
    fs::write(notices.join("LICENSE"), "LGPL-2.1\n").unwrap();
    fs::write(notices.join("LICENSE.BSD-2-Clause"), "BSD-2-Clause\n").unwrap();
    fs::write(notices.join("notes.txt"), "not a notice\n").unwrap();
    symlink("/etc/hosts", notices.join("COPYING")).unwrap();

    let metadata = assemble(
        &rootfs,
        &json!({
            "target_glibc": "2.31",
            "libbpf_link": "static",
            "search_dirs": [search],
            "static_libbpf_license_dir": notices,
            "static_libbpf_version": "1.8.0",
            "require_static_libbpf_licenses": true,
        }),
    )
    .unwrap();

    assert_eq!(metadata["schema"], 1);
    assert_eq!(metadata["portable"], true);
    assert_eq!(
        metadata["target"]["elf_machine"],
        expected_machine(None).unwrap()
    );
    assert_eq!(metadata["target"]["glibc"], "2.31");
    assert_eq!(metadata["target"]["glibcxx"], serde_json::Value::Null);
    assert_eq!(metadata["target"]["libbpf"], "static");
    assert_eq!(metadata["private_library_dir"], "/usr/libexec/neu-box/lib");
    assert_eq!(metadata["license_dir"], "/usr/share/neu-box/licenses");
    assert_eq!(
        metadata["private_sonames"],
        json!(["libbar.so.1", "libfoo.so.1"])
    );
    assert_eq!(metadata["incompatibilities"], json!([]));
    assert_eq!(metadata["violations"], json!([]));

    let libraries = metadata["libraries"].as_array().unwrap();
    assert_eq!(libraries.len(), 2);
    for library in libraries {
        let expected_needed_by = if library["soname"] == "libfoo.so.1" {
            "usr/libexec/neu-box/neu-box-sandbox"
        } else {
            "usr/libexec/neu-box/lib/libfoo.so.1"
        };
        assert_eq!(library["needed_by"], json!([expected_needed_by]));
        assert_eq!(library["provenance"]["manager"], serde_json::Value::Null);
        assert!(library["provenance"].get("notice_sources").is_none());
        assert_eq!(library["max_glibc"], "2.17");
        assert!(library["sha256"].as_str().unwrap().len() == 64);
    }

    let linkage = &metadata["static_linkage"]["libbpf"];
    assert_eq!(linkage["linkage"], "static");
    assert_eq!(linkage["version"], "1.8.0");
    assert_eq!(linkage["notices_present"], true);
    let license_files = linkage["license_files"].as_array().unwrap();
    let installed_names: Vec<String> = license_files
        .iter()
        .map(|entry| {
            Path::new(entry["installed"].as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(installed_names, vec!["LICENSE", "LICENSE.BSD-2-Clause"]);
    for entry in license_files {
        assert!(rootfs.join(entry["installed"].as_str().unwrap()).is_file());
    }
    assert!(!rootfs.join(LICENSE_DIR).join("libbpf/COPYING").exists());

    let private = rootfs.join(PRIVATE_LIBRARY_DIR);
    for soname in ["libfoo.so.1", "libbar.so.1"] {
        let path = private.join(soname);
        assert!(path.is_file());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    assert_eq!(
        fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let summary = metadata["elfs"].as_array().unwrap();
    assert_eq!(summary.len(), 3);
    let sandbox_summary = summary
        .iter()
        .find(|entry| entry["path"] == "usr/libexec/neu-box/neu-box-sandbox")
        .unwrap();
    assert_eq!(sandbox_summary["private"], false);
    assert_eq!(sandbox_summary["runpath"], json!(["$ORIGIN/lib"]));
    assert_eq!(
        sandbox_summary["needed"],
        json!(["libc.so.6", "libfoo.so.1"])
    );

    let metadata_file = rootfs.join(METADATA_PATH);
    assert!(metadata_file.is_file());
    assert_eq!(
        fs::metadata(&metadata_file).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let stored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&metadata_file).unwrap()).unwrap();
    assert_eq!(stored, metadata);

    let manifest = metadata_for_manifest(&metadata);
    assert_eq!(manifest["portable"], true);
    assert_eq!(manifest["libbpf"], "static");
    assert_eq!(
        manifest["private_sonames"],
        json!(["libbar.so.1", "libfoo.so.1"])
    );
}

#[test]
fn assembles_glibc_baseline_override_and_custom_metadata_path() {
    let temp = TempDir::new().unwrap();
    let rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            versions: vec!["GLIBC_2.17", "GLIBC_2.38"],
            ..Default::default()
        },
    );
    let strict = assemble(
        &rootfs,
        &json!({
            "target_glibc": "2.31",
            "target_glibcxx": "3.4.28",
        }),
    );
    assert!(strict.is_err());
    let message = strict.unwrap_err().to_string();
    assert!(message.contains("GLIBC_2.38"), "{message}");
    assert!(message.contains("baseline"), "{message}");
    assert!(!rootfs.join(METADATA_PATH).exists());

    let metadata = assemble(
        &rootfs,
        &json!({
            "target_glibc": [2, 31],
            "target_glibcxx": [3, 4, 28],
            "allow_incompatible_glibc": true,
            "metadata_path": "usr/share/custom/runtime.json",
        }),
    )
    .unwrap();
    assert_eq!(metadata["portable"], false);
    assert_eq!(metadata["target"]["glibc"], "2.31");
    assert_eq!(metadata["target"]["glibcxx"], "3.4.28");
    assert!(
        metadata["incompatibilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item.as_str().unwrap().contains("GLIBC_2.38"))
    );
    assert!(rootfs.join("usr/share/custom/runtime.json").is_file());
    assert!(!rootfs.join(METADATA_PATH).exists());
}

#[test]
fn rejects_dt_relr_architecture_mismatch_and_missing_sandbox() {
    let temp = TempDir::new().unwrap();
    let relr_rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            versions: vec!["GLIBC_2.17", "GLIBC_ABI_DT_RELR"],
            ..Default::default()
        },
    );
    let old = assemble(&relr_rootfs, &json!({"target_glibc": "2.31"}));
    assert!(old.unwrap_err().to_string().contains("DT_RELR"));
    let new = assemble(&relr_rootfs, &json!({"target_glibc": "2.36"}));
    assert!(new.is_ok());

    let temp = TempDir::new().unwrap();
    let wrong_machine = if machine_number() == 183 { 62 } else { 183 };
    let wrong_rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            machine: wrong_machine,
            ..Default::default()
        },
    );
    let mismatch = assemble(&wrong_rootfs, &json!({}));
    assert!(
        mismatch
            .unwrap_err()
            .to_string()
            .contains("does not match the package architecture")
    );

    let empty_rootfs = temp.path().join("empty-rootfs");
    fs::create_dir_all(&empty_rootfs).unwrap();
    let missing = assemble(&empty_rootfs, &json!({}));
    assert!(
        missing
            .unwrap_err()
            .to_string()
            .contains("native sandbox executable is missing")
    );
}

#[test]
fn rejects_forbidden_glibc_writable_private_library_and_symlink_escape() {
    let temp = TempDir::new().unwrap();
    let rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let private = rootfs.join(PRIVATE_LIBRARY_DIR);
    fs::create_dir_all(&private).unwrap();
    fs::write(private.join("libc.so.6"), b"not really libc").unwrap();
    let glibc_error = assemble(&rootfs, &json!({})).unwrap_err().to_string();
    assert!(glibc_error.contains("glibc/loader"), "{glibc_error}");

    let writable_rootfs = temp.path().join("writable-rootfs");
    write_elf(
        &sandbox_path(&writable_rootfs),
        &build_elf(&ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        }),
    );
    let writable_private = writable_rootfs.join(PRIVATE_LIBRARY_DIR);
    fs::create_dir_all(&writable_private).unwrap();
    let library = writable_private.join("libz.so.1");
    fs::write(&library, b"x").unwrap();
    fs::set_permissions(&library, fs::Permissions::from_mode(0o666)).unwrap();
    let writable_error = assemble(&writable_rootfs, &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        writable_error.contains("group/world writable"),
        "{writable_error}"
    );

    let outside_rootfs = temp.path().join("outside-rootfs");
    write_elf(
        &sandbox_path(&outside_rootfs),
        &build_elf(&ElfFixture {
            needed: vec!["libfoo.so.1"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        }),
    );
    let outside_private = outside_rootfs.join(PRIVATE_LIBRARY_DIR);
    fs::create_dir_all(&outside_private).unwrap();
    let outside_library = temp.path().join("outside-libfoo.so.1");
    write_elf(
        &outside_library,
        &build_elf(&ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN"],
            soname: Some("libfoo.so.1"),
            ..Default::default()
        }),
    );
    symlink(&outside_library, outside_private.join("libfoo.so.1")).unwrap();
    let escape_error = assemble(&outside_rootfs, &json!({}))
        .unwrap_err()
        .to_string();
    assert!(
        escape_error.contains("not reachable through this ELF's $ORIGIN RUNPATH"),
        "{escape_error}"
    );
}

#[test]
fn rejects_missing_library_libbpf_mismatch_and_missing_notices() {
    let temp = TempDir::new().unwrap();
    let missing_rootfs = make_rootfs(
        &temp,
        &ElfFixture {
            needed: vec!["libneubox-missing-fixture.so.1"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let empty_search = temp.path().join("empty-search");
    fs::create_dir_all(&empty_search).unwrap();
    let missing_error = assemble(&missing_rootfs, &json!({"search_dirs": [empty_search]}))
        .unwrap_err()
        .to_string();
    assert!(
        missing_error
            .contains("cannot find build-environment library 'libneubox-missing-fixture.so.1'"),
        "{missing_error}"
    );

    let notices_temp = TempDir::new().unwrap();
    let notices_rootfs = make_rootfs(
        &notices_temp,
        &ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let notices_error = assemble(
        &notices_rootfs,
        &json!({"require_static_libbpf_licenses": true}),
    )
    .unwrap_err()
    .to_string();
    assert!(notices_error.contains("license notices"), "{notices_error}");

    let static_temp = TempDir::new().unwrap();
    let static_rootfs = make_rootfs(
        &static_temp,
        &ElfFixture {
            needed: vec!["libc.so.6", "libbpf.so.1"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let search = static_temp.path().join("libbpf-search");
    write_elf(
        &search.join("libbpf.so.1"),
        &build_elf(&ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN"],
            soname: Some("libbpf.so.1"),
            ..Default::default()
        }),
    );
    let static_error = assemble(
        &static_rootfs,
        &json!({"libbpf_link": "static", "search_dirs": [search.clone()]}),
    )
    .unwrap_err()
    .to_string();
    assert!(
        static_error.contains("dynamic libbpf dependency"),
        "{static_error}"
    );

    let dynamic_temp = TempDir::new().unwrap();
    let dynamic_rootfs = make_rootfs(
        &dynamic_temp,
        &ElfFixture {
            needed: vec!["libc.so.6"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let dynamic_error = assemble(
        &dynamic_rootfs,
        &json!({"libbpf_link": "dynamic", "search_dirs": [search.clone()]}),
    )
    .unwrap_err()
    .to_string();
    assert!(
        dynamic_error.contains("statically linked against libbpf"),
        "{dynamic_error}"
    );

    let dynamic_ok_temp = TempDir::new().unwrap();
    let dynamic_ok_rootfs = make_rootfs(
        &dynamic_ok_temp,
        &ElfFixture {
            needed: vec!["libc.so.6", "libbpf.so.1"],
            runpath: vec!["$ORIGIN/lib"],
            ..Default::default()
        },
    );
    let dynamic_metadata =
        assemble(&dynamic_ok_rootfs, &json!({"libbpf_link": "dynamic"})).unwrap();
    assert_eq!(dynamic_metadata["target"]["libbpf"], "dynamic");
    assert_eq!(dynamic_metadata["static_linkage"], json!({}));
}

#[test]
fn validates_options_and_exposes_constants() {
    let temp = TempDir::new().unwrap();
    let rootfs = make_rootfs(&temp, &ElfFixture::default());
    assert!(
        assemble(&rootfs, &json!({"target_glibc": "3"}))
            .unwrap_err()
            .to_string()
            .contains("major.minor")
    );
    assert!(
        assemble(&rootfs, &json!({"target_glibcxx": "3"}))
            .unwrap_err()
            .to_string()
            .contains("GLIBCXX")
    );
    assert!(
        assemble(&rootfs, &json!({"libbpf_link": "bogus"}))
            .unwrap_err()
            .to_string()
            .contains("unknown libbpf link mode: bogus")
    );
    assert!(
        assemble(&rootfs, &json!({"unknown_key": true}))
            .unwrap_err()
            .to_string()
            .contains("unknown option")
    );
    assert!(
        assemble(&rootfs, &json!({"search_dirs": "not-an-array"}))
            .unwrap_err()
            .to_string()
            .contains("search_dirs")
    );
}

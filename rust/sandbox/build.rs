use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=LIBBPF_STATIC_LIB");
    println!("cargo:rerun-if-env-changed=LIBBPF_STATIC_EXTRA_LIBS");
    println!("cargo:rerun-if-env-changed=LIBBPF_STATIC_LIBS");
    println!("cargo:rerun-if-env-changed=LIBBPF_EXTRA_LIBS");
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        return;
    }

    let static_lib = env::var_os("LIBBPF_STATIC_LIB").filter(|value| !value.is_empty());
    if let Some(raw) = static_lib {
        let given = PathBuf::from(&raw);
        let archive = if given.is_dir() {
            given.join("libbpf.a")
        } else {
            given
        };
        let archive = if archive.is_file() {
            absolute(&archive)
        } else {
            panic!(
                "LIBBPF_STATIC_LIB does not point to an existing libbpf.a: {}",
                archive.display()
            );
        };
        let parent = archive
            .parent()
            .expect("LIBBPF_STATIC_LIB archive must have a parent directory");
        let filename = archive
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let library = filename
            .strip_prefix("lib")
            .and_then(|name| name.strip_suffix(".a"))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                panic!(
                    "LIBBPF_STATIC_LIB archive must be named lib<name>.a: {}",
                    archive.display()
                )
            });

        // Register the archive as a normal static Rust native library so it is
        // ordered before the dynamic dependencies and libc on the link line.
        println!("cargo:rustc-link-search=native={}", parent.display());
        println!("cargo:rustc-link-lib=static={library}");
        // Static libbpf's own dynamic/static dependencies follow it.
        println!("cargo:rustc-link-lib=elf");
        println!("cargo:rustc-link-lib=z");
        println!("cargo:rustc-link-lib=pthread");
        for variable in [
            "LIBBPF_STATIC_EXTRA_LIBS",
            "LIBBPF_STATIC_LIBS",
            "LIBBPF_EXTRA_LIBS",
        ] {
            if let Some(extra) = env::var_os(variable) {
                for token in extra.to_string_lossy().split_whitespace() {
                    if let Some(name) = token.strip_prefix("-l") {
                        if !name.is_empty() {
                            println!("cargo:rustc-link-lib={name}");
                        }
                    } else if token.starts_with('-') {
                        println!("cargo:rustc-link-arg={token}");
                    } else {
                        println!("cargo:rustc-link-lib={token}");
                    }
                }
            }
        }
    } else {
        println!("cargo:rustc-link-lib=bpf");
    }

    // Keep the published binary's RUNPATH and hardened linkage regardless of
    // the selected libbpf linkage mode.
    println!("cargo:rustc-link-arg=-Wl,--enable-new-dtags");
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/lib");
    println!("cargo:rustc-link-arg=-Wl,-z,relro,-z,now");
    println!("cargo:rustc-link-arg=-Wl,-z,noexecstack");
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

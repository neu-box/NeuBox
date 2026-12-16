use neubox_inputs::{
    Error, cache_file, create_docker_context, export_bundle, host_arch, image_ref, import_bundle,
    link_dir, load_lock, lock_digest, prepare, repo_root, required_materials, resolve_path,
    sqlite_version, validate_image, verify,
};
use std::path::PathBuf;

const USAGE: &str = "\
Manage pinned, project-local materials for the portable NeuBox release build.

usage: neubox-inputs [--lock FILE] [--cache DIR] [--arch arm64|amd64] COMMAND [OPTIONS]

Global options:
  --lock FILE              pinned material lock (default: deploy/container/versions.lock.json)
  --cache DIR              project-local material cache (default: build/portable-cache)
  --arch arm64|amd64       target architecture (default: host architecture)

Commands:
  prepare [--with-image]
      Online step: fetch missing pinned archives into the cache, verify their
      SHA256, materialize links-<arch>, and optionally pull the pinned builder
      image with docker.
  verify [--require-base-image]
      Offline gate: fail if a pinned archive is missing or hash-mismatched;
      --require-base-image also checks the pinned builder image is present.
  export [--output FILE] [--builder-image IMAGE]
      Write one offline bundle with archives, optional public Cargo registry
      metadata/archives, and an optional saved builder image.
  import --bundle FILE [--no-image]
      Restore an offline bundle into the project cache, validating its manifest,
      archive checksums, lock provenance, Cargo cache and optional builder image.
  context --output DIR
      Write the minimal Docker build context (Dockerfile.bullseye as Dockerfile
      and versions.lock.json only).
  validate-image --image IMAGE
      Require the builder image to carry this lock's provenance labels.
  show
      Print resolved paths, builder image reference, lock digest and pinned
      SQLite version.

External executables used only when their workflow requires them: tar for
offline bundle archives, curl for prepare downloads, and docker for image
preparation/provenance/export/import.
";

enum Parsed {
    Help,
    Run(Cli),
}

struct Cli {
    lock: Option<PathBuf>,
    cache: Option<PathBuf>,
    arch: Option<String>,
    command: CommandKind,
}

enum CommandKind {
    Prepare {
        with_image: bool,
    },
    Verify {
        require_base_image: bool,
    },
    Export {
        output: Option<PathBuf>,
        builder_image: Option<String>,
    },
    Import {
        bundle: PathBuf,
        no_image: bool,
    },
    Context {
        output: PathBuf,
    },
    ValidateImage {
        image: String,
    },
    Show,
}

fn option_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let arg = &args[*index];
    let prefix = format!("{flag}=");
    if let Some(value) = arg.strip_prefix(&prefix) {
        return Ok(value.to_string());
    }
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_args(args: Vec<String>) -> Result<Parsed, String> {
    let mut lock: Option<PathBuf> = None;
    let mut cache: Option<PathBuf> = None;
    let mut arch: Option<String> = None;
    let mut command_name: Option<String> = None;
    let mut with_image = false;
    let mut require_base_image = false;
    let mut output: Option<PathBuf> = None;
    let mut builder_image: Option<String> = None;
    let mut bundle: Option<PathBuf> = None;
    let mut no_image = false;
    let mut context_output: Option<PathBuf> = None;
    let mut image_arg: Option<String> = None;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].clone();
        if arg == "--help" || arg == "-h" {
            return Ok(Parsed::Help);
        }
        if arg == "--lock" || arg.starts_with("--lock=") {
            let value = option_value(&args, &mut index, "--lock")?;
            lock = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if arg == "--cache" || arg.starts_with("--cache=") {
            let value = option_value(&args, &mut index, "--cache")?;
            cache = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if arg == "--arch" || arg.starts_with("--arch=") {
            let value = option_value(&args, &mut index, "--arch")?;
            arch = Some(value);
            index += 1;
            continue;
        }
        if !arg.starts_with('-') {
            if command_name.is_some() {
                return Err(format!("unexpected argument: {arg}"));
            }
            match arg.as_str() {
                "prepare" | "verify" | "export" | "import" | "context" | "validate-image"
                | "show" => command_name = Some(arg),
                _ => return Err(format!("unknown command: {arg}")),
            }
            index += 1;
            continue;
        }
        let Some(command) = command_name.as_deref() else {
            return Err(format!("unknown option: {arg}"));
        };
        match command {
            "prepare" if arg == "--with-image" => with_image = true,
            "verify" if arg == "--require-base-image" => require_base_image = true,
            "export" if arg == "--output" || arg.starts_with("--output=") => {
                output = Some(PathBuf::from(option_value(&args, &mut index, "--output")?));
            }
            "export" if arg == "--builder-image" || arg.starts_with("--builder-image=") => {
                builder_image = Some(option_value(&args, &mut index, "--builder-image")?);
            }
            "import" if arg == "--bundle" || arg.starts_with("--bundle=") => {
                bundle = Some(PathBuf::from(option_value(&args, &mut index, "--bundle")?));
            }
            "import" if arg == "--no-image" => no_image = true,
            "context" if arg == "--output" || arg.starts_with("--output=") => {
                context_output = Some(PathBuf::from(option_value(&args, &mut index, "--output")?));
            }
            "validate-image" if arg == "--image" || arg.starts_with("--image=") => {
                image_arg = Some(option_value(&args, &mut index, "--image")?);
            }
            _ => return Err(format!("unknown option for {command}: {arg}")),
        }
        index += 1;
    }

    let Some(command_name) = command_name else {
        return Err("a command is required".to_string());
    };
    let command = match command_name.as_str() {
        "prepare" => CommandKind::Prepare { with_image },
        "verify" => CommandKind::Verify { require_base_image },
        "export" => CommandKind::Export {
            output,
            builder_image,
        },
        "import" => CommandKind::Import {
            bundle: bundle.ok_or_else(|| "import requires --bundle".to_string())?,
            no_image,
        },
        "context" => CommandKind::Context {
            output: context_output.ok_or_else(|| "context requires --output".to_string())?,
        },
        "validate-image" => CommandKind::ValidateImage {
            image: image_arg.ok_or_else(|| "validate-image requires --image".to_string())?,
        },
        "show" => CommandKind::Show,
        _ => unreachable!(),
    };
    Ok(Parsed::Run(Cli {
        lock,
        cache,
        arch,
        command,
    }))
}

fn run(cli: Cli) -> Result<(), Error> {
    let root = repo_root();
    let arch = match cli.arch {
        Some(value) => {
            if value != "arm64" && value != "amd64" {
                return Err(Error::Input(format!("unsupported architecture: {value}")));
            }
            value
        }
        None => host_arch()?,
    };
    let lock = resolve_path(&cli.lock.unwrap_or_else(|| {
        root.join("deploy")
            .join("container")
            .join("versions.lock.json")
    }))?;
    let cache = resolve_path(
        &cli.cache
            .unwrap_or_else(|| root.join("build").join("portable-cache")),
    )?;

    match cli.command {
        CommandKind::Prepare { with_image } => prepare(&cache, &lock, &arch, with_image)?,
        CommandKind::Verify { require_base_image } => {
            verify(&cache, &lock, &arch, require_base_image)?;
            println!("ok: all pinned inputs present for {arch}");
        }
        CommandKind::Export {
            output,
            builder_image,
        } => {
            let output = output.unwrap_or_else(|| {
                root.join("build")
                    .join("offline")
                    .join(format!("neubox-portable-{arch}.tar"))
            });
            let output = resolve_path(&output)?;
            export_bundle(&cache, &lock, &arch, &output, builder_image.as_deref())?;
        }
        CommandKind::Import { bundle, no_image } => {
            let bundle = resolve_path(&bundle)?;
            import_bundle(&cache, &bundle, !no_image)?;
        }
        CommandKind::Context { output } => {
            let result = create_docker_context(&output)?;
            println!("{}", result.display());
        }
        CommandKind::ValidateImage { image } => {
            validate_image(&image, &arch, &lock)?;
            println!("ok: builder image {image} matches the pinned lock");
        }
        CommandKind::Show => {
            let data = load_lock(&lock)?;
            let reference = image_ref(&data)?;
            let digest = lock_digest(&lock)?;
            let version = sqlite_version(&data)?;
            println!("cache={}", cache.display());
            println!("image={reference}");
            println!("lock_sha256={digest}");
            println!("links={}", link_dir(&cache, &arch).display());
            for material in required_materials(&data, &arch)? {
                println!(
                    "{}={}",
                    material.kind,
                    cache_file(&cache, &material).display()
                );
            }
            println!("sqlite_version={version}");
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(args) {
        Ok(Parsed::Help) => {
            print!("{USAGE}");
        }
        Ok(Parsed::Run(cli)) => {
            if let Err(error) = run(cli) {
                eprintln!("error: {error}");
                std::process::exit(error.exit_code());
            }
        }
        Err(message) => {
            eprintln!("error: {message}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

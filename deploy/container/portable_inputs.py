#!/usr/bin/env python3
"""Manage the pinned, project-local materials for the portable release build.

The repository only tracks this script and ``versions.lock.json``.  Large input
archives (SQLite, libbpf) and builder images live in ``build/portable-cache`` (Git
ignored).  Three workflows are supported:

* ``prepare`` — explicitly online: download missing pinned archives into the
  project cache, verify their SHA256, and optionally pull the pinned base image.
* ``verify``  — offline: check that every material the build needs is present
  and hash-correct.  It never downloads anything, so a missing material fails
  the build instead of silently fetching a different version.
* ``export`` / ``import`` — move the materials (including a saved builder image)
  to/from another machine as one offline bundle.

The container entry script reads the cache through a ``links-<arch>`` directory
with relative symlinks, so the same paths work inside the mounted container.
SQLite is a pinned source archive like libbpf: the entry builds it with its
unmodified upstream configure/make/install flow, and the archive is part of the
offline bundle.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_LOCK = Path(__file__).resolve().parent / "versions.lock.json"
DEFAULT_CACHE = ROOT / "build" / "portable-cache"
ARCHES = ("arm64", "amd64")


class InputError(RuntimeError):
    """A pinned build input is missing or does not match the lock."""


def host_arch(machine: str | None = None) -> str:
    value = (machine or platform.machine()).lower()
    mapping = {
        "aarch64": "arm64",
        "arm64": "arm64",
        "x86_64": "amd64",
        "amd64": "amd64",
    }
    try:
        return mapping[value]
    except KeyError as exc:
        raise InputError(f"unsupported architecture: {value}") from exc


def load_lock(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as exc:
        raise InputError(f"missing input lock: {path}") from exc
    except ValueError as exc:
        raise InputError(f"invalid input lock {path}: {exc}") from exc
    for section, key in (("libbpf", "sha256"),
                         ("sqlite", "sha256"), ("python", "digest")):
        if section not in data or key not in data[section]:
            raise InputError(f"input lock is missing {section}.{key}")
    return data


def lock_digest(path: Path) -> str:
    return sha256_file(path)


def validate_image(image: str, arch: str, lock_path: Path) -> dict:
    """Require the builder image to carry this lock's provenance labels."""
    data = load_lock(lock_path)
    expected_lock = lock_digest(lock_path)
    expected_base = image_ref(data)
    output = _capture(["docker", "image", "inspect", image])
    try:
        images = json.loads(output)
    except ValueError as exc:
        raise InputError(f"docker image inspect returned invalid JSON for {image}") from exc
    if not isinstance(images, list) or not images:
        raise InputError(f"docker image inspect returned no image for {image}")
    image_data = images[0]
    labels = (image_data.get("Config") or {}).get("Labels") or {}
    checks = {
        "architecture": (image_data.get("Architecture"), arch),
        "os": (image_data.get("Os"), "linux"),
        "org.neubox.portable.schema": (labels.get("org.neubox.portable.schema"), "1"),
        "org.neubox.portable.lock-sha256": (
            labels.get("org.neubox.portable.lock-sha256"), expected_lock,
        ),
        "org.neubox.portable.base-image": (
            labels.get("org.neubox.portable.base-image"), expected_base,
        ),
    }
    failures = [
        f"{name}: got {observed!r}, expected {expected!r}"
        for name, (observed, expected) in checks.items()
        if observed != expected
    ]
    if failures:
        raise InputError(
            f"builder image {image!r} does not match the pinned lock:\n  "
            + "\n  ".join(failures)
            + "\nRebuild with --prepare (online) or import the matching "
            "offline bundle; an arbitrary preexisting tag is not trusted."
        )
    return {"image": image, "id": image_data.get("Id"), "labels": labels}


def _libbpf_entry(lock: dict) -> dict:
    return {
        "name": f"libbpf-{lock['libbpf']['version']}.tar.gz",
        "url": lock["libbpf"]["url"],
        "sha256": lock["libbpf"]["sha256"],
        "kind": "libbpf",
        "arch": None,
    }


def _sqlite_entry(lock: dict) -> dict:
    entry = lock["sqlite"]
    name = entry.get("archive") or Path(entry["url"]).name
    if not name or Path(name).name != name:
        raise InputError("SQLite lock must name the exact archive basename")
    return {
        "name": name,
        "url": entry["url"],
        "sha256": entry["sha256"],
        "kind": "sqlite",
        "arch": None,
    }


def required_materials(lock: dict, arch: str) -> list[dict]:
    if arch not in ("arm64", "amd64"):
        raise InputError(f"unsupported architecture: {arch}")
    return [_libbpf_entry(lock), _sqlite_entry(lock)]


def image_ref(lock: dict) -> str:
    return f"{lock['python']['image']}@{lock['python']['digest']}"


def cache_file(cache: Path, material: dict) -> Path:
    return cache / "archives" / material["sha256"] / material["name"]


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def check_material(path: Path, material: dict) -> None:
    if not path.is_file():
        raise InputError(
            f"missing pinned {material['kind']} input {material['name']}: "
            f"{path}"
        )
    observed = sha256_file(path)
    if observed != material["sha256"]:
        raise InputError(
            f"SHA256 mismatch for {material['name']}: expected "
            f"{material['sha256']}, got {observed}"
        )


def link_dir(cache: Path, arch: str) -> Path:
    return cache / f"links-{arch}"


def materialize_links(cache: Path, lock: dict, arch: str) -> Path:
    """Create stable basenames the container entry script can glob."""
    directory = link_dir(cache, arch)
    directory.mkdir(parents=True, exist_ok=True)
    for material in required_materials(lock, arch):
        source = cache_file(cache, material)
        check_material(source, material)
        link = directory / material["name"]
        relative = os.path.relpath(source, directory)
        if link.is_symlink() or link.exists():
            link.unlink()
        link.symlink_to(relative)
    return directory


def _download(url: str, destination: Path) -> None:
    print(f"fetch: {url}", flush=True)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with urllib.request.urlopen(url, timeout=120) as response:  # noqa: S310
        with destination.open("wb") as stream:
            shutil.copyfileobj(response, stream)


def wheel_dir(cache: Path, arch: str) -> Path:
    return cache / "wheels" / arch


def download_wheels(cache: Path, arch: str) -> Path:
    """Download the full frozen Python wheel set (explicit online prepare)."""
    requirements = Path(__file__).resolve().parent / "python-requirements.lock"
    if not requirements.is_file():
        raise InputError(f"missing frozen Python requirements: {requirements}")
    destination = wheel_dir(cache, arch)
    destination.mkdir(parents=True, exist_ok=True)
    _run([
        sys.executable, "-m", "pip", "download",
        "--no-cache-dir", "--only-binary=:all:", "--no-deps",
        "--dest", str(destination), "-r", str(requirements),
    ])
    return destination


def prepare(
    cache: Path,
    lock: Path,
    arch: str,
    *,
    with_image: bool,
    with_wheels: bool = False,
) -> None:
    data = load_lock(lock)
    cache.mkdir(parents=True, exist_ok=True)
    for material in required_materials(data, arch):
        destination = cache_file(cache, material)
        if destination.is_file():
            check_material(destination, material)
            print(f"ok: {destination}", flush=True)
            continue
        temporary = destination.with_suffix(destination.suffix + ".part")
        temporary.unlink(missing_ok=True)
        try:
            _download(material["url"], temporary)
            observed = sha256_file(temporary)
            if observed != material["sha256"]:
                raise InputError(
                    f"downloaded {material['name']} has SHA256 {observed}, "
                    f"expected {material['sha256']}"
                )
            destination.parent.mkdir(parents=True, exist_ok=True)
            temporary.replace(destination)
        finally:
            temporary.unlink(missing_ok=True)
        print(f"ok: {destination}", flush=True)
    materialize_links(cache, data, arch)
    if with_wheels:
        download_wheels(cache, arch)
    if with_image:
        reference = image_ref(data)
        _run(["docker", "pull", reference])
        _run(["docker", "image", "inspect", reference])


def verify(
    cache: Path,
    lock: Path,
    arch: str,
    *,
    require_base_image: bool = False,
) -> list[Path]:
    data = load_lock(lock)
    present: list[Path] = []
    for material in required_materials(data, arch):
        path = cache_file(cache, material)
        check_material(path, material)
        present.append(path)
    materialize_links(cache, data, arch)
    if require_base_image:
        _run_quiet(
            ["docker", "image", "inspect", image_ref(data)],
            "pinned base image is not present locally; run "
            "`portable_inputs.py prepare --with-image` or import an offline "
            "bundle",
        )
    return present


def _run(command: list[str]) -> None:
    print("+", " ".join(command), flush=True)
    subprocess.run(command, check=True, env=os.environ)


def _run_quiet(command: list[str], message: str) -> None:
    result = subprocess.run(
        command, capture_output=True, text=True, env=os.environ,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise InputError(f"{message}{': ' + detail if detail else ''}")


def _safe_extract(archive: Path, destination: Path) -> None:
    destination.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive, mode="r:*") as tar:
        root = destination.resolve()
        for member in tar.getmembers():
            target = (destination / member.name).resolve()
            try:
                target.relative_to(root)
            except ValueError as exc:
                raise InputError(
                    f"offline bundle contains an unsafe path: {member.name}"
                ) from exc
            if member.issym() or member.islnk():
                raise InputError(
                    f"offline bundle contains a link: {member.name}"
                )
            if member.isdev():
                raise InputError(
                    f"offline bundle contains a device node: {member.name}"
                )
        try:
            tar.extractall(destination, filter="data")  # noqa: S202
        except TypeError:  # Python < 3.11.4 has no extraction filter
            tar.extractall(destination)  # noqa: S202 - paths checked above


def _bundle_member(root: Path, relative: str, description: str) -> Path:
    if not relative or os.path.isabs(relative):
        raise InputError(f"offline bundle {description} path is absolute or empty")
    candidate = (root / relative).resolve()
    try:
        candidate.relative_to(root.resolve())
    except ValueError as exc:
        raise InputError(
            f"offline bundle {description} escapes the bundle: {relative}"
        ) from exc
    if not candidate.is_file():
        raise InputError(
            f"offline bundle is missing {description}: {relative}"
        )
    return candidate


def _registry_inventory(root: Path) -> dict[str, str]:
    """Only transfer public registry metadata and compressed archives.

    Exclude unpacked sources, build artifacts, configuration and credentials.
    Cargo verifies crate payloads against the repository lock on offline use.
    """
    files = {}
    for pattern in ("index/index.crates.io-*/config.json",
                    "index/index.crates.io-*/.cache/**/*",
                    "cache/index.crates.io-*/*.crate"):
        for item in root.glob(pattern):
            if item.is_file():
                if item.is_symlink() or root.resolve() not in item.resolve().parents:
                    raise InputError("unexpected link in the public Cargo cache")
                files[item.relative_to(root).as_posix()] = sha256_file(item)
    return files


def _copy_registry(source: Path, target: Path, files: dict[str, str]) -> None:
    for relative in files:
        destination = target / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        if destination.is_symlink() or target.resolve() not in destination.resolve().parents:
            raise InputError("invalid Cargo registry destination")
        shutil.copyfile(source / relative, destination)


def export_bundle(
    cache: Path,
    lock: Path,
    arch: str,
    output: Path,
    *,
    builder_image: str | None,
) -> Path:
    data = load_lock(lock)
    verify(cache, lock, arch)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="neubox-offline-") as raw:
        staging = Path(raw) / "portable-materials"
        (staging / "archives").mkdir(parents=True)
        shutil.copy2(lock, staging / "versions.lock.json")
        for material in required_materials(data, arch):
            source = cache_file(cache, material)
            destination = staging / "archives" / material["sha256"] / material["name"]
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, destination)
        manifest = {
            "schema": 1,
            "architecture": arch,
            "glibc": data["baseline"]["glibc"],
            "lock_sha256": lock_digest(lock),
            "archives": [
                {"name": material["name"], "sha256": material["sha256"]}
                for material in required_materials(data, arch)
            ],
        }
        registry = cache / f"cargo-{arch}" / "registry"
        if files := _registry_inventory(registry):
            manifest["cargo"] = {"lock_sha256": lock_digest(ROOT / "Cargo.lock"), "files": files}
            _copy_registry(registry, staging / "registry", files)
        if builder_image:
            provenance = validate_image(builder_image, arch, lock)
            image_archive = staging / "builder-image.tar"
            _run(["docker", "save", "-o", str(image_archive), builder_image])
            manifest["builder_image"] = {
                "tag": builder_image,
                "id": provenance["id"],
                "archive": "builder-image.tar",
                "sha256": sha256_file(image_archive),
                "architecture": arch,
                "lock_sha256": manifest["lock_sha256"],
                "base_image": image_ref(data),
            }
        (staging / "manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        with tarfile.open(output, "w") as tar:
            tar.add(staging, arcname="portable-materials")
    print(output)
    return output


def import_bundle(cache: Path, bundle: Path, *, load_image: bool = True) -> None:
    if not bundle.is_file():
        raise InputError(f"offline bundle does not exist: {bundle}")
    with tempfile.TemporaryDirectory(prefix="neubox-import-") as raw:
        staging = Path(raw)
        _safe_extract(bundle, staging)
        root = staging / "portable-materials"
        manifest_path = root / "manifest.json"
        if not manifest_path.is_file():
            raise InputError("offline bundle is missing portable-materials/manifest.json")
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        bundled_lock = root / "versions.lock.json"
        if bundled_lock.is_file() and manifest.get("lock_sha256"):
            observed_lock = sha256_file(bundled_lock)
            if observed_lock != manifest["lock_sha256"]:
                raise InputError(
                    "offline bundle lock file does not match its manifest: "
                    f"{observed_lock} != {manifest['lock_sha256']}"
                )
        expected = {entry["sha256"] for entry in manifest.get("archives", [])}
        for path in (root / "archives").rglob("*"):
            if not path.is_file():
                continue
            digest = path.parent.name
            if digest not in expected:
                raise InputError(
                    f"offline bundle contains an unexpected archive: {path.name}"
                )
            observed = sha256_file(path)
            if observed != digest:
                raise InputError(
                    f"offline bundle archive {path.name} has SHA256 {observed}, "
                    f"expected {digest}"
                )
            destination = cache / "archives" / digest / path.name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, destination)
            print(f"imported: {destination}", flush=True)
        arch = manifest.get("architecture")
        if arch not in ("arm64", "amd64"):
            raise InputError("invalid offline bundle architecture")
        if cargo := manifest.get("cargo"):
            if cargo["lock_sha256"] != lock_digest(ROOT / "Cargo.lock"):
                raise InputError("offline bundle Cargo.lock does not match this checkout")
            files = _registry_inventory(root / "registry")
            if files != cargo["files"]:
                raise InputError("offline Cargo registry SHA256 mismatch")
            _copy_registry(root / "registry", cache / f"cargo-{arch}" / "registry", files)
        bundled_lock = root / "versions.lock.json"
        image = manifest.get("builder_image")
        if image and load_image:
            archive_relative = image.get("archive") or ""
            archive = _bundle_member(root, archive_relative, "builder image archive")
            expected_sha = image.get("sha256")
            if not expected_sha:
                raise InputError(
                    "offline bundle builder image has no SHA256 in the manifest"
                )
            observed = sha256_file(archive)
            if observed != expected_sha:
                raise InputError(
                    "offline bundle builder image archive has SHA256 "
                    f"{observed}, expected {expected_sha}"
                )
            if image.get("architecture") not in {None, arch}:
                raise InputError(
                    "offline bundle builder image architecture does not match "
                    f"the bundle: {image.get('architecture')!r} != {arch!r}"
                )
            _run(["docker", "load", "-i", str(archive)])
            tag = image.get("tag")
            if not tag:
                raise InputError("offline bundle builder image has no tag")
            expected_id = image.get("id")
            if expected_id:
                observed_id = _capture([
                    "docker", "image", "inspect", "--format", "{{.Id}}", tag,
                ]).strip()
                if observed_id != expected_id:
                    raise InputError(
                        "offline bundle builder image ID does not match the "
                        f"manifest: {observed_id} != {expected_id}"
                    )
            if not bundled_lock.is_file():
                raise InputError(
                    "offline bundle builder image has no versions.lock.json; "
                    "cannot verify its provenance"
                )
            validate_image(tag, arch, bundled_lock)
        if arch:
            if bundled_lock.is_file():
                materialize_links(cache, load_lock(bundled_lock), arch)


CONTEXT_FILES = (
    "Dockerfile.bullseye",
    "versions.lock.json",
    "install_python.py",
)


def create_docker_context(destination: Path) -> Path:
    """Build a minimal Docker context with no repository/private content.

    Sending the whole checkout as build context would serialize third-party
    checkouts, local deploy evidence and build artifacts to the Docker daemon.
    The builder image needs only the recipe, the pinned lock and the small
    metadata verifier, so the context is exactly those files.
    """
    destination = destination.expanduser().resolve()
    if destination.exists():
        shutil.rmtree(destination)
    destination.mkdir(parents=True)
    source_dir = Path(__file__).resolve().parent
    for name in CONTEXT_FILES:
        source = source_dir / name
        if not source.is_file():
            raise InputError(f"missing container recipe file: {source}")
        target = destination / (
            "Dockerfile" if name == "Dockerfile.bullseye" else name
        )
        shutil.copy2(source, target)
        target.chmod(0o644)
    return destination


def _capture(command: list[str]) -> str:
    result = subprocess.run(
        command, check=True, capture_output=True, text=True, env=os.environ,
    )
    return result.stdout


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lock", type=Path, default=DEFAULT_LOCK)
    parser.add_argument("--cache", type=Path, default=DEFAULT_CACHE)
    parser.add_argument("--arch", choices=ARCHES, default=None)
    subparsers = parser.add_subparsers(dest="command", required=True)

    prepare_parser = subparsers.add_parser(
        "prepare", help="online: fetch missing pinned archives/base image",
    )
    prepare_parser.add_argument("--with-image", action="store_true")
    prepare_parser.add_argument(
        "--with-wheels", action="store_true",
        help="download the full frozen Python wheel set for offline reuse",
    )

    verify_parser = subparsers.add_parser(
        "verify", help="offline: fail if a pinned material is missing",
    )
    verify_parser.add_argument("--require-base-image", action="store_true")

    export_parser = subparsers.add_parser(
        "export", help="write one offline bundle with archives/builder image",
    )
    export_parser.add_argument("--output", type=Path, default=None)
    export_parser.add_argument("--builder-image", default=None)

    import_parser = subparsers.add_parser(
        "import", help="restore an offline bundle into the project cache",
    )
    import_parser.add_argument("--bundle", type=Path, required=True)
    import_parser.add_argument("--no-image", action="store_true")

    context_parser = subparsers.add_parser(
        "context", help="write the minimal Docker build context",
    )
    context_parser.add_argument("--output", type=Path, required=True)

    image_parser = subparsers.add_parser(
        "validate-image",
        help="require lock/provenance labels on the builder image",
    )
    image_parser.add_argument("--image", required=True)

    subparsers.add_parser("show", help="print resolved paths")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _parser()
    args = parser.parse_args(argv)
    arch = args.arch or host_arch()
    cache = args.cache.expanduser().resolve()
    lock = args.lock.expanduser().resolve()
    try:
        if args.command == "prepare":
            prepare(
                cache, lock, arch, with_image=args.with_image,
                with_wheels=args.with_wheels,
            )
        elif args.command == "verify":
            verify(
                cache, lock, arch,
                require_base_image=args.require_base_image,
            )
            print(f"ok: all pinned inputs present for {arch}")
        elif args.command == "export":
            output = args.output or (
                ROOT / "build" / "offline" / f"neubox-portable-{arch}.tar"
            )
            export_bundle(
                cache, lock, arch, output.expanduser().resolve(),
                builder_image=args.builder_image,
            )
        elif args.command == "import":
            import_bundle(
                cache, args.bundle.expanduser().resolve(),
                load_image=not args.no_image,
            )
        elif args.command == "context":
            print(create_docker_context(args.output))
        elif args.command == "validate-image":
            validate_image(args.image, arch, lock)
            print(f"ok: builder image {args.image} matches the pinned lock")
        elif args.command == "show":
            data = load_lock(lock)
            print(f"cache={cache}")
            print(f"image={image_ref(data)}")
            print(f"lock_sha256={lock_digest(lock)}")
            print(f"links={link_dir(cache, arch)}")
            for material in required_materials(data, arch):
                print(f"{material['kind']}={cache_file(cache, material)}")
    except InputError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    except subprocess.CalledProcessError as exc:
        print(f"error: command failed: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
"""Compose one Neu Box Debian package from the same prebuilt payload as the RPM.

The installed file layout, default configuration profiles and payload checks are
shared with ``deploy/rpm/build_rpm.py``.  This module only adds the Debian
control archive, conffile metadata and maintainer scripts, then invokes
``dpkg-deb``.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = Path(__file__).resolve().parents[1]
DEB_DIR = Path(__file__).resolve().parent
DEFAULT_BUILD = ROOT / "build" / "release"

sys.path.insert(0, str(DEPLOY / "rpm"))
import build_rpm  # noqa: E402  (shared payload/validation implementation)


PACKAGE_NAME = build_rpm.PACKAGE_NAME
PROFILES = build_rpm.PROFILES
DEFAULT_PROFILE = build_rpm.DEFAULT_PROFILE
CONFIG_DIR = build_rpm.CONFIG_DIR
RUNTIME_BINARIES = build_rpm.RUNTIME_BINARIES
DRIVER_HANDLERS = build_rpm.DRIVER_HANDLERS

DEB_ARCHITECTURES = {"x86_64": "amd64", "aarch64": "arm64"}
# Debian upstream versions may not contain "_"; build_rpm's RPM-safe pattern is
# a superset.  Reject anything the Debian version grammar cannot express.
_DEB_VERSION = re.compile(r"[0-9][A-Za-z0-9.+~]*")
_DEB_RELEASE = re.compile(r"[A-Za-z0-9.+~]+")
_EPOCH_FROM_RELEASE = re.compile(r"^(\d{8}T\d{6})Z\.")

# The package-private /usr/libexec/neu-box/lib closes the non-glibc closure
# (libelf, libzstd, zlib, libstdc++, libgcc_s, ...).  The only system baseline
# the package still needs is glibc plus systemd; a dynamic libbpf build adds
# the distribution libbpf1 explicitly.
STATIC_DEPENDS = (
    "libc6 (>= {glibc})",
    "systemd",
)
DYNAMIC_EXTRA_DEPENDS = (
    "libbpf1 (>= 1:1.0.0)",
)


def _deb_architecture() -> str:
    try:
        return DEB_ARCHITECTURES[platform.machine()]
    except KeyError as exc:
        raise SystemExit(
            f"unsupported Debian architecture: {platform.machine()}"
        ) from exc


def _source_date_epoch(release: str, explicit: int | None) -> int:
    if explicit is not None:
        return explicit
    environment = os.environ.get("SOURCE_DATE_EPOCH")
    if environment is not None:
        try:
            return int(environment)
        except ValueError as exc:
            raise SystemExit(
                f"SOURCE_DATE_EPOCH is not an integer: {environment!r}"
            ) from exc
    match = _EPOCH_FROM_RELEASE.match(release)
    if match:
        moment = datetime.strptime(match.group(1), "%Y%m%dT%H%M%S").replace(
            tzinfo=timezone.utc,
        )
        return int(moment.timestamp())
    return 0


def _shared_libraries(path: Path) -> list[str]:
    output = build_rpm._capture(
        ["readelf", "-d", str(path)],
        f"reading dynamic dependencies: {path}",
    )
    return re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", output)


def _validate_libbpf_link(args: argparse.Namespace) -> None:
    needed = _shared_libraries(args.sandbox_executable)
    uses_system_libbpf = any(name.startswith("libbpf.so") for name in needed)
    if args.libbpf_link == "static" and uses_system_libbpf:
        raise SystemExit(
            "native sandbox still links the system libbpf shared library; "
            "build it with --static-libbpf (or pass a sandbox linked against "
            "libbpf.a)"
        )
    if args.libbpf_link == "dynamic" and not uses_system_libbpf:
        raise SystemExit(
            "native sandbox is statically linked against libbpf, but "
            "--libbpf-link dynamic was requested"
        )


def _validate_debian_version(args: argparse.Namespace) -> None:
    if not _DEB_VERSION.fullmatch(args.version):
        raise SystemExit(
            f"Debian upstream version is not expressible: {args.version!r} "
            "(must start with a digit; allowed characters: A-Z a-z 0-9 . + ~)"
        )
    if not _DEB_RELEASE.fullmatch(args.release):
        raise SystemExit(
            f"Debian revision is not expressible: {args.release!r} "
            "(allowed characters: A-Z a-z 0-9 . + ~)"
        )


def _installed_size(rootfs: Path) -> int:
    total = 0
    for current, _directories, files in os.walk(rootfs):
        for name in files:
            path = Path(current) / name
            if path.is_symlink():
                total += len(os.readlink(path))
            else:
                total += path.stat().st_size
    return (total + 1023) // 1024


def _copy_file(source: Path, destination: Path, mode: int) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)
    destination.chmod(mode)


def _copy_tree(source: Path, destination: Path) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(source, destination, symlinks=True)


def _depends(args: argparse.Namespace) -> tuple[str, ...]:
    baseline = getattr(args, "target_glibc", "2.31")
    depends = [entry.format(glibc=baseline) for entry in STATIC_DEPENDS]
    if getattr(args, "libbpf_link", "static") == "dynamic":
        depends = list(DYNAMIC_EXTRA_DEPENDS) + depends
    return tuple(depends)


def _write_control(
    args: argparse.Namespace, stage: Path, *, architecture: str,
) -> None:
    depends = _depends(args)
    portable = "yes" if getattr(args, "portable", True) else "no"
    control = (
        f"Package: {PACKAGE_NAME}\n"
        f"Version: {args.version}-{args.release}\n"
        "Section: utils\n"
        "Priority: optional\n"
        f"Architecture: {architecture}\n"
        "Maintainer: Neu Box contributors <noreply@neu-box.local>\n"
        f"Installed-Size: {_installed_size(stage)}\n"
        f"Depends: {', '.join(depends)}\n"
        f"X-Neu-Box-Glibc-Baseline: {getattr(args, 'target_glibc', '2.31')}\n"
        f"X-Neu-Box-Portable: {portable}\n"
        "X-Neu-Box-Private-Libraries: /usr/libexec/neu-box/lib\n"
        "Homepage: https://github.com/neu-box/NeuBox\n"
        "Description: Neu Box Worker, client, and OCI runtime\n"
        " Neu Box runs accelerator jobs and enforces their device isolation on\n"
        " a single Linux node. This package ships the Worker daemon (neuboxd),\n"
        " the neubox client, the OCI runtime wrapper and hook, both vendor\n"
        " driver handlers, the direct NVML/DCMI telemetry collector, the\n"
        " native sandbox, the BPF object, deployment tests, and the\n"
        " systemd unit.\n"
        " .\n"
        " The package ships the same programs for both profiles; only the\n"
        " default /etc/neu-box/worker.env and runtime.env.example differ.\n"
        " .\n"
        " Non-glibc shared libraries (libelf, libzstd, zlib, libstdc++,\n"
        " libgcc_s, ...) are shipped in /usr/libexec/neu-box/lib and resolved\n"
        " with \\$ORIGIN RUNPATHs; glibc and the dynamic loader stay system\n"
        " dependencies.\n"
    )
    control_path = stage / "DEBIAN" / "control"
    control_path.parent.mkdir(parents=True, exist_ok=True)
    control_path.write_text(control, encoding="utf-8")
    control_path.chmod(0o644)


def _write_md5sums(stage: Path) -> None:
    entries: list[str] = []
    for current, directories, files in os.walk(stage):
        directories.sort()
        if Path(current) == stage / "DEBIAN":
            directories[:] = []
            continue
        for name in sorted(files):
            path = Path(current) / name
            if path.is_symlink() or not path.is_file():
                continue
            digest = hashlib.md5(path.read_bytes()).hexdigest()
            relative = path.relative_to(stage).as_posix()
            entries.append(f"{digest}  {relative}\n")
    target = stage / "DEBIAN" / "md5sums"
    target.write_text("".join(entries), encoding="utf-8")
    target.chmod(0o644)


def _write_docs(args: argparse.Namespace, stage: Path, epoch: int) -> None:
    docs = stage / "usr" / "share" / "doc" / PACKAGE_NAME
    docs.mkdir(parents=True, exist_ok=True)
    _copy_file(ROOT / "LICENSE", docs / "copyright", 0o644)
    _copy_file(ROOT / "docs" / "deployment.md", docs / "DEPLOYMENT.md", 0o644)
    changelog = (
        f"{PACKAGE_NAME} ({args.version}-{args.release}) unstable; urgency=medium\n"
        "\n"
        "  * Build from the current Neu Box source tree.\n"
        "\n"
        f" -- Neu Box contributors <noreply@neu-box.local>  "
        f"{datetime.fromtimestamp(epoch, timezone.utc):%a, %d %b %Y %H:%M:%S +0000}\n"
    )
    with (docs / "changelog.Debian.gz").open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=epoch) as stream:
            stream.write(changelog.encode("utf-8"))
    (docs / "changelog.Debian.gz").chmod(0o644)


def _write_maintainer_scripts(stage: Path) -> None:
    for name in ("preinst", "postinst", "prerm", "postrm"):
        source = DEB_DIR / "maintainer" / name
        if not source.is_file():
            raise SystemExit(f"missing Debian maintainer script: {source}")
        _copy_file(source, stage / "DEBIAN" / name, 0o755)
    (stage / "DEBIAN" / "conffiles").write_text(
        "/etc/neu-box/worker.env\n", encoding="utf-8",
    )
    (stage / "DEBIAN" / "conffiles").chmod(0o644)


def _normalize_tree(root: Path, epoch: int) -> None:
    """Make the payload deterministic and give the daemon-private dirs 0750."""
    for current, directories, files in os.walk(root):
        directories.sort()
        path = Path(current)
        if path != root and not path.is_symlink():
            path.chmod(0o755)
        for name in sorted(files):
            file_path = path / name
            os.utime(file_path, (epoch, epoch), follow_symlinks=False)
        for name in directories:
            directory = path / name
            os.utime(directory, (epoch, epoch), follow_symlinks=False)
    os.utime(root, (epoch, epoch), follow_symlinks=False)
    for relative, mode in (
        ("etc/neu-box", 0o750),
        ("var/lib/neu-box", 0o750),
        ("var/lib/neu-box/worker", 0o750),
        ("usr/libexec/neu-box", 0o755),
    ):
        directory = root / relative
        if directory.is_dir():
            directory.chmod(mode)


def _compose_stage(args: argparse.Namespace, stage: Path, epoch: int) -> None:
    stage.mkdir(parents=True, exist_ok=True)
    build_rpm._compose_rootfs(args, stage)
    _write_docs(args, stage, epoch)
    (stage / "DEBIAN").mkdir(parents=True, exist_ok=True)
    _write_maintainer_scripts(stage)
    _write_control(args, stage, architecture=_deb_architecture())
    _write_md5sums(stage)
    _normalize_tree(stage, epoch)


def _build(stage: Path, output: Path, epoch: int) -> None:
    if not shutil.which("dpkg-deb"):
        raise SystemExit(
            "missing dpkg-deb; install dpkg or run the isolated Ubuntu 20.04 "
            "build script (deploy/deb/build_on_ubuntu2004.sh)"
        )
    environment = os.environ.copy()
    environment["SOURCE_DATE_EPOCH"] = str(epoch)
    command = [
        "dpkg-deb", "--build", "--root-owner-group", "-Zxz", "-z9",
        str(stage), str(output),
    ]
    print("+", " ".join(command), flush=True)
    subprocess.run(command, check=True, env=environment)


def _package_names(args: argparse.Namespace, architecture: str) -> tuple[str, str]:
    versioned = (
        f"{PACKAGE_NAME}-{args.profile}_{args.version}-{args.release}_"
        f"{architecture}.deb"
    )
    latest = f"{PACKAGE_NAME}-{args.profile}-latest_{architecture}.deb"
    return versioned, latest


def _publish(source: Path, destination: Path) -> None:
    build_rpm._publish_file(source, destination)


def _deb_control_field(
    package: Path, field: str, *, required: bool = True,
) -> str:
    """Read one control field, tolerating both bare and ``Field:`` output.

    ``dpkg-deb -f`` has varied between releases/output modes: a single field may
    be printed bare, while a multi-field query prefixes the field name.  Query
    one field at a time (no reliance on line ordering) and accept both shapes.
    """
    try:
        raw = build_rpm._capture(
            ["dpkg-deb", "-f", str(package), field],
            f"querying DEB control field {field}: {package}",
        ).strip()
    except SystemExit:
        if required:
            raise
        return ""
    prefix = field.lower() + ":"
    values: list[str] = []
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped.lower().startswith(prefix):
            values.append(stripped[len(field) + 1:].strip())
        elif line[:1].isspace():
            # RFC822 continuation line (e.g. a wrapped Depends list).
            values.append(stripped)
        elif not values:
            # Bare values may contain Debian version epochs (e.g. 1:1.0.0).
            values.append(stripped)
    return " ".join(part for part in values if part).strip()


def _verify_deb_metadata(package: Path, args: argparse.Namespace) -> None:
    """Reject a DEB whose Depends do not describe the real system baseline."""
    if not shutil.which("dpkg-deb"):
        raise SystemExit("dpkg-deb is required to verify the built package")
    depends_line = _deb_control_field(package, "Depends")
    declared = {
        entry.strip()
        for entry in depends_line.split(",")
        if entry.strip()
    }
    expected = set(_depends(args))
    if declared != expected:
        raise SystemExit(
            "DEB Depends do not describe the portable runtime baseline: "
            f"got {sorted(declared)}, expected {sorted(expected)}"
        )
    portable_value = _deb_control_field(
        package, "X-Neu-Box-Portable", required=False,
    )
    expected_portable = "yes" if getattr(args, "portable", True) else "no"
    if portable_value != expected_portable:
        raise SystemExit(
            f"DEB portability marker is missing or wrong: {portable_value!r}"
        )
    listing = build_rpm._capture(
        ["dpkg-deb", "-c", str(package)], f"listing built DEB files: {package}",
    ).splitlines()
    private = [line for line in listing if "/usr/libexec/neu-box/lib/" in line]
    if not private:
        raise SystemExit(
            "DEB does not contain the private runtime library directory"
        )
    if not any("portable-runtime.json" in line for line in listing):
        raise SystemExit("DEB does not contain portable-runtime.json")
    for line in listing:
        if re.search(r"/usr/lib(?:64)?/[^\s]*\.so", line):
            raise SystemExit(
                "DEB installs a shared library outside the private directory: "
                f"{line.strip()}"
            )


def _parser() -> argparse.ArgumentParser:
    parser = build_rpm._parser(
        description=__doc__,
        default_output_dir=ROOT / "dist" / "deb",
        include_source_only=False,
    )
    # The DEB release default is static libbpf, like the RPM.  ``auto`` (the
    # shared parser default) is resolved to static in build_rpm._validate_args.
    parser.set_defaults(libbpf_link="static")
    parser.add_argument(
        "--stage-dir",
        type=build_rpm._path,
        default=None,
        help="keep the composed package tree at this path (debugging/tests)",
    )
    parser.add_argument(
        "--stage-only",
        action="store_true",
        help="compose the tree but do not run dpkg-deb",
    )
    parser.add_argument(
        "--source-date-epoch",
        type=int,
        default=None,
        help=(
            "deterministic timestamp for payload and package metadata "
            "(default: SOURCE_DATE_EPOCH, the release timestamp, or 0)"
        ),
    )
    return parser


def main() -> int:
    parser = _parser()
    args = parser.parse_args()
    if args.stage_only and args.stage_dir is None:
        parser.error("--stage-only requires --stage-dir")
    if not args.release:
        sys.path.insert(0, str(DEPLOY))
        from buildinfo import generate_build_id

        args.release = generate_build_id()

    # build_rpm's validation is the shared payload contract: worker probe,
    # architecture, migrations, handlers, profiles, external input gate, ...
    build_rpm._validate_args(args)
    _validate_debian_version(args)
    _validate_libbpf_link(args)

    architecture = _deb_architecture()
    epoch = _source_date_epoch(args.release, args.source_date_epoch)
    output_dir = args.output_dir
    output_dir.mkdir(parents=True, exist_ok=True)

    temporary_root: Path | None = None
    if args.stage_dir is not None:
        stage = args.stage_dir
        if stage.exists():
            shutil.rmtree(stage)
        stage.mkdir(parents=True)
    else:
        temporary_root = Path(
            tempfile.mkdtemp(prefix="neu-box-deb-", dir=str(output_dir))
        )
        stage = temporary_root / "stage"
        stage.mkdir()
    try:
        # _compose_stage performs the shared portable-runtime gating and may
        # append the .unportable marker to args.release, so artifact names must
        # be computed afterwards.
        _compose_stage(args, stage, epoch)
        versioned_name, latest_name = _package_names(args, architecture)
        if args.stage_only:
            print(stage)
            return 0
        package = (
            (temporary_root or stage.parent) / versioned_name
        )
        _build(stage, package, epoch)
        _verify_deb_metadata(package, args)
        destination = output_dir / versioned_name
        _publish(package, destination)
        if args.latest_alias and getattr(args, "portable", True):
            _publish(destination, output_dir / latest_name)
    finally:
        if temporary_root is not None:
            shutil.rmtree(temporary_root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

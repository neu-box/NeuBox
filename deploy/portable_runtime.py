#!/usr/bin/env python3
"""Portable-runtime closure and ELF baseline checks shared by RPM and DEB.

The release packages must run on a declared glibc <= 2.31 baseline (Debian 11 /
Ubuntu 20.04) on both supported architectures.  Three things are checked here and
nowhere else, so the two package formats cannot drift:

* every packaged ELF targets the right architecture and does not require a
  GLIBC/GLIBC_ABI symbol version newer than the declared baseline;
* every non-glibc ``DT_NEEDED`` is reachable through a ``$ORIGIN``-relative
  RUNPATH, and the required libraries are either already inside a private
  directory (PyInstaller ``_internal``) or copied into the package-private
  ``/usr/libexec/neu-box/lib`` directory;
* glibc, the dynamic loader and ``libnss_*`` are never copied into the package.
  They stay the system's responsibility, and the package metadata only declares
  the real system baseline.

The library closure is collected from the build environment, offline: this
module never downloads anything.  It reads ELF/package metadata and license
notices only; it does not need third-party source code.

Callers pass a composed rootfs (already containing the payload) and get back the
metadata dictionary that is written to
``/usr/share/neu-box/portable-runtime.json`` and referenced from the package
manifest.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path


DEFAULT_GLIBC_BASELINE = "2.31"
# GLIBCXX baseline used only for ELFs that are *not* shipped with a private
# libstdc++.  Release payloads link the C++ runtime privately, so this is a
# fallback guard for explicit development builds.
DEFAULT_GLIBCXX_BASELINE = "3.4.28"
PRIVATE_LIBRARY_DIR = "usr/libexec/neu-box/lib"
LICENSE_DIR = "usr/share/neu-box/licenses"
METADATA_PATH = "usr/share/neu-box/portable-runtime.json"

# glibc and the loader are provided by the host.  They must never be copied into
# the package, and they are the only NEEDED entries that need no private copy.
_GLIBC_SONAMES = frozenset({
    "libanl.so.1",
    "libBrokenLocale.so.1",
    "libc.so.6",
    "libdl.so.2",
    "libm.so.6",
    "libmemusage.so",
    "libmvec.so.1",
    "libnsl.so.1",
    "libpcprofile.so",
    "libpthread.so.0",
    "libresolv.so.2",
    "librt.so.1",
    "libthread_db.so.1",
    "libutil.so.1",
    "linux-vdso.so.1",
})
_GLIBC_PREFIXES = ("ld-linux", "ld64.so", "libnss_")
_GLIBC_ABI_PREFIX = "GLIBC_ABI_"

# Package managers we never invoke to "install" anything; they are only queried
# for ownership and license notices of already-installed build inputs.
_LICENSE_NAMES = re.compile(
    r"^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|README|licenses?)([._-].*)?$",
    re.IGNORECASE,
)


class PortabilityError(RuntimeError):
    """A payload cannot be made portable by this build."""


def parse_version(value: str | tuple[int, int] | None) -> tuple[int, int] | None:
    """Parse ``"2.31"`` / ``(2, 31)`` into a comparable tuple."""
    if value is None:
        return None
    if isinstance(value, tuple):
        return value
    match = re.fullmatch(r"\s*(\d+)\.(\d+)\s*", str(value))
    if not match:
        raise PortabilityError(f"not a major.minor version: {value!r}")
    return (int(match.group(1)), int(match.group(2)))


def parse_glibcxx_version(value: str | tuple[int, ...] | None) -> tuple[int, ...] | None:
    """Parse a GLIBCXX/CXXABI baseline such as ``3.4.28`` (2-4 components)."""
    if value is None:
        return None
    if isinstance(value, tuple):
        return value
    match = re.fullmatch(r"\s*(\d+)\.(\d+)(?:\.(\d+))?(?:\.(\d+))?\s*", str(value))
    if not match:
        raise PortabilityError(
            f"not a GLIBCXX major.minor[.patch] version: {value!r}"
        )
    return tuple(int(part) for part in match.groups() if part is not None)


def parse_symbol_version(value: str) -> tuple[int, ...]:
    """Parse a symbol version name such as ``GLIBC_2.2.5`` or ``GLIBCXX_3.4.30``."""
    suffix = value.split("_", 1)[1] if "_" in value else value
    parts: list[int] = []
    for part in suffix.split("."):
        if not part.isdigit():
            break
        parts.append(int(part))
    return tuple(parts) or (0,)


def glibc_family(soname: str) -> bool:
    """True for glibc/loader sonames that must never be bundled."""
    if soname in _GLIBC_SONAMES:
        return True
    return any(soname.startswith(prefix) for prefix in _GLIBC_PREFIXES)


def _capture(command: list[str], description: str, *, timeout: int = 90) -> str:
    try:
        result = subprocess.run(
            command,
            check=True,
            text=True,
            capture_output=True,
            env={**os.environ, "LC_ALL": "C"},
            timeout=timeout,
        )
    except FileNotFoundError as exc:
        raise PortabilityError(
            f"missing build command: {command[0]} (needed to {description})"
        ) from exc
    except subprocess.TimeoutExpired as exc:
        raise PortabilityError(f"timed out while {description}") from exc
    except subprocess.CalledProcessError as exc:
        detail = (exc.stderr or exc.stdout or "").strip()
        suffix = f": {detail}" if detail else ""
        raise PortabilityError(f"failed while {description}{suffix}") from exc
    return result.stdout


@dataclass(frozen=True)
class ElfInfo:
    """The subset of ELF metadata the packaging contract depends on."""

    path: Path
    elf_class: str
    data: str
    machine: str
    elf_type: str
    soname: str | None
    needed: tuple[str, ...]
    runpath: tuple[str, ...]
    rpath: tuple[str, ...]
    glibc_versions: frozenset[str] = frozenset()
    glibcxx_versions: frozenset[str] = frozenset()
    cxxabi_versions: frozenset[str] = frozenset()
    relr: bool = False

    @property
    def needs_dynamic_loader(self) -> bool:
        return bool(self.needed)

    def max_glibc(self) -> tuple[int, ...] | None:
        return _max_version(self.glibc_versions)

    def max_glibcxx(self) -> tuple[int, ...] | None:
        versions = set(self.glibcxx_versions) | set(self.cxxabi_versions)
        return _max_version(versions)


def _max_version(versions) -> tuple[int, ...] | None:
    parsed = [parse_symbol_version(value) for value in versions]
    return max(parsed) if parsed else None


def format_version(version: tuple[int, ...] | None) -> str | None:
    return ".".join(str(part) for part in version) if version else None


def is_elf(path: Path) -> bool:
    try:
        with path.open("rb") as stream:
            return stream.read(4) == b"\x7fELF"
    except OSError:
        return False


_VERSION_NEEDS = re.compile(r"Name:\s+([A-Za-z0-9_.]+)")


def read_elf(path: Path) -> ElfInfo:
    """Read the ELF header, dynamic section and required symbol versions."""
    output = _capture(
        [
            "readelf", "--wide", "--file-header", "--dynamic",
            "--version-info", str(path),
        ],
        f"reading ELF metadata: {path}",
    )
    headers = dict(
        re.findall(
            r"^\s*(Class|Data|Type|Machine):\s*(.*?)\s*$",
            output,
            flags=re.MULTILINE,
        )
    )
    needed = tuple(re.findall(
        r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", output,
    ))
    soname_match = re.search(r"\(SONAME\)\s+Library soname: \[([^\]]*)\]", output)
    runpath = tuple(
        entry
        for chunk in re.findall(
            r"\(RUNPATH\)\s+Library runpath: \[([^\]]*)\]", output,
        )
        for entry in chunk.split(":")
        if entry
    )
    rpath = tuple(
        entry
        for chunk in re.findall(
            r"\(RPATH\)\s+Library rpath: \[([^\]]*)\]", output,
        )
        for entry in chunk.split(":")
        if entry
    )

    # Only the "Version needs" section is a requirement.  "Version definition"
    # describes the versions a library itself provides (for example the
    # libstdc++ copy), and must not be mistaken for a host requirement.
    needs_text = output
    if "Version needs section" in output:
        needs_text = output.split("Version needs section", 1)[1]
        if "Version definition section" in needs_text:
            needs_text = needs_text.split("Version definition section", 1)[0]
    else:
        needs_text = ""
    glibc: set[str] = set()
    glibcxx: set[str] = set()
    cxxabi: set[str] = set()
    relr = False
    for name in _VERSION_NEEDS.findall(needs_text):
        if name.startswith(_GLIBC_ABI_PREFIX):
            # GLIBC_ABI_DT_RELR means the loader must understand DT_RELR,
            # introduced in glibc 2.36.
            if "DT_RELR" in name:
                relr = True
            continue
        if name.startswith("GLIBCXX_"):
            glibcxx.add(name)
        elif name.startswith("CXXABI_"):
            cxxabi.add(name)
        elif name.startswith("GLIBC_"):
            glibc.add(name)

    return ElfInfo(
        path=path,
        elf_class=headers.get("Class", ""),
        data=headers.get("Data", ""),
        machine=headers.get("Machine", ""),
        elf_type=headers.get("Type", ""),
        soname=soname_match.group(1) if soname_match else None,
        needed=needed,
        runpath=runpath,
        rpath=rpath,
        glibc_versions=frozenset(glibc),
        glibcxx_versions=frozenset(glibcxx),
        cxxabi_versions=frozenset(cxxabi),
        relr=relr,
    )


def walk_elfs(root: Path) -> list[Path]:
    """All regular ELF files below ``root`` in deterministic order."""
    found: list[Path] = []
    for current, directories, files in os.walk(root, followlinks=False):
        directories.sort()
        for name in sorted(files):
            path = Path(current) / name
            if path.is_symlink() or not path.is_file():
                continue
            if is_elf(path):
                found.append(path)
    return found


def expected_machine(machine: str | None = None) -> str:
    name = machine or os.uname().machine
    mapping = {
        "aarch64": "AArch64",
        "x86_64": "Advanced Micro Devices X86-64",
    }
    try:
        return mapping[name]
    except KeyError as exc:
        raise PortabilityError(f"unsupported build architecture: {name}") from exc


# ── build-environment library discovery ────────────────────────────────────


def parse_ldconfig(output: str) -> dict[str, list[Path]]:
    """Parse ``ldconfig -p`` into soname -> candidate paths (cache order)."""
    cache: dict[str, list[Path]] = {}
    for line in output.splitlines():
        match = re.match(r"\s*(\S+)\s+\([^)]*\)\s+=>\s+(\S+)\s*$", line)
        if not match:
            continue
        name, location = match.groups()
        cache.setdefault(name, []).append(Path(location))
    return cache


def system_library_cache() -> dict[str, list[Path]]:
    if not shutil.which("ldconfig"):
        return {}
    return parse_ldconfig(_capture(["ldconfig", "-p"], "reading the loader cache"))


def _library_dirs_from_environment() -> list[Path]:
    raw = os.environ.get("NEU_BOX_PORTABLE_LIBRARY_DIRS", "")
    return [
        Path(entry).expanduser().resolve()
        for entry in raw.split(":")
        if entry.strip()
    ]


def find_library(
    soname: str,
    search_dirs: list[Path],
    cache: dict[str, list[Path]] | None = None,
) -> Path:
    """Find an already-installed library for the given DT_NEEDED name."""
    for directory in search_dirs:
        candidate = directory / soname
        if candidate.is_file():
            return candidate.resolve()
    for candidate in (cache or {}).get(soname, []):
        if candidate.is_file():
            return candidate.resolve()
    raise PortabilityError(
        f"cannot find build-environment library {soname!r}; install its "
        "development/runtime package or pass --library-search-dir. The closure "
        "helper never downloads libraries."
    )


# ── provenance and license notices ────────────────────────────────────────


def _query_dpkg(path: Path) -> dict | None:
    if not shutil.which("dpkg-query") or not shutil.which("dpkg"):
        return None
    try:
        owner = _capture(
            ["dpkg", "-S", str(path)],
            f"querying the Debian package owning {path}",
        ).strip()
    except PortabilityError:
        return None
    # dpkg -S prints "pkg[,pkg2]: /path"; take the first package name.
    package = owner.split(":", 1)[0].split(",", 1)[0].strip()
    if not package:
        return None
    try:
        fields = _capture(
            [
                "dpkg-query", "-W",
                "-f=${Package}|${Version}|${Source}|${Homepage}\\n", package,
            ],
            f"querying Debian package metadata for {package}",
        ).strip()
    except PortabilityError:
        fields = f"{package}|||"
    name, version, source, homepage = (fields.split("|") + ["", "", "", ""])[:4]
    doc = Path("/usr/share/doc") / package
    notices = _notice_files(doc)
    return {
        "manager": "dpkg",
        "package": name or package,
        "version": version or None,
        "source": source or None,
        "homepage": homepage or None,
        "license_expression": None,
        "notice_sources": notices,
    }


def _query_rpm(path: Path) -> dict | None:
    if not shutil.which("rpm"):
        return None
    try:
        output = _capture(
            [
                "rpm", "-qf", "--qf",
                "%{NAME}|%{VERSION}-%{RELEASE}|%{SOURCERPM}|%{LICENSE}|"
                "%{URL}\\n", str(path),
            ],
            f"querying the RPM package owning {path}",
        ).strip()
    except PortabilityError:
        return None
    if not output or "not owned" in output:
        return None
    name, version, source, license_expression, homepage = (
        output.split("|") + ["", "", "", "", ""]
    )[:5]
    notices: list[Path] = []
    for directory in (
        Path("/usr/share/licenses") / name,
        Path("/usr/share/doc") / name,
    ):
        notices.extend(_notice_files(directory))
    return {
        "manager": "rpm",
        "package": name or None,
        "version": version or None,
        "source": source or None,
        "homepage": homepage or None,
        "license_expression": license_expression or None,
        "notice_sources": notices,
    }


def _notice_files(directory: Path) -> list[Path]:
    if not directory.is_dir():
        return []
    found: list[Path] = []
    for current, subdirectories, files in os.walk(directory):
        subdirectories.sort()
        for name in sorted(files):
            if _LICENSE_NAMES.match(name):
                path = Path(current) / name
                if path.is_file() and not path.is_symlink():
                    found.append(path)
        # Only follow one level of per-package license directories.
        if Path(current) != directory and Path(current).parent != directory:
            subdirectories[:] = []
    return found


def query_provenance(path: Path) -> dict:
    """Best-effort package ownership + license notice discovery.

    The helper must not require a particular package manager and must not read
    dependency source.  When nothing is discoverable the library is still
    recorded as ``unowned``; callers can decide whether that is acceptable.
    """
    for query in (_query_dpkg, _query_rpm):
        result = query(path)
        if result:
            return result
    return {
        "manager": None,
        "package": None,
        "version": None,
        "source": None,
        "homepage": None,
        "license_expression": None,
        "notice_sources": [],
    }


def _copy_notices(
    rootfs: Path,
    soname: str,
    notices: list[Path],
) -> list[dict[str, str]]:
    installed: list[dict[str, str]] = []
    if not notices:
        return installed
    base = rootfs / LICENSE_DIR / soname
    for source in notices:
        destination = base / source.name
        counter = 1
        while destination.exists():
            destination = base / f"{source.stem}-{counter}{source.suffix}"
            counter += 1
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        destination.chmod(0o644)
        installed.append({
            "source": str(source),
            "installed": destination.relative_to(rootfs).as_posix(),
        })
    return installed


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


# ── layout: where each ELF resolves its private libraries ──────────────────


@dataclass(frozen=True)
class _Layout:
    private_dir: Path
    runpath: tuple[str, ...]


def _bundle_private_dirs(rootfs: Path) -> list[Path]:
    """PyInstaller onedir private directories (``.../_internal``)."""
    return sorted(
        path for path in rootfs.rglob("_internal")
        if path.is_dir() and not path.is_symlink()
    )


def _layout_for(rootfs: Path, path: Path, native_dir: Path) -> _Layout:
    """Return the private library directory and required ``$ORIGIN`` RUNPATH."""
    relative = path.relative_to(rootfs)
    for internal in _bundle_private_dirs(rootfs):
        internal_relative = internal.relative_to(rootfs)
        if relative == internal_relative or internal_relative in relative.parents:
            # Inside _internal: sibling libraries are at $ORIGIN; subdirectories
            # need to walk back to _internal for libpython and friends.
            if path.parent == internal:
                return _Layout(internal, ("$ORIGIN",))
            back = os.path.relpath(internal, path.parent).replace(os.sep, "/")
            return _Layout(internal, ("$ORIGIN", f"$ORIGIN/{back}"))
        bundle = internal.parent
        if path.parent == bundle:
            # The PyInstaller bootloader sits beside _internal.
            return _Layout(internal, ("$ORIGIN/_internal",))
    if path.parent == native_dir.parent:
        return _Layout(native_dir, ("$ORIGIN/" + native_dir.name,))
    if native_dir in path.parents:
        return _Layout(native_dir, ("$ORIGIN",))
    # Anything else in the package (for example the static Go client) still
    # resolves through the package-private directory if it ever needs one.
    back = os.path.relpath(native_dir, path.parent).replace(os.sep, "/")
    return _Layout(native_dir, ("$ORIGIN",) if back == "." else (f"$ORIGIN/{back}",))


def _patch_runpath(path: Path, info: ElfInfo, entries: tuple[str, ...]) -> None:
    """Set a ``$ORIGIN``-relative RUNPATH with patchelf (idempotent)."""
    if not info.needed:
        # Static Go binaries have no dynamic loader and patchelf rejects them.
        return
    merged: list[str] = []
    for entry in (*entries, *info.runpath):
        if entry and entry not in merged:
            merged.append(entry)
    if tuple(merged) == info.runpath:
        return
    if not shutil.which("patchelf"):
        raise PortabilityError(
            "patchelf is required to make package-private libraries relocatable; "
            "install it in the build environment (the container recipe does)"
        )
    _capture(
        ["patchelf", "--set-rpath", ":".join(merged), str(path)],
        f"setting RUNPATH on {path}",
    )


# ── assembly ───────────────────────────────────────────────────────────────


@dataclass
class BundleReport:
    copied: list[dict] = field(default_factory=list)
    private_dirs: list[Path] = field(default_factory=list)


def assemble_portable_runtime(
    rootfs: Path,
    *,
    machine: str | None = None,
    target_glibc: str | tuple[int, int] = DEFAULT_GLIBC_BASELINE,
    target_glibcxx: str | tuple[int, ...] | None = None,
    libbpf_link: str = "static",
    search_dirs: list[Path] | None = None,
    allow_incompatible_glibc: bool = False,
    allow_system_libraries: tuple[str, ...] = (),
    static_libbpf_license_dir: Path | None = None,
    static_libbpf_version: str | None = None,
    require_static_libbpf_licenses: bool = False,
    metadata_path: str = METADATA_PATH,
) -> dict:
    """Copy the non-glibc closure privately, patch RUNPATHs and validate.

    Raises :class:`PortabilityError` for structural problems and for baseline
    incompatibilities unless ``allow_incompatible_glibc`` is set (development
    override; the caller must then mark the artifact as not portable).
    """
    if libbpf_link not in {"static", "dynamic"}:
        raise PortabilityError(f"unknown libbpf link mode: {libbpf_link}")
    baseline = parse_version(target_glibc)
    glibcxx_baseline = parse_glibcxx_version(target_glibcxx)
    expected = expected_machine(machine)
    native_dir = rootfs / PRIVATE_LIBRARY_DIR
    native_dir.mkdir(parents=True, exist_ok=True)
    native_dir.chmod(0o755)
    (rootfs / LICENSE_DIR).mkdir(parents=True, exist_ok=True)

    directories = list(search_dirs or [])
    directories.extend(_library_dirs_from_environment())
    cache = system_library_cache()
    private_dirs = [native_dir, *_bundle_private_dirs(rootfs)]

    copied: list[dict] = []
    seen_private: set[tuple[Path, str]] = set()
    queue: deque[Path] = deque(walk_elfs(rootfs))
    processed: set[Path] = set()
    while queue:
        path = queue.popleft()
        if path in processed:
            continue
        processed.add(path)
        info = read_elf(path)
        layout = _layout_for(rootfs, path, native_dir)
        for soname in info.needed:
            if glibc_family(soname):
                continue
            if (layout.private_dir / soname).is_file():
                continue
            if soname in allow_system_libraries:
                continue
            if libbpf_link == "dynamic" and soname.startswith("libbpf.so"):
                # Explicit development build: target distribution provides it
                # and the package metadata declares libbpf1.
                continue
            key = (layout.private_dir, soname)
            if key in seen_private:
                continue
            seen_private.add(key)
            source = find_library(soname, directories, cache)
            destination = layout.private_dir / soname
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
            destination.chmod(0o644)
            source_info = read_elf(destination)
            if glibc_family(soname) or glibc_family(
                source_info.soname or "",
            ):
                destination.unlink()
                raise PortabilityError(
                    f"refusing to bundle system glibc/loader library {soname!r} "
                    f"from {source}"
                )
            _patch_runpath(destination, source_info, ("$ORIGIN",))
            provenance = query_provenance(source)
            notices = _copy_notices(
                rootfs, soname, provenance.pop("notice_sources", []),
            )
            copied.append({
                "soname": soname,
                "source": str(source),
                "sha256": sha256(destination),
                "needed_by": [path.relative_to(rootfs).as_posix()],
                "provenance": provenance,
                "notice_files": notices,
                "max_glibc": format_version(source_info.max_glibc()),
                "max_glibcxx": format_version(source_info.max_glibcxx()),
            })
            queue.append(destination)
        _patch_runpath(path, info, layout.runpath)

    # Re-read after patching: the validation below must observe the final files.
    elfs = [read_elf(path) for path in walk_elfs(rootfs)]
    report = _validate(
        rootfs,
        elfs,
        expected_machine=expected,
        baseline=baseline,
        glibcxx_baseline=glibcxx_baseline,
        libbpf_link=libbpf_link,
        allow_system_libraries=allow_system_libraries,
        native_dir=native_dir,
        private_dirs=private_dirs,
    )
    fatal = report["fatal"]
    incompatible = report["incompatible"]
    if fatal:
        raise PortabilityError(
            "package payload is not portable:\n  - " + "\n  - ".join(fatal)
        )
    if incompatible and not allow_incompatible_glibc:
        raise PortabilityError(
            "package payload exceeds the declared glibc "
            f"{format_version(baseline)} baseline:\n  - "
            + "\n  - ".join(incompatible)
            + "\nBuild in the glibc-baseline container, or pass "
            "--allow-incompatible-glibc for a development-only package that "
            "is marked as not portable."
        )

    static_libbpf: dict | None = None
    if libbpf_link == "static":
        static_libbpf = _record_static_libbpf(
            rootfs,
            license_dir=static_libbpf_license_dir,
            version=static_libbpf_version,
            required=require_static_libbpf_licenses,
        )
    private_sonames = _private_sonames(elfs, private_dirs)
    portability = not incompatible
    metadata = {
        "schema": 1,
        "portable": portability,
        "target": {
            "architecture": machine or os.uname().machine,
            "elf_machine": expected,
            "glibc": format_version(baseline),
            "glibcxx": format_version(glibcxx_baseline),
            "libbpf": libbpf_link,
        },
        "private_library_dir": "/" + PRIVATE_LIBRARY_DIR,
        "license_dir": "/" + LICENSE_DIR,
        "private_sonames": private_sonames,
        "libraries": copied,
        "static_linkage": {"libbpf": static_libbpf} if static_libbpf else {},
        "elfs": _elf_summary(rootfs, elfs, native_dir, private_dirs),
        "incompatibilities": incompatible,
        "violations": fatal,
    }
    target = rootfs / metadata_path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        json.dumps(metadata, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    target.chmod(0o644)
    return metadata


def _record_static_libbpf(
    rootfs: Path,
    *,
    license_dir: Path | None,
    version: str | None,
    required: bool,
) -> dict:
    """Copy attribution/notices for the statically linked libbpf archive.

    A static archive contributes no DT_NEEDED entry, so the ordinary closure
    collection cannot see it.  The caller points at the notices shipped with
    the verified libbpf prefix/archive; only license text files are copied (the
    dependency implementation is never read).
    """
    notices: list[dict[str, str]] = []
    if license_dir is not None:
        directory = Path(license_dir)
        if not directory.is_dir():
            raise PortabilityError(
                f"static libbpf license directory does not exist: {directory}"
            )
        for source in sorted(directory.rglob("*")):
            if not source.is_file() or source.is_symlink():
                continue
            if not _LICENSE_NAMES.match(source.name):
                continue
            notices.extend(_copy_notices(rootfs, "libbpf", [source]))
    if required and not notices:
        raise PortabilityError(
            "static libbpf is linked but no license notices were supplied. "
            "Copy LICENSE/COPYING files from the verified libbpf archive or "
            "prefix into <prefix>/licenses and pass --libbpf-license-dir "
            "(the container entry does this automatically)."
        )
    return {
        "name": "libbpf",
        "linkage": "static",
        "version": version,
        "license_files": notices,
        "notices_present": bool(notices),
    }


def _private_sonames(elfs: list[ElfInfo], private_dirs: list[Path]) -> list[str]:
    names: set[str] = set()
    for info in elfs:
        if not any(directory in info.path.parents for directory in private_dirs):
            continue
        if info.soname:
            names.add(info.soname)
        elif re.match(r"^lib[^/]+\.so(\.|$)", info.path.name):
            names.add(info.path.name)
    return sorted(name for name in names if not glibc_family(name))


def _elf_summary(
    rootfs: Path,
    elfs: list[ElfInfo],
    native_dir: Path,
    private_dirs: list[Path],
) -> list[dict]:
    summary = []
    for info in elfs:
        summary.append({
            "path": info.path.relative_to(rootfs).as_posix(),
            "machine": info.machine,
            "type": info.elf_type,
            "private": any(
                directory in info.path.parents for directory in private_dirs
            ),
            "needed": list(info.needed),
            "runpath": list(info.runpath),
            "max_glibc": format_version(info.max_glibc()),
            "max_glibcxx": format_version(info.max_glibcxx()),
            "relr": info.relr,
        })
    return summary


def _validate(
    rootfs: Path,
    elfs: list[ElfInfo],
    *,
    expected_machine: str,
    baseline: tuple[int, int],
    glibcxx_baseline: tuple[int, int] | None,
    libbpf_link: str,
    allow_system_libraries: tuple[str, ...],
    native_dir: Path,
    private_dirs: list[Path],
) -> dict:
    fatal: list[str] = []
    incompatible: list[str] = []
    sandbox = rootfs / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox_seen = False

    for info in elfs:
        relative = info.path.relative_to(rootfs).as_posix()
        if info.machine == "Linux BPF":
            continue
        if info.machine != expected_machine:
            fatal.append(
                f"{relative}: machine {info.machine!r} does not match the "
                f"package architecture {expected_machine!r}"
            )
            continue
        if not info.machine.startswith(("AArch64", "Advanced Micro Devices")):
            continue
        if info.elf_class != "ELF64" or "little endian" not in info.data:
            fatal.append(
                f"{relative}: expected ELF64 little-endian, got "
                f"{info.elf_class}/{info.data}"
            )
        maximum = info.max_glibc()
        if maximum is not None and maximum > baseline:
            incompatible.append(
                f"{relative}: requires GLIBC_{format_version(maximum)}, newer "
                f"than the declared glibc {format_version(baseline)} baseline"
            )
        if info.relr and baseline < (2, 36):
            incompatible.append(
                f"{relative}: uses DT_RELR, which needs a glibc 2.36 loader"
            )
        if info.path == sandbox:
            sandbox_seen = True
            dynamic_libbpf = any(
                name.startswith("libbpf.so") for name in info.needed
            )
            if libbpf_link == "static" and dynamic_libbpf:
                fatal.append(
                    "native sandbox still has a dynamic libbpf dependency; "
                    "build it with --libbpf static / a libbpf.a"
                )
            if libbpf_link == "dynamic" and not dynamic_libbpf:
                fatal.append(
                    "native sandbox is statically linked against libbpf but the "
                    "build requested --libbpf-link dynamic"
                )
        _validate_closure(
            rootfs, info, relative, private_dirs, native_dir,
            libbpf_link, allow_system_libraries, fatal,
        )
        _validate_glibcxx(
            info, relative, rootfs, private_dirs, native_dir,
            glibcxx_baseline, allow_system_libraries, fatal,
        )

    if not sandbox_seen:
        fatal.append("native sandbox executable is missing from the payload")

    for directory in private_dirs:
        if directory != native_dir and not directory.exists():
            continue
        for path in sorted(directory.rglob("*")):
            if not path.is_file() or path.is_symlink():
                continue
            if glibc_family(path.name):
                fatal.append(
                    "system glibc/loader library is bundled privately: "
                    f"{path.relative_to(rootfs).as_posix()}"
                )
            mode = stat.S_IMODE(path.stat().st_mode)
            if mode & 0o022:
                fatal.append(
                    "private library is group/world writable: "
                    f"{path.relative_to(rootfs).as_posix()} ({mode:o})"
                )
    return {"fatal": fatal, "incompatible": incompatible}


def _validate_glibcxx(
    info: ElfInfo,
    relative: str,
    rootfs: Path,
    private_dirs: list[Path],
    native_dir: Path,
    baseline: tuple[int, int] | None,
    allow_system_libraries: tuple[str, ...],
    fatal: list[str],
) -> None:
    maximum = info.max_glibcxx()
    if maximum is None:
        return
    if "libstdc++.so.6" in allow_system_libraries:
        if baseline is not None and maximum > baseline:
            fatal.append(
                f"{relative}: requires GLIBCXX_{format_version(maximum)} from "
                f"the system libstdc++, newer than "
                f"{format_version(baseline)}"
            )
        return
    layout = _layout_for(rootfs, info.path, native_dir)
    if (layout.private_dir / "libstdc++.so.6").is_file():
        return
    fatal.append(
        f"{relative}: requires GLIBCXX_{format_version(maximum)} but no "
        "private libstdc++.so.6 is shipped; the C++ runtime must travel with "
        "the package"
    )


def _validate_closure(
    rootfs: Path,
    info: ElfInfo,
    relative: str,
    private_dirs: list[Path],
    native_dir: Path,
    libbpf_link: str,
    allow_system_libraries: tuple[str, ...],
    fatal: list[str],
) -> None:
    layout = _layout_for(rootfs, info.path, native_dir)
    for entry in (*info.runpath, *info.rpath):
        if not entry.startswith("$ORIGIN"):
            fatal.append(
                f"{relative}: RUNPATH entry {entry!r} is not $ORIGIN-relative"
            )
    for soname in info.needed:
        if glibc_family(soname):
            continue
        if soname in allow_system_libraries:
            continue
        if libbpf_link == "dynamic" and soname.startswith("libbpf.so"):
            continue
        resolved = _resolve_runpath(rootfs, info, soname)
        if resolved is None:
            expected = (layout.private_dir / soname)
            if expected.is_file():
                fatal.append(
                    f"{relative}: {soname} is present in "
                    f"{expected.relative_to(rootfs).as_posix()} but is not "
                    "reachable through this ELF's $ORIGIN RUNPATH"
                )
            else:
                fatal.append(
                    f"{relative}: missing dependency closure for {soname!r}"
                )
            continue
        if not expected_machine_compatible(resolved):
            fatal.append(
                f"{relative}: dependency {soname!r} resolves outside the ELF "
                f"architecture: {resolved}"
            )


def expected_machine_compatible(path: Path) -> bool:
    try:
        info = read_elf(path)
    except PortabilityError:
        return False
    return info.machine in {
        "AArch64", "Advanced Micro Devices X86-64", "Linux BPF",
    }


def _resolve_runpath(rootfs: Path, info: ElfInfo, soname: str) -> Path | None:
    for entry in info.runpath:
        if not entry.startswith("$ORIGIN"):
            continue
        suffix = entry[len("$ORIGIN"):].lstrip("/")
        directory = info.path.parent if not suffix else info.path.parent / suffix
        candidate = directory / soname
        try:
            candidate.resolve().relative_to(rootfs.resolve())
        except (OSError, ValueError):
            continue
        if candidate.is_file():
            return candidate.resolve()
    return None


# ── caller helpers ─────────────────────────────────────────────────────────


def mark_unportable_release(release: str) -> str:
    """Make a development override obvious in the artifact filename/version."""
    if release.endswith(".unportable"):
        return release
    return f"{release}.unportable"


def private_requires_exclude(sonames: list[str]) -> str:
    """RPM ``__requires_exclude`` regex for privately shipped sonames."""
    if not sonames:
        return "__neu_box_no_private_sonames__"
    escaped = "|".join(re.escape(name) for name in sonames)
    # Match both the bare soname and rpm's versioned/arch-qualified form.
    # POSIX extended regex: no non-capturing groups.
    return f"^({escaped})(\\(|$)"


def spec_escape(regex: str) -> str:
    """Double backslashes for a value written into an RPM spec file."""
    return regex.replace("\\", "\\\\")


def summarize_target(target: dict) -> str:
    """One-line summary for build logs."""
    return (
        f"arch={target.get('architecture')} "
        f"glibc<={target.get('glibc')} "
        f"libbpf={target.get('libbpf')}"
    )


def metadata_for_manifest(metadata: dict) -> dict:
    """The portable-runtime subset recorded in the package manifest."""
    return {
        "portable": metadata["portable"],
        "architecture": metadata["target"]["architecture"],
        "glibc": metadata["target"]["glibc"],
        "glibcxx": metadata["target"]["glibcxx"],
        "libbpf": metadata["target"]["libbpf"],
        "private_library_dir": metadata["private_library_dir"],
        "private_sonames": metadata["private_sonames"],
    }


if __name__ == "__main__":  # pragma: no cover - small manual inspection helper
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rootfs", type=Path)
    parser.add_argument("--target-glibc", default=DEFAULT_GLIBC_BASELINE)
    arguments = parser.parse_args()
    result = assemble_portable_runtime(
        arguments.rootfs, target_glibc=arguments.target_glibc,
    )
    print(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True))
    sys.exit(0)

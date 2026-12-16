#!/usr/bin/env python3
"""Build one RPM or DEB containing the Worker, client, and OCI runtime."""

from __future__ import annotations

import argparse
import os
import platform
import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
BUILD_ROOT = Path(
    os.environ.get("NEU_BOX_BUILD_ROOT", ROOT / "build" / "release"),
).expanduser().resolve()

sys.path.insert(0, str(ROOT / "deploy"))
from buildinfo import resolve_release  # noqa: E402


def _run(
    command: list[str], *, cwd: Path = ROOT, env: dict[str, str] | None = None,
) -> None:
    print("+", " ".join(command), flush=True)
    subprocess.run(command, cwd=cwd, env=env, check=True)


def _version() -> str:
    return tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]


RUNTIME_BINARIES = (
    "neu-box-runtime", "neu-box-hook", "neu-box-ascend-guard", "neu-box-nvidia-guard",
)


def _build_rust(static_libbpf: Path | None) -> Path:
    """Build all production executables together, using the pinned native SQLite."""
    target = BUILD_ROOT / "cargo"
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_NET_OFFLINE="true")
    if static_libbpf:
        env.update(LIBBPF_STATIC_LIB=str(static_libbpf))
    else:
        env.pop("LIBBPF_STATIC_LIB", None)
    if prefix := env.get("NEU_BOX_SQLITE_PREFIX"):
        # A cached SQLite prefix can be mounted at a different path than
        # sqlite3.pc records. Link against this prefix even after relocation.
        env["SQLITE3_NO_PKG_CONFIG"] = "1"
        env["SQLITE3_LIB_DIR"] = str(Path(prefix) / "lib")
        env["SQLITE3_INCLUDE_DIR"] = str(Path(prefix) / "include")
    _run([
        "cargo", "build", "--workspace", "--bins", "--release",
        "--locked", "--offline", "--no-default-features",
    ], env=env)
    return target / "release"


def _stage_rust(binaries: Path, worker: Path, native: Path) -> None:
    # Never let a previous Python bundle or a stale executable enter the package.
    shutil.rmtree(worker, ignore_errors=True)
    worker.mkdir(parents=True)
    shutil.copy2(binaries / "neuboxd", worker / "neuboxd")
    # The standalone CLI smoke test runs with LD_LIBRARY_PATH cleared.
    # Mirror the installed RUNPATH layout outside the worker bundle too.
    private_sqlite = worker.parent / "lib" / "libsqlite3.so.0"
    private_sqlite.unlink(missing_ok=True)
    if prefix := os.environ.get("NEU_BOX_SQLITE_PREFIX"):
        private_sqlite.parent.mkdir(exist_ok=True)
        shutil.copy2(Path(prefix) / "lib/libsqlite3.so.0", private_sqlite)
    shutil.copy2(binaries / "neu-box-sandbox", native / "neu-box-sandbox")
    for name in RUNTIME_BINARIES:
        if name.endswith("-guard"):
            _check_handler(binaries / name, name)


def _check_handler(binary: Path, name: str) -> None:
    """handler 自检：喂一个坏请求，必须退非 0 且不写 stdout。

    失败语义是协议的一部分（"看不懂 = 不许起"），所以自检也按这个口径验：
    退出码为 0 说明它把坏请求当成成功了，那是不合格的 handler。
    """
    result = subprocess.run(
        [str(binary)],
        input=b"this is not a request",
        capture_output=True,
        env={**os.environ, "PATH": "/usr/bin:/bin", "NEU_BOX_CONFIG": "/nonexistent/runtime.env"},
        timeout=30,
    )
    if result.returncode == 0:
        raise SystemExit(f"{name} 接受了坏请求（退出码 0），不是合格的驱动处理程序")
    if result.stdout:
        raise SystemExit(f"{name} 在失败时往 stdout 写了东西：{result.stdout[:200]!r}")


def _build_bpf(build_dir: Path) -> None:
    shutil.rmtree(build_dir, ignore_errors=True)
    _run(["make", "-C", str(ROOT / "native" / "sandbox"),
          f"BUILD_DIR={build_dir}", "bpf", "test-bpf"])


def _check_maintenance_mode(bundle: Path) -> None:
    """Probe the daemon's embedded maintenance mode without starting a service."""
    entry = bundle / "neuboxd"
    _run([str(entry), "--version"])
    _run([str(entry), "__node_maintenance__", "self-check", "--json"])
    _run([str(entry), "__node_maintenance__", "help"])
    _run([str(entry), "__node_maintenance__", "db", "--help"])


def _build_deployment_tests(dist_dir: Path, work_dir: Path) -> None:
    """打包第 3 层实机验收套件。

    产物自带 pytest 和套件源码，部署机不需要 Python —— 装完 worker RPM 就能
    ``neubox node test``。
    """
    shutil.rmtree(dist_dir / "neu-box-deployment-tests", ignore_errors=True)
    shutil.rmtree(work_dir, ignore_errors=True)
    _run([
        sys.executable,
        "-m", "PyInstaller",
        "--log-level=WARN",
        "--clean",
        "--noconfirm",
        "--distpath", str(dist_dir),
        "--workpath", str(work_dir),
        str(ROOT / "deploy" / "pyinstaller" / "deployment_tests.spec"),
    ])
    # 打包期自检：产物能起来、pytest 真的在包里、套件源码齐全。
    entry = dist_dir / "neu-box-deployment-tests" / "neu-box-deployment-tests"
    _run([str(entry), "--self-check"])


def _pkg_config(*arguments: str) -> str:
    result = subprocess.run(
        ["pkg-config", *arguments],
        capture_output=True, text=True, check=False, env=os.environ,
    )
    if result.returncode != 0:
        raise SystemExit(
            "pkg-config " + " ".join(arguments) + " failed: "
            + (result.stderr or result.stdout).strip()
        )
    return result.stdout.strip()


def _libbpf_uapi(args: argparse.Namespace) -> Path | None:
    explicit = args.libbpf_uapi_dir or os.environ.get(
        "NEU_BOX_LIBBPF_UAPI_DIR",
    )
    if not explicit:
        return None
    path = Path(explicit).expanduser().resolve()
    if not (path / "linux" / "bpf.h").is_file():
        raise SystemExit(
            "libbpf UAPI include directory must contain linux/bpf.h: "
            f"{path}"
        )
    print(f"info: libbpf UAPI include path {path}", flush=True)
    return path


def _static_libbpf(args: argparse.Namespace) -> Path:
    explicit = args.libbpf_static_lib or os.environ.get(
        "NEU_BOX_LIBBPF_STATIC",
    )
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file():
            raise SystemExit(f"libbpf static archive does not exist: {path}")
        return path
    libdir = _pkg_config("--variable=libdir", "libbpf")
    candidate = Path(libdir) / "libbpf.a"
    if candidate.is_file():
        return candidate.resolve()
    raise SystemExit(
        "static libbpf requested but libbpf.a was not found. Pass "
        "--libbpf-static-lib /path/to/libbpf.a (or set "
        "NEU_BOX_LIBBPF_STATIC) and make PKG_CONFIG_PATH point at the "
        "private libbpf prefix. Use --libbpf dynamic only when the target "
        "distribution provides libbpf1."
    )


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--format",
        choices=("rpm", "deb"),
        default="rpm",
        help=(
            "package format (default: rpm). Both formats default to a "
            "statically linked libbpf and the declared glibc baseline"
        ),
    )
    parser.add_argument(
        "--output-dir",
        default=None,
        help="artifact directory (default: dist/rpm for rpm, dist/deb for deb)",
    )
    parser.add_argument(
        "--libbpf",
        choices=("auto", "dynamic", "static"),
        default="static",
        help=(
            "native sandbox libbpf link mode. static (default) links "
            "libbpf.a into the helper for both RPM and DEB, so an older target "
            "does not need libbpf1. auto also selects static. dynamic is a "
            "development option for distributions that already ship libbpf1"
        ),
    )
    parser.add_argument(
        "--libbpf-uapi-dir",
        default=None,
        metavar="DIR",
        help=(
            "directory containing linux/bpf.h from the libbpf 1.x source "
            "(default: NEU_BOX_LIBBPF_UAPI_DIR). Needed on Ubuntu 20.04 when "
            "its system UAPI headers are older than libbpf's bpf/libbpf.h; "
            "legacy compatibility option, Rust uses the libbpf ABI directly"
        ),
    )
    parser.add_argument(
        "--libbpf-static-lib",
        "--static-libbpf",
        dest="libbpf_static_lib",
        default=None,
        metavar="LIBBPF_A",
        help=(
            "path to libbpf.a (default: NEU_BOX_LIBBPF_STATIC or "
            "pkg-config --variable=libdir libbpf + /libbpf.a). "
            "--static-libbpf is an alias"
        ),
    )
    parser.add_argument(
        "--libbpf-license-dir",
        default=None,
        metavar="DIR",
        help=(
            "LICENSE/COPYING notices from the verified libbpf archive or "
            "prefix (default: NEU_BOX_LIBBPF_LICENSE_DIR or <prefix>/licenses "
            "next to --libbpf-static-lib). Required for static releases"
        ),
    )
    parser.add_argument(
        "--libbpf-version",
        default=None,
        metavar="VERSION",
        help=(
            "libbpf version recorded in the package metadata (default: "
            "NEU_BOX_LIBBPF_VERSION or pkg-config --modversion libbpf)"
        ),
    )
    parser.add_argument(
        "--sqlite-version",
        default=None,
        metavar="VERSION",
        help=(
            "bundled SQLite version recorded in the package metadata "
            "(default: the version pinned in versions.lock.json; a different "
            "value is rejected by the packaging gate)"
        ),
    )
    parser.add_argument(
        "--target-glibc",
        default="2.31",
        metavar="X.Y",
        help=(
            "declared glibc baseline checked against every packaged ELF "
            "(default: 2.31, the Debian 11 / Ubuntu 20.04 baseline). Release "
            "builds must be made in that baseline container"
        ),
    )
    parser.add_argument(
        "--target-glibcxx",
        default=None,
        metavar="X.Y.Z",
        help=(
            "optional GLIBCXX baseline for ELFs that use the system libstdc++ "
            "(the release payload ships the C++ runtime privately)"
        ),
    )
    parser.add_argument(
        "--allow-incompatible-glibc",
        action="store_true",
        help=(
            "development-only override: build above the declared glibc "
            "baseline and mark the artifact as non-portable (.unportable). "
            "Never use for a release"
        ),
    )
    parser.add_argument(
        "--library-search-dir",
        action="append",
        default=[],
        metavar="DIR",
        help=(
            "extra build-environment directory used to resolve non-glibc "
            "shared libraries for the private runtime closure (repeatable, "
            "offline read-only lookup)"
        ),
    )
    parser.add_argument(
        "--release",
        default=None,
        help=(
            "构建 release/revision 标识；默认自动生成一个 UTC 构建标识（同一次"
            "构建只生成一次并透传给打包）。显式指定用于复现某个构建"
        ),
    )
    parser.add_argument(
        "--profile",
        choices=("nvidia", "ascend"),
        default="nvidia",
        help=(
            "which shipped default configuration pair to install as "
            "/etc/neu-box/worker.env + /usr/share/neu-box/runtime.env.example "
            "(default: nvidia). Both profiles contain the same programs"
        ),
    )
    parser.add_argument(
        "--source-only",
        action="store_true",
        help="compose the binary payload source archive without rpmbuild",
    )
    return parser


def _looks_like_license(path: Path) -> bool:
    return path.name.upper().startswith(
        ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE"),
    )


def _libbpf_license_dir(args: argparse.Namespace, static_lib: Path | None) -> Path | None:
    explicit = args.libbpf_license_dir or os.environ.get(
        "NEU_BOX_LIBBPF_LICENSE_DIR",
    )
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_dir():
            raise SystemExit(f"libbpf license directory does not exist: {path}")
        return path
    if static_lib is None:
        return None
    candidates = (
        static_lib.parent / "licenses",
        static_lib.parent.parent / "licenses",
        static_lib.parent.parent / "share" / "licenses" / "libbpf",
        static_lib.parent.parent / "licenses" / "libbpf",
    )
    for candidate in candidates:
        if candidate.is_dir() and any(
            _looks_like_license(path)
            for path in candidate.rglob("*") if path.is_file()
        ):
            return candidate
    return None


def _libbpf_version(args: argparse.Namespace) -> str | None:
    explicit = args.libbpf_version or os.environ.get("NEU_BOX_LIBBPF_VERSION")
    if explicit:
        return str(explicit)
    try:
        return _pkg_config("--modversion", "libbpf")
    except SystemExit:
        return None


def main() -> int:
    parser = _parser()
    args = parser.parse_args()
    if args.format == "deb" and args.source_only:
        parser.error("--source-only only applies to --format rpm")
    sys.path.insert(0, str(ROOT / "deploy"))
    from frozen_sqlite_gate import expected_sqlite_version

    pinned_sqlite = expected_sqlite_version()
    if args.sqlite_version is None:
        args.sqlite_version = pinned_sqlite
    elif args.sqlite_version != pinned_sqlite:
        raise SystemExit(
            f"bundled SQLite version {args.sqlite_version!r} does not match "
            f"the version pinned in versions.lock.json ({pinned_sqlite!r}); "
            "rebuild the SQLite prefix from the pinned archive instead of "
            "letting a cached prefix redefine the release"
        )
    version = _version()
    release = resolve_release(args.release)
    output_dir = Path(
        args.output_dir or (ROOT / "dist" / args.format)
    ).expanduser().resolve()
    libbpf_mode = args.libbpf
    if libbpf_mode == "auto":
        libbpf_mode = "static"
    static_libbpf = _static_libbpf(args) if libbpf_mode == "static" else None
    _libbpf_uapi(args)  # Accept legacy build arguments.
    print(
        f"build: format={args.format} version={version} release={release} "
        f"libbpf={libbpf_mode} sqlite={args.sqlite_version} "
        f"glibc<={args.target_glibc}",
        flush=True,
    )

    native_build = BUILD_ROOT / "native-sandbox"
    pyinstaller_dist = BUILD_ROOT / "pyinstaller-dist"
    pyinstaller_work = BUILD_ROOT / "pyinstaller-work"

    _build_bpf(native_build)
    binaries = _build_rust(static_libbpf)
    _stage_rust(binaries, pyinstaller_dist / "neuboxd", native_build)
    _check_maintenance_mode(pyinstaller_dist / "neuboxd")
    _build_deployment_tests(
        pyinstaller_dist, pyinstaller_work / "deployment-tests",
    )
    client_binary = binaries / "neubox"
    runtime_bin_dir = binaries
    telemetry_binary = binaries / "neu-box-telemetry"

    builder = ROOT / "deploy" / args.format / (
        "build_rpm.py" if args.format == "rpm" else "build_deb.py"
    )
    command = [
        sys.executable,
        str(builder),
        "--release", release,
        "--output-dir", str(output_dir),
        "--worker-bundle", str(pyinstaller_dist / "neuboxd"),
        "--tests-bundle", str(pyinstaller_dist / "neu-box-deployment-tests"),
        "--sandbox-executable", str(native_build / "neu-box-sandbox"),
        "--bpf-object", str(native_build / "device_block.o"),
        "--client-executable", str(client_binary),
        "--runtime-bin-dir", str(runtime_bin_dir),
        "--telemetry-executable", str(telemetry_binary),
        "--profile", args.profile,
        "--libbpf-link", libbpf_mode,
        "--target-glibc", args.target_glibc,
        "--allow-incompatible-glibc" if args.allow_incompatible_glibc else None,
    ]
    libbpf_license_dir = _libbpf_license_dir(args, static_libbpf)
    if libbpf_license_dir is not None:
        command.extend(["--libbpf-license-dir", str(libbpf_license_dir)])
    libbpf_version = _libbpf_version(args)
    if libbpf_version:
        command.extend(["--libbpf-version", libbpf_version])
    command = [entry for entry in command if entry is not None]
    command.extend(["--sqlite-version", args.sqlite_version])
    if args.target_glibcxx:
        command.extend(["--target-glibcxx", args.target_glibcxx])
    for directory in args.library_search_dir:
        command.extend(["--library-search-dir", directory])
    if args.source_only:
        command.append("--source-only")
    _run(command)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

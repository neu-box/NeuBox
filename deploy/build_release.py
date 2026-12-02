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
    source = (ROOT / "src" / "neu_box" / "__init__.py").read_text(
        encoding="utf-8",
    )
    match = re.search(r'^__version__\s*=\s*["\']([^"\']+)["\']', source, re.M)
    if not match:
        raise SystemExit("cannot read Worker version")
    return match.group(1)


def _build_client(build_dir: Path, version: str) -> Path:
    source = ROOT / "native" / "client"
    if not (source / "go.mod").is_file():
        raise SystemExit(f"missing client source: {source}")
    go = shutil.which("go")
    if not go:
        raise SystemExit("missing Go toolchain for the neubox client")
    build_dir.mkdir(parents=True, exist_ok=True)
    binary = build_dir / "neubox"
    architecture = {"x86_64": "amd64", "aarch64": "arm64"}.get(
        platform.machine(),
    )
    if not architecture:
        raise SystemExit(f"unsupported build architecture: {platform.machine()}")
    environment = os.environ.copy()
    environment.update({
        "CGO_ENABLED": "0",
        "GOOS": "linux",
        "GOARCH": architecture,
        "GOTOOLCHAIN": "local",
        "GOCACHE": str(build_dir / "go-cache"),
    })
    symbol = "github.com/neu-box/NeuBox/native/client/internal/cli.version"
    _run([
        go, "build", "-trimpath", "-buildvcs=false", "-tags=netgo,osusergo",
        "-ldflags", f"-s -w -X {symbol}={version}",
        "-o", str(binary), "./cmd/neubox",
    ], cwd=source, env=environment)
    _run([str(binary), "version"])
    return binary


# 打包的驱动处理程序（driver handler）：(go 包目录, 产物名)。
#
# runtime.env、RPM 文件清单与 setup 引用产物名，Go 构建引用源码目录名。
DRIVER_HANDLERS = (
    ("neu-ascend-guard", "neu-box-ascend-guard"),
    ("neu-nvidia-guard", "neu-box-nvidia-guard"),
)


def _build_runtime(build_dir: Path) -> Path:
    source = ROOT / "native" / "runtime"
    if not (source / "go.mod").is_file():
        raise SystemExit(f"missing OCI runtime source: {source}")
    go = shutil.which("go")
    if not go:
        raise SystemExit("missing Go toolchain for the OCI runtime")
    build_dir.mkdir(parents=True, exist_ok=True)
    architecture = {"x86_64": "amd64", "aarch64": "arm64"}.get(
        platform.machine(),
    )
    if not architecture:
        raise SystemExit(f"unsupported build architecture: {platform.machine()}")
    environment = os.environ.copy()
    environment.update({
        "CGO_ENABLED": "0",
        "GOOS": "linux",
        "GOARCH": architecture,
        "GOTOOLCHAIN": "local",
        "GOCACHE": str(build_dir / "go-cache"),
    })
    # wrapper / hook 是一组；两个驱动 handler 各是独立可执行文件（cmd/neu-*-guard）。
    for component in ("runtime", "hook"):
        _run([
            go, "build", "-trimpath", "-buildvcs=false",
            "-ldflags", "-s -w",
            "-o", str(build_dir / f"neu-box-{component}"),
            f"./cmd/neu-{component}",
        ], cwd=source, env=environment)
    for package, name in DRIVER_HANDLERS:
        _run([
            go, "build", "-trimpath", "-buildvcs=false",
            "-ldflags", "-s -w",
            "-o", str(build_dir / name),
            f"./cmd/{package}",
        ], cwd=source, env=environment)
        # 打包期自检：handler 必须能按协议应答。**不**假设这台机器装了任何厂商
        # 工具链：一次坏请求退非 0 就证明它是能跑起来的 handler，而不是一个被
        # 错当成 handler 的空文件。
        _check_handler(build_dir / name, name)
    return build_dir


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


def _require_pidfd_open() -> None:
    """拒绝用一个没有 os.pidfd_open 的解释器打包。

    这个函数是 CPython 编译期决定的（构建时 <sys/syscall.h> 里要有
    SYS_pidfd_open），conda 拿老 sysroot 编的解释器就没有。PyInstaller 会把
    构建解释器的运行时一起打包，所以在缺它的解释器上打出来的 Worker，会在
    ``/container/register`` 里抛 AttributeError、回 500 —— 装完一个容器都登记
    不了，而单元测试全把这条路径换成了替身，构建期不拦就没人拦得住。
    """
    if not hasattr(os, "pidfd_open"):
        raise SystemExit(
            f"构建解释器 {sys.executable} 没有 os.pidfd_open，打出来的 Worker "
            f"会登记不了容器。换一个有它的解释器（pyproject.toml 的 "
            f"requires-python 上界就是为此设的）。"
        )


def _build_native(
    build_dir: Path, static_libbpf: Path | None,
    libbpf_uapi_dir: Path | None,
) -> None:
    shutil.rmtree(build_dir, ignore_errors=True)
    command = [
        "make",
        "-C", str(ROOT / "native" / "sandbox"),
        f"BUILD_DIR={build_dir}",
    ]
    if static_libbpf is not None:
        # Link libbpf.a into the helper.  The BPF object and its program/map
        # layout are unchanged; this only removes libbpf.so from NEEDED so a
        # glibc 2.31 / libbpf0 host can run a libbpf 1.x helper.
        command.append(f"LIBBPF_STATIC_LIB={static_libbpf}")
    environment = os.environ.copy()
    if libbpf_uapi_dir is not None:
        # Ubuntu 20.04's /usr/include/linux/bpf.h predates the enum used by
        # libbpf 1.8's bpf/libbpf.h.  Put the matching libbpf source UAPI
        # headers first for the C++ user-space compile.  This is a build
        # include path only: the BPF target rule does not use CPPFLAGS, and
        # the BPF source/policy/layout are untouched.
        previous = environment.get("CPPFLAGS", "").strip()
        prefix = f"-I{libbpf_uapi_dir}"
        environment["CPPFLAGS"] = f"{prefix} {previous}".strip()
    command.extend(["all", "test"])
    _run(command, env=environment)


def _build_worker(dist_dir: Path, work_dir: Path) -> None:
    # 多个 PyInstaller 产物共用同一个 --distpath，所以只清自己的目录。
    shutil.rmtree(dist_dir / "neuboxd", ignore_errors=True)
    shutil.rmtree(work_dir, ignore_errors=True)
    _run([
        sys.executable,
        "-m", "PyInstaller",
        "--log-level=WARN",
        "--clean",
        "--noconfirm",
        "--distpath", str(dist_dir),
        "--workpath", str(work_dir),
        str(ROOT / "deploy" / "pyinstaller" / "neuboxd.spec"),
    ])


def _check_maintenance_mode(bundle: Path) -> None:
    """打包后自检：隐藏维护模式真的在产物里，并且不会去 serve。

    漏收集隐藏模块的表现是部署机上 ``neubox node setup`` 直接
    ModuleNotFoundError；单元测试跑的是源码树导入，抓不到这种情况。这里用打
    出来的解释器跑一次维护模式的帮助，只做一次导入，不需要 root，也不会启动
    后台服务。
    """
    entry = bundle / "neuboxd"
    _run([str(entry), "--version"])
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


def main() -> int:
    _require_pidfd_open()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--format",
        choices=("rpm", "deb"),
        default="rpm",
        help=(
            "package format (default: rpm). deb is intended for "
            "Debian/Ubuntu and defaults to a statically linked libbpf"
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
        default="auto",
        help=(
            "native sandbox libbpf link mode. auto selects dynamic for rpm "
            "(existing RPM behavior) and static for deb (Ubuntu 20.04 safe). "
            "static requires libbpf.a; dynamic requires libbpf1 on the target"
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
            "this only changes the C++ include path, not the BPF source/layout"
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
    args = parser.parse_args()
    if args.format == "deb" and args.source_only:
        parser.error("--source-only only applies to --format rpm")
    version = _version()
    release = resolve_release(args.release)
    output_dir = Path(
        args.output_dir or (ROOT / "dist" / args.format)
    ).expanduser().resolve()
    libbpf_mode = args.libbpf
    if libbpf_mode == "auto":
        libbpf_mode = "static" if args.format == "deb" else "dynamic"
    static_libbpf = _static_libbpf(args) if libbpf_mode == "static" else None
    libbpf_uapi_dir = _libbpf_uapi(args)
    print(
        f"build: format={args.format} version={version} release={release} "
        f"libbpf={libbpf_mode}",
        flush=True,
    )

    native_build = BUILD_ROOT / "native-sandbox"
    pyinstaller_dist = BUILD_ROOT / "pyinstaller-dist"
    pyinstaller_work = BUILD_ROOT / "pyinstaller-work"

    _build_native(native_build, static_libbpf, libbpf_uapi_dir)
    _build_worker(pyinstaller_dist, pyinstaller_work / "worker")
    _check_maintenance_mode(pyinstaller_dist / "neuboxd")
    _build_deployment_tests(
        pyinstaller_dist, pyinstaller_work / "deployment-tests",
    )
    client_binary = _build_client(BUILD_ROOT / "client", version)
    runtime_bin_dir = _build_runtime(BUILD_ROOT / "runtime")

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
        "--profile", args.profile,
    ]
    if args.format == "deb":
        command.extend(["--libbpf-link", libbpf_mode])
    if args.source_only:
        command.append("--source-only")
    _run(command)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

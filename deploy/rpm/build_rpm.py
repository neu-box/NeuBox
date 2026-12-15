#!/usr/bin/env python3
"""Compose one Neu Box RPM from prebuilt Worker, client, and runtime artifacts."""

from __future__ import annotations

import argparse
import gzip
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RPM_DIR = Path(__file__).resolve().parent
DEFAULT_BUILD = ROOT / "build" / "release"

sys.path.insert(0, str(ROOT / "deploy"))
import frozen_sqlite_gate  # noqa: E402
import portable_runtime  # noqa: E402

# 打包的 OCI runtime 组件。前两个是 wrapper 与登记 hook，后两个是独立的驱动
# 处理程序（driver handler）——加厂商只要往这里和 build_release.py 的同一份清单
# 里加名字，不用动 runtime 主路径。
RUNTIME_BINARIES = (
    "neu-box-runtime",
    "neu-box-hook",
)
DRIVER_HANDLERS = (
    "neu-box-ascend-guard",
    "neu-box-nvidia-guard",
)
TELEMETRY_BINARY = "neu-box-telemetry"
VENDOR_DRIVER_LIBRARY_PATTERNS = (
    "libnvidia-ml.so",
    "libcuda.so",
    "libdcmi.so",
    "libdrvdcmi.so",
    "libdrvdsmi",
)

# 默认配置 profile：成对选择 Worker 与 runtime 模板，避免跨 profile 错配。
# 两个 profile 装的是**同一份程序**（Worker/client/runtime/两个 handler 全都在），
# 只有这里选中的两份默认配置不同。
PROFILES = ("nvidia", "ascend")
DEFAULT_PROFILE = "nvidia"
CONFIG_DIR = ROOT / "deploy" / "config"
PACKAGE_NAME = "neubox"
# 旧包名（RPM Name 改成 neubox 之前）。只用于生成 Provides/Obsoletes 与
# `neubox node update` 的预检提示；不回退、不自动迁移 Docker 配置。
FORMER_PACKAGE_NAME = "neuboxd"

# RPM 的 Version/Release 必须路径安全且不含 '-'（版本分隔符）。
_RELEASE_PATTERN = re.compile(r"[A-Za-z0-9][A-Za-z0-9._+~]*")


def profile_config(profile: str, role: str) -> Path:
    """该 profile 下的默认配置文件（role 是 worker / runtime）。"""
    return CONFIG_DIR / profile / f"{role}.env.example"


def resolve_profile(args: argparse.Namespace) -> tuple[Path, Path]:
    """返回成对的 (worker 模板, runtime 模板)，并拒绝跨 profile 错配。

    默认就取 ``--profile`` 选中的那一对。显式 ``--config`` /
    ``--runtime-config`` 必须**同时**给出，并且只有两种合法形态：

      * 两个都正好是仓库里同一个 profile 的模板（届时 ``--profile`` 必须与它们
        一致，否则就是"包名标着 NVIDIA、默认值却是 Ascend"）；
      * 两个都是仓库之外的站点文件（需显式 ``--allow-external-inputs``）。

    一个仓库模板配一个仓库模板但 profile 不同、或者仓库模板配站点文件，都在
    这里直接拒绝 —— 那就是跨 profile 错配的入口。
    """
    explicit_worker = getattr(args, "config", None)
    explicit_runtime = getattr(args, "runtime_config", None)
    if explicit_worker is None and explicit_runtime is None:
        return profile_config(args.profile, "worker"), profile_config(
            args.profile, "runtime")
    if explicit_worker is None or explicit_runtime is None:
        raise SystemExit(
            "--config and --runtime-config must be given together: the "
            "Worker and runtime defaults have to come from the same profile"
        )

    profiles = {}
    for profile in PROFILES:
        pair = (profile_config(profile, "worker"), profile_config(profile, "runtime"))
        profiles[pair] = profile
    resolved = (explicit_worker.resolve(), explicit_runtime.resolve())
    known = {pair[0].resolve(): pair[1].resolve() for pair in profiles}
    repository_present = [
        path for path in resolved
        if path in set(known) | set(known.values())
    ]
    if repository_present:
        if len(repository_present) == 1:
            raise SystemExit(
                "refusing to mix a repository default with an arbitrary file: "
                "give both files from the same profile, or both as external "
                "inputs (with --allow-external-inputs)"
            )
        matching = [
            name for pair, name in profiles.items()
            if (pair[0].resolve(), pair[1].resolve()) == resolved
        ]
        if not matching:
            raise SystemExit(
                "refusing a Worker/runtime default pair from different "
                f"profiles: {explicit_worker} + {explicit_runtime}"
            )
        if matching[0] != args.profile:
            raise SystemExit(
                f"--profile {args.profile} does not match the given default "
                f"files, which belong to the {matching[0]} profile"
            )
    return explicit_worker, explicit_runtime


def _api_version() -> int:
    """读 Worker 包声明的 HTTP API 版本（真实兼容性依据之一）。"""
    text = (ROOT / "src" / "neu_box" / "__init__.py").read_text(
        encoding="utf-8"
    )
    match = re.search(r"^API_VERSION\s*=\s*(\d+)", text, re.M)
    if not match:
        raise SystemExit("cannot read API_VERSION from src/neu_box/__init__.py")
    return int(match.group(1))


def _project_version() -> str:
    text = (ROOT / "src" / "neu_box" / "__init__.py").read_text(
        encoding="utf-8"
    )
    match = re.search(r'^__version__\s*=\s*["\']([^"\']+)["\']', text, re.M)
    if not match:
        raise SystemExit("cannot read __version__ from src/neu_box/__init__.py")
    return match.group(1)


def _validate_bundle_symlink(root: Path, path: Path, target: str) -> Path:
    if Path(target).is_absolute():
        raise SystemExit(f"Worker bundle contains an absolute symlink: {path}")
    try:
        resolved = (path.parent / target).resolve(strict=True)
        resolved.relative_to(root.resolve())
    except (FileNotFoundError, RuntimeError, ValueError) as exc:
        raise SystemExit(
            f"Worker bundle symlink is broken or escapes the bundle: "
            f"{path} -> {target}"
        ) from exc
    return resolved


def _path(value: str) -> Path:
    return Path(value).expanduser().resolve()


def _require_file(path: Path, description: str, *, executable: bool = False) -> None:
    if not path.is_file():
        raise SystemExit(f"missing {description}: {path}")
    if executable and not os.access(path, os.X_OK):
        raise SystemExit(f"{description} is not executable: {path}")


def _require_dir(path: Path, description: str) -> None:
    if not path.is_dir():
        raise SystemExit(f"missing {description}: {path}")


def _copy_file(source: Path, destination: Path, mode: int) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)
    destination.chmod(mode)


def _copy_tree(source: Path, destination: Path) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(source, destination, symlinks=True)


def _publish_file(source: Path, destination: Path) -> None:
    """Atomically publish a release file, replacing the same output name."""
    if destination.is_symlink() or (
        destination.exists() and not destination.is_file()
    ):
        raise SystemExit(
            f"release output target is not a regular file: {destination}"
        )

    destination.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{destination.name}.",
        suffix=".tmp",
        dir=destination.parent,
    )
    os.close(descriptor)
    temporary = Path(temporary_name)
    try:
        shutil.copy2(source, temporary)
        os.replace(temporary, destination)
    finally:
        temporary.unlink(missing_ok=True)
    print(destination)


def _publish_latest(source: Path, alias: Path) -> None:
    """发布/刷新稳定别名副本；内容与带构建号的产物完全一致。"""
    if alias.is_symlink():
        # 允许把上次的软链直接换成普通文件副本，保证 update 拿到的是一份
        # 自洽的包（不会因为符号链接指向被清掉的旧构建而失效）。
        alias.unlink()
    _publish_file(source, alias)


def _run(command: list[str]) -> None:
    print("+", " ".join(command), flush=True)
    subprocess.run(command, check=True)


def _capture(command: list[str], description: str, *, timeout: int = 15) -> str:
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
        raise SystemExit(f"missing build command: {command[0]}") from exc
    except subprocess.TimeoutExpired as exc:
        raise SystemExit(f"timed out while {description}") from exc
    except subprocess.CalledProcessError as exc:
        detail = (exc.stderr or exc.stdout or "").strip()
        suffix = f": {detail}" if detail else ""
        raise SystemExit(f"failed while {description}{suffix}") from exc
    return result.stdout


def _elf_headers(path: Path, description: str) -> dict[str, str]:
    output = _capture(
        ["readelf", "--file-header", str(path)],
        f"reading {description} ELF header: {path}",
    )
    return dict(
        re.findall(
            r"^\s*(Class|Data|Type|Machine):\s*(.*?)\s*$",
            output,
            flags=re.MULTILINE,
        )
    )


def _expected_elf_machine() -> str:
    return {
        "aarch64": "AArch64",
        "x86_64": "Advanced Micro Devices X86-64",
    }[platform.machine()]


def _validate_native_sandbox(path: Path) -> None:
    headers = _elf_headers(path, "native sandbox")
    expected = {
        "Class": "ELF64",
        "Data": "2's complement, little endian",
        "Machine": _expected_elf_machine(),
    }
    for field, value in expected.items():
        if headers.get(field) != value:
            raise SystemExit(
                f"native sandbox has unexpected {field}: "
                f"{headers.get(field)!r} (expected {value!r})"
            )
    if not headers.get("Type", "").startswith(("EXEC ", "DYN ")):
        raise SystemExit(
            "native sandbox is not an executable ELF: "
            f"{headers.get('Type')!r}"
        )

    help_output = _capture(
        [str(path), "--help"],
        f"executing native sandbox self-check: {path}",
    )
    required_help = (
        "--bpf-object PATH",
        "--managed-majors LIST",
        "--shared-devices LIST",
        "create <name> <cpu> <mem>",
        "join <name> <PID>",
        "cleanup",
    )
    if any(marker not in help_output for marker in required_help):
        raise SystemExit(
            "native sandbox --help output does not identify the expected CLI"
        )


def _is_elf(path: Path) -> bool:
    try:
        with path.open("rb") as stream:
            return stream.read(4) == b"\x7fELF"
    except OSError as exc:
        raise SystemExit(f"cannot read Worker bundle file: {path}: {exc}") from exc


def _validate_worker_elf_architecture(
    worker_bundle: Path,
    worker: Path,
) -> None:
    _validate_elf_bundle(worker_bundle, worker, "Worker")


def _validate_elf_bundle(bundle: Path, entry: Path, description: str) -> None:
    """自检 PyInstaller onedir 产物：入口是 ELF、架构对、软链不出目录。"""
    if bundle.is_symlink():
        raise SystemExit(
            f"PyInstaller {description} bundle must not be a symlink: {bundle}"
        )
    bundle_root = bundle.resolve()
    if entry.is_symlink():
        _validate_bundle_symlink(bundle_root, entry, os.readlink(entry))
    if not _is_elf(entry):
        raise SystemExit(
            f"PyInstaller {description} entry point is not an ELF executable: "
            f"{entry}"
        )

    expected = {
        "Class": "ELF64",
        "Data": "2's complement, little endian",
        "Machine": _expected_elf_machine(),
    }
    for current, directory_names, file_names in os.walk(
        bundle,
        topdown=True,
        followlinks=False,
    ):
        directory_names.sort()
        for directory_name in directory_names:
            directory = Path(current) / directory_name
            if directory.is_symlink():
                _validate_bundle_symlink(
                    bundle_root,
                    directory,
                    os.readlink(directory),
                )
        for file_name in sorted(file_names):
            path = Path(current) / file_name
            if path.is_symlink():
                _validate_bundle_symlink(
                    bundle_root,
                    path,
                    os.readlink(path),
                )
                continue
            if not path.is_file() or not _is_elf(path):
                continue
            relative = path.relative_to(bundle)
            headers = _elf_headers(path, f"{description} bundle file {relative}")
            if headers.get("Machine") == "Linux BPF":
                continue
            for field, expected_value in expected.items():
                if headers.get(field) != expected_value:
                    raise SystemExit(
                        f"{description} bundle ELF {relative} has unexpected "
                        f"{field}: {headers.get(field)!r} "
                        f"(expected {expected_value!r})"
                    )


def _validate_deployment_tests(bundle: Path) -> None:
    """验收套件产物：能起来、pytest 在包里、套件源码齐全。"""
    entry = bundle / "neu-box-deployment-tests"
    _require_file(
        entry, "deployment acceptance suite entry point", executable=True,
    )
    _validate_elf_bundle(bundle, entry, "deployment tests")
    observed = _capture(
        [str(entry), "--self-check"],
        f"running deployment acceptance suite self-check: {entry}",
        timeout=60,
    )
    for marker in ("pytest ", "suite: "):
        if marker not in observed:
            raise SystemExit(
                f"deployment acceptance suite self-check output is not "
                f"recognizable (missing {marker!r}): {observed.strip()[:400]}"
            )


# 业务版本字符串只用于展示与排错，不是兼容性依据：RPM Version、Worker
# __version__、客户端展示值可以不同，构建不因它们不一致而拒绝。真正的检查是
# 角色/API/schema、架构、原生 ABI、能力与二进制存在性。
def _read_component_version(binary: Path, description: str) -> str:
    """读组件自报的展示版本；读不到也不阻止构建。"""
    try:
        return _capture(
            [str(binary), "--version"],
            f"reading {description} version: {binary}",
        ).strip()
    except SystemExit:
        return "unknown"


def _probe_worker(worker: Path, expected_api: int) -> dict:
    """探测**实际待打包的** Worker，而不是只相信退出码。

    只读自检（`__node_maintenance__ self-check --json`）证明这个可执行文件确实
    是能维护本机的 Worker：角色是 worker、API 版本够、维护模式在。业务版本
    字符串可以不同，但角色/API/能力不对就是打包错误 —— 一个同架构的
    /bin/true 也能以 0 退出，所以必须校验内容。
    """
    raw = _capture(
        [str(worker), "__node_maintenance__", "self-check", "--json"],
        f"probing the packaged Worker: {worker}",
        timeout=120,
    )
    try:
        payload = json.loads(raw)
    except ValueError as exc:
        raise SystemExit(
            f"packaged Worker self-check did not return JSON ({worker}): "
            f"{raw.strip()[:300]!r}"
        ) from exc
    if not isinstance(payload, dict):
        raise SystemExit(
            f"packaged Worker self-check returned {type(payload).__name__}, "
            "expected an object"
        )
    if payload.get("role") != "worker":
        raise SystemExit(
            f"packaged Worker reports role={payload.get('role')!r}, expected "
            f"'worker' ({worker})"
        )
    observed_api = payload.get("api_version")
    if not isinstance(observed_api, int) or observed_api < expected_api:
        raise SystemExit(
            f"packaged Worker reports api_version={observed_api!r}, but the RP"
            f"M ships API {expected_api}; the bundle is stale ({worker})"
        )
    capabilities = payload.get("capabilities") or []
    if "node-local-maintenance" not in capabilities:
        raise SystemExit(
            "packaged Worker does not advertise node-local-maintenance; "
            f"`neubox node ...` would have no maintenance mode ({worker})"
        )
    if payload.get("maintenance_mode") != "embedded":
        raise SystemExit(
            f"packaged Worker maintenance_mode={payload.get('maintenance_mode')!r}, "
            f"expected 'embedded' ({worker})"
        )
    # 必须是真正的整数：缺失、字符串或 bool 都不能当作"兼容性可选项"放过。
    schema_version = payload.get("schema_version")
    if not isinstance(schema_version, int) or isinstance(schema_version, bool):
        raise SystemExit(
            "packaged Worker must report an integer schema_version, got "
            f"{schema_version!r} ({worker})"
        )
    if schema_version <= 0:
        raise SystemExit(
            f"packaged Worker reports schema_version={schema_version} ({worker})"
        )
    return payload


def _record_component_version(observed: str, expected: str, description: str) -> None:
    """中性记录展示版本差异。

    解耦之后"组件自报版本 != RPM Version"是正常状态，不是问题：只把实际值写进
    manifest 供排错，不打印 warning、不要求任何处理。
    """
    if observed:
        print(
            f"info: {description} 展示版本 {observed}（RPM Version {expected}；"
            "仅展示，不参与兼容性判断）",
            flush=True,
        )


def _validate_handler(path: Path, name: str) -> None:
    """驱动处理程序自检：能跑起来，并且**坏请求必须退非 0**。

    为什么只验这一条：handler 在真机上能不能判对，取决于那台机器装了什么驱动
    与工具链（Ascend 的能力位、NVIDIA 的 procfs 与 toolkit）。打包机能验的是
    "这个文件确实是我们的 handler"：给它一个不合协议的输入，它必须失败，而不是
    把坏请求当成"ok"静默放行。

    用空环境变量把配置指到一个不存在的文件：handler 读不到配置会用默认值，正好
    验证"配置读不动也不崩"。
    """
    result = subprocess.run(
        [str(path)],
        input=b"not-a-protocol-request",
        capture_output=True,
        env={**os.environ, "PATH": "/usr/bin:/bin",
             "NEU_BOX_CONFIG": "/nonexistent/neu-box/runtime.env"},
        timeout=30,
    )
    if result.returncode == 0:
        raise SystemExit(
            f"{name} accepted a malformed request (exit 0); it is not a valid "
            "driver handler"
        )
    if result.stdout:
        raise SystemExit(
            f"{name} wrote to stdout while failing: {result.stdout[:200]!r}"
        )


def _validate_runtime_binaries(directory: Path) -> None:
    for name in RUNTIME_BINARIES + DRIVER_HANDLERS:
        binary = directory / name
        _require_file(binary, name, executable=True)
        headers = _elf_headers(binary, name)
        if headers.get("Machine") != _expected_elf_machine():
            raise SystemExit(f"{name} architecture does not match the RPM")
        if name in DRIVER_HANDLERS:
            _validate_handler(binary, name)


def _validate_telemetry_binary(path: Path) -> None:
    """Validate the standalone Go+cgo/dlfcn collector artifact before packaging.

    The collector must be our own ELF, must run its driver-free self-check, and
    must not link/bundle host vendor driver libraries (they are dlopen()ed from
    the host at runtime only).
    """
    _require_file(path, "telemetry collector", executable=True)
    headers = _elf_headers(path, "telemetry collector")
    expected = {
        "Class": "ELF64",
        "Data": "2's complement, little endian",
        "Machine": _expected_elf_machine(),
    }
    for field, value in expected.items():
        if headers.get(field) != value:
            raise SystemExit(
                f"telemetry collector has unexpected {field}: "
                f"{headers.get(field)!r} (expected {value!r})"
            )
    if not headers.get("Type", "").startswith(("EXEC ", "DYN ")):
        raise SystemExit(
            "telemetry collector is not an executable ELF: "
            f"{headers.get('Type')!r}"
        )
    dynamic = _capture(
        ["readelf", "-d", str(path)],
        f"reading telemetry collector dynamic dependencies: {path}",
    )
    needed = re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", dynamic)
    for soname in needed:
        for pattern in VENDOR_DRIVER_LIBRARY_PATTERNS:
            if soname.startswith(pattern):
                raise SystemExit(
                    "telemetry collector must dlopen host vendor driver "
                    f"libraries, not link {soname!r}"
                )
    output = _capture(
        [str(path), "--self-check"],
        f"running telemetry collector self-check: {path}",
    )
    if "neu-box-telemetry" not in output:
        raise SystemExit(
            "telemetry collector --self-check output is not recognizable: "
            f"{output.strip()[:200]!r}"
        )


def _validate_bpf_object(path: Path) -> None:
    observed_headers = _elf_headers(path, "BPF")
    expected_headers = {
        "Class": "ELF64",
        "Data": "2's complement, little endian",
        "Type": "REL (Relocatable file)",
        "Machine": "Linux BPF",
    }
    for field, expected in expected_headers.items():
        if observed_headers.get(field) != expected:
            raise SystemExit(
                f"BPF object has unexpected {field}: "
                f"{observed_headers.get(field)!r} (expected {expected!r})"
            )

    section_output = _capture(
        ["readelf", "--sections", "--wide", str(path)],
        f"reading BPF ELF sections: {path}",
    )
    sections = set(
        re.findall(r"^\s*\[\s*\d+\]\s+(\S+)", section_output, re.MULTILINE)
    )
    required_sections = {"cgroup/dev", ".maps", ".rodata", "license"}
    missing_sections = sorted(required_sections - sections)
    if missing_sections:
        raise SystemExit(
            "BPF object is missing required sections: "
            + ", ".join(missing_sections)
        )

    symbol_output = _capture(
        ["readelf", "--symbols", "--wide", str(path)],
        f"reading BPF ELF symbols: {path}",
    )
    global_symbols = set(
        re.findall(
            r"^\s*\d+:\s+\S+\s+\d+\s+\S+\s+GLOBAL\s+\S+\s+\S+\s+(\S+)\s*$",
            symbol_output,
            flags=re.MULTILINE,
        )
    )
    required_symbols = {
        # 程序 + 三个 map + license。bpf_config 的成员（受管 major 清单 /
        # 共享设备清单 / 宿主 mount+user namespace）不是全局符号，不能列在这里；
        # 布局由
        # native CLI 加载时的 value_size 与 pinned 读取时的元数据校验。
        "device_reserve",
        "reserved_devices",
        "reserved_majors",
        "container_owner",
        "LICENSE",
    }
    missing_symbols = sorted(required_symbols - global_symbols)
    if missing_symbols:
        raise SystemExit(
            "BPF object is missing required global symbols: "
            + ", ".join(missing_symbols)
        )


def _parser(
    *, description: str | None = None, default_output_dir: Path | None = None,
    include_source_only: bool = True,
) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=description or __doc__)
    parser.add_argument("--version", default=_project_version())
    parser.add_argument(
        "--release",
        default=None,
        help=(
            "RPM release 标识；默认自动生成一个 UTC 构建标识。构建入口 "
            "build_release.py 会生成一次并把同一个值传进来"
        ),
    )
    parser.add_argument(
        "--worker-bundle",
        type=_path,
        default=DEFAULT_BUILD / "pyinstaller-dist" / "neuboxd",
        help="prebuilt PyInstaller onedir bundle",
    )
    parser.add_argument(
        "--sandbox-executable",
        type=_path,
        default=DEFAULT_BUILD / "native-sandbox" / "neu-box-sandbox",
    )
    parser.add_argument(
        "--bpf-object",
        type=_path,
        default=DEFAULT_BUILD / "native-sandbox" / "device_block.o",
    )
    parser.add_argument(
        "--client-executable",
        type=_path,
        default=DEFAULT_BUILD / "client" / "neubox",
        help="prebuilt Go client from native/client",
    )
    parser.add_argument(
        "--runtime-bin-dir",
        type=_path,
        default=DEFAULT_BUILD / "runtime",
        help=(
            "prebuilt Go OCI runtime binaries: "
            + ", ".join(RUNTIME_BINARIES + DRIVER_HANDLERS)
        ),
    )
    parser.add_argument(
        "--telemetry-executable",
        type=_path,
        default=DEFAULT_BUILD / "telemetry" / TELEMETRY_BINARY,
        help="prebuilt Go+cgo/dlfcn direct-driver telemetry collector",
    )
    parser.add_argument(
        "--info-dir",
        type=_path,
        default=ROOT / "src" / "neu_box" / "resources" / "info",
    )
    parser.add_argument(
        "--profile",
        choices=PROFILES,
        default=DEFAULT_PROFILE,
        help=(
            "default configuration profile installed as /etc/neu-box/worker.env "
            "and /usr/share/neu-box/runtime.env.example (default: nvidia). The "
            "program payload is identical in both profiles"
        ),
    )
    parser.add_argument(
        "--config",
        type=_path,
        default=None,
        help=(
            "explicit Worker default file; must be given together with "
            "--runtime-config (default: --profile's deploy/config/<profile>/worker.env.example)"
        ),
    )
    parser.add_argument(
        "--runtime-config",
        type=_path,
        default=None,
        help=(
            "explicit runtime.env.example; must be given together with --config"
        ),
    )
    parser.add_argument(
        "--unit",
        type=_path,
        default=ROOT / "deploy" / "systemd" / "neuboxd.service",
    )
    parser.add_argument(
        "--tests-bundle",
        type=_path,
        default=DEFAULT_BUILD / "pyinstaller-dist" / "neu-box-deployment-tests",
        help="prebuilt PyInstaller onedir bundle of the deployment suite",
    )
    parser.add_argument(
        "--libbpf-link",
        choices=("auto", "static", "dynamic"),
        default="auto",
        help=(
            "how the native sandbox links libbpf. auto selects static for both "
            "RPM and DEB (the release default): libbpf.a is linked into the "
            "helper, so the target does not need libbpf1. dynamic keeps the "
            "libbpf.so link and declares the matching system dependency; it is "
            "a development option for distributions that already have libbpf1"
        ),
    )
    parser.add_argument(
        "--sqlite-version",
        default=None,
        metavar="VERSION",
        help=(
            "bundled SQLite version recorded in package metadata and enforced "
            "by the frozen-runtime gate (must match versions.lock.json)"
        ),
    )
    parser.add_argument(
        "--target-glibc",
        default=portable_runtime.DEFAULT_GLIBC_BASELINE,
        metavar="X.Y",
        help=(
            "declared glibc baseline for every packaged ELF (default: "
            f"{portable_runtime.DEFAULT_GLIBC_BASELINE}, Debian 11/Ubuntu 20.04). "
            "Newer GLIBC symbol requirements reject the build unless "
            "--allow-incompatible-glibc is given"
        ),
    )
    parser.add_argument(
        "--target-glibcxx",
        default=None,
        metavar="X.Y.Z",
        help=(
            "GLIBCXX baseline for ELFs that use the system libstdc++ (default: "
            "not applied when the C++ runtime is shipped privately, which is "
            "the release case)"
        ),
    )
    parser.add_argument(
        "--allow-incompatible-glibc",
        action="store_true",
        help=(
            "development override: build even when a packaged ELF requires a "
            "newer glibc than --target-glibc. The artifact is marked "
            "non-portable in its version/filename and metadata; never use it "
            "for a release"
        ),
    )
    parser.add_argument(
        "--libbpf-license-dir",
        type=_path,
        default=None,
        metavar="DIR",
        help=(
            "directory with LICENSE/COPYING notices from the verified libbpf "
            "archive/prefix. Required for static libbpf releases so the "
            "privately linked runtime carries its attribution"
        ),
    )
    parser.add_argument(
        "--libbpf-version",
        default=None,
        metavar="VERSION",
        help="libbpf version recorded in portable-runtime.json (static linkage)",
    )
    parser.add_argument(
        "--library-search-dir",
        action="append",
        default=[],
        type=_path,
        metavar="DIR",
        help=(
            "extra build-environment directory used to resolve non-glibc "
            "DT_NEEDED entries for the package-private library closure. The "
            "helper only reads files already present; it never downloads"
        ),
    )
    parser.add_argument(
        "--output-dir",
        type=_path,
        default=default_output_dir or ROOT / "dist" / "rpm",
    )
    if include_source_only:
        parser.add_argument(
            "--source-only",
            action="store_true",
            help="only emit the rpmbuild source tarball and rendered spec",
        )
    parser.set_defaults(latest_alias=True)
    parser.add_argument(
        "--no-latest-alias",
        dest="latest_alias",
        action="store_false",
        help=(
            "do not publish the stable neubox-<profile>-latest.<arch>.rpm copy next to "
            "the versioned RPM (default: publish it, so `neubox node update` "
            "has one fixed path)"
        ),
    )
    parser.add_argument(
        "--allow-external-inputs",
        action="store_true",
        help=(
            "allow non-repository info/config/unit inputs (explicit switch; "
            "not inferred from the version or release string)"
        ),
    )
    return parser


def _normalise_libbpf_mode(args: argparse.Namespace) -> None:
    """Resolve ``auto`` to the release default without touching payload files."""
    if getattr(args, "libbpf_link", "auto") == "auto":
        args.libbpf_link = "static"
    if args.libbpf_link not in {"static", "dynamic"}:
        raise SystemExit(f"unknown libbpf link mode: {args.libbpf_link}")


def _validate_args(args: argparse.Namespace) -> None:
    if not _RELEASE_PATTERN.fullmatch(args.version):
        raise SystemExit("RPM version must be path-safe and must not contain '-'")
    if not _RELEASE_PATTERN.fullmatch(args.release):
        raise SystemExit("RPM release must be path-safe and must not contain '-'")
    if platform.machine() not in {"x86_64", "aarch64"}:
        raise SystemExit(f"unsupported build architecture: {platform.machine()}")

    # Both formats default to a statically linked libbpf: the target then never
    # needs a distribution libbpf1 package, which older glibc 2.31 images do not
    # provide.  ``dynamic`` stays available for explicit development builds.
    _normalise_libbpf_mode(args)
    try:
        baseline = portable_runtime.parse_version(args.target_glibc)
        if args.target_glibcxx is not None:
            portable_runtime.parse_glibcxx_version(args.target_glibcxx)
    except portable_runtime.PortabilityError as exc:
        raise SystemExit(str(exc)) from exc
    if baseline is None:
        raise SystemExit("--target-glibc must be a major.minor version")
    args.target_glibc = portable_runtime.format_version(baseline)
    if getattr(args, "library_search_dir", None) is None:
        args.library_search_dir = []
    pinned_sqlite = frozen_sqlite_gate.expected_sqlite_version()
    requested_sqlite = getattr(args, "sqlite_version", None)
    if requested_sqlite is not None and requested_sqlite != pinned_sqlite:
        raise SystemExit(
            f"bundled SQLite version {requested_sqlite!r} does not match "
            f"the version pinned in versions.lock.json ({pinned_sqlite!r}); "
            "rebuild the SQLite prefix from the pinned archive instead of "
            "letting a cached prefix redefine the release"
        )
    args.sqlite_version = pinned_sqlite

    worker_config, runtime_config = resolve_profile(args)
    args.resolved_config = worker_config
    args.resolved_runtime_config = runtime_config

    # resolve_profile 已经保证这一对来自同一个 profile（且与 --profile 一致），
    # 这里只判断它们是不是仓库自带的模板：是就不算外部输入，不是就必须显式
    # 打开 --allow-external-inputs。
    repository_pair = {
        (profile_config(profile, "worker").resolve(),
         profile_config(profile, "runtime").resolve())
        for profile in PROFILES
    }
    repository_inputs = {
        "device info script directory": (
            args.info_dir,
            ROOT / "src" / "neu_box" / "resources" / "info",
        ),
        "systemd unit": (
            args.unit,
            ROOT / "deploy" / "systemd" / "neuboxd.service",
        ),
    }
    external_inputs = [
        description
        for description, (observed, expected) in repository_inputs.items()
        if observed.resolve() != expected.resolve()
    ]
    if (worker_config.resolve(), runtime_config.resolve()) not in repository_pair:
        external_inputs.append("Worker and runtime configuration")
    if external_inputs and not getattr(args, "allow_external_inputs", False):
        raise SystemExit(
            "production packaging requires repository-owned inputs; "
            "external inputs require the explicit --allow-external-inputs switch: "
            + ", ".join(external_inputs)
        )

    _require_dir(args.worker_bundle, "PyInstaller worker bundle")
    worker = args.worker_bundle / "neuboxd"
    _require_file(
        worker,
        "PyInstaller worker entry point",
        executable=True,
    )
    _validate_worker_elf_architecture(
        args.worker_bundle,
        worker,
    )
    worker_version = _read_component_version(worker, "PyInstaller Worker")
    _record_component_version(worker_version, args.version, "PyInstaller Worker")
    args.worker_version = worker_version
    # 真实探针结果留到 manifest 里，与迁移文件算出的 schema 一起交叉校验。
    args.worker_probe = _probe_worker(worker, _api_version())
    _require_file(args.sandbox_executable, "native sandbox", executable=True)
    _validate_native_sandbox(args.sandbox_executable)
    _require_file(args.bpf_object, "precompiled BPF object")
    if args.sandbox_executable.parent != args.bpf_object.parent:
        raise SystemExit(
            "native sandbox and device_block.o must come from the same build "
            "directory"
        )
    _validate_bpf_object(args.bpf_object)
    _require_file(args.client_executable, "Go client", executable=True)
    client_headers = _elf_headers(args.client_executable, "Go client")
    if client_headers.get("Machine") != _expected_elf_machine():
        raise SystemExit("Go client architecture does not match the RPM")
    client_version_json = _capture(
        [str(args.client_executable), "--json", "version"],
        "checking Go client version",
    )
    try:
        client_version = json.loads(client_version_json)["version"]
    except (ValueError, KeyError, TypeError) as exc:
        raise SystemExit(
            f"Go client did not return a JSON version: {client_version_json!r}"
        ) from exc
    _record_component_version(
        str(client_version), args.version, "Go client",
    )
    args.client_version = str(client_version)
    _require_dir(args.runtime_bin_dir, "OCI runtime binary directory")
    _validate_runtime_binaries(args.runtime_bin_dir)
    _validate_telemetry_binary(args.telemetry_executable)
    _require_dir(args.info_dir, "device info script directory")
    info_scripts = list(args.info_dir.glob("*_info.sh"))
    if not info_scripts:
        raise SystemExit(f"no *_info.sh scripts found in {args.info_dir}")
    _require_file(worker_config, f"Worker configuration ({args.profile})")
    _require_file(runtime_config, f"runtime configuration example ({args.profile})")
    _require_file(args.unit, "systemd unit")
    _require_dir(args.tests_bundle, "deployment acceptance suite bundle")
    _validate_deployment_tests(args.tests_bundle)
    _require_file(ROOT / "LICENSE", "license")
    _require_file(RPM_DIR / "neubox.spec", "RPM spec")

    if not external_inputs:
        repository_paths = [
            args.info_dir,
            worker_config,
            runtime_config,
            args.unit,
        ]
        repository_paths.extend(info_scripts)
        symlinks = [path for path in repository_paths if path.is_symlink()]
        if symlinks:
            raise SystemExit(
                "repository-owned packaging inputs must not be symlinks: "
                + ", ".join(str(path) for path in symlinks)
            )


def _compose_rootfs(args: argparse.Namespace, rootfs: Path) -> dict:
    """Lay out the package payload shared by the RPM and DEB builders.

    Both package formats ship exactly the same installed files.  Keeping this
    function in one place is deliberate: a DEB-only copy of the layout would
    drift from the RPM and the two packages would stop being interchangeable.
    """
    api_version = _api_version()
    _copy_tree(
        args.worker_bundle,
        rootfs / "usr" / "libexec" / "neu-box" / "neuboxd",
    )
    _copy_file(
        args.sandbox_executable,
        rootfs / "usr" / "libexec" / "neu-box" / "neu-box-sandbox",
        0o755,
    )
    _copy_file(
        args.bpf_object,
        rootfs / "usr" / "libexec" / "neu-box" / "device_block.o",
        0o644,
    )
    client = rootfs / "usr" / "local" / "bin" / "neubox"
    _copy_file(args.client_executable, client, 0o755)
    for runtime_name in RUNTIME_BINARIES + DRIVER_HANDLERS:
        _copy_file(
            args.runtime_bin_dir / runtime_name,
            rootfs / "usr" / "libexec" / "neu-box" / runtime_name,
            0o755,
        )
    _copy_file(
        args.telemetry_executable,
        rootfs / "usr" / "libexec" / "neu-box" / TELEMETRY_BINARY,
        0o755,
    )
    # 包里选中的两份默认配置：runtime.env.example 是 Go runtime 的 profile
    # 默认值，worker.env.example 是 Worker 补缺用的同一 profile 模板
    # （src/neu_box/runtime/devices.py 的 PACKAGED_WORKER_DEFAULT）。两者必须
    # 来自同一个 --profile，否则就是跨 profile 错配。
    _copy_file(
        args.resolved_runtime_config,
        rootfs / "usr" / "share" / "neu-box" / "runtime.env.example",
        0o644,
    )
    _copy_file(
        args.resolved_config,
        rootfs / "usr" / "share" / "neu-box" / "worker.env.example",
        0o644,
    )
    _copy_tree(args.info_dir, rootfs / "usr" / "share" / "neu-box" / "info")
    for script in (rootfs / "usr" / "share" / "neu-box" / "info").glob(
        "*_info.sh"
    ):
        script.chmod(0o755)
    # Host vendor driver libraries are loaded dynamically at runtime and must
    # never be bundled in the package payload.
    for root_directory in (
        rootfs / "usr" / "libexec" / "neu-box",
        rootfs / "usr" / "share" / "neu-box" / "info",
    ):
        if not root_directory.is_dir():
            continue
        for candidate in root_directory.rglob("*"):
            if not candidate.is_file():
                continue
            name = candidate.name
            if any(pattern in name for pattern in (
                "libnvidia-ml.so", "libcuda.so", "libdcmi.so",
                "libdrvdcmi.so", "libdrvdsmi",
            )):
                raise SystemExit(
                    "package payload must not bundle vendor driver library: "
                    f"{candidate.relative_to(rootfs)}"
                )
    # 实机验收套件是 PyInstaller onedir 产物（自带 pytest 与套件源码），
    # 部署机上不需要 Python 环境。
    _copy_tree(
        args.tests_bundle,
        rootfs / "usr" / "libexec" / "neu-box" / "tests",
    )
    tests_entry = (
        rootfs / "usr" / "libexec" / "neu-box" / "tests"
        / "neu-box-deployment-tests"
    )
    if tests_entry.is_file():
        tests_entry.chmod(0o755)

    # Collect the non-glibc closure privately and gate every packaged ELF on the
    # declared glibc baseline.  This runs on the composed rootfs, after the
    # PyInstaller bundles and the native helper have been copied, so it sees
    # exactly what the package ships (including libpython and extensions).
    search_dirs = [args.sandbox_executable.parent, *(args.library_search_dir or [])]
    try:
        portable = portable_runtime.assemble_portable_runtime(
            rootfs,
            machine=platform.machine(),
            target_glibc=args.target_glibc,
            target_glibcxx=args.target_glibcxx,
            libbpf_link=args.libbpf_link,
            search_dirs=search_dirs,
            allow_incompatible_glibc=getattr(
                args, "allow_incompatible_glibc", False,
            ),
            static_libbpf_license_dir=getattr(
                args, "libbpf_license_dir", None,
            ),
            static_libbpf_version=getattr(args, "libbpf_version", None),
            require_static_libbpf_licenses=args.libbpf_link == "static",
        )
    except portable_runtime.PortabilityError as exc:
        raise SystemExit(str(exc)) from exc
    args.portable = portable["portable"]
    args.private_sonames = portable["private_sonames"]
    if not args.portable:
        # A development build above the declared baseline must be visibly
        # different from a release artifact and must never refresh the stable
        # "latest" alias.
        print(
            "warning: package exceeds the declared glibc baseline; marking it "
            "as non-portable (.unportable release suffix)",
            flush=True,
        )
        args.release = portable_runtime.mark_unportable_release(args.release)
    print(
        "info: portable runtime "
        + portable_runtime.summarize_target(portable["target"])
        + f" bundled_sqlite={args.sqlite_version}"
        + f" private_libraries={len(portable['libraries'])}",
        flush=True,
    )
    try:
        frozen_sqlite_gate.verify_worker_runtime(
            rootfs / "usr" / "libexec" / "neu-box" / "neuboxd",
            expected_version=args.sqlite_version,
        )
    except frozen_sqlite_gate.GateError as exc:
        raise SystemExit(f"frozen SQLite runtime gate failed: {exc}") from exc
    _copy_file(
        args.unit,
        rootfs / "usr" / "lib" / "systemd" / "system" / "neuboxd.service",
        0o644,
    )
    _copy_file(args.resolved_config, rootfs / "etc" / "neu-box" / "worker.env", 0o640)
    migration_files = sorted(
        path.name for path in (ROOT / "src" / "neu_box" /
                               "migrations").iterdir()
        if re.fullmatch(r"[0-9]{4}_[a-z0-9_]+\.(?:sql|py)", path.name)
    )
    probe = getattr(args, "worker_probe", {}) or {}
    worker_version = getattr(args, "worker_version", "") or "unknown"
    client_version = getattr(args, "client_version", "") or "unknown"
    packaged_schema = max(
        (int(name[:4]) for name in migration_files), default=0,
    )
    probed_schema = probe.get("schema_version")
    if probed_schema != packaged_schema:
        raise SystemExit(
            "packaged Worker reports schema_version="
            f"{probed_schema!r} but this release ships migrations up to "
            f"{packaged_schema}; rebuild the Worker bundle from the current source"
        )

    manifest = {
        "component": PACKAGE_NAME,
        "package": PACKAGE_NAME,
        # 只是默认配置的选组标记；两个 profile 装的是同一份程序。
        "config_profile": args.profile,
        "bundled_components": ["worker", "client", "runtime", "telemetry"],
        # version/release 是排错用的展示信息；兼容性只看 api_version、
        # schema_version、compatibility 里列出的真实能力与 ABI。
        "version": args.version,
        "worker_version": worker_version,
        "client_version": client_version,
        "release": args.release,
        "api_version": api_version,
        "schema_version": packaged_schema,
        "migrations": migration_files,
        "compatibility": {
            "api_version": api_version,
            "schema_version": packaged_schema,
            "architecture": platform.machine(),
            "capabilities": [
                "tasks-v2",
                "sandbox-v2",
                "containers-v2",
                "node-local-maintenance",
                "driver-handler",
                "direct-driver-telemetry",
            ],
            "runtime_abi": {"oci_runtime_spec": "1.0",
                            "hook_phase": "createRuntime",
                            # 驱动处理程序协议（internal/driver）：外部可执行文件
                            # 通过 stdin/stdout 的 JSON 契约参与 OCI 上下文处理。
                            "driver_handler_protocol": 1},
        },
        "driver_handlers": {
            name: f"/usr/libexec/neu-box/{name}"
            for name in DRIVER_HANDLERS
        },
        "telemetry_collector": {
            "path": f"/usr/libexec/neu-box/{TELEMETRY_BINARY}",
            "vendors": ["nvidia", "ascend"],
            "libraries": "host-dlopen-only",
            "wrappers": {
                "nvidia": "/usr/share/neu-box/info/gpu_info.sh",
                "ascend": "/usr/share/neu-box/info/npu_info.sh",
            },
        },
        "entrypoints": {
            "client": "/usr/local/bin/neubox",
            "daemon": "/usr/libexec/neu-box/neuboxd/neuboxd",
            "node_maintenance": "__node_maintenance__",
        },
        "runtime_baseline": {
            **portable_runtime.metadata_for_manifest(portable),
            "sqlite": {
                "version": args.sqlite_version,
                "abi": "libsqlite3.so.0",
            },
        },
        "upgrade": "node-update",
    }
    manifest_path = rootfs / "usr" / "share" / "neu-box" / "manifest.json"
    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    manifest_path.write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    (rootfs / "var" / "lib" / "neu-box" / "worker").mkdir(parents=True)
    return manifest


def _compose_source(args: argparse.Namespace, topdir: Path) -> tuple[Path, Path]:
    name = f"{PACKAGE_NAME}-{args.version}"
    source_root = topdir / "source" / name
    rootfs = source_root / "rootfs"

    _compose_rootfs(args, rootfs)
    _copy_file(ROOT / "LICENSE", source_root / "LICENSE", 0o644)
    _copy_file(ROOT / "docs" / "deployment.md", source_root / "DEPLOYMENT.md", 0o644)

    sources = topdir / "SOURCES"
    specs = topdir / "SPECS"
    sources.mkdir(parents=True)
    specs.mkdir(parents=True)
    # 源档名带 profile：两个 profile 用同一个 --release 构建时，源档与 spec 都不
    # 能互相覆盖。spec 里的 Source0 用同一个文件名，%autosetup 解出来的顶层目录
    # 仍是上面的 name（= neubox-<version>），与源档文件名无关。
    archive = sources / _profile_source_name(name, args.profile, args.release)
    with archive.open("wb") as raw_archive:
        with gzip.GzipFile(
            filename="",
            mode="wb",
            fileobj=raw_archive,
            mtime=0,
        ) as compressed_archive:
            with tarfile.open(
                fileobj=compressed_archive,
                mode="w",
                format=tarfile.PAX_FORMAT,
            ) as tar:
                def normalize(member: tarfile.TarInfo) -> tarfile.TarInfo:
                    member.uid = 0
                    member.gid = 0
                    member.uname = "root"
                    member.gname = "root"
                    member.mtime = 0
                    member.pax_headers = {}
                    return member

                tar.add(source_root, arcname=name, filter=normalize)
    spec = specs / f"{PACKAGE_NAME}-{args.profile}.spec"
    # 三个宏都在生成的 spec 里固化：`--source-only` 导出的 spec 必须能脱离
    # 命令行 --define 独立 rpmbuild，否则 Ascend 的 spec 会退回缺省 nvidia 去找
    # 一份不存在的源档。
    spec.write_text(_render_spec(args), encoding="utf-8")
    return archive, spec


def _render_spec(args: argparse.Namespace) -> str:
    """Render the repository spec with the release-specific macro values.

    Everything that must also work when the generated spec is used directly
    (``--source-only``) is written into the file: version, release, profile, the
    declared glibc baseline and the list of privately shipped sonames whose
    automatic RPM dependencies/provides must be suppressed.
    """
    spec_template = (RPM_DIR / "neubox.spec").read_text(encoding="utf-8")
    baseline = getattr(args, "target_glibc", portable_runtime.DEFAULT_GLIBC_BASELINE)
    sonames = list(getattr(args, "private_sonames", []) or [])
    replacements = (
        (
            "%{!?neu_box_version:%global neu_box_version 0.0.0}",
            f"%global neu_box_version {args.version}",
        ),
        (
            "%{!?neu_box_release:%global neu_box_release 1}",
            f"%global neu_box_release {args.release}",
        ),
        (
            "%{!?neu_box_profile:%global neu_box_profile nvidia}",
            f"%global neu_box_profile {args.profile}",
        ),
        (
            "%{!?neu_box_glibc_baseline:%global neu_box_glibc_baseline "
            f"{portable_runtime.DEFAULT_GLIBC_BASELINE}}}",
            f"%global neu_box_glibc_baseline {baseline}",
        ),
        (
            "%{!?neu_box_private_sonames:%global neu_box_private_sonames "
            "__neu_box_no_private_sonames__}",
            "%global neu_box_private_sonames "
            + portable_runtime.spec_escape(
                portable_runtime.private_requires_exclude(sonames),
            ),
        ),
    )
    text = spec_template
    for placeholder, value in replacements:
        if placeholder not in text:
            raise SystemExit(f"spec template is missing macro placeholder: {placeholder}")
        text = text.replace(placeholder, value, 1)
    return text


def _profile_source_name(name: str, profile: str, release: str) -> str:
    """``neubox-<ver>`` → ``neubox-<profile>-<ver>-<release>.tar.gz``。

    与 spec 里的 ``Source0`` 逐字一致；顶层目录仍是 ``name``。
    """
    prefix = f"{PACKAGE_NAME}-"
    if not name.startswith(prefix):
        raise SystemExit(f"unexpected source name: {name}")
    return f"{prefix}{profile}-{name[len(prefix):]}-{release}.tar.gz"


def _profile_package_name(name: str, profile: str) -> str:
    """把 ``neubox-<ver>-<rel>.<arch>.rpm`` 变成 ``neubox-<profile>-...``。

    RPM Name 本身不随 profile 变（同一个软件包，不允许并装），只有发布的文件名
    带 profile，避免两个 profile 的构建互相覆盖。
    """
    prefix = f"{PACKAGE_NAME}-"
    if not name.startswith(prefix):
        raise SystemExit(f"unexpected RPM file name: {name}")
    return f"{prefix}{profile}-{name[len(prefix):]}"


def _query_rpm_package(package: Path, *arguments: str) -> str:
    return _capture(
        ["rpm", "-qp", *arguments, str(package)],
        f"querying the built RPM metadata: {package}",
    )


def _verify_rpm_metadata(package: Path, args: argparse.Namespace) -> None:
    """Reject an RPM that would advertise bundled libraries as system deps."""
    buildhost = _query_rpm_package(package, "--qf", "%{BUILDHOST}").strip()
    if buildhost != "neu-box-build":
        raise SystemExit(
            "RPM BuildHost leaks the builder hostname: "
            f"{buildhost!r} (expected 'neu-box-build')"
        )
    files = _capture(
        ["rpm", "-qpl", str(package)], "listing built RPM files",
    ).splitlines()
    private_prefix = "/usr/libexec/neu-box/lib/"
    if not any(path.startswith(private_prefix) for path in files):
        raise SystemExit("RPM does not contain the private runtime library directory")
    for path in files:
        if re.match(r"^/usr/lib(?:64)?/.*\.so", path):
            raise SystemExit(
                f"RPM installs a shared library outside the private directory: {path}"
            )
    provides = _query_rpm_package(package, "--provides").splitlines()
    requires = _query_rpm_package(package, "--requires").splitlines()
    bundled = set(getattr(args, "private_sonames", []) or [])
    for soname in bundled:
        pattern = re.compile(rf"^{re.escape(soname)}(?:\(|$)")
        for line in provides:
            if pattern.match(line.strip()):
                raise SystemExit(
                    f"RPM advertises privately bundled {soname!r} as a system "
                    f"capability: {line.strip()}"
                )
        for line in requires:
            if pattern.match(line.strip()):
                raise SystemExit(
                    f"RPM still requires system {soname!r}; it is shipped "
                    f"privately: {line.strip()}"
                )
    declared = {line.strip() for line in requires}
    expected = f"glibc >= {getattr(args, 'target_glibc', '2.31')}"
    if expected not in declared:
        raise SystemExit(
            f"RPM metadata does not declare the runtime baseline {expected!r}"
        )


def main() -> int:
    parser = _parser()
    args = parser.parse_args()
    if not args.release:
        # 直接调用本脚本时也要有默认构建标识，和 build_release.py 行为一致。
        sys.path.insert(0, str(ROOT / "deploy"))
        from buildinfo import generate_build_id

        args.release = generate_build_id()
    _validate_args(args)
    args.output_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="neu-box-rpmbuild-") as raw_temp:
        topdir = Path(raw_temp)
        for directory in ("BUILD", "BUILDROOT", "RPMS", "SRPMS", "TMP"):
            (topdir / directory).mkdir()
        archive, spec = _compose_source(args, topdir)

        if args.source_only:
            output_archive = args.output_dir / archive.name
            output_spec = args.output_dir / (
                f"{PACKAGE_NAME}-{args.profile}-{args.version}-{args.release}.spec"
            )
            _publish_file(archive, output_archive)
            _publish_file(spec, output_spec)
            return 0

        command = [
            "rpmbuild",
            "-bb",
            "--define",
            f"_topdir {topdir}",
            "--define",
            f"_tmppath {topdir / 'TMP'}",
            # A Debian-based baseline image has different rpmbuild defaults.
            # These are canonical installed locations, not host-derived ones.
            "--define",
            "_libexecdir /usr/libexec",
            "--define",
            "_unitdir /usr/lib/systemd/system",
            # Never leak the builder hostname into the RPM header.
            "--define",
            "_buildhost neu-box-build",
            "--define",
            f"neu_box_version {args.version}",
            "--define",
            f"neu_box_release {args.release}",
            "--define",
            f"neu_box_profile {args.profile}",
            "--define",
            f"neu_box_glibc_baseline {args.target_glibc}",
        ]
        command.append(str(spec))
        _run(command)

        packages = sorted((topdir / "RPMS").glob("**/*.rpm"))
        if not packages:
            raise SystemExit("rpmbuild completed without producing an RPM")
        for package in packages:
            _verify_rpm_metadata(package, args)
            # 两个 profile 的 RPM Name 都是 neubox（不可能并装），只有默认配置
            # 不同，所以产物文件名必须带上 profile，否则同版本的两个构建会互相
            # 覆盖。
            destination = args.output_dir / _profile_package_name(
                package.name, args.profile)
            _publish_file(package, destination)
            if args.latest_alias and args.portable:
                # 稳定别名：`neubox node update` 有一条固定命令，不用手抄构建
                # 号，也不会让 shell 通配符展开成多个参数。别名同样按 profile
                # 区分。真实带构建号的产物仍然保留，用于排错和复现。
                alias = args.output_dir / (
                    f"{PACKAGE_NAME}-{args.profile}-latest."
                    f"{platform.machine()}.rpm"
                )
                _publish_latest(destination, alias)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

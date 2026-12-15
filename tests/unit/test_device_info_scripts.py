"""Thin wrapper + direct-driver collector protocol and hot-replace tests.

These tests do not need GPUs, root, or vendor tools. C ABI integration tests
live in native/telemetry/telemetry_test.go and compile our own fake NVML/DCMI
shared libraries from documented ABI types.
"""

from __future__ import annotations

import ast
import importlib.util
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import struct
import subprocess
import sys

import pytest


ROOT = Path(__file__).resolve().parents[2]
GPU_SCRIPT = ROOT / "src" / "neu_box" / "resources" / "info" / "gpu_info.sh"
NPU_SCRIPT = ROOT / "src" / "neu_box" / "resources" / "info" / "npu_info.sh"
COLLECTOR_SOURCE = ROOT / "native" / "telemetry"
HOT_REPLACE = ROOT / "deploy" / "hot_replace_telemetry.py"


def _make_executable(path: Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


@pytest.fixture(scope="module")
def collector_binary(tmp_path_factory):
    if shutil.which("go") is None or (
        shutil.which("gcc") is None and shutil.which("cc") is None
    ):
        pytest.skip("Go and a C compiler are required to build the collector")
    output_dir = tmp_path_factory.mktemp("telemetry-collector")
    binary = output_dir / "neu-box-telemetry"
    environment = os.environ.copy()
    environment.update({
        "CGO_ENABLED": "1",
        "GOOS": "linux",
        "GOTOOLCHAIN": "local",
        "GOCACHE": str(output_dir / "go-cache"),
    })
    subprocess.run(
        [shutil.which("go"), "build", "-trimpath", "-buildvcs=false",
         "-o", str(binary), "."],
        cwd=str(COLLECTOR_SOURCE), env=environment, check=True,
        capture_output=True, text=True, timeout=120,
    )
    assert os.access(binary, os.X_OK)
    return binary


def _base_env(tmp_path: Path, extra=None):
    environment = os.environ.copy()
    proc = tmp_path / "proc"
    dev = tmp_path / "dev"
    sysfs = tmp_path / "sys"
    for directory in (proc, dev, sysfs):
        directory.mkdir(parents=True, exist_ok=True)
    environment.update({
        "NVIDIA_PROC_ROOT": str(proc),
        "NVIDIA_DEVICE_ROOT": str(dev),
        "NPU_DEVICE_ROOT": str(dev),
        "NEU_BOX_SYSFS_ROOT": str(sysfs),
    })
    environment.update(extra or {})
    return environment


def _run(command, environment, check=True):
    return subprocess.run(
        command, env=environment, capture_output=True, text=True,
        timeout=20, check=check,
    )


def test_wrappers_are_thin_and_never_invoke_smi_commands(tmp_path):
    calls = tmp_path / "smi-calls.txt"
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    for name in ("nvidia-smi", "npu-smi"):
        _make_executable(
            fake_bin / name,
            "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> \"$SMI_CALLS\"\nexit 9\n",
        )
    invocation = tmp_path / "collector-args.txt"
    fake_collector = tmp_path / "fake-collector"
    _make_executable(fake_collector, '''#!/bin/sh
printf '%s|%s\\n' "$1" "$*" >> "$COLLECTOR_ARGS"
if [ "$1" = "ascend" ]; then
  printf '%s\\n' '{"total":0,"idle":0,"busy_ids":[],"vendor":"ascend","devices":[]}'
else
  printf '%s\\n' '{"total":0,"idle":0,"busy_ids":[],"vendor":"nvidia","devices":[]}'
fi
''')
    environment = _base_env(tmp_path, {
        "PATH": str(fake_bin) + os.pathsep + os.environ.get("PATH", ""),
        "SMI_CALLS": str(calls),
        "COLLECTOR_ARGS": str(invocation),
        "NEU_BOX_TELEMETRY_COLLECTOR": str(fake_collector),
        "NEU_BOX_DEVICE_INFO_DETAILS": "0",
    })

    gpu = _run([str(GPU_SCRIPT)], environment)
    assert json.loads(gpu.stdout)["vendor"] == "nvidia"
    npu = _run([str(NPU_SCRIPT), "--details"], environment)
    assert json.loads(npu.stdout)["vendor"] == "ascend"
    lines = invocation.read_text(encoding="utf-8").splitlines()
    assert lines[0] == "nvidia|nvidia"
    assert lines[1] == "ascend|ascend --details"
    assert not calls.exists() or calls.read_text(encoding="utf-8") == ""


def test_real_wrappers_invoke_collector_and_preserve_exact_protocol(
        tmp_path, collector_binary):
    calls = tmp_path / "smi-calls.txt"
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    for name in ("nvidia-smi", "npu-smi"):
        _make_executable(
            fake_bin / name,
            "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> \"$SMI_CALLS\"\nexit 9\n",
        )
    missing = tmp_path / "missing-driver.so"
    environment = _base_env(tmp_path, {
        "PATH": str(fake_bin) + os.pathsep + os.environ.get("PATH", ""),
        "SMI_CALLS": str(calls),
        "NEU_BOX_TELEMETRY_COLLECTOR": str(collector_binary),
        "NEU_BOX_TELEMETRY_NVML_LIB": str(missing),
        "NEU_BOX_TELEMETRY_DCMI_LIB": str(missing),
        "NEU_BOX_DEVICE_INFO_DETAILS": "0",
    })

    for script, vendor in ((GPU_SCRIPT, "nvidia"), (NPU_SCRIPT, "ascend")):
        minimal = json.loads(_run([str(script)], environment).stdout)
        assert minimal == {"total": 0, "idle": 0, "busy_ids": []}

        environment["NEU_BOX_DEVICE_INFO_DETAILS"] = "1"
        details = json.loads(_run([str(script)], environment).stdout)
        assert details["total"] == 0
        assert details["idle"] == 0
        assert details["busy_ids"] == []
        assert details["vendor"] == vendor
        assert details["devices"] == []
        assert details["provenance"]["library"]["loaded"] is False
        attempts = details["provenance"]["library"]["attempts"]
        assert attempts and attempts[0]["error"]
        assert len(attempts[0]["error"]) <= 511
        assert details["diagnostics"]["messages"]
        environment["NEU_BOX_DEVICE_INFO_DETAILS"] = "0"
    assert not calls.exists() or calls.read_text(encoding="utf-8") == ""

    # --details works as an explicit argument too, with the same minimal/env
    # behavior (collector reads the env var as well).
    details_arg = json.loads(
        _run([str(GPU_SCRIPT), "--details"], environment).stdout)
    assert details_arg["vendor"] == "nvidia"


def test_hot_replace_installs_versioned_collector_then_switches_and_rolls_back(
        tmp_path, collector_binary):
    root = tmp_path / "root"
    info = root / "usr" / "share" / "neu-box" / "info"
    libexec = root / "usr" / "libexec" / "neu-box"
    info.mkdir(parents=True)
    libexec.mkdir(parents=True)
    old_gpu = b"#!/bin/sh\necho old-gpu\n"
    old_npu = b"#!/bin/sh\necho old-npu\n"
    old_binary = b"#!/bin/sh\necho old-collector\n"
    (info / "gpu_info.sh").write_bytes(old_gpu)
    (info / "npu_info.sh").write_bytes(old_npu)
    (info / "gpu_info.sh").chmod(0o755)
    (info / "npu_info.sh").chmod(0o751)
    (libexec / "neu-box-telemetry").write_bytes(old_binary)
    (libexec / "neu-box-telemetry").chmod(0o755)

    service_calls = tmp_path / "service-calls.txt"
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    for name in ("systemctl", "docker", "service"):
        _make_executable(
            fake_bin / name,
            "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> \"$SERVICE_CALLS\"\n",
        )
    environment = os.environ.copy()
    environment.update({
        "PATH": str(fake_bin) + os.pathsep + environment.get("PATH", ""),
        "SERVICE_CALLS": str(service_calls),
    })

    applied = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root),
        "--collector", str(collector_binary),
        "--version", "test-v1",
        "--backup-id", "backup-1",
    ], environment)
    result = json.loads(applied.stdout)
    assert result["status"] == "applied"
    assert result["restarted_service"] is False
    versioned = libexec / "telemetry" / "neu-box-telemetry-test-v1"
    assert versioned.is_file() and os.access(versioned, os.X_OK)
    assert versioned.read_bytes() == collector_binary.read_bytes()
    # Old unversioned binary was not overwritten.
    assert (libexec / "neu-box-telemetry").read_bytes() == old_binary

    for wrapper, vendor in ((info / "gpu_info.sh", "nvidia"),
                            (info / "npu_info.sh", "ascend")):
        text = wrapper.read_text(encoding="utf-8")
        assert str(versioned) in text
        assert "exec \"$COLLECTOR\" %s" % vendor in text
        assert os.access(wrapper, os.X_OK)

    # The switched wrapper actually invokes the versioned collector.
    wrapper_env = _base_env(tmp_path, {
        "NEU_BOX_TELEMETRY_NVML_LIB": str(tmp_path / "missing.so"),
        "NEU_BOX_TELEMETRY_DCMI_LIB": str(tmp_path / "missing.so"),
        "NEU_BOX_DEVICE_INFO_DETAILS": "1",
    })
    wrapper_env.pop("NEU_BOX_TELEMETRY_COLLECTOR", None)
    switched = json.loads(_run([str(info / "gpu_info.sh")], wrapper_env).stdout)
    assert switched["vendor"] == "nvidia"
    assert switched["total"] == 0

    rolled = _run([
        sys.executable, str(HOT_REPLACE), "rollback",
        "--root", str(root), "--backup-id", "backup-1",
    ], environment)
    rollback = json.loads(rolled.stdout)
    assert rollback["status"] == "rolled_back"
    assert rollback["restarted_service"] is False
    assert (info / "gpu_info.sh").read_bytes() == old_gpu
    assert (info / "npu_info.sh").read_bytes() == old_npu
    assert stat.S_IMODE((info / "gpu_info.sh").stat().st_mode) == 0o755
    assert stat.S_IMODE((info / "npu_info.sh").stat().st_mode) == 0o751
    assert (libexec / "neu-box-telemetry").read_bytes() == old_binary
    # Versioned collector remains intact for audit/forward reference.
    assert versioned.read_bytes() == collector_binary.read_bytes()
    assert not service_calls.exists() or service_calls.read_text() == ""


def test_hot_replace_rejects_bad_collector_without_touching_wrappers(tmp_path):
    root = tmp_path / "root"
    info = root / "usr" / "share" / "neu-box" / "info"
    info.mkdir(parents=True)
    old = b"#!/bin/sh\necho old\n"
    (info / "gpu_info.sh").write_bytes(old)
    (info / "npu_info.sh").write_bytes(old)
    (info / "gpu_info.sh").chmod(0o755)
    (info / "npu_info.sh").chmod(0o755)
    def assert_target_untouched():
        assert (info / "gpu_info.sh").read_bytes() == old
        assert (info / "npu_info.sh").read_bytes() == old
        assert not (root / "usr" / "libexec" / "neu-box" / "telemetry").exists()
        assert not (root / "var" / "lib" / "neu-box" / "telemetry-hot-replace").exists()

    bad = tmp_path / "not-executable"
    bad.write_bytes(b"x")
    bad.chmod(0o644)
    result = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root), "--collector", str(bad),
    ], os.environ.copy(), check=False)
    assert result.returncode != 0
    assert_target_untouched()

    # Executable non-ELF script.
    non_elf = tmp_path / "not-elf"
    non_elf.write_text("#!/bin/sh\necho neu-box-telemetry self-check ok\n")
    non_elf.chmod(0o755)
    result = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root), "--collector", str(non_elf),
    ], os.environ.copy(), check=False)
    assert result.returncode != 0
    assert_target_untouched()

    # Native ELF with wrong e_machine (always different from host arch).
    wrong_arch = tmp_path / "wrong-arch"
    header = bytearray(64)
    header[:4] = b"\x7fELF"
    header[4] = 2  # ELF64
    header[5] = 1  # little endian
    struct.pack_into("<H", header, 16, 3)    # ET_DYN
    struct.pack_into("<H", header, 18, 9999) # impossible machine
    wrong_arch.write_bytes(bytes(header))
    wrong_arch.chmod(0o755)
    result = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root), "--collector", str(wrong_arch),
    ], os.environ.copy(), check=False)
    assert result.returncode != 0
    assert "architecture" in result.stderr or "machine" in result.stderr
    assert_target_untouched()

    # Real native ELF but failed/unrecognizable --self-check (/bin/true).
    native_elf = tmp_path / "native-true"
    shutil.copy2("/bin/true", str(native_elf))
    native_elf.chmod(0o755)
    result = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root), "--collector", str(native_elf),
    ], os.environ.copy(), check=False)
    assert result.returncode != 0
    assert_target_untouched()


def test_hot_replace_self_check_is_bounded_before_target_mutation(tmp_path):
    if shutil.which("gcc") is None and shutil.which("cc") is None:
        pytest.skip("gcc required for native sleeper fixture")
    compiler = shutil.which("gcc") or shutil.which("cc")
    sleeper_c = tmp_path / "sleeper.c"
    sleeper_c.write_text(
        "#include <unistd.h>\nint main(void){sleep(30);return 0;}\n")
    sleeper = tmp_path / "sleeper"
    subprocess.run([compiler, "-O0", "-o", str(sleeper), str(sleeper_c)],
                   check=True, capture_output=True)
    spec = importlib.util.spec_from_file_location(
        "neu_box_hot_replace_test", HOT_REPLACE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module._SELF_CHECK_TIMEOUT_SECONDS = 0.25
    with pytest.raises(module.HotReplaceError, match="timed out"):
        module._check_collector(sleeper)


def test_hot_replace_shell_quotes_collector_path_literally(
        tmp_path, collector_binary):
    # Shell metacharacters/expansions in the rooted install path must remain
    # literal data when the generated wrapper assigns DEFAULT_COLLECTOR.
    root = tmp_path / "root $(touch escaped_marker) `touch escaped_marker2` $HOME"
    info = root / "usr" / "share" / "neu-box" / "info"
    libexec = root / "usr" / "libexec" / "neu-box"
    info.mkdir(parents=True)
    libexec.mkdir(parents=True)
    old = b"#!/bin/sh\necho old\n"
    (info / "gpu_info.sh").write_bytes(old)
    (info / "npu_info.sh").write_bytes(old)
    (info / "gpu_info.sh").chmod(0o755)
    (info / "npu_info.sh").chmod(0o755)
    applied = _run([
        sys.executable, str(HOT_REPLACE), "apply",
        "--root", str(root),
        "--collector", str(collector_binary),
        "--version", "shell-v1",
        "--backup-id", "shell-backup",
    ], os.environ.copy())
    assert json.loads(applied.stdout)["status"] == "applied"
    versioned = libexec / "telemetry" / "neu-box-telemetry-shell-v1"
    assert versioned.is_file()
    wrapper_text = (info / "gpu_info.sh").read_text(encoding="utf-8")
    assert "DEFAULT_COLLECTOR='" in wrapper_text
    environment = _base_env(tmp_path, {
        "NEU_BOX_TELEMETRY_NVML_LIB": str(tmp_path / "missing.so"),
        "NEU_BOX_TELEMETRY_DCMI_LIB": str(tmp_path / "missing.so"),
        "NEU_BOX_DEVICE_INFO_DETAILS": "0",
        "HOME": str(tmp_path / "fake-home"),
    })
    environment.pop("NEU_BOX_TELEMETRY_COLLECTOR", None)
    output = _run([str(info / "gpu_info.sh")], environment)
    assert json.loads(output.stdout) == {"total": 0, "idle": 0, "busy_ids": []}
    assert not (tmp_path / "escaped_marker").exists()
    assert not (tmp_path / "escaped_marker2").exists()
    assert not (Path.cwd() / "escaped_marker").exists()
    assert not (Path.cwd() / "escaped_marker2").exists()


def test_hot_replace_tool_is_python38_syntax_compatible():
    source = HOT_REPLACE.read_text(encoding="utf-8")
    ast.parse(source, filename=str(HOT_REPLACE), feature_version=(3, 8))


def test_ascend_collector_shape_stays_compatible_with_old_worker_normalization():
    """Old running Workers only load the collector JSON, not new Python code.

    The explicit physical minor is authoritative; npu_id matches it, while a
    differing vendor DCMI card id stays in the additive vendor_card_id field.
    """
    from neu_box.runtime import telemetry, vendor

    row = {
        "npu_id": 0,
        "minor": 0,
        "vendor_card_id": 7,
        "vendor_device_id": 0,
        "logic_id": 0,
        "phy_id": 0,
        "chip_id": 0,
        "pci_bus_id": "c1:00.0",
        "visible": True,
        "busy": False,
        "mapping_certain": True,
        "memory_total_mb": 32768,
        "memory_used_mb": 0,
        "utilization_percent": 0,
        "processes_known": True,
        "processes_coverage": "svm",
        "processes": [{"pid": 51000, "chip_id": 0}],
        "memory_regions": [{"kind": "hbm", "status": "known"}],
        "field_status": {"memory_total_mb": {"status": "known"}},
    }
    data = {
        "total": 1, "idle": 0, "busy_ids": [0],
        "vendor": "ascend", "devices": [row],
    }
    assert vendor._entry_minor(row) == 0
    snapshot = telemetry.collect_snapshot(
        script_data=data,
        managed=[("/dev/davinci0", "234:0")],
        reservations=[],
        proc_identity=lambda pid: {
            "pid": pid, "uid": 1000, "user": "alice",
            "user_available": True, "name": "python",
            "name_available": True, "alive": True,
        },
    )
    card = snapshot["devices"][0]
    assert card["minor"] == 0
    assert card["vendor"] == "ascend"
    assert card["pci_bus_id"] == "c1:00.0"
    assert card["mapping_certain"] is True
    assert card["memory_total_mb"] == 32768
    assert card["memory_used_mb"] == 0
    assert card["utilization_percent"] == 0
    assert card["busy"] is False
    assert card["scheduler_free"] is True
    assert card["processes_known"] is True
    assert card["processes_coverage"] == "svm"
    assert card["users"] == ["alice"]

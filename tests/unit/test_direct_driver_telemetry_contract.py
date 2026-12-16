"""Packaging/build contracts for the first-party direct-driver collector."""

from __future__ import annotations

from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"


def test_release_builds_telemetry_with_cargo_and_passes_it_to_packagers():
    source = (DEPLOY / "build_release.py").read_text(encoding="utf-8")
    assert '"cargo", "build", "--workspace", "--bins"' in source
    assert '"--locked", "--offline"' in source
    assert "neu-box-telemetry" in source
    assert "\"--telemetry-executable\"" in source


def test_rpm_and_deb_payloads_ship_collector_and_exclude_vendor_libraries():
    rpm = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    assert "TELEMETRY_BINARY = \"neu-box-telemetry\"" in rpm
    assert "def _validate_telemetry_binary" in rpm
    assert "libnvidia-ml.so" in rpm and "libdcmi.so" in rpm
    assert "rootfs / \"usr\" / \"libexec\" / \"neu-box\" / TELEMETRY_BINARY" in rpm
    assert "\"direct-driver-telemetry\"" in rpm
    assert "\"host-dlopen-only\"" in rpm

    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    assert "test -x %{buildroot}%{_libexecdir}/neu-box/neu-box-telemetry" in spec
    assert "%attr(0755,root,root) %{_libexecdir}/neu-box/neu-box-telemetry" in spec
    assert "libnvidia-ml.so" in spec and "libdcmi.so" in spec

    deb = (DEPLOY / "deb" / "build_deb.py").read_text(encoding="utf-8")
    assert "direct NVML/DCMI telemetry collector" in deb
    assert "build_rpm._compose_rootfs(args, stage)" in deb


def test_wrappers_are_thin_collector_wrappers_with_no_smi_fallback():
    for name, vendor in (("gpu_info.sh", "nvidia"), ("npu_info.sh", "ascend")):
        text = (ROOT / "src" / "neu_box" / "resources" / "info" / name).read_text(
            encoding="utf-8")
        assert "neu-box-telemetry" in text
        assert "exec \"$COLLECTOR\" %s \"$@\"" % vendor in text
        for forbidden in ("nvidia-smi", "npu-smi", "awk ", "csv", "xml"):
            assert forbidden not in text.lower()
    # Config templates still point at the same existing script paths.
    assert "NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/gpu_info.sh" in (
        DEPLOY / "config" / "nvidia" / "worker.env.example").read_text(
            encoding="utf-8")
    assert "NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/npu_info.sh" in (
        DEPLOY / "config" / "ascend" / "worker.env.example").read_text(
            encoding="utf-8")


def test_hot_replace_tool_presence_and_temp_root_only_contract():
    text = (DEPLOY / "hot_replace_telemetry.py").read_text(encoding="utf-8")
    assert "telemetry" in text and "neu-box-telemetry-%s" in text
    assert "os.replace" in text
    assert "restarted_service" in text
    assert "rollback" in text and "--root" in text
    assert "systemctl" not in text or "never restarts" in text

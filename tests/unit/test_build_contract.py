"""构建与打包契约：版本解耦、默认构建标识、维护模式只走一个程序。

这些是纯单元测试：不调用 rpmbuild、dnf、PyInstaller 或 systemctl，只校验源码
里的契约（参数默认值、清单内容、spec 的安装/提示、供应脚本里的自检）。
"""

from __future__ import annotations

import importlib.util
import json
import re
from datetime import datetime, timezone
from pathlib import Path

import pytest

from neu_box import API_VERSION


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


buildinfo = _load("neu_box_buildinfo", DEPLOY / "buildinfo.py")
build_release = _load("neu_box_build_release", DEPLOY / "build_release.py")
build_rpm = _load("neu_box_build_rpm", DEPLOY / "rpm" / "build_rpm.py")


# ── 默认构建标识 ────────────────────────────────────────────────


def test_generated_build_id_is_utc_stamped_and_rpm_safe():
    moment = datetime(2025, 3, 4, 5, 6, 7, tzinfo=timezone.utc)
    identifier = buildinfo.generate_build_id(moment)
    assert identifier.startswith("20250304T050607Z.")
    assert build_rpm._RELEASE_PATTERN.fullmatch(identifier), identifier
    assert "-" not in identifier
    # 后缀足够长，避免同秒内的随机碰撞。
    suffix = identifier.split(".", 1)[1]
    assert len(suffix) == 8 and all(c in "0123456789abcdef" for c in suffix), suffix


def test_generated_build_ids_do_not_collide_within_the_same_second():
    moment = datetime(2025, 3, 4, 5, 6, 7, tzinfo=timezone.utc)
    identifiers = {buildinfo.generate_build_id(moment) for _ in range(64)}
    # 时间戳相同，靠 32 bit 随机后缀区分。碰撞概率约 64²/2³³ ≈ 5e-7，用例
    # 不会因为随机空间太小而间歇失败。
    assert len(identifiers) == 64


def test_explicit_release_is_kept_for_reproduction():
    assert buildinfo.resolve_release("42") == "42"
    assert buildinfo.resolve_release("0.6.0.dev1").startswith("0.6.0.dev1")


def test_default_release_is_generated_not_fixed():
    assert buildinfo.resolve_release(None) != "1"
    assert buildinfo.resolve_release(None) != buildinfo.resolve_release(None)


def test_both_build_entry_points_default_to_generated_release():
    """两个入口的 --release 默认都必须留空，由同一个生成器补上。"""
    source = (DEPLOY / "build_release.py").read_text(encoding="utf-8")
    assert 'default=None' in source
    assert "resolve_release(" in source
    assert '"--release", args.release' not in source
    assert '"--release", release' in source

    rpm_source = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    assert "generate_build_id()" in rpm_source


# ── 取消版本绑定 ────────────────────────────────────────────────


def _asserts_together(source: str) -> None:
    for pattern in (
        r"worker.*version.*does not match",
        r"does not match RPM\s*Version",
        r"version != args\.version",
    ):
        assert re.search(pattern, source, re.IGNORECASE) is None, pattern


def test_build_rpm_does_not_bind_component_versions_to_rpm_version():
    source = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    _asserts_together(source)
    assert "_probe_worker(" in source, "必须探测真实的待打包 Worker"


def test_version_comparison_is_not_a_release_gate_in_rpm_spec():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    # 包格式要求的 Version/Release 仍然存在。
    assert "Version:        %{neu_box_version}" in spec
    assert "Release:        %{neu_box_release}" in spec
    # 但不再有 .dev 之类的后缀门槛。
    assert ".dev" not in spec


def test_external_inputs_gate_is_an_explicit_switch():
    source = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    assert 'args.release.endswith(".dev")' not in source
    assert "--allow-external-inputs" in source


def test_worker_probe_checks_role_api_and_maintenance_mode():
    source = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    probe = source[source.index("def _probe_worker"):source.index("def _record_component_version")]
    for marker in (
        "self-check",
        '"role"',
        "api_version",
        "node-local-maintenance",
        "maintenance_mode",
        "schema_version",
    ):
        assert marker in probe, marker
    # 只看退出码会把 /bin/true 之类当成 Worker。
    assert "returncode" not in probe


def test_no_neuboxctl_packaging_left():
    for path in (
        DEPLOY / "build_release.py",
        DEPLOY / "rpm" / "build_rpm.py",
        DEPLOY / "rpm" / "neubox.spec",
        ROOT / "pyproject.toml",
    ):
        source = path.read_text(encoding="utf-8")
        assert "neuboxctl.spec" not in source, path
        assert "neuboxctl = " not in source, path
        assert "--ctl-bundle" not in source, path
    assert not (DEPLOY / "pyinstaller" / "neuboxctl.spec").exists()


def test_rpm_spec_rejects_a_shipped_neuboxctl():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    assert "test ! -e %{buildroot}/usr/local/bin/neuboxctl" in spec
    assert "test ! -e %{buildroot}%{_libexecdir}/neu-box/bin" in spec
    assert "test ! -e %{buildroot}%{_libexecdir}/neu-box/ctl" in spec
    assert "test ! -e %{buildroot}%{_libexecdir}/neu-box/neuboxctl" in spec
    # 文件清单里也不能再列 ctl bundle 或私有软链。
    files = spec[spec.index("%files"):]
    assert "neu-box/ctl" not in files
    assert "neu-box/bin" not in files


def test_rpm_spec_user_hints_use_neubox_node():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    assert "sudo neubox node setup" in spec
    assert "sudo neubox node test" in spec
    assert "sudo neubox node pause" in spec
    assert "neubox node update" in spec
    assert "/usr/libexec/neu-box/bin/neuboxctl" not in spec


def test_rpm_pre_refuses_install_while_maintenance_child_runs():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    pre = spec[spec.index("%pre\n"):spec.index("%post")]
    # 替换 onedir 之前不能有 Python 维护子进程还在加载模块。
    assert "__node_maintenance__" in pre
    assert "pgrep" in pre
    assert "neubox node pause" in pre


def test_packaging_checks_the_rust_maintenance_entry_point():
    source = (DEPLOY / "build_release.py").read_text(encoding="utf-8")
    assert '_check_maintenance_mode(' in source
    assert '"__node_maintenance__", "self-check", "--json"' in source
    assert '"__node_maintenance__", "db", "--help"' in source


def test_daemon_has_no_public_management_subcommands():
    from neu_box import app

    parser = app._parser()
    assert parser.parse_args(["serve"]).command == "serve"
    for name in ("setup", "pause", "resume", "db", "sandbox", "test"):
        with pytest.raises(SystemExit):
            parser.parse_args([name])
    assert app.MAINTENANCE_TOKEN not in parser.format_help()


# ── 真实探针的回归 ──────────────────────────────────────────────


def _probe_with(monkeypatch, output: str):
    captured = {}

    def fake_capture(command, description, *, timeout=15):
        captured["command"] = command
        return output

    monkeypatch.setattr(build_rpm, "_capture", fake_capture)
    return captured


def test_probe_worker_accepts_a_different_business_version(monkeypatch, tmp_path):
    """/bin/true 之类的同架构可执行文件退出 0，但内容不是 Worker —— 必须拒绝。"""
    worker = tmp_path / "neuboxd"
    worker.write_text("#!/bin/sh\n", encoding="utf-8")
    _probe_with(monkeypatch, json.dumps({
        "role": "worker",
        "version": "9.9.9-not-the-rpm-version",
        "api_version": API_VERSION,
        "schema_version": 8,
        "maintenance_mode": "embedded",
        "capabilities": ["node-local-maintenance"],
    }))
    payload = build_rpm._probe_worker(worker, API_VERSION)
    assert payload["version"] == "9.9.9-not-the-rpm-version"


@pytest.mark.parametrize(
    "payload,message",
    [
        ({"role": "webui", "api_version": 2, "schema_version": 8,
          "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "role"),
        ({"role": "worker", "api_version": 1, "schema_version": 8,
          "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "api_version"),
        ({"role": "worker", "api_version": 2, "schema_version": 8,
          "maintenance_mode": "embedded", "capabilities": []}, "node-local-maintenance"),
        ({"role": "worker", "api_version": 2, "schema_version": 8,
          "maintenance_mode": "remote", "capabilities": ["node-local-maintenance"]},
         "maintenance_mode"),
        ({"role": "worker", "api_version": 2, "schema_version": 0,
          "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "schema_version"),
        ({"role": "worker", "api_version": 2, "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "integer schema_version"),
        ({"role": "worker", "api_version": 2, "schema_version": "8",
          "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "integer schema_version"),
        ({"role": "worker", "api_version": 2, "schema_version": True,
          "maintenance_mode": "embedded",
          "capabilities": ["node-local-maintenance"]}, "integer schema_version"),
    ],
)
def test_probe_worker_rejects_wrong_role_api_or_missing_maintenance(
    monkeypatch, tmp_path, payload, message,
):
    worker = tmp_path / "neuboxd"
    worker.write_text("#!/bin/sh\n", encoding="utf-8")
    _probe_with(monkeypatch, json.dumps(payload))
    with pytest.raises(SystemExit) as failure:
        build_rpm._probe_worker(worker, API_VERSION)
    assert message in str(failure.value)


def test_probe_worker_rejects_non_json_output(monkeypatch, tmp_path):
    worker = tmp_path / "neuboxd"
    worker.write_text("#!/bin/sh\n", encoding="utf-8")
    _probe_with(monkeypatch, "")
    with pytest.raises(SystemExit) as failure:
        build_rpm._probe_worker(worker, API_VERSION)
    assert "JSON" in str(failure.value)


def test_probe_invokes_the_hidden_maintenance_self_check(monkeypatch, tmp_path):
    worker = tmp_path / "neuboxd"
    worker.write_text("#!/bin/sh\n", encoding="utf-8")
    captured = _probe_with(monkeypatch, json.dumps({
        "role": "worker", "api_version": API_VERSION, "schema_version": 8,
        "maintenance_mode": "embedded",
        "capabilities": ["node-local-maintenance"],
    }))
    build_rpm._probe_worker(worker, API_VERSION)
    assert captured["command"][1:] == ["__node_maintenance__", "self-check", "--json"]


def test_latest_alias_is_a_stable_single_argument():
    """发布后有一个固定路径的包，`node update` 不必手抄构建号也不会被通配符展开。"""
    source = (DEPLOY / "rpm" / "build_rpm.py").read_text(encoding="utf-8")
    # 别名按 profile 区分：两个 profile 的包名相同（都是 neubox），只有文件名
    # 带 profile，否则同 release 的两次构建会互相覆盖。
    assert '{PACKAGE_NAME}-{args.profile}-latest.' in source or \
        "neubox-{args.profile}-latest." in source or \
        'f"{PACKAGE_NAME}-{args.profile}-latest."' in source
    assert "_publish_latest(" in source
    # 带版本号的产物仍然保留，用于排错与复现。
    assert "_profile_package_name(" in source


def test_docs_do_not_use_a_glob_that_expands_to_many_packages():
    for path in list((ROOT / "docs").glob("*.md")) + [ROOT / "README.md"]:
        text = path.read_text(encoding="utf-8")
        assert "node update ./dist/rpm/*.rpm" not in text, path
        assert "node update dist/rpm/*.rpm" not in text, path


# ── 默认驱动目标：NVIDIA ────────────────────────────────────────


def _env_values(path: Path) -> dict[str, str]:
    values = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, value = stripped.split("=", 1)
        values[key.strip()] = value.strip()
    return values


CONFIG = DEPLOY / "config"


def test_nvidia_profile_defaults():
    """nvidia profile（缺省）: NVIDIA 设备口径 + NVIDIA handler。"""
    worker = _env_values(CONFIG / "nvidia" / "worker.env.example")
    assert worker["NEU_BOX_DEVICE_FILTER"] == "nvidia[0-9]+"
    assert worker["NEU_BOX_DEVICE_INFO_SCRIPT"] == "/usr/share/neu-box/info/gpu_info.sh"
    # 空清单：官方 Container Toolkit 自己注入设备；辅助节点永不等于卡。
    assert worker["NEU_BOX_AUXILIARY_DEVICES"] == ""
    # 这两个已经是兼容 NVIDIA 的值，保持不动。
    assert worker["NEU_BOX_BPF_EXTRA_MAJORS"] == "195"
    assert worker["NEU_BOX_BPF_SHARED_DEVICES"] == "195:255"
    # Execution timeout is per request; the scheduler window defaults are
    # seconds and must stay at 5/20 minutes (not 5/20 seconds).
    assert worker["NEU_BOX_COMMAND_TIMEOUT"] == "0"
    assert worker["NEU_BOX_SCHED_WINDOW_INITIAL"] == "300"
    assert worker["NEU_BOX_SCHED_WINDOW_MAX"] == "1200"
    assert worker["NEU_BOX_SCHED_WINDOW_GROWTH"] == "1.5"
    assert worker["NEU_BOX_SCHED_WINDOW_MARGIN"] == "30"

    runtime = _env_values(CONFIG / "nvidia" / "runtime.env.example")
    assert runtime["NEU_BOX_DRIVER_HANDLER"] == (
        "/usr/libexec/neu-box/neu-box-nvidia-guard"
    )
    assert runtime["NEU_BOX_DRIVER_TIMEOUT"] == "10"
    # Ascend 的私有键不进模板，也不是 setup 的职责。
    assert "NEU_BOX_CAP_GUARD" not in runtime


def test_ascend_profile_defaults():
    """ascend profile 必须显式写全昇腾口径，不能靠引擎的 NVIDIA 默认。"""
    worker = _env_values(CONFIG / "ascend" / "worker.env.example")
    assert worker["NEU_BOX_DEVICE_FILTER"] == "davinci[0-9]+"
    assert worker["NEU_BOX_DEVICE_INFO_SCRIPT"] == (
        "/usr/share/neu-box/info/npu_info.sh"
    )
    assert worker["NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT"] == "3"
    assert worker["NEU_BOX_AUXILIARY_DEVICES"] == (
        "davinci_manager,devmm_svm,hisi_hdc"
    )
    # BPF 受管范围两个 profile 相同（旧硬编码行为等价）。
    assert worker["NEU_BOX_BPF_EXTRA_MAJORS"] == "195"
    assert worker["NEU_BOX_BPF_SHARED_DEVICES"] == "195:255"
    assert worker["NEU_BOX_COMMAND_TIMEOUT"] == "0"
    assert worker["NEU_BOX_SCHED_WINDOW_INITIAL"] == "300"
    assert worker["NEU_BOX_SCHED_WINDOW_MAX"] == "1200"
    assert worker["NEU_BOX_SCHED_WINDOW_GROWTH"] == "1.5"
    assert worker["NEU_BOX_SCHED_WINDOW_MARGIN"] == "30"

    runtime = _env_values(CONFIG / "ascend" / "runtime.env.example")
    assert runtime["NEU_BOX_DRIVER_HANDLER"] == (
        "/usr/libexec/neu-box/neu-box-ascend-guard"
    )
    assert runtime["NEU_BOX_DRIVER_TIMEOUT"] == "10"
    assert "NEU_BOX_CAP_GUARD" not in runtime


def test_profiles_only_differ_in_the_vendor_specific_keys():
    """两个 profile 是同一套程序的默认配置：不能悄悄改端口/路径/BPF。"""
    nvidia = _env_values(CONFIG / "nvidia" / "worker.env.example")
    ascend = _env_values(CONFIG / "ascend" / "worker.env.example")
    vendor_keys = {
        "NEU_BOX_DEVICE_FILTER",
        "NEU_BOX_DEVICE_INFO_SCRIPT",
        "NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT",
        "NEU_BOX_AUXILIARY_DEVICES",
    }
    assert set(nvidia) == set(ascend)
    assert {key for key in nvidia if nvidia[key] != ascend[key]} <= vendor_keys


# ── profile 选组（构建入口与 clone 前的成对校验） ────────────────


def test_profile_defaults_to_nvidia_on_both_entry_points():
    for script in (DEPLOY / "build_release.py", DEPLOY / "rpm" / "build_rpm.py"):
        source = script.read_text(encoding="utf-8")
        assert 'choices=("nvidia", "ascend")' in source or \
            'choices=PROFILES' in source, script
        assert 'default="nvidia"' in source or 'DEFAULT_PROFILE = "nvidia"' in source, script


def _build_args(**overrides):
    args = build_rpm._parser().parse_args([])
    for key, value in overrides.items():
        setattr(args, key, value)
    return args


def test_profile_selection_is_a_pair_of_files_from_one_profile():
    for profile in build_rpm.PROFILES:
        worker, runtime = build_rpm.resolve_profile(_build_args(profile=profile))
        assert worker == build_rpm.profile_config(profile, "worker")
        assert runtime == build_rpm.profile_config(profile, "runtime")


def test_mixing_profiles_is_rejected_before_composing():
    """显式给 Worker 与 runtime 默认文件时，混搭两个 profile 必须直接失败。"""
    args = _build_args(
        profile="nvidia",
        config=build_rpm.profile_config("nvidia", "worker"),
        runtime_config=build_rpm.profile_config("ascend", "runtime"),
    )
    with pytest.raises(SystemExit, match="different profiles|same profile"):
        build_rpm.resolve_profile(args)

    # 仓库模板 + 站点文件同样拒绝（跨来源混搭）。
    args = _build_args(
        profile="nvidia",
        config=build_rpm.profile_config("nvidia", "worker"),
        runtime_config=DEPLOY / "config" / "nvidia" / "worker.env.example",
    )
    with pytest.raises(SystemExit):
        build_rpm.resolve_profile(args)

    # 只给一个也不行：无法保证成对。
    args = _build_args(profile="nvidia", config=build_rpm.profile_config("nvidia", "worker"))
    with pytest.raises(SystemExit, match="together"):
        build_rpm.resolve_profile(args)


def test_explicit_profile_label_must_match_the_given_files():
    args = _build_args(
        profile="nvidia",
        config=build_rpm.profile_config("ascend", "worker"),
        runtime_config=build_rpm.profile_config("ascend", "runtime"),
    )
    with pytest.raises(SystemExit, match="does not match"):
        build_rpm.resolve_profile(args)


def test_same_release_two_profiles_do_not_overwrite_each_other():
    """同一 --release 打两个 profile：源档、spec 与 RPM 文件名都要区分。"""
    source_names = {
        build_rpm._profile_source_name("neubox-0.6.0", profile, "RELEASE")
        for profile in build_rpm.PROFILES
    }
    assert len(source_names) == len(build_rpm.PROFILES)
    assert source_names == {
        "neubox-nvidia-0.6.0-RELEASE.tar.gz",
        "neubox-ascend-0.6.0-RELEASE.tar.gz",
    }

    package_names = {
        build_rpm._profile_package_name("neubox-0.6.0-RELEASE.aarch64.rpm", profile)
        for profile in build_rpm.PROFILES
    }
    assert package_names == {
        "neubox-nvidia-0.6.0-RELEASE.aarch64.rpm",
        "neubox-ascend-0.6.0-RELEASE.aarch64.rpm",
    }


def test_spec_source0_matches_the_profile_source_archive():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    # Source0 与 _compose_source 生成的文件名必须逐字一致，否则 rpmbuild 找不到源档。
    assert "Source0:        %{name}-%{neu_box_profile}-%{version}-%{release}.tar.gz" in spec
    # 解包后的顶层目录仍是 %{name}-%{version}（%autosetup 用它）。
    assert "%setup" not in spec  # 用的是 %autosetup
    assert "%autosetup -p1" in spec


# ── 驱动处理程序（driver handler）打包契约 ──────────────────────


def test_rpm_packages_and_verifies_both_handlers():
    spec = (DEPLOY / "rpm" / "neubox.spec").read_text(encoding="utf-8")
    files = spec[spec.index("%files"):]
    for name in ("neu-box-ascend-guard", "neu-box-nvidia-guard"):
        assert f"%attr(0755,root,root) %{{_libexecdir}}/neu-box/{name}" in files, name
        # 安装期自检：文件必须真的存在且可执行。
        assert f"test -x %{{buildroot}}%{{_libexecdir}}/neu-box/{name}" in spec, name
        # 私有目录之外不能出现（它们是内部组件，不是用户命令）。
        assert f"test ! -e %{{buildroot}}/usr/local/bin/{name}" in spec, name


@pytest.mark.parametrize("handler", ["neu-box-ascend-guard", "neu-box-nvidia-guard"])
@pytest.mark.parametrize("broken", ["missing", "not-executable", "bad-protocol", "wrong-architecture"])
def test_runtime_validation_rejects_unusable_handlers(monkeypatch, tmp_path, handler, broken):
    for name in ("neu-box-runtime", "neu-box-hook", "neu-box-ascend-guard", "neu-box-nvidia-guard"):
        binary = tmp_path / name
        binary.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        binary.chmod(0o755)
    target = tmp_path / handler
    machine = build_rpm._expected_elf_machine()
    monkeypatch.setattr(build_rpm, "_elf_headers", lambda path, _label: {
        "Machine": "wrong" if broken == "wrong-architecture" and path == target else machine,
    })
    if broken == "missing":
        target.unlink()
    elif broken == "not-executable":
        target.chmod(0o644)
    elif broken == "bad-protocol":
        target.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")

    with pytest.raises(SystemExit, match=handler):
        build_rpm._validate_runtime_binaries(tmp_path)

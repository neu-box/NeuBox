"""Debian 打包契约：payload 复用、conffiles、维护脚本边界与链接模式。

这些是纯单元测试：不调用 dpkg-deb、apt、systemctl 或 PyInstaller。真正的包
结构由本机/容器构建后的 ``dpkg-deb -I/-c`` 验证。
"""

from __future__ import annotations

import argparse
import importlib.util
import shutil
import subprocess
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"
DEB = DEPLOY / "deb"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


build_deb = _load("neu_box_build_deb", DEB / "build_deb.py")
build_release_source = (DEPLOY / "build_release.py").read_text(encoding="utf-8")
maintainer = DEB / "maintainer"


def _args(**overrides):
    values = {
        "version": "0.5.0",
        "release": "20261202T010203Z.abcd1234",
        "profile": "nvidia",
        "libbpf_link": "static",
        "target_glibc": "2.31",
        "portable": True,
    }
    values.update(overrides)
    return argparse.Namespace(**values)


def test_debian_architecture_matches_dpkg_names():
    assert set(build_deb.DEB_ARCHITECTURES.values()) == {"amd64", "arm64"}
    assert build_deb._deb_architecture() in {"amd64", "arm64"}


def test_version_and_release_are_passed_through_without_manual_binding():
    args = _args()
    build_deb._validate_debian_version(args)
    assert f"{args.version}-{args.release}" in (
        "0.5.0-20261202T010203Z.abcd1234"
    )
    # Debian 的 Version 就是 upstream-revision，不要求用户额外提供版本号。
    with pytest.raises(SystemExit):
        build_deb._validate_debian_version(_args(version="v0.5"))


def test_static_control_does_not_depend_on_libbpf1(tmp_path):
    stage = tmp_path / "stage"
    (stage / "usr" / "bin").mkdir(parents=True)
    (stage / "usr" / "bin" / "neuboxd").write_bytes(b"x")
    build_deb._write_control(_args(libbpf_link="static"), stage, architecture="amd64")
    control = (stage / "DEBIAN" / "control").read_text(encoding="utf-8")
    assert "Package: neubox\n" in control
    assert "Architecture: amd64\n" in control
    assert "Version: 0.5.0-20261202T010203Z.abcd1234\n" in control
    assert "libbpf1" not in control.split("Description:", 1)[0]
    assert "libc6 (>= 2.31)" in control
    assert "systemd" in control
    # The non-glibc closure travels privately; those system packages are no
    # longer install/runtime requirements.
    for bundled in ("libelf1", "libzstd1", "zlib1g", "libstdc++6", "libgcc-s1"):
        assert bundled not in control.split("Description:", 1)[0], bundled
    assert "X-Neu-Box-Glibc-Baseline: 2.31" in control
    assert "X-Neu-Box-Portable: yes" in control
    assert "X-Neu-Box-Private-Libraries: /usr/libexec/neu-box/lib" in control


def test_dynamic_control_declares_libbpf1(tmp_path):
    stage = tmp_path / "stage"
    (stage / "usr" / "bin").mkdir(parents=True)
    (stage / "usr" / "bin" / "neuboxd").write_bytes(b"x")
    build_deb._write_control(_args(libbpf_link="dynamic"), stage, architecture="arm64")
    control = (stage / "DEBIAN" / "control").read_text(encoding="utf-8")
    assert "Architecture: arm64\n" in control
    assert "libbpf1 (>= 1:1.0.0)" in control


def test_unportable_development_package_is_marked(tmp_path):
    stage = tmp_path / "stage"
    (stage / "usr" / "bin").mkdir(parents=True)
    (stage / "usr" / "bin" / "neuboxd").write_bytes(b"x")
    build_deb._write_control(
        _args(portable=False), stage, architecture="amd64",
    )
    control = (stage / "DEBIAN" / "control").read_text(encoding="utf-8")
    assert "X-Neu-Box-Portable: no" in control


def test_conffiles_and_maintainer_scripts_are_installed(tmp_path):
    stage = tmp_path / "stage"
    build_deb._write_maintainer_scripts(stage)
    conffiles = (stage / "DEBIAN" / "conffiles").read_text(encoding="utf-8")
    assert conffiles == "/etc/neu-box/worker.env\n"
    for name in ("preinst", "postinst", "prerm", "postrm"):
        path = stage / "DEBIAN" / name
        assert path.is_file()
        assert path.stat().st_mode & 0o111


def test_preinst_refuses_live_worker_legacy_unit_and_maintenance_child():
    script = (maintainer / "preinst").read_text(encoding="utf-8")
    assert "neuboxd.service" in script
    assert "neu-box-worker.service" in script
    assert "is-active" in script
    assert "is-enabled" in script
    assert "__node_maintenance__" in script
    assert "sudo neubox node pause" in script
    assert "/opt/neu-box/current" in script
    assert 'if [ "${1:-}" = "install" ]' in script
    assert "exit 1" in script
    # 安装脚本不能启动服务或改 Docker。
    assert "systemctl start" not in script
    assert "systemctl enable" not in script
    assert "daemon.json" not in script


def test_prerm_only_runs_uninstall_checks_on_final_remove():
    script = (maintainer / "prerm").read_text(encoding="utf-8")
    assert '[ "${1:-}" = "remove" ] || exit 0' in script
    # Docker 引用/活服务/维护子进程检查必须排在最终 remove 守卫之后。
    guard = script.index('[ "${1:-}" = "remove" ] || exit 0')
    assert script.index('"neu-box-runtime"') > guard
    assert "maintenance_child_running" in script[guard:]
    assert "is-active" in script
    # 脚本没有 upgrade 分支：普通 upgrade 不会进入卸载检查。
    assert "upgrade)" not in script


def test_postinst_never_starts_or_enables_the_worker():
    script = (maintainer / "postinst").read_text(encoding="utf-8")
    assert "systemctl daemon-reload" in script
    assert "systemctl start" not in script
    assert "systemctl enable" not in script
    assert "neubox node setup" in script
    # 安装器不碰 Docker 配置；这是 setup 的职责。
    assert "daemon.json" not in script


def test_postrm_never_removes_database_logs_or_site_config():
    script = (maintainer / "postrm").read_text(encoding="utf-8")
    for forbidden in (
        "rm -rf /var/lib/neu-box",
        "rm -rf /var/log/neu-box",
        "rm -rf /etc/neu-box",
    ):
        assert forbidden not in script
    assert "/var/lib/neu-box/worker" in script
    assert "/etc/neu-box/worker.env" in script


def test_package_names_are_profile_scoped_and_dpkg_style():
    versioned, latest = build_deb._package_names(_args(), "amd64")
    assert versioned == (
        "neubox-nvidia_0.5.0-20261202T010203Z.abcd1234_amd64.deb"
    )
    assert latest == "neubox-nvidia-latest_amd64.deb"
    ascend, _ = build_deb._package_names(_args(profile="ascend"), "arm64")
    assert ascend.startswith("neubox-ascend_")


def test_build_release_has_explicit_format_and_link_modes():
    assert 'choices=("rpm", "deb")' in build_release_source
    assert 'default="rpm"' in build_release_source
    assert 'choices=("auto", "dynamic", "static")' in build_release_source
    assert 'default="static"' in build_release_source
    assert '--target-glibc' in build_release_source
    assert 'default="2.31"' in build_release_source
    assert '--allow-incompatible-glibc' in build_release_source
    assert "deploy\" / args.format / (" in build_release_source
    assert '"build_rpm.py" if args.format == "rpm" else "build_deb.py"' in build_release_source
    assert '"--libbpf-static-lib"' in build_release_source
    assert '"--libbpf-uapi-dir"' in build_release_source
    assert '"--libbpf-link", libbpf_mode' in build_release_source
    assert "LIBBPF_STATIC_LIB=" in build_release_source
    assert "NEU_BOX_LIBBPF_UAPI_DIR" in build_release_source


def test_makefile_static_libbpf_is_opt_in_and_keeps_dynamic_default():
    makefile = (ROOT / "native" / "sandbox" / "Makefile").read_text(encoding="utf-8")
    assert "LIBBPF_STATIC_LIB ?=" in makefile
    assert "ifneq ($(strip $(LIBBPF_STATIC_LIB)),)" in makefile
    assert "--libs --static libbpf" in makefile
    assert "sed 's/-lbpf//g'" in makefile
    # 默认分支仍是原来的动态链接。
    assert "$(shell $(PKG_CONFIG) --libs libbpf 2>/dev/null)" in makefile
    # The packaged helper resolves private libraries beside itself; this is a
    # link flag only and never sets LD_LIBRARY_PATH.
    assert "SANDBOX_RUNPATH ?= $$ORIGIN/lib" in makefile
    assert "-Wl,-rpath,'$(SANDBOX_RUNPATH)'" in makefile
    assert "export LD_LIBRARY_PATH" not in makefile


def test_deb_payload_is_composed_from_the_shared_rpm_rootfs():
    source = (DEB / "build_deb.py").read_text(encoding="utf-8")
    assert "build_rpm._compose_rootfs(args, stage)" in source
    assert "build_rpm._validate_args(args)" in source
    # 不复制整套 RPM 打包逻辑：DEB 只加 control/conffiles/维护脚本。
    assert "def _compose_rootfs" not in source
    assert "neubox.spec" not in source


def _tiny_deb(tmp_path: Path, *, depends: str, portable: str = "yes") -> Path:
    stage = tmp_path / "deb-stage"
    (stage / "DEBIAN").mkdir(parents=True)
    (stage / "DEBIAN" / "control").write_text(
        "Package: neubox\n"
        "Version: 0.5.0-20261202T010203Z.abcd1234\n"
        "Architecture: amd64\n"
        "Maintainer: Neu Box contributors <noreply@neu-box.local>\n"
        f"Depends: {depends}\n"
        f"X-Neu-Box-Portable: {portable}\n"
        "Description: tiny metadata verifier fixture\n",
        encoding="utf-8",
    )
    for relative in (
        "usr/libexec/neu-box/lib/libz.so.1",
        "usr/share/neu-box/portable-runtime.json",
    ):
        path = stage / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"fixture\n")
    package = tmp_path / "neubox.deb"
    subprocess.run(
        [
            "dpkg-deb", "--build", "--root-owner-group",
            str(stage), str(package),
        ],
        check=True, capture_output=True, text=True,
    )
    return package


@pytest.mark.skipif(
    shutil.which("dpkg-deb") is None, reason="dpkg-deb is not installed",
)
def test_verify_deb_metadata_accepts_real_dpkg_control_output(tmp_path):
    package = _tiny_deb(
        tmp_path, depends="libc6 (>= 2.31), systemd",
    )
    # This is the real multi-field/prefix behavior seen on the build image.
    build_deb._verify_deb_metadata(package, _args())
    # Field access itself must tolerate both bare and "Field:" shapes.
    assert build_deb._deb_control_field(package, "Depends") == (
        "libc6 (>= 2.31), systemd"
    )
    assert build_deb._deb_control_field(
        package, "X-Neu-Box-Portable",
    ) == "yes"


@pytest.mark.skipif(
    shutil.which("dpkg-deb") is None, reason="dpkg-deb is not installed",
)
def test_verify_deb_metadata_rejects_real_wrong_depends(tmp_path):
    package = _tiny_deb(
        tmp_path, depends="libc6 (>= 2.31), libelf1, systemd",
    )
    with pytest.raises(SystemExit, match="Depends"):
        build_deb._verify_deb_metadata(package, _args())


@pytest.mark.skipif(
    shutil.which("dpkg-deb") is None, reason="dpkg-deb is not installed",
)
def test_verify_deb_metadata_reads_real_portable_marker(tmp_path):
    package = _tiny_deb(
        tmp_path, depends="libc6 (>= 2.31), systemd", portable="no",
    )
    with pytest.raises(SystemExit, match="portability marker"):
        build_deb._verify_deb_metadata(package, _args(portable=True))
    build_deb._verify_deb_metadata(package, _args(portable=False))


@pytest.mark.skipif(
    shutil.which("dpkg-deb") is None, reason="dpkg-deb is not installed",
)
def test_verify_deb_metadata_accepts_real_dependency_version_epochs(tmp_path):
    depends = "libbpf1 (>= 1:1.0.0), libc6 (>= 2.31), systemd"
    package = _tiny_deb(tmp_path, depends=depends)
    assert build_deb._deb_control_field(package, "Depends") == depends
    build_deb._verify_deb_metadata(package, _args(libbpf_link="dynamic"))

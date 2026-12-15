"""Portable packaging contract: glibc baseline, private closure, RUNPATH, metadata.

The tests use real tiny ELF fixtures compiled from first-party C sources where
practical, so symbol-version/RUNPATH/closure checks exercise the dynamic loader
and readelf instead of mirroring strings.  Tests that need ``patchelf`` skip
when it is not installed; the release container installs it.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
DEPLOY = ROOT / "deploy"
CONTAINER = DEPLOY / "container"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


portable = _load("neu_box_portable_runtime", DEPLOY / "portable_runtime.py")
build_rpm = _load("neu_box_build_rpm", DEPLOY / "rpm" / "build_rpm.py")
build_deb = _load("neu_box_build_deb", DEPLOY / "deb" / "build_deb.py")
build_release = _load("neu_box_build_release", DEPLOY / "build_release.py")
inputs = _load(
    "neu_box_portable_inputs", CONTAINER / "portable_inputs.py",
)

requires_cc = pytest.mark.skipif(
    shutil.which("gcc") is None, reason="gcc is not installed",
)
requires_patchelf = pytest.mark.skipif(
    shutil.which("patchelf") is None, reason="patchelf is not installed",
)
requires_readelf = pytest.mark.skipif(
    shutil.which("readelf") is None, reason="readelf is not installed",
)


# ── pure helpers ───────────────────────────────────────────────────────────


def test_version_parsing_and_glibc_family_classification():
    assert portable.parse_version("2.31") == (2, 31)
    assert portable.parse_version((3, 4, 28)) == (3, 4, 28)
    with pytest.raises(portable.PortabilityError):
        portable.parse_version("2")
    assert portable.parse_symbol_version("GLIBC_2.2.5") == (2, 2, 5)
    assert portable.parse_symbol_version("GLIBCXX_3.4.30") == (3, 4, 30)

    for name in (
        "libc.so.6", "libm.so.6", "libpthread.so.0", "libdl.so.2",
        "libresolv.so.2", "libnss_files.so.2", "ld-linux-aarch64.so.1",
        "ld64.so.2", "linux-vdso.so.1",
    ):
        assert portable.glibc_family(name), name
    for name in (
        "libstdc++.so.6", "libgcc_s.so.1", "libelf.so.1", "libzstd.so.1",
        "libz.so.1", "libpython3.11.so.1.0", "libcrypto.so.3",
    ):
        assert not portable.glibc_family(name), name


def test_private_soname_requires_exclude_is_escaped_for_rpm_spec():
    regex = portable.private_requires_exclude(
        ["libz.so.1", "libstdc++.so.6"],
    )
    assert regex == r"^(libz\.so\.1|libstdc\+\+\.so\.6)(\(|$)"
    # rpm spec files unescape doubled backslashes; simulate that round trip.
    spec_value = portable.spec_escape(regex).replace("\\\\", "\\")
    assert spec_value == regex
    assert re.match(spec_value, "libz.so.1()(64bit)")
    assert re.match(spec_value, "libz.so.1(GLIBC_2.17)(64bit)")
    assert not re.match(spec_value, "libzip.so.5()(64bit)")


def test_unportable_marker_is_idempotent():
    assert portable.mark_unportable_release("42") == "42.unportable"
    assert portable.mark_unportable_release("42.unportable") == "42.unportable"


def test_closure_helper_never_downloads_anything():
    source = (DEPLOY / "portable_runtime.py").read_text(encoding="utf-8")
    for forbidden in (
        "urllib", "requests", "urlopen", "curl ", "wget ", "http://",
        "https://",
    ):
        assert forbidden not in source, forbidden


# ── build options ──────────────────────────────────────────────────────────


def test_build_release_defaults_to_static_libbpf_and_glibc_231():
    args = build_release._parser().parse_args([])
    assert args.format == "rpm"
    assert args.libbpf == "static"
    assert args.target_glibc == "2.31"
    assert args.allow_incompatible_glibc is False
    assert args.library_search_dir == []

    explicit = build_release._parser().parse_args([
        "--format", "deb", "--libbpf", "dynamic",
        "--target-glibc", "2.34", "--allow-incompatible-glibc",
    ])
    assert explicit.format == "deb"
    assert explicit.libbpf == "dynamic"
    assert explicit.target_glibc == "2.34"
    assert explicit.allow_incompatible_glibc is True


def test_deb_build_defaults_to_static_libbpf_and_gates_the_baseline():
    args = build_deb._parser().parse_args([])
    assert args.libbpf_link == "static"
    assert args.target_glibc == "2.31"
    assert build_deb._depends(args) == (
        "libc6 (>= 2.31)",
        "systemd",
    )
    dynamic = build_deb._parser().parse_args(["--libbpf-link", "dynamic"])
    assert build_deb._depends(dynamic)[0] == "libbpf1 (>= 1:1.0.0)"


def test_rpm_build_resolves_auto_to_static():
    # Isolation: the normalization must not read preexisting build/release
    # payloads (a host-built glibc 2.38 bundle must not affect this result).
    args = build_rpm._parser().parse_args([])
    assert args.libbpf_link == "auto"
    build_rpm._normalise_libbpf_mode(args)
    assert args.libbpf_link == "static"
    assert build_rpm._parser().parse_args(
        ["--libbpf-link", "dynamic"],
    ).libbpf_link == "dynamic"
    # And the shared argument validator still exposes the release default.
    assert build_rpm._parser().parse_args([]).target_glibc == "2.31"


# ── RPM/DEB metadata ───────────────────────────────────────────────────────


def _spec_args(**overrides):
    values = {
        "version": "0.5.0",
        "release": "20261202T010203Z.abcd1234",
        "profile": "nvidia",
        "target_glibc": "2.31",
        "libbpf_link": "static",
        "portable": True,
        "private_sonames": ["libz.so.1", "libstdc++.so.6"],
    }
    values.update(overrides)
    import argparse

    return argparse.Namespace(**values)


def test_rendered_spec_declares_baseline_canonical_paths_and_private_libs():
    spec = build_rpm._render_spec(_spec_args())
    assert "%{!?neu_box_version" not in spec
    assert "%global neu_box_version 0.5.0" in spec
    assert "%global neu_box_glibc_baseline 2.31" in spec
    assert "Requires:       glibc >= %{neu_box_glibc_baseline}" in spec
    assert "%global _libexecdir /usr/libexec" in spec
    assert "%global _unitdir /usr/lib/systemd/system" in spec
    assert "%global _buildhost neu-box-build" in spec
    assert "%attr(0644,root,root) %{_libexecdir}/neu-box/lib/*" in spec
    assert "%{_datadir}/neu-box/licenses/*" in spec
    assert "libz\\\\.so\\\\.1" in spec
    assert "__neu_box_no_private_sonames__" not in spec


def test_rendered_spec_parses_and_expands_canonical_paths(tmp_path):
    if shutil.which("rpmspec") is None:
        pytest.skip("rpmspec is not installed")
    source = build_rpm._render_spec(_spec_args())
    path = tmp_path / "neubox.spec"
    path.write_text(source, encoding="utf-8")
    result = subprocess.run(
        ["rpmspec", "-P", str(path)],
        capture_output=True, text=True, env={**os.environ, "LC_ALL": "C"},
    )
    assert result.returncode == 0, result.stderr
    parsed = result.stdout
    assert "Requires:       glibc >= 2.31" in parsed
    assert "/usr/libexec/neu-box/lib/*" in parsed
    assert "/usr/lib/systemd/system/neuboxd.service" in parsed
    assert "%{_libexecdir}" not in parsed


def _rpm_query(monkeypatch, *, provides="neuboxd = 0.5.0-20261202T010203Z.abcd1234",
               requires=("libc.so.6(GLIBC_2.17)(64bit)",
                         "glibc >= 2.31", "systemd"),
               buildhost="neu-box-build",
               files=("/usr/local/bin/neubox",
                      "/usr/libexec/neu-box/lib/libz.so.1",
                      "/usr/libexec/neu-box/portable-runtime.json")):
    def fake_capture(command, description, *, timeout=15):
        joined = " ".join(command)
        if "--qf" in command:
            return buildhost + "\n"
        if "-qpl" in command:
            return "\n".join(files) + "\n"
        if "--provides" in command:
            return provides + "\n"
        if "--requires" in command:
            return "\n".join(requires) + "\n"
        raise AssertionError(joined)

    monkeypatch.setattr(build_rpm, "_capture", fake_capture)
    args = _spec_args()
    return args


def test_rpm_metadata_verifier_accepts_a_portable_package(monkeypatch, tmp_path):
    args = _rpm_query(monkeypatch)
    build_rpm._verify_rpm_metadata(tmp_path / "neubox.rpm", args)


@pytest.mark.parametrize(
    "overrides,message",
    [
        ({"buildhost": "builder.example"}, "BuildHost"),
        ({"provides": "libz.so.1()(64bit)"}, "system capability"),
        ({"requires": ("libz.so.1()(64bit)", "glibc >= 2.31")},
         "requires system"),
        ({"files": ("/usr/libexec/neu-box/lib/libz.so.1",
                    "/usr/lib64/libz.so.1")}, "outside the private"),
        ({"files": ("/usr/local/bin/neubox",)}, "private runtime library"),
        ({"requires": ("systemd",)}, "runtime baseline"),
    ],
)
def test_rpm_metadata_verifier_rejects_leaks_and_missing_baseline(
    monkeypatch, tmp_path, overrides, message,
):
    args = _rpm_query(monkeypatch, **overrides)
    with pytest.raises(SystemExit) as failure:
        build_rpm._verify_rpm_metadata(tmp_path / "neubox.rpm", args)
    assert message in str(failure.value)


def _deb_query(monkeypatch, *, depends="libc6 (>= 2.31), systemd",
               portable="yes", files=(
                   "./usr/libexec/neu-box/lib/libz.so.1",
                   "./usr/share/neu-box/portable-runtime.json",
               )):
    def fake_capture(command, description, *, timeout=15):
        if "-f" in command:
            # The verifier queries one control field at a time.
            field = command[-1]
            if field == "Depends":
                return depends + "\n"
            if field == "X-Neu-Box-Portable":
                return portable + "\n"
            raise AssertionError(field)
        if "-c" in command:
            return "\n".join(files) + "\n"
        raise AssertionError(" ".join(command))

    # build_deb imports build_rpm under its own module name; patch the copy it
    # actually calls rather than the test's separately loaded module object.
    monkeypatch.setattr(build_deb.build_rpm, "_capture", fake_capture)
    monkeypatch.setattr(build_deb.shutil, "which", lambda name: "/usr/bin/" + name)
    return _spec_args()


def test_deb_metadata_verifier_accepts_the_portable_baseline(
    monkeypatch, tmp_path,
):
    args = _deb_query(monkeypatch)
    build_deb._verify_deb_metadata(tmp_path / "neubox.deb", args)


@pytest.mark.parametrize(
    "overrides,message",
    [
        ({"depends": "libc6 (>= 2.31), libelf1, systemd"}, "Depends"),
        ({"portable": "no"}, "portability marker"),
        ({"files": ("./usr/libexec/neu-box/lib/libz.so.1",
                    "./usr/share/neu-box/portable-runtime.json",
                    "./usr/lib/x86_64-linux-gnu/libz.so.1")},
         "outside the private"),
        ({"files": ("./usr/share/neu-box/portable-runtime.json",)},
         "private runtime library"),
        ({"files": ("./usr/libexec/neu-box/lib/libz.so.1",)},
         "portable-runtime.json"),
    ],
)
def test_deb_metadata_verifier_rejects_wrong_depends_and_layout(
    monkeypatch, tmp_path, overrides, message,
):
    args = _deb_query(monkeypatch, **overrides)
    with pytest.raises(SystemExit) as failure:
        build_deb._verify_deb_metadata(tmp_path / "neubox.deb", args)
    assert message in str(failure.value)


# ── synthetic ELF validation ───────────────────────────────────────────────


def _elf(path: Path, *, needed=(), runpath=(), glibc=(), glibcxx=(),
         soname=None, machine=None, relr=False):
    return portable.ElfInfo(
        path=path,
        elf_class="ELF64",
        data="2's complement, little endian",
        machine=machine or portable.expected_machine(),
        elf_type="DYN (Position-Independent Executable file)",
        soname=soname,
        needed=tuple(needed),
        runpath=tuple(runpath),
        rpath=(),
        glibc_versions=frozenset(glibc),
        glibcxx_versions=frozenset(glibcxx),
        relr=relr,
    )


def _validate(rootfs: Path, elfs, **overrides):
    arguments = {
        "expected_machine": portable.expected_machine(),
        "baseline": (2, 31),
        "glibcxx_baseline": None,
        "libbpf_link": "static",
        "allow_system_libraries": (),
        "native_dir": rootfs / portable.PRIVATE_LIBRARY_DIR,
        "private_dirs": [rootfs / portable.PRIVATE_LIBRARY_DIR],
    }
    arguments.update(overrides)
    return portable._validate(rootfs, elfs, **arguments)


def test_symbol_version_gate_rejects_private_libpython(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    libpython = (
        tmp_path / "usr/libexec/neu-box/neuboxd/_internal"
        / "libpython3.11.so.1.0"
    )
    libpython.parent.mkdir(parents=True)
    libpython.write_bytes(b"x")
    report = _validate(tmp_path, [
        _elf(sandbox, needed=("libc.so.6",)),
        _elf(libpython, glibc=("GLIBC_2.17", "GLIBC_2.38"),
             needed=("libc.so.6",)),
    ])
    assert report["fatal"] == []
    assert any(
        "libpython3.11.so.1.0" in problem and "GLIBC_2.38" in problem
        for problem in report["incompatible"]
    ), report


def test_dt_relr_is_rejected_below_glibc_236(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    report = _validate(tmp_path, [_elf(sandbox, relr=True)])
    assert any("DT_RELR" in problem for problem in report["incompatible"])


def test_glibc_loader_is_never_bundled(tmp_path):
    private = tmp_path / portable.PRIVATE_LIBRARY_DIR
    private.mkdir(parents=True)
    (private / "libc.so.6").write_bytes(b"not really libc")
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True, exist_ok=True)
    sandbox.write_bytes(b"x")
    report = _validate(
        tmp_path,
        [_elf(sandbox)],
        private_dirs=[private],
    )
    assert any("glibc/loader" in problem for problem in report["fatal"]), report


def test_missing_dependency_closure_is_fatal(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    report = _validate(tmp_path, [
        _elf(sandbox, needed=("libelf.so.1",), runpath=("$ORIGIN/lib",)),
    ])
    assert any(
        "missing dependency closure for 'libelf.so.1'" in problem
        for problem in report["fatal"]
    ), report


def test_dependency_must_be_reachable_from_the_elf_runpath(tmp_path):
    private = tmp_path / portable.PRIVATE_LIBRARY_DIR
    private.mkdir(parents=True)
    (private / "libelf.so.1").write_bytes(b"x")
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True, exist_ok=True)
    sandbox.write_bytes(b"x")
    # Library exists in the private dir, but this ELF's RUNPATH does not cover it.
    report = _validate(
        tmp_path,
        [_elf(sandbox, needed=("libelf.so.1",), runpath=("$ORIGIN",))],
        private_dirs=[private],
    )
    assert any("not reachable" in problem for problem in report["fatal"]), report


def test_absolute_runpath_is_fatal(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    report = _validate(
        tmp_path,
        [_elf(sandbox, needed=("libc.so.6",), runpath=("/usr/lib",))],
    )
    assert any("not $ORIGIN-relative" in problem for problem in report["fatal"])


def test_static_dynamic_libbpf_mismatch_is_fatal(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    info = _elf(sandbox, needed=("libbpf.so.1",), runpath=("$ORIGIN/lib",))
    static = _validate(tmp_path, [info], libbpf_link="static")
    assert any("dynamic libbpf" in problem for problem in static["fatal"])
    dynamic = _validate(tmp_path, [info], libbpf_link="dynamic")
    assert dynamic["fatal"] == []


def test_cxx_runtime_must_ship_privately(tmp_path):
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True)
    sandbox.write_bytes(b"x")
    info = _elf(sandbox, needed=("libc.so.6",),
                glibcxx=("GLIBCXX_3.4.29",))
    missing = _validate(tmp_path, [info])
    assert any("private libstdc++.so.6" in problem for problem in missing["fatal"])
    private = tmp_path / portable.PRIVATE_LIBRARY_DIR
    private.mkdir(parents=True)
    (private / "libstdc++.so.6").write_bytes(b"x")
    present = _validate(
        tmp_path, [info], private_dirs=[private],
        native_dir=private,
    )
    assert present["fatal"] == []


def test_private_library_mode_must_not_be_world_writable(tmp_path):
    private = tmp_path / portable.PRIVATE_LIBRARY_DIR
    private.mkdir(parents=True)
    library = private / "libelf.so.1"
    library.write_bytes(b"x")
    library.chmod(0o666)
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.parent.mkdir(parents=True, exist_ok=True)
    sandbox.write_bytes(b"x")
    report = _validate(
        tmp_path, [_elf(sandbox)],
        private_dirs=[private], native_dir=private,
    )
    assert any("group/world writable" in problem for problem in report["fatal"])


# ── layout/RUNPATH helpers ─────────────────────────────────────────────────


def test_layout_places_native_and_pyinstaller_libraries_privately(tmp_path):
    native = tmp_path / portable.PRIVATE_LIBRARY_DIR
    bundle = tmp_path / "usr/libexec/neu-box/neuboxd"
    internal = bundle / "_internal"
    nested = internal / "psutil"
    native.mkdir(parents=True)
    nested.mkdir(parents=True)
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.write_bytes(b"x")
    bootloader = bundle / "neuboxd"
    bootloader.write_bytes(b"x")
    library = internal / "libpython3.11.so.1.0"
    library.write_bytes(b"x")
    extension = nested / "_psutil.abi3.so"
    extension.write_bytes(b"x")

    assert portable._layout_for(tmp_path, sandbox, native).runpath == ("$ORIGIN/lib",)
    assert portable._layout_for(tmp_path, library, native).runpath == ("$ORIGIN",)
    assert portable._layout_for(tmp_path, bootloader, native).runpath == (
        "$ORIGIN/_internal",
    )
    assert portable._layout_for(tmp_path, extension, native).runpath == (
        "$ORIGIN", "$ORIGIN/..",
    )
    assert portable._layout_for(tmp_path, extension, native).private_dir == internal


def test_resolve_runpath_only_accepts_files_inside_the_rootfs(tmp_path):
    private = tmp_path / portable.PRIVATE_LIBRARY_DIR
    private.mkdir(parents=True)
    (private / "libelf.so.1").write_bytes(b"x")
    sandbox = tmp_path / "usr/libexec/neu-box/neu-box-sandbox"
    sandbox.write_bytes(b"x")
    info = _elf(sandbox, runpath=("$ORIGIN/lib",))
    assert portable._resolve_runpath(
        tmp_path, info, "libelf.so.1",
    ) == (private / "libelf.so.1").resolve()
    outside = _elf(sandbox, runpath=("$ORIGIN/../../../../etc",))
    assert portable._resolve_runpath(tmp_path, outside, "libc.so.6") is None


# ── real ELF fixtures: closure, RUNPATH, execution ────────────────────────


def _compile_fixture(tmp_path: Path) -> tuple[Path, Path]:
    """Build app -> libfoo.so.1 -> libbar.so.1 without any RUNPATH."""
    build = tmp_path / "build-libs"
    build.mkdir()
    # Real libc dependency: a leaf with no DT_NEEDED would legitimately skip
    # RUNPATH patching (nothing to resolve), which would make a RUNPATH
    # assertion meaningless.
    (tmp_path / "bar.c").write_text(
        "#include <unistd.h>\n"
        "int bar_value(void) { return getpid() > 0 ? 42 : 43; }\n",
        encoding="utf-8",
    )
    (tmp_path / "foo.c").write_text(
        "extern int bar_value(void);\n"
        "int foo_value(void) { return bar_value() + 1; }\n",
        encoding="utf-8",
    )
    (tmp_path / "app.c").write_text(
        "#include <stdio.h>\n"
        "extern int foo_value(void);\n"
        "int main(void) { printf(\"%d\\n\", foo_value()); return 0; }\n",
        encoding="utf-8",
    )
    subprocess.run(
        ["gcc", "-shared", "-fPIC", "-Wl,-soname,libbar.so.1",
         "-o", str(build / "libbar.so.1"), str(tmp_path / "bar.c")],
        check=True,
    )
    subprocess.run(
        ["gcc", "-shared", "-fPIC", "-Wl,-soname,libfoo.so.1",
         "-o", str(build / "libfoo.so.1"), str(tmp_path / "foo.c"),
         str(build / "libbar.so.1")],
        check=True,
    )
    app = tmp_path / "app"
    subprocess.run(
        ["gcc", "-o", str(app), str(tmp_path / "app.c"),
         str(build / "libfoo.so.1"),
         f"-Wl,-rpath-link,{build}"],
        check=True,
    )
    return app, build


def _fixture_rootfs(tmp_path: Path, app: Path) -> Path:
    rootfs = tmp_path / "rootfs"
    executable = rootfs / "usr/libexec/neu-box/neu-box-sandbox"
    executable.parent.mkdir(parents=True)
    shutil.copy2(app, executable)
    shutil.copy2(app, executable.parent / "neu-box-libfixture")
    return rootfs


@requires_cc
def test_missing_runtime_library_fails_the_build(tmp_path):
    app, _build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    with pytest.raises(portable.PortabilityError, match="libfoo.so.1"):
        portable.assemble_portable_runtime(
            rootfs, target_glibc="2.99", search_dirs=[tmp_path / "empty"],
        )


@requires_cc
@requires_patchelf
@requires_readelf
def test_private_closure_indirect_runpath_and_actual_execution(tmp_path):
    app, build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    metadata = portable.assemble_portable_runtime(
        rootfs,
        target_glibc="2.99",
        libbpf_link="static",
        search_dirs=[build],
    )
    private = rootfs / portable.PRIVATE_LIBRARY_DIR
    for soname in ("libfoo.so.1", "libbar.so.1"):
        assert (private / soname).is_file(), soname
        info = portable.read_elf(private / soname)
        runpath = info.runpath
        assert runpath == ("$ORIGIN",), (soname, runpath)
        assert info.needed, f"{soname} must have a real dependency to patch"
    sandbox = portable.read_elf(
        rootfs / "usr/libexec/neu-box/neu-box-sandbox",
    )
    assert sandbox.runpath == ("$ORIGIN/lib",), sandbox.runpath
    assert metadata["portable"] is True
    assert set(metadata["private_sonames"]) >= {"libfoo.so.1", "libbar.so.1"}
    assert (rootfs / portable.METADATA_PATH).is_file()

    # The packaged program must actually start with no LD_LIBRARY_PATH set:
    # this proves both the direct ($ORIGIN/lib) and indirect ($ORIGIN) RUNPATHs.
    environment = {
        key: value for key, value in os.environ.items()
        if key != "LD_LIBRARY_PATH"
    }
    result = subprocess.run(
        [str(rootfs / "usr/libexec/neu-box/neu-box-libfixture")],
        capture_output=True, text=True, env=environment, check=True,
    )
    assert result.stdout.strip() == "43"


@requires_cc
@requires_patchelf
@requires_readelf
def test_development_override_marks_the_artifact_non_portable(tmp_path):
    app, build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    # Any real glibc build needs symbol versions newer than a 2.2 baseline, so
    # this exercises the override path on every host.
    metadata = portable.assemble_portable_runtime(
        rootfs,
        target_glibc="2.2",
        search_dirs=[build],
        allow_incompatible_glibc=True,
    )
    assert metadata["portable"] is False
    assert metadata["incompatibilities"]
    assert portable.mark_unportable_release("42") == "42.unportable"
    with pytest.raises(portable.PortabilityError, match="baseline"):
        portable.assemble_portable_runtime(
            _fixture_rootfs(tmp_path / "strict", app),
            target_glibc="2.2",
            search_dirs=[build],
        )


# ── pinned offline materials ───────────────────────────────────────────────


def _tiny_archive(path: Path, name: str) -> str:
    import hashlib

    path.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(path, "w:gz") as tar:
        payload = path.parent / name
        payload.write_text("fixture\n", encoding="utf-8")
        tar.add(payload, arcname=name)
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _test_lock(tmp_path: Path) -> Path:
    go_dir = tmp_path / "downloads"
    go = go_dir / "go1.2.3.linux-arm64.tar.gz"
    libbpf = go_dir / "libbpf-9.9.9.tar.gz"
    sqlite = go_dir / "sqlite-autoconf-3990000.tar.gz"
    go_sha = _tiny_archive(go, "go.txt")
    libbpf_sha = _tiny_archive(libbpf, "libbpf.txt")
    sqlite_sha = _tiny_archive(sqlite, "sqlite.txt")
    lock = {
        "schema": 1,
        "baseline": {"glibc": "2.31"},
        "python": {
            "image": "python:3.11-bullseye",
            "digest": "sha256:" + "0" * 64,
        },
        "go": {
            "version": "1.2.3",
            "archives": {
                "arm64": {"url": go.as_uri(), "sha256": go_sha},
                "amd64": {"url": go.as_uri(), "sha256": go_sha},
            },
        },
        "libbpf": {"version": "9.9.9", "url": libbpf.as_uri(),
                   "sha256": libbpf_sha},
        "sqlite": {
            "version": "3.99.0",
            "archive": "sqlite-autoconf-3990000.tar.gz",
            "url": sqlite.as_uri(),
            "sha256": sqlite_sha,
        },
    }
    path = tmp_path / "versions.lock.json"
    path.write_text(json.dumps(lock), encoding="utf-8")
    return path


def test_committed_lock_pins_verified_materials():
    lock = inputs.load_lock(CONTAINER / "versions.lock.json")
    assert lock["baseline"]["glibc"] == "2.31"
    assert lock["python"]["digest"] == (
        "sha256:df0bd610af061603b29d63eb82027b64d5a3f15506e39270422b10b2a55079fc"
    )
    assert lock["libbpf"]["sha256"] == (
        "28705bf2c5d715740386a43dfa0400053c3a332fe3e40fcdd637c08cde97ae09"
    )
    assert lock["sqlite"] == {
        "version": "3.55.0",
        "archive": "sqlite-autoconf-3550000.tar.gz",
        "url": "https://www.sqlite.org/2026/sqlite-autoconf-3550000.tar.gz",
        "sha256": "1d9c4569215c99f8e8e1c4a8aa405a89105de45bb1ce010a6bfba9dfa74049e8",
        "size": 3418982,
        "official_sha3_256": "21ba795069fe2197759d1622c281c299e1953c6640c327bc5604e2b0a8367a27",
        "build": "./configure --prefix=<prefix> --libdir=<prefix>/lib --enable-shared --disable-static --disable-readline && make && make install",
        "normalize": "patchelf --set-soname libsqlite3.so.0 --set-rpath '$ORIGIN' <prefix>/lib/libsqlite3.so.3.55.0",
        "note": "Pinned, officially verified upstream SQLite amalgamation source archive. It is built opaque with the unmodified configure/make/install commands; the implementation source is never inspected or edited. The built shared library is normalized to the libsqlite3.so.0 ABI and $ORIGIN RUNPATH before packaging.",
    }
    assert {
        material["kind"] for material in inputs.required_materials(lock, "arm64")
    } == {"go", "libbpf", "sqlite"}
    assert lock["go"]["archives"]["arm64"]["sha256"] == (
        "6646f0fca41f88090aef3ebbfc2b93a80b33c329f16f8a140302809eea0ebbdb"
    )
    assert lock["go"]["archives"]["amd64"]["sha256"] == (
        "174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91"
    )
    assert set(inputs.required_materials(lock, "arm64")[0]) >= {
        "name", "url", "sha256",
    }


def test_offline_verify_refuses_an_empty_cache(tmp_path):
    lock = _test_lock(tmp_path)
    with pytest.raises(inputs.InputError, match="missing pinned"):
        inputs.verify(tmp_path / "cache", lock, "arm64")


def test_online_prepare_verifies_hashes_and_creates_relative_links(tmp_path):
    lock_path = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock_path, "arm64", with_image=False)
    links = cache / "links-arm64"
    go_link = links / "go1.2.3.linux-arm64.tar.gz"
    libbpf_link = links / "libbpf-9.9.9.tar.gz"
    sqlite_link = links / "sqlite-autoconf-3990000.tar.gz"
    assert go_link.is_symlink() and libbpf_link.is_symlink()
    assert sqlite_link.is_symlink()
    assert not go_link.resolve().is_relative_to(links)
    inputs.verify(cache, lock_path, "arm64")

    # A modified archive must be refused, not silently accepted.
    stored = inputs.cache_file(cache, inputs.required_materials(
        inputs.load_lock(lock_path), "arm64")[0])
    stored.write_bytes(b"tampered")
    with pytest.raises(inputs.InputError, match="SHA256 mismatch"):
        inputs.verify(cache, lock_path, "arm64")


def test_offline_bundle_round_trip(tmp_path):
    lock_path = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock_path, "arm64", with_image=False)
    bundle = tmp_path / "offline" / "neubox-portable-arm64.tar"
    inputs.export_bundle(cache, lock_path, "arm64", bundle, builder_image=None)
    assert bundle.is_file()

    restored = tmp_path / "restored"
    inputs.import_bundle(restored, bundle, load_image=False)
    inputs.verify(restored, lock_path, "arm64")
    assert (restored / "links-arm64" / "go1.2.3.linux-arm64.tar.gz").is_file()
    assert (restored / "links-arm64" / "sqlite-autoconf-3990000.tar.gz").is_file()


def test_prepare_refuses_a_hash_mismatch(tmp_path):
    lock_path = _test_lock(tmp_path)
    lock = json.loads(lock_path.read_text(encoding="utf-8"))
    lock["libbpf"]["sha256"] = "0" * 64
    lock_path.write_text(json.dumps(lock), encoding="utf-8")
    with pytest.raises(inputs.InputError, match="SHA256"):
        inputs.prepare(tmp_path / "cache", lock_path, "arm64", with_image=False)


@requires_cc
def test_missing_patchelf_is_a_clear_build_error(monkeypatch, tmp_path):
    app, build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    monkeypatch.setattr(portable.shutil, "which", lambda name: None)
    with pytest.raises(portable.PortabilityError, match="patchelf is required"):
        portable.assemble_portable_runtime(
            rootfs, target_glibc="2.99", search_dirs=[build],
        )


# ── offline workflow, minimal context and safe import ─────────────────────


def test_lock_pairs_the_verified_libbpf_api_url_with_its_sha256():
    lock = inputs.load_lock(CONTAINER / "versions.lock.json")
    assert lock["libbpf"]["url"] == (
        "https://api.github.com/repos/libbpf/libbpf/tarball/v1.8.0"
    )
    assert lock["libbpf"]["sha256"] == (
        "28705bf2c5d715740386a43dfa0400053c3a332fe3e40fcdd637c08cde97ae09"
    )


def test_python_pins_are_metadata_backed_and_verified():
    lock = inputs.load_lock(CONTAINER / "versions.lock.json")
    pins = lock["packages"]["python"]
    assert len(pins) == len(set(pins))
    for pin in pins:
        assert re.fullmatch(r"[A-Za-z0-9_.-]+==[0-9][A-Za-z0-9.+!-]*", pin), pin
    # Top-level build tools are the values observed in the verified bootstrap
    # image, not guesses from the older uv.lock.
    top_level = set(lock["packages"]["python_top_level"])
    assert "pyinstaller==6.22.3" in top_level
    assert "pytest==9.2.0" in top_level
    assert "python-dotenv==1.2.4" in top_level
    assert top_level <= set(pins)

    requirements = (CONTAINER / "python-requirements.lock").read_text(
        encoding="utf-8",
    ).split()
    assert set(requirements) == set(pins)

    dockerfile = (CONTAINER / "Dockerfile.bullseye").read_text(encoding="utf-8")
    assert "install_python.py" in dockerfile
    installer = (CONTAINER / "install_python.py").read_text(encoding="utf-8")
    assert "importlib.metadata.version" in installer
    assert '["packages"]["python"]' in installer

    # When the parent's bootstrap metadata is present, the committed lock must
    # be exactly that freeze (no unverified additions).
    bootstrap = (
        ROOT / "build" / "portable-cache" / "bootstrap-inputs"
        / "requirements-arm64.lock"
    )
    if bootstrap.is_file():
        observed = set(bootstrap.read_text(encoding="utf-8").split())
        assert set(pins) == observed


def test_docker_context_contains_only_recipe_inputs(tmp_path):
    context = inputs.create_docker_context(tmp_path / "context")
    entries = sorted(
        path.relative_to(context).as_posix()
        for path in context.rglob("*")
    )
    assert entries == sorted([
        "Dockerfile",
        "install_python.py",
        "versions.lock.json",
    ])
    for forbidden in ("thirds", "deploy", ".git", "build", "dist"):
        assert not (context / forbidden).exists(), forbidden


def test_import_rejects_path_traversal_and_links(tmp_path):
    bundle = tmp_path / "evil.tar"
    payload = tmp_path / "payload"
    payload.write_text("x", encoding="utf-8")
    with tarfile.open(bundle, "w") as tar:
        info = tarfile.TarInfo("../escape")
        info.size = 1
        tar.addfile(info, payload.open("rb"))
    with pytest.raises(inputs.InputError, match="unsafe path"):
        inputs.import_bundle(tmp_path / "cache", bundle, load_image=False)

    link_bundle = tmp_path / "link.tar"
    with tarfile.open(link_bundle, "w") as tar:
        info = tarfile.TarInfo("portable-materials/link")
        info.type = tarfile.SYMTYPE
        info.linkname = "/etc/passwd"
        tar.addfile(info)
    with pytest.raises(inputs.InputError, match="link"):
        inputs.import_bundle(tmp_path / "cache", link_bundle, load_image=False)


def _fake_docker(
    tmp_path: Path, *, image_present: bool = True, arch: str = "arm64",
    lock: Path | None = None,
) -> tuple[Path, Path]:
    binary = tmp_path / "bin" / "docker"
    binary.parent.mkdir(parents=True)
    log = tmp_path / "docker.log"
    labels = {}
    if lock is not None:
        labels = {
            "org.neubox.portable.schema": "1",
            "org.neubox.portable.lock-sha256": inputs.lock_digest(lock),
            "org.neubox.portable.base-image": inputs.image_ref(
                inputs.load_lock(lock),
            ),
        }
    payload = json.dumps([{
        "Id": "sha256:" + "a" * 64,
        "Architecture": arch,
        "Os": "linux",
        "Config": {"Labels": labels},
    }])
    binary.write_text(
        "#!/bin/sh\n"
        f'printf "%s\\n" "$*" >> "{log}"\n'
        'if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then\n'
        f'  [ {int(image_present)} = 1 ] || exit 1\n'
        '  case "$*" in\n'
        '    *--format*) printf "%s\\n" "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ;;\n'
        f'    *) cat <<\'JSON\'\n{payload}\nJSON\n ;;\n'
        '  esac\n'
        'fi\n'
        "exit 0\n",
        encoding="utf-8",
    )
    binary.chmod(0o755)
    return binary, log


def _offline_wrapper_env(tmp_path: Path, fake_bin: Path) -> dict[str, str]:
    # Fake Docker only inspects mount arguments. Do not depend on a particular
    # native toolchain or on rustup's default HOME on the test host.
    rust = tmp_path / "rust"
    (rust / "bin").mkdir(parents=True, exist_ok=True)
    (rust / "lib/rustlib/aarch64-unknown-linux-gnu/lib").mkdir(parents=True, exist_ok=True)
    for name in ("cargo", "rustc"):
        (rust / "bin" / name).touch(mode=0o755)
    return {
        **os.environ,
        "PATH": f"{fake_bin}:{os.environ['PATH']}",
        "HOME": str(tmp_path / "home"),
        "NEU_BOX_PORTABLE_SCRATCH": str(tmp_path / "scratch"),
        "NEUBOX_RUST_SYSROOT": str(rust),
        "NEU_BOX_PORTABLE_CACHE": str(tmp_path / "cache"),
    }


def test_offline_build_never_invokes_docker_build_or_network(tmp_path):
    lock = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock, "arm64", with_image=False)
    fake, log = _fake_docker(tmp_path, image_present=True, lock=lock)
    environment = _offline_wrapper_env(tmp_path, fake.parent)
    result = subprocess.run(
        [
            "bash", str(CONTAINER / "build_portable.sh"),
            "--offline", "--arch", "arm64", "--lock", str(lock),
            "--cache", str(cache), "--format", "rpm", "--profile", "nvidia",
        ],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode == 0, result.stderr
    invocations = log.read_text(encoding="utf-8").splitlines()
    assert invocations, "docker was not invoked"
    assert not [line for line in invocations if line.startswith("build")], invocations
    assert not [line for line in invocations if line.startswith("pull")], invocations
    run = next(line for line in invocations if line.startswith("run "))
    assert "--network none" in run
    assert "TMPDIR=/var/tmp/neubox/tmp" in run
    assert "XDG_CACHE_HOME=/var/tmp/neubox/xdg-cache" in run
    assert "PYINSTALLER_CONFIG_DIR=/var/tmp/neubox/pyinstaller" in run
    assert f"{tmp_path / 'rust'}:/opt/neubox-rust:ro" in run
    assert "CARGO_HOME=/var/tmp/neubox/cargo" in run
    assert "PYTHONNOUSERSITE=1" in run
    assert f"HOME={environment['HOME']}" in run
    assert "--env HOME" not in run


def test_offline_build_refuses_a_missing_builder_image(tmp_path):
    lock = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock, "arm64", with_image=False)
    fake, log = _fake_docker(tmp_path, image_present=False, lock=lock)
    environment = _offline_wrapper_env(tmp_path, fake.parent)
    result = subprocess.run(
        [
            "bash", str(CONTAINER / "build_portable.sh"),
            "--offline", "--arch", "arm64", "--lock", str(lock),
            "--cache", str(cache),
        ],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode == 2
    assert "not available locally" in result.stderr
    invocations = log.read_text(encoding="utf-8").splitlines()
    assert all(not line.startswith("build") for line in invocations)


def test_rebuild_is_rejected_without_an_explicit_online_prepare(tmp_path):
    result = subprocess.run(
        [
            "bash", str(CONTAINER / "build_portable.sh"),
            "--offline", "--rebuild",
        ],
        capture_output=True, text=True,
    )
    assert result.returncode == 2
    assert "--rebuild requires --prepare" in result.stderr


def test_network_and_build_commands_are_confined_to_prepare():
    source = (CONTAINER / "build_portable.sh").read_text(encoding="utf-8")
    assert "171.0.0.1" not in source and "localhost" not in source
    assert "HOME=/tmp" not in source
    prepare = source.index('if [ "$PREPARE" = "1" ]')
    offline_gate = source.index("# Offline gate")
    build = source.index('docker build "${BUILD_ARGS[@]}"')
    assert prepare < build < offline_gate
    assert source.count("\n    docker build") == 1
    assert 'NETWORK=none' in source
    assert '--network "$NETWORK"' in source
    # Only preparation forwards the caller's proxy environment; nothing is
    # hardcoded and the packaging run never receives it.
    proxy_block = source[prepare:offline_gate]
    assert "HTTP_PROXY" in proxy_block
    assert "HTTPS_PROXY" in proxy_block
    assert "NO_PROXY" in proxy_block
    assert "HTTP_PROXY" not in source[offline_gate:]


def test_full_frozen_python_requirements_are_tracked_and_preparable():
    lock = inputs.load_lock(CONTAINER / "versions.lock.json")
    requirements = (CONTAINER / "python-requirements.lock").read_text(
        encoding="utf-8",
    ).split()
    assert set(requirements) == set(lock["packages"]["python"])
    assert any(pin.startswith("pyinstaller-hooks-contrib==") for pin in requirements)
    args = inputs._parser().parse_args([
        "--cache", "/tmp/cache", "--arch", "arm64", "prepare", "--with-wheels",
    ])
    assert args.with_wheels is True


def test_validate_image_rejects_an_unpinned_preexisting_tag(monkeypatch, tmp_path):
    lock = _test_lock(tmp_path)
    expected_lock = inputs.lock_digest(lock)
    base = inputs.image_ref(inputs.load_lock(lock))
    good = json.dumps([{
        "Id": "sha256:" + "a" * 64, "Architecture": "arm64", "Os": "linux",
        "Config": {"Labels": {
            "org.neubox.portable.schema": "1",
            "org.neubox.portable.lock-sha256": expected_lock,
            "org.neubox.portable.base-image": base,
        }},
    }])
    monkeypatch.setattr(inputs, "_capture", lambda command: good)
    provenance = inputs.validate_image("some:tag", "arm64", lock)
    assert provenance["id"].startswith("sha256:")

    wrong = good.replace(expected_lock, "0" * 64)
    monkeypatch.setattr(inputs, "_capture", lambda command: wrong)
    with pytest.raises(inputs.InputError, match="lock-sha256|does not match"):
        inputs.validate_image("some:tag", "arm64", lock)

    wrong_arch = good.replace('"Architecture": "arm64"', '"Architecture": "amd64"')
    monkeypatch.setattr(inputs, "_capture", lambda command: wrong_arch)
    with pytest.raises(inputs.InputError, match="architecture"):
        inputs.validate_image("some:tag", "arm64", lock)


def test_builder_image_bundle_records_hash_and_import_checks_it(
    monkeypatch, tmp_path,
):
    lock = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock, "arm64", with_image=False)
    image_bytes = b"fake docker image tar"
    image_id = "sha256:" + "b" * 64
    monkeypatch.setattr(
        inputs, "validate_image",
        lambda image, arch, path: {"id": image_id, "labels": {}},
    )

    def fake_run(command):
        if command[:2] == ["docker", "save"]:
            Path(command[command.index("-o") + 1]).write_bytes(image_bytes)

    monkeypatch.setattr(inputs, "_run", fake_run)
    monkeypatch.setattr(inputs, "_run_quiet", lambda command, message: None)
    bundle = tmp_path / "offline.tar"
    inputs.export_bundle(
        cache, lock, "arm64", bundle, builder_image="neubox-portable:arm64",
    )

    with tarfile.open(bundle) as tar:
        manifest = json.loads(
            tar.extractfile("portable-materials/manifest.json").read(),
        )
    image = manifest["builder_image"]
    assert image["sha256"] == hashlib.sha256(image_bytes).hexdigest()
    assert image["id"] == image_id
    assert image["architecture"] == "arm64"
    assert image["lock_sha256"] == inputs.lock_digest(lock)
    assert image["archive"] == "builder-image.tar"

    restored = tmp_path / "restored"
    monkeypatch.setattr(
        inputs, "_capture",
        lambda command: image_id + "\n",
    )
    inputs.import_bundle(restored, bundle, load_image=True)
    inputs.verify(restored, lock, "arm64")

    # Tamper with the saved image but keep the manifest hash: import must fail.
    tampered = tmp_path / "tampered"
    tampered.mkdir()
    with tarfile.open(bundle) as tar:
        tar.extractall(tampered)
    (tampered / "portable-materials" / "builder-image.tar").write_bytes(
        b"tampered image",
    )
    tampered_bundle = tmp_path / "tampered.tar"
    with tarfile.open(tampered_bundle, "w") as tar:
        tar.add(tampered / "portable-materials", arcname="portable-materials")
    with pytest.raises(inputs.InputError, match="SHA256"):
        inputs.import_bundle(
            tmp_path / "tampered-cache", tampered_bundle, load_image=True,
        )


def test_import_rejects_an_image_archive_path_that_escapes(tmp_path):
    bundle = tmp_path / "bundle.tar"
    with tarfile.open(bundle, "w") as tar:
        for name, payload in (
            ("portable-materials/manifest.json", json.dumps({
                "schema": 1,
                "architecture": "arm64",
                "archives": [],
                "builder_image": {
                    "tag": "x", "id": "sha256:" + "a" * 64,
                    "archive": "../../etc/passwd",
                    "sha256": "0" * 64,
                },
            }).encode()),
            ("portable-materials/versions.lock.json", b"{}"),
        ):
            info = tarfile.TarInfo(name)
            info.size = len(payload)
            tar.addfile(info, __import__("io").BytesIO(payload))
    with pytest.raises(inputs.InputError, match="escapes|absolute"):
        inputs.import_bundle(tmp_path / "cache", bundle, load_image=True)


def test_disable_selinux_label_is_explicit_and_off_by_default(tmp_path):
    lock = _test_lock(tmp_path)
    cache = tmp_path / "cache"
    inputs.prepare(cache, lock, "arm64", with_image=False)
    source = (CONTAINER / "build_portable.sh").read_text(encoding="utf-8")
    assert "SELINUX_LABEL=1" in source
    assert "--security-opt label=disable" in source
    assert "SELINUX_LABEL" in source and "--disable-selinux-label" in source

    fake, log = _fake_docker(tmp_path, image_present=True, lock=lock)
    environment = _offline_wrapper_env(tmp_path, fake.parent)
    result = subprocess.run(
        [
            "bash", str(CONTAINER / "build_portable.sh"),
            "--offline", "--arch", "arm64", "--lock", str(lock),
            "--cache", str(cache), "--disable-selinux-label",
        ],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode == 0, result.stderr
    run = next(
        line for line in log.read_text(encoding="utf-8").splitlines()
        if line.startswith("run ")
    )
    assert "--security-opt label=disable" in run

    log.unlink()
    result = subprocess.run(
        [
            "bash", str(CONTAINER / "build_portable.sh"),
            "--offline", "--arch", "arm64", "--lock", str(lock),
            "--cache", str(cache),
        ],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode == 0, result.stderr
    run = next(
        line for line in log.read_text(encoding="utf-8").splitlines()
        if line.startswith("run ")
    )
    assert "label=disable" not in run


# ── static libbpf attribution ──────────────────────────────────────────────


@requires_cc
@requires_patchelf
def test_static_libbpf_licenses_are_copied_and_recorded(tmp_path):
    app, build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    notices = tmp_path / "libbpf-licenses"
    notices.mkdir()
    (notices / "LICENSE").write_text("LGPL-2.1\n", encoding="utf-8")
    (notices / "LICENSE.BSD-2-Clause").write_text("BSD-2-Clause\n", encoding="utf-8")
    metadata = portable.assemble_portable_runtime(
        rootfs,
        target_glibc="2.99",
        search_dirs=[build],
        static_libbpf_license_dir=notices,
        static_libbpf_version="1.8.0",
        require_static_libbpf_licenses=True,
    )
    linkage = metadata["static_linkage"]["libbpf"]
    assert linkage["linkage"] == "static"
    assert linkage["version"] == "1.8.0"
    assert linkage["notices_present"] is True
    installed = {
        Path(entry["installed"]).name for entry in linkage["license_files"]
    }
    assert installed == {"LICENSE", "LICENSE.BSD-2-Clause"}
    for entry in linkage["license_files"]:
        assert (rootfs / entry["installed"]).is_file()


@requires_cc
@requires_patchelf
def test_static_libbpf_without_notices_is_a_release_error(tmp_path):
    app, build = _compile_fixture(tmp_path)
    rootfs = _fixture_rootfs(tmp_path, app)
    with pytest.raises(portable.PortabilityError, match="license notices"):
        portable.assemble_portable_runtime(
            rootfs,
            target_glibc="2.99",
            search_dirs=[build],
            require_static_libbpf_licenses=True,
        )


def test_build_release_exposes_and_autodetects_libbpf_notices(tmp_path):
    args = build_release._parser().parse_args([
        "--libbpf-license-dir", "/some/licenses",
        "--libbpf-version", "1.8.0",
    ])
    assert args.libbpf_version == "1.8.0"

    import argparse

    # The parser accepts the flags; the helper validates the real directory.
    prefix = tmp_path / "prefix"
    (prefix / "lib").mkdir(parents=True)
    (prefix / "lib" / "libbpf.a").write_bytes(b"archive")
    license_dir = prefix / "licenses"
    license_dir.mkdir()
    (license_dir / "LICENSE").write_text("LGPL-2.1\n", encoding="utf-8")
    explicit = argparse.Namespace(
        libbpf_license_dir=str(license_dir), libbpf_version="1.8.0",
    )
    assert build_release._libbpf_license_dir(
        explicit, prefix / "lib" / "libbpf.a",
    ) == license_dir.resolve()

    # Autodetection from the usual <prefix>/licenses layout.
    autodetect = argparse.Namespace(
        libbpf_license_dir=None, libbpf_version=None,
    )
    assert build_release._libbpf_license_dir(
        autodetect, prefix / "lib" / "libbpf.a",
    ) == license_dir.resolve()


def test_container_entry_copies_only_archive_license_texts():
    source = (CONTAINER / "container_entry.sh").read_text(encoding="utf-8")
    assert 'for notice in "$source_dir"/LICENSE* "$source_dir"/COPYING*' in source
    assert 'cp "$notice" "$PREFIX/licenses/"' in source
    assert "NEU_BOX_LIBBPF_VERSION" in source


def test_container_entry_installs_libbpf_into_prefix_lib(tmp_path):
    if shutil.which("make") is None or shutil.which("tar") is None:
        pytest.skip("make/tar are required for the entry preflight")
    machine = platform.machine().lower()
    go_arch = "arm64" if machine in {"aarch64", "arm64"} else "amd64"
    inputs_dir = tmp_path / "inputs"
    inputs_dir.mkdir()

    go_tree = tmp_path / "go-tree" / "go" / "bin"
    go_tree.mkdir(parents=True)
    fake_go = go_tree / "go"
    fake_go.write_text(
        "#!/bin/sh\n"
        'case "$1" in version) echo "go version go1.2.3 linux/' + go_arch + '"; exit 0;; esac\n'
        "exit 0\n",
        encoding="utf-8",
    )
    fake_go.chmod(0o755)
    with tarfile.open(inputs_dir / f"go1.2.3.linux-{go_arch}.tar.gz", "w:gz") as tar:
        tar.add(tmp_path / "go-tree" / "go", arcname="go")

    source = tmp_path / "libbpf-source" / "libbpf-9.9.9"
    (source / "src").mkdir(parents=True)
    (source / "include" / "uapi" / "linux").mkdir(parents=True)
    (source / "include" / "uapi" / "linux" / "bpf.h").write_text(
        "/* uapi */\n", encoding="utf-8",
    )
    (source / "LICENSE").write_text("LGPL-2.1\n", encoding="utf-8")
    (source / "LICENSE.BSD-2-Clause").write_text("BSD-2-Clause\n", encoding="utf-8")
    (source / "src" / "Makefile").write_text(
        "install:\n"
        "\t@test \"$(LIBDIR)\" = \"$(PREFIX)/lib\" || "
        "{ echo \"bad LIBDIR $(LIBDIR)\" >&2; exit 7; }\n"
        "\tmkdir -p \"$(LIBDIR)\"\n"
        "\tprintf archive > \"$(LIBDIR)/libbpf.a\"\n"
        "\tmkdir -p \"$(PREFIX)/lib/pkgconfig\"\n"
        "\tprintf 'Name: libbpf\\nVersion: 9.9.9\\n' "
        "> \"$(PREFIX)/lib/pkgconfig/libbpf.pc\"\n",
        encoding="utf-8",
    )
    with tarfile.open(inputs_dir / "libbpf-9.9.9.tar.gz", "w:gz") as tar:
        tar.add(source, arcname="libbpf-9.9.9")

    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    log = tmp_path / "build.log"
    fake_python = fake_bin / "python3"
    fake_python.write_text(
        "#!/bin/sh\n"
        f'printf "%s\\n" "$*" >> "{log}"\n'
        "exit 0\n",
        encoding="utf-8",
    )
    fake_python.chmod(0o755)
    patchelf_log = tmp_path / "patchelf.log"
    fake_patchelf = fake_bin / "patchelf"
    fake_patchelf.write_text(
        "#!/bin/sh\n"
        f'printf "%s\\n" "$*" >> "{patchelf_log}"\n'
        "case \"$1\" in\n"
        "  --print-soname) printf '%s\\n' libsqlite3.so.0 ;;\n"
        "  --print-rpath) printf '%s\\n' '$ORIGIN' ;;\n"
        "esac\n"
        "exit 0\n",
        encoding="utf-8",
    )
    fake_patchelf.chmod(0o755)
    fake_readelf = fake_bin / "readelf"
    fake_readelf.write_text(
        "#!/bin/sh\n"
        "printf '%s\\n' \\\n"
        "  ' 0x000000000000000e (SONAME)             Library soname: [libsqlite3.so.0]' \\\n"
        "  ' 0x000000000000001d (RUNPATH)            Library runpath: [$ORIGIN]'\n"
        "exit 0\n",
        encoding="utf-8",
    )
    fake_readelf.chmod(0o755)

    prefix = tmp_path / "prefix"
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    sqlite_prefix = tmp_path / "sqlite-prefix"
    (sqlite_prefix / "lib" / "pkgconfig").mkdir(parents=True)
    (sqlite_prefix / "lib" / "libsqlite3.so.0").write_bytes(b"sqlite library")
    (sqlite_prefix / "lib" / "pkgconfig" / "sqlite3.pc").write_text(
        "Name: SQLite\nDescription: SQLite\nVersion: 3.55.0\n"
        "Libs: -lsqlite3\n", encoding="utf-8",
    )
    environment = {
        **os.environ,
        "PATH": f"{fake_bin}:{os.environ['PATH']}",
        "TMPDIR": str(scratch),
        "NEUBOX_INPUTS": str(inputs_dir),
        "LIBBPF_PREFIX": str(prefix),
        "NEUBOX_SQLITE_PREFIX": str(sqlite_prefix),
        "NEU_BOX_SQLITE_VERSION": "3.55.0",
    }
    for variable in ("NEUBOX_GO_DIR", "LIBBPF_SOURCE", "NEUBOX_LIBBPF_VERSION"):
        environment.pop(variable, None)
    result = subprocess.run(
        ["sh", str(CONTAINER / "container_entry.sh")],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode == 0, result.stderr
    assert (prefix / "lib" / "libbpf.a").is_file()
    assert (prefix / "licenses" / "LICENSE").is_file()
    assert (prefix / "licenses" / "LICENSE.BSD-2-Clause").is_file()
    invoked = log.read_text(encoding="utf-8")
    assert f"--libbpf-static-lib {prefix}/lib/libbpf.a" in invoked
    assert f"--libbpf-uapi-dir {scratch}/neubox-libbpf-source/include/uapi" in invoked
    assert "--sqlite-version 3.55.0" in invoked
    assert f"--library-search-dir {sqlite_prefix}/lib" in invoked
    patchelf_calls = patchelf_log.read_text(encoding="utf-8").splitlines()
    assert any(
        line.startswith("--set-soname libsqlite3.so.0 ")
        and "--set-rpath" not in line
        for line in patchelf_calls
    ), patchelf_calls
    assert any(
        line.startswith("--set-rpath $ORIGIN ")
        and "--set-soname" not in line
        for line in patchelf_calls
    ), patchelf_calls


def test_container_entry_rejects_a_stale_sqlite_prefix(tmp_path):
    if shutil.which("pkg-config") is None:
        pytest.skip("pkg-config is required for the entry preflight")
    machine = platform.machine().lower()
    go_arch = "arm64" if machine in {"aarch64", "arm64"} else "amd64"
    inputs_dir = tmp_path / "inputs"
    inputs_dir.mkdir()
    go_tree = tmp_path / "go-tree" / "go" / "bin"
    go_tree.mkdir(parents=True)
    fake_go = go_tree / "go"
    fake_go.write_text(
        "#!/bin/sh\n"
        'case "$1" in version) echo "go version go1.2.3 linux/' + go_arch + '"; exit 0;; esac\n'
        "exit 0\n",
        encoding="utf-8",
    )
    fake_go.chmod(0o755)
    with tarfile.open(inputs_dir / f"go1.2.3.linux-{go_arch}.tar.gz", "w:gz") as tar:
        tar.add(tmp_path / "go-tree" / "go", arcname="go")
    prefix = tmp_path / "prefix"
    (prefix / "lib").mkdir(parents=True)
    (prefix / "lib" / "libbpf.a").write_bytes(b"archive")
    sqlite_prefix = tmp_path / "sqlite-prefix"
    (sqlite_prefix / "lib" / "pkgconfig").mkdir(parents=True)
    (sqlite_prefix / "lib" / "libsqlite3.so.0").write_bytes(b"stale")
    (sqlite_prefix / "lib" / "pkgconfig" / "sqlite3.pc").write_text(
        "Name: SQLite\nDescription: SQLite\nVersion: 3.34.1\n"
        "Libs: -lsqlite3\n", encoding="utf-8",
    )
    scratch = tmp_path / "scratch"
    scratch.mkdir()
    environment = {
        **os.environ,
        "TMPDIR": str(scratch),
        "NEUBOX_INPUTS": str(inputs_dir),
        "LIBBPF_PREFIX": str(prefix),
        "NEUBOX_SQLITE_PREFIX": str(sqlite_prefix),
        "NEU_BOX_SQLITE_VERSION": "3.55.0",
    }
    result = subprocess.run(
        ["sh", str(CONTAINER / "container_entry.sh")],
        capture_output=True, text=True, env=environment,
    )
    assert result.returncode != 0
    assert "3.34.1" in result.stderr and "3.55.0" in result.stderr
    assert "stale/mismatched" in result.stderr


def test_recipe_uses_https_archive_retries_and_explicit_libdir():
    dockerfile = (CONTAINER / "Dockerfile.bullseye").read_text(encoding="utf-8")
    assert "https://archive.debian.org/debian" in dockerfile
    assert "https://archive.debian.org/debian-security" in dockerfile
    assert 'Acquire::Retries "3"' in dockerfile
    assert 'Acquire::Check-Valid-Until "false"' in dockerfile
    # `ldd --version | head` under pipefail can exit 141 on SIGPIPE.
    assert "ldd --version |" not in dockerfile
    entry = (CONTAINER / "container_entry.sh").read_text(encoding="utf-8")
    assert 'LIBDIR="$PREFIX/lib"' in entry
    assert "NEUBOX_ALLOW_DYNAMIC_LIBBPF" in entry


def test_glibcxx_baseline_accepts_three_components_and_gates_system_cxx():
    assert portable.parse_glibcxx_version("3.4.28") == (3, 4, 28)
    assert portable.parse_glibcxx_version((3, 4, 30)) == (3, 4, 30)
    assert portable.parse_glibcxx_version(None) is None
    with pytest.raises(portable.PortabilityError):
        portable.parse_glibcxx_version("3")
    assert build_release._parser().parse_args(
        ["--target-glibcxx", "3.4.28"],
    ).target_glibcxx == "3.4.28"

    rootfs = Path("/tmp/neu-box-rootfs")
    sandbox = rootfs / "usr/libexec/neu-box/neu-box-sandbox"
    info = _elf(sandbox, glibcxx=("GLIBCXX_3.4.30",))
    report = portable._validate(
        rootfs,
        [info],
        expected_machine=portable.expected_machine(),
        baseline=(2, 31),
        glibcxx_baseline=(3, 4, 28),
        libbpf_link="static",
        allow_system_libraries=("libstdc++.so.6",),
        native_dir=rootfs / portable.PRIVATE_LIBRARY_DIR,
        private_dirs=[rootfs / portable.PRIVATE_LIBRARY_DIR],
    )
    assert any(
        "GLIBCXX_3.4.30" in problem for problem in report["fatal"]
    ), report

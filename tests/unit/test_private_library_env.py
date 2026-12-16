"""Private library paths must not leak into task/vendor environments."""

from __future__ import annotations

import os
from pathlib import Path

from neu_box.runtime.libraries import (
    NATIVE_PRIVATE_LIBRARY_DIR,
    private_library_dirs,
    sanitize_execution_environment,
    sanitize_library_path,
)


ROOT = Path(__file__).resolve().parents[2]
PRIVATE = ("/usr/libexec/neu-box/lib", "/srv/neu-box/neuboxd/_internal")


def test_private_directories_include_native_and_pyinstaller_locations():
    directories = private_library_dirs()
    assert NATIVE_PRIVATE_LIBRARY_DIR in directories
    assert all(os.path.isabs(path) for path in directories)
    assert any(path.endswith("/_internal") for path in directories)


def test_sanitize_removes_only_private_entries_and_preserves_user_value():
    value = ":".join([
        "/opt/vendor/lib",
        PRIVATE[0],
        "/usr/lib",
        PRIVATE[1],
        "/opt/user/override",
    ])
    cleaned = sanitize_library_path(value, private_dirs=PRIVATE)
    assert cleaned == "/opt/vendor/lib:/usr/lib:/opt/user/override"


def test_sanitize_keeps_empty_entries_and_relative_entries():
    value = "::relative-lib:/opt/vendor/lib"
    assert sanitize_library_path(value, private_dirs=PRIVATE) == value


def test_sanitize_of_only_private_entries_removes_the_variable():
    environment = {"LD_LIBRARY_PATH": ":".join(PRIVATE), "PATH": "/usr/bin"}
    cleaned = sanitize_execution_environment(environment, private_dirs=PRIVATE)
    assert "LD_LIBRARY_PATH" not in cleaned
    assert cleaned["PATH"] == "/usr/bin"


def test_sanitize_preserves_other_variables_and_missing_variable():
    environment = {"PATH": "/usr/bin", "NEU_BOX_USER": "alice"}
    assert sanitize_execution_environment(
        environment, private_dirs=PRIVATE,
    ) == environment


def test_sanitize_ignores_path_prefix_lookalikes():
    value = "/usr/libexec/neu-box/library-tools:/usr/libexec/neu-box/lib64"
    assert sanitize_library_path(value, private_dirs=PRIVATE) == value


def test_execution_paths_use_the_sanitizer():
    for relative in (
        "tests/reference/neu_box/execution/host.py",
        "tests/reference/neu_box/runtime/devices.py",
        "tests/reference/neu_box/runtime/sandbox.py",
    ):
        source = (ROOT / relative).read_text(encoding="utf-8")
        assert "sanitize_execution_environment(" in source, relative


def test_explicit_empty_and_colon_only_values_are_preserved():
    for value in ("", ":", "::", ":/opt/vendor/lib", "/opt/vendor/lib:"):
        environment = {"LD_LIBRARY_PATH": value}
        assert sanitize_execution_environment(
            environment, private_dirs=PRIVATE,
        ) == environment, value


def test_empty_entries_survive_while_private_entries_are_removed():
    environment = {
        "LD_LIBRARY_PATH": f":{PRIVATE[0]}::/opt/vendor/lib:",
    }
    cleaned = sanitize_execution_environment(environment, private_dirs=PRIVATE)
    assert cleaned["LD_LIBRARY_PATH"] == "::/opt/vendor/lib:"


def test_all_private_nonempty_entries_remove_the_variable():
    environment = {"LD_LIBRARY_PATH": PRIVATE[0] + ":" + PRIVATE[1]}
    cleaned = sanitize_execution_environment(environment, private_dirs=PRIVATE)
    assert "LD_LIBRARY_PATH" not in cleaned

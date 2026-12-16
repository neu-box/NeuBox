"""Private library locations and execution-environment filtering.

The packaged Worker and native helper resolve their non-glibc shared libraries
from private, root-owned directories:

* ``/usr/libexec/neu-box/lib`` for the native helper and any other packaged
  executable that needs them;
* the PyInstaller ``_internal`` directory for the frozen Worker/tests bundles.

Those paths must not leak into environments handed to user tasks or vendor
tools.  Doing so would let an unrelated process pick our private copies (or a
different version of them) and would expose the packaging layout to code that
never asked for it.

Only entries that point below one of *our* private directories are removed.  A
unit file or caller that sets ``LD_LIBRARY_PATH`` for the Worker keeps that value
verbatim, and this module never invents a value of its own.
"""

from __future__ import annotations

import os
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path


# Installed location of the package-private native runtime libraries.
NATIVE_PRIVATE_LIBRARY_DIR = "/usr/libexec/neu-box/lib"
_LD_LIBRARY_PATH = "LD_LIBRARY_PATH"


def _normalised(path: str) -> str:
    value = os.path.expanduser(path)
    if not os.path.isabs(value):
        # LD_LIBRARY_PATH entries may be relative to the process working
        # directory; compare them after resolving that same way.
        value = os.path.join(os.getcwd(), value)
    return os.path.realpath(os.path.normpath(value))


def private_library_dirs() -> tuple[str, ...]:
    """All private directories owned by this first-party packaging.

    ``sys._MEIPASS`` is the PyInstaller bundle's ``_internal`` directory.  The
    executable-relative fallback also covers a frozen process that has not
    populated ``_MEIPASS`` (for example a maintenance child).
    """
    candidates: list[str] = [NATIVE_PRIVATE_LIBRARY_DIR]
    meipass = getattr(sys, "_MEIPASS", None)
    if meipass:
        candidates.append(str(meipass))
    executable = Path(sys.executable)
    candidates.append(str(executable.resolve().parent / "_internal"))
    unique: list[str] = []
    for candidate in candidates:
        if candidate not in unique:
            unique.append(candidate)
    return tuple(unique)


def _is_private(entry: str, private_dirs: Sequence[str]) -> bool:
    resolved = _normalised(entry)
    for directory in private_dirs:
        private = _normalised(directory)
        if resolved == private or resolved.startswith(private + os.sep):
            return True
    return False


def sanitize_library_path(
    value: str,
    *,
    private_dirs: Sequence[str] | None = None,
) -> str:
    """Drop private-directory entries from one ``LD_LIBRARY_PATH`` value.

    Empty entries (which mean "the current working directory" to the loader)
    and every non-private entry are preserved in order.
    """
    directories = private_dirs or private_library_dirs()
    return ":".join(
        entry for entry in value.split(":")
        if not entry or not _is_private(entry, directories)
    )


def sanitize_execution_environment(
    environment: Mapping[str, str],
    *,
    private_dirs: Sequence[str] | None = None,
) -> dict[str, str]:
    """Return a copy of ``environment`` without private library entries.

    If every entry was private the key is removed instead of being left empty:
    an empty ``LD_LIBRARY_PATH`` still makes the loader search the current
    working directory, which is not the original meaning.
    """
    result = dict(environment)
    if _LD_LIBRARY_PATH not in result:
        return result
    original = result[_LD_LIBRARY_PATH]
    entries = original.split(":")
    kept = [
        entry for entry in entries
        if not entry or not _is_private(
            entry, private_dirs or private_library_dirs(),
        )
    ]
    if kept == entries:
        return result
    cleaned = ":".join(kept)
    # Empty entries are meaningful to the loader ("current directory") and are
    # preserved exactly.  Only a value made *entirely* of private, non-empty
    # entries is removed; otherwise setting an empty/colon-only value would
    # change its original meaning.
    if "" in kept:
        result[_LD_LIBRARY_PATH] = cleaned
    elif kept:
        result[_LD_LIBRARY_PATH] = cleaned
    else:
        result.pop(_LD_LIBRARY_PATH, None)
    return result

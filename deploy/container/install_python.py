#!/usr/bin/env python3
"""Install and metadata-verify the Python build dependencies from the lock.

The versions come from ``deploy/container/versions.lock.json`` (kept in sync
with ``uv.lock``); this script deliberately does not guess or float versions.
After pip finishes it compares every installed distribution's metadata version
with the pin, so a resolver/wheel substitution cannot silently change the build
environment.
"""

from __future__ import annotations

import importlib.metadata
import json
import subprocess
import sys
from pathlib import Path


LOCK = Path("/opt/neubox/versions.lock.json")


def main() -> int:
    pins = json.loads(LOCK.read_text(encoding="utf-8"))["packages"]["python"]
    subprocess.run(
        [sys.executable, "-m", "pip", "install", "--no-cache-dir", *pins],
        check=True,
    )
    failed = []
    for pin in pins:
        name, expected = pin.split("==", 1)
        observed = importlib.metadata.version(name)
        print(f"{name}: {observed}")
        if observed != expected:
            failed.append(f"{name}: expected {expected}, installed {observed}")
    if failed:
        print("pinned build dependency mismatch:\\n  " + "\\n  ".join(failed),
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

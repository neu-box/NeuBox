"""Real dpkg-deb contract for the shared package/version/arch parser.

Skipped on hosts without dpkg-deb.  When dpkg is available this creates a real
minimal DEB and proves we use ``--showformat`` rather than parsing the labeled
``dpkg-deb -f Package Version Architecture`` output.
"""

from __future__ import annotations

import importlib.util
import shutil
import subprocess
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "deploy" / "deb" / "migrate_legacy_opt.py"


def _module():
    spec = importlib.util.spec_from_file_location("neu_box_migrate_dpkg", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


@pytest.mark.skipif(
    shutil.which("dpkg-deb") is None, reason="dpkg-deb is not installed",
)
def test_package_fields_reads_bare_values_from_a_real_deb(tmp_path):
    stage = tmp_path / "stage"
    control = stage / "DEBIAN" / "control"
    control.parent.mkdir(parents=True)
    control.write_text(
        "Package: neubox\n"
        "Version: 0.5.0-20261202T000000Z.deadbeef\n"
        "Architecture: amd64\n"
        "Maintainer: Neu Box contributors <noreply@neu-box.local>\n"
        "Description: minimal contract package\n",
        encoding="utf-8",
    )
    deb = tmp_path / "neubox.deb"
    subprocess.run(
        ["dpkg-deb", "--build", "--root-owner-group", str(stage), str(deb)],
        check=True,
    )
    fields = _module().package_fields(deb)
    assert fields == {
        "package": "neubox",
        "version": "0.5.0-20261202T000000Z.deadbeef",
        "architecture": "amd64",
    }


def test_go_package_file_uses_showformat_not_labeled_multifield_output():
    source = (ROOT / "native" / "client" / "internal" / "cli" / "node.go").read_text(
        encoding="utf-8",
    )
    assert '"--show", "--showformat="+nodeDEBQueryFormat' in source
    assert '"-f", path, "Package", "Version", "Architecture"' not in source

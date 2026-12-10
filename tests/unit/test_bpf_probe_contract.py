"""The maintenance-window BPF probe is load-only: no attach, pin, or map write."""

from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "deploy" / "deb" / "bpf_verifier_probe.cpp"


def test_probe_uses_the_current_loader_policy_values():
    source = SOURCE.read_text(encoding="utf-8")
    assert "config.major_count = 1" in source
    assert "config.majors[0] = 195" in source
    assert "config.shared_count = 1" in source
    assert "config.shared[0] = DeviceId{195, 255}" in source
    assert 'config.host_mnt_ns = namespace_of_self("/proc/self/ns/mnt")' in source
    assert 'config.host_user_ns = namespace_of_self("/proc/self/ns/user")' in source
    assert "config.host_user_ns == 0" in source
    assert "bpf_map__value_size(rodata)" in source
    assert "bpf_object__load(object)" in source


def test_probe_never_attaches_or_pins_or_writes_maps():
    source = SOURCE.read_text(encoding="utf-8")
    for forbidden in (
        "bpf_prog_attach",
        "bpf_prog_detach",
        "bpf_object__pin",
        "bpf_program__pin",
        "bpf_map__pin",
        "bpf_map_update_elem",
        "bpf_map_delete_elem",
        "bpf_obj_pin",
    ):
        assert forbidden not in source, forbidden
    assert "bpf_object__close(object)" in source


def test_probe_build_script_links_static_libbpf_and_uapi_first():
    script = (ROOT / "deploy" / "deb" / "build_bpf_verifier_probe.sh").read_text(
        encoding="utf-8",
    )
    assert "LIBBPF_A" in script
    assert "LIBBPF_UAPI_DIR" in script
    assert "pkg-config --libs --static libbpf" in script
    assert "sed 's/-lbpf//g'" in script

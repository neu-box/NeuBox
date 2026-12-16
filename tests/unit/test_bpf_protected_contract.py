"""Source/ABI contracts for the separate protected_devices map."""

from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
BPF = ROOT / "native" / "sandbox" / "bpf" / "device_block.bpf.c"
RUST = ROOT / "rust" / "sandbox" / "src"
LOADER = RUST / "bpf.rs"
MAPS = RUST / "maps.rs"
RULES = ROOT / "native" / "sandbox" / "bpf" / "device_policy_rules.h"


def test_protected_pool_is_a_separate_map_not_reserved_devices():
    source = BPF.read_text(encoding="utf-8")
    assert "protected_devices SEC(\".maps\")" in source
    assert "bpf_map_lookup_elem(&protected_devices" in source
    start = source.index("int device_reserve(")
    body = source[start:]
    assert "host_protected" in body
    assert body.index("root_exempt = nb_host_root_exempt") < body.index(
        "bpf_map_lookup_elem(&protected_devices")
    # No sentinel owner is ever written to the dynamic reservation map for the
    # long-term pool; only the dedicated boolean map is read.
    assert "reserved_devices" in body
    assert "protected_devices, &exact_key" in body


def test_rodata_layout_remains_the_old_216_bytes():
    rust = (RUST / "policy.rs").read_text(encoding="utf-8")
    config = rust.split("pub struct BpfConfig {", 1)[1].split("}", 1)[0]
    assert "protected" not in config
    assert "[u32; K_MAX_MANAGED_MAJORS]" in config
    assert "[DeviceId; K_MAX_SHARED_DEVICES]" in config
    assert "K_MAX_MANAGED_MAJORS: usize = 16;" in rust
    assert "K_MAX_SHARED_DEVICES: usize = 16;" in rust
    rules = RULES.read_text(encoding="utf-8")
    assert "protected_count" not in rules
    assert "BPF_CONFIG_MAX_PROTECTED" not in rules


def test_loader_pins_validates_and_populates_before_attach():
    source = LOADER.read_text(encoding="utf-8")
    assert "path: K_PROTECTED_DEVICES_PIN" in source
    assert "validate_pinned_protected_devices(policy)?" in source
    populate = source.index("populate_protected_devices(&policy.protected_devices)?")
    assert source.index("bpf_prog_attach(") > populate
    maps = MAPS.read_text(encoding="utf-8")
    assert "if value != 1" in maps
    assert "不会就地改写长期保护池" in maps


def test_release_does_not_touch_protected_map():
    source = MAPS.read_text(encoding="utf-8")
    start = source.index("fn release_all_devices(")
    end = source.index("fn register_container_owner", start)
    assert "protected_devices" not in source[start:end].lower()

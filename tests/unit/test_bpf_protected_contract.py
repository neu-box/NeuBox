"""Source/ABI contracts for the separate protected_devices map."""

from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
BPF = ROOT / "native" / "sandbox" / "bpf" / "device_block.bpf.c"
LOADER = ROOT / "native" / "sandbox" / "src" / "bpf.cpp"
HEADER = ROOT / "native" / "sandbox" / "src" / "sandbox.hpp"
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
    header = HEADER.read_text(encoding="utf-8")
    assert "std::uint32_t protected_count" not in header
    assert "DeviceId protected_devices[kMaxProtectedDevices]" not in header
    assert "sizeof(BpfConfig) == 4 + 4 * kMaxManagedMajors + 4 +" in header
    assert "8 * kMaxSharedDevices + 8 + 8" in header
    rules = RULES.read_text(encoding="utf-8")
    assert "protected_count" not in rules
    assert "BPF_CONFIG_MAX_PROTECTED" not in rules


def test_loader_pins_validates_and_populates_before_attach():
    source = LOADER.read_text(encoding="utf-8")
    assert "kProtectedDevicesPin" in source
    assert '{"protected_devices", kProtectedDevicesPin' in source
    assert "validate_pinned_protected_devices" in source
    assert "populate_protected_devices(policy.protected_devices);" in source
    populate = source.index("populate_protected_devices(policy.protected_devices);")
    attach = source.index("bpf_prog_attach", populate)
    assert populate < attach
    assert "entry.second != 1" in source
    assert "不会就地改写长期保护池" in source


def test_release_does_not_touch_protected_map():
    source = LOADER.read_text(encoding="utf-8")
    start = source.index("void release_all_devices(")
    end = source.index("void register_container_owner", start)
    body = source[start:end]
    assert "protected_devices" not in body
    assert "kProtectedDevicesPin" not in body

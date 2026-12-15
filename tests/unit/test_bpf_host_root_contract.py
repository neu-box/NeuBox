"""Source/ABI contract for the host-root BPF exemption.

Semantic branch tests live in native/sandbox/tests/bpf_policy_test.cpp and run
the shared pure helpers used by the BPF program.  This test pins the actual
BPF field selection and early-return/lookup ordering that cannot be executed
without loading a privileged program.
"""

from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
BPF = ROOT / "native" / "sandbox" / "bpf" / "device_block.bpf.c"
RULES = ROOT / "native" / "sandbox" / "bpf" / "device_policy_rules.h"


def test_bpf_uses_kernel_5_10_current_task_helper_and_fails_closed():
    source = BPF.read_text(encoding="utf-8")
    # The verified HCE 5.10 vendor kernel only permits the legacy task pointer
    # helper (#35) for this CGROUP_DEVICE program, not the BTF-typed helper
    # #158 introduced upstream in 5.11; other 5.10 builds require the
    # load-only verifier to confirm their own helper/BTF capabilities.
    assert source.count(
        "(struct task_struct*)bpf_get_current_task()"
    ) == 2
    assert "bpf_get_current_task_btf" not in source
    for function in (
        "read_current_mount_namespace",
        "read_current_credentials",
    ):
        start = source.index(f"int {function}(")
        end = source.index("\n}\n", start)
        body = source[start:end]
        assert "(struct task_struct*)bpf_get_current_task();" in body
        assert "if (!task)" in body
        assert "return 0;" in body


def test_bpf_reads_effective_uid_from_cred_not_real_uid_helper():
    source = BPF.read_text(encoding="utf-8")
    assert "#include \"device_policy_rules.h\"" in source
    assert "read_current_credentials" in source
    assert "&cred->euid.val" in source
    assert "&cred->user_ns" in source
    assert "nb_host_root_exempt" in source
    rules = RULES.read_text(encoding="utf-8")
    assert "host_user_ns" in rules
    assert "bpf_get_current_uid_gid(" not in source


def test_bpf_shared_helpers_carry_mount_failure_and_root_predicate():
    source = RULES.read_text(encoding="utf-8")
    assert "nb_mount_identity_ok" in source
    assert "mount_read_ok && mnt_ns != 0" in source
    assert "host_mnt_ns != 0" in source
    assert "host_user_ns != 0" in source
    assert "user_ns == config->host_user_ns" in source
    assert "euid == 0" in source


def test_bpf_early_returns_precede_identity_and_map_lookups():
    source = BPF.read_text(encoding="utf-8")
    body = source[source.index("int device_reserve("):]
    early_config = body.index("nb_config_capacity_valid")
    early_major = body.index("nb_major_is_managed")
    early_shared = body.index("nb_device_is_shared")
    mount_read = body.index("read_current_mount_namespace")
    map_lookup = body.index("bpf_map_lookup_elem(&reserved_devices")
    assert early_config < early_major < early_shared < mount_read < map_lookup
    assert "if (!nb_mount_identity_ok(mnt_ok, my_mnt_ns))" in body


def test_container_branch_precedes_host_root_exemption_expression():
    source = BPF.read_text(encoding="utf-8")
    body = source[source.index("int device_reserve("):]
    container_branch = body.index("if (is_container)")
    root_exemption = body.index("root_exempt = nb_host_root_exempt")
    assert container_branch < root_exemption

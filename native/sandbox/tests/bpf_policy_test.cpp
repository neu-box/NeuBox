// Rootless tests for the exact pure decision helpers called by device_reserve.
//
// The header is shared with the BPF C program; this test compiles the same
// functions as ordinary C++ and exercises the full branch matrix without
// loading, attaching, or pinning a BPF object.  It therefore tests policy
// semantics, not a copied copy of the BPF expression.

#include "../bpf/device_policy_rules.h"
#include "../src/sandbox.hpp"

#include <cstddef>
#include <iostream>
#include <string_view>

namespace {

static_assert(sizeof(struct bpf_config) ==
              sizeof(neu_box::sandbox::BpfConfig));
static_assert(offsetof(struct bpf_config, host_mnt_ns) ==
              offsetof(neu_box::sandbox::BpfConfig, host_mnt_ns));
static_assert(offsetof(struct bpf_config, host_user_ns) ==
              offsetof(neu_box::sandbox::BpfConfig, host_user_ns));

auto failures = 0;

void expect(bool condition, std::string_view name) {
    if (condition) {
        return;
    }
    ++failures;
    std::cerr << name << ": expected true\n";
}

auto decision(int config_ok, int managed, int shared, int container,
              int container_registered, int container_owner_matches,
              int root_exempt, int exact_reserved, int exact_owner_matches,
              int major_reserved, int host_protected = 0) -> int {
    return nb_device_access_decision(
        config_ok, managed, shared, container, container_registered,
        container_owner_matches, root_exempt, exact_reserved,
        exact_owner_matches, host_protected, major_reserved);
}

void test_mount_identity_failure_cannot_be_rescued_by_key_zero() {
    expect(nb_mount_identity_ok(0, 100) == 0,
           "failed mount namespace read denies before any map lookup");
    expect(nb_mount_identity_ok(1, 0) == 0,
           "zero mount namespace denies before container_owner[0] lookup");
    expect(nb_mount_identity_ok(1, 100) == 1,
           "successful non-zero mount namespace proceeds");
}

void test_early_validation_and_shared_devices() {
    // Invalid/truncated config denies even when everything else would allow.
    expect(decision(0, 1, 0, 0, 0, 0, 0, 0, 0, 0) == 0,
           "invalid config denies before any identity branch");
    // Unmanaged majors remain outside the policy.
    expect(decision(1, 0, 0, 0, 0, 0, 0, 1, 0, 1) == 1,
           "unmanaged major is outside policy");
    // Shared devices are allowed for host and container alike.
    expect(decision(1, 1, 1, 0, 0, 0, 0, 1, 0, 1) == 1,
           "shared managed device is allowed for host");
    expect(decision(1, 1, 1, 1, 0, 0, 0, 1, 0, 0) == 1,
           "shared managed device remains allowed for container");
}

void test_host_root_exemption() {
    struct bpf_config config = {};
    config.host_mnt_ns = 100;
    config.host_user_ns = 200;

    expect(nb_host_root_exempt(&config, 1, 100, 200, 0) == 1,
           "host root with matching mnt/user namespaces is exempt");
    expect(nb_host_root_exempt(&config, 1, 100, 200, 1000) == 0,
           "non-root effective UID is not exempt");
    expect(nb_host_root_exempt(&config, 0, 100, 200, 0) == 0,
           "identity read failure is not exempt");
    expect(nb_host_root_exempt(&config, 1, 101, 200, 0) == 0,
           "different mount namespace is not exempt");
    expect(nb_host_root_exempt(&config, 1, 100, 201, 0) == 0,
           "different user namespace (rootless container) is not exempt");

    config.host_user_ns = 0;
    expect(nb_host_root_exempt(&config, 1, 100, 0, 0) == 0,
           "missing configured host user namespace never exempts");
    config.host_mnt_ns = 0;
    config.host_user_ns = 200;
    expect(nb_host_root_exempt(&config, 1, 0, 200, 0) == 0,
           "missing configured host mount namespace never exempts");
}

void test_host_nonroot_old_authorization() {
    // Foreign reservation: non-root denied; own reservation allowed.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 1, 0, 0) == 0,
           "host non-root foreign exact reservation denied");
    expect(decision(1, 1, 0, 0, 0, 0, 0, 1, 1, 0) == 1,
           "host non-root own exact reservation allowed");
    expect(decision(1, 1, 0, 0, 0, 0, 0, 0, 0, 1) == 0,
           "host non-root other major reservation denied");
    expect(decision(1, 1, 0, 0, 0, 0, 0, 0, 0, 0) == 1,
           "unreserved host card keeps historical allow");
}

void test_host_root_can_use_foreign_reserved_card() {
    expect(decision(1, 1, 0, 0, 0, 0, 1, 1, 0, 0) == 1,
           "host root bypasses foreign exact reservation");
    expect(decision(1, 1, 0, 0, 0, 0, 1, 0, 0, 1) == 1,
           "host root bypasses other-cgroup major reservation");
}

void test_protected_pool_truth_table() {
    // Ordinary host caller: protected denies, even when otherwise unreserved.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 1) == 0,
           "protected host device denies ordinary caller");
    // An actual dynamic reservation still wins for its owner.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 1, 1, 0, 1) == 1,
           "owner reservation remains allowed on protected device");
    // Foreign dynamic reservation remains denied.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 1) == 0,
           "foreign reservation denied on protected device");
    // Verified host root still sees all cards.
    expect(decision(1, 1, 0, 0, 0, 0, 1, 0, 0, 0, 1) == 1,
           "verified host root bypasses protected pool");
    // Container root cannot bypass: container branch decides first.
    expect(decision(1, 1, 0, 1, 1, 0, 1, 1, 0, 0, 1) == 0,
           "container root does not bypass protected/owner policy");
    expect(decision(1, 1, 0, 1, 1, 1, 1, 1, 1, 0, 1) == 1,
           "registered container with actual owner reservation allowed");
    // Unreserved unprotected retains historical allow.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0) == 1,
           "unprotected unreserved host card still allowed");
    // Existing reserved-major gate remains after protected check.
    expect(decision(1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0) == 0,
           "reserved-major policy preserved");
}

void test_container_branch_precedes_root_exemption() {
    // Even a fabricated root exemption must not bypass the container branch.
    expect(decision(1, 1, 0, 1, 0, 0, 1, 0, 0, 0) == 0,
           "unregistered container denied despite root exemption flag");
    expect(decision(1, 1, 0, 1, 1, 0, 1, 1, 0, 0) == 0,
           "registered container without matching owner denied");
    expect(decision(1, 1, 0, 1, 1, 1, 1, 1, 1, 0) == 1,
           "registered container with matching owned card allowed");
}

} // namespace

auto main() -> int {
    test_mount_identity_failure_cannot_be_rescued_by_key_zero();
    test_early_validation_and_shared_devices();
    test_host_root_exemption();
    test_host_nonroot_old_authorization();
    test_host_root_can_use_foreign_reserved_card();
    test_protected_pool_truth_table();
    test_container_branch_precedes_root_exemption();
    if (failures != 0) {
        std::cerr << failures << " bpf policy expectation(s) failed\n";
        return 1;
    }
    std::cout << "bpf policy tests passed\n";
    return 0;
}

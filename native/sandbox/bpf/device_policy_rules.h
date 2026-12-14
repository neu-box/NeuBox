// Pure, vendor-neutral device-access decisions shared by the BPF program and
// the rootless native policy test harness.
//
// This header deliberately contains no BPF helpers and no kernel types: the
// BPF object includes it after bpf_helpers.h, while the native test compiles it
// as ordinary C++.  Keeping the branch order here makes it testable without
// loading or attaching a BPF program.
#ifndef NEU_BOX_BPF_DEVICE_POLICY_RULES_H
#define NEU_BOX_BPF_DEVICE_POLICY_RULES_H

#define BPF_CONFIG_MAX_MAJORS 16
#define BPF_CONFIG_MAX_SHARED 16

// Layout must match native/sandbox/src/sandbox.hpp BpfConfig and the packaged
// verifier probe.  The loader checks .rodata value_size before every load.
struct dev_key {
    unsigned int major;
    unsigned int minor;
};

struct bpf_config {
    unsigned int major_count;
    unsigned int majors[BPF_CONFIG_MAX_MAJORS];
    unsigned int shared_count;
    struct dev_key shared[BPF_CONFIG_MAX_SHARED];
    unsigned long long host_mnt_ns;
    unsigned long long host_user_ns;
};

static inline int nb_config_capacity_valid(const volatile struct bpf_config *config) {
    return config->major_count <= BPF_CONFIG_MAX_MAJORS &&
           config->shared_count <= BPF_CONFIG_MAX_SHARED;
}

static inline int nb_major_is_managed(const volatile struct bpf_config *config,
                                      unsigned int major) {
    unsigned int count = config->major_count;
    for (unsigned int index = 0; index < BPF_CONFIG_MAX_MAJORS; ++index) {
        if (index >= count) {
            break;
        }
        if (config->majors[index] == major) {
            return 1;
        }
    }
    return 0;
}

static inline int nb_device_is_shared(const volatile struct bpf_config *config,
                                      unsigned int major, unsigned int minor) {
    unsigned int count = config->shared_count;
    for (unsigned int index = 0; index < BPF_CONFIG_MAX_SHARED; ++index) {
        if (index >= count) {
            break;
        }
        if (config->shared[index].major == major &&
            config->shared[index].minor == minor) {
            return 1;
        }
    }
    return 0;
}

// Host-root exemption is intentionally narrow and vendor-neutral: the
// credential read must have succeeded, both trusted namespaces must be
// configured and match, and the effective UID must be 0.  A root UID in another
// mount/user namespace (notably a container or rootless user namespace) never
// qualifies.
// A managed, non-shared device must have a successfully read, non-zero mount
// namespace before any container_owner lookup.  In particular, a failed read
// must never fall through to container_owner[0].
static inline int nb_mount_identity_ok(int mount_read_ok,
                                       unsigned long long mnt_ns) {
    return mount_read_ok && mnt_ns != 0;
}

static inline int nb_host_root_exempt(const volatile struct bpf_config *config,
                                      int identity_ok,
                                      unsigned long long mnt_ns,
                                      unsigned long long user_ns,
                                      unsigned int euid) {
    return identity_ok && config->host_mnt_ns != 0 && config->host_user_ns != 0 &&
           mnt_ns == config->host_mnt_ns && user_ns == config->host_user_ns &&
           euid == 0;
}

// Final allow/deny decision.  Container classification and authorization run
// before the host-root exemption: a root credential must never bypass the
// container branch.  For host processes an owned dynamic reservation wins;
// then protected-pool denial applies; then the old per-cgroup major/unreserved
// rules remain for non-root callers.
static inline int nb_device_access_decision(int config_ok,
                                            int managed,
                                            int shared,
                                            int is_container,
                                            int container_registered,
                                            int container_owner_matches,
                                            int host_root_exempt,
                                            int host_exact_reserved,
                                            int host_exact_owner_matches,
                                            int host_protected,
                                            int host_major_reserved) {
    if (!config_ok) {
        return 0;
    }
    if (!managed) {
        return 1;
    }
    if (shared) {
        return 1;
    }
    if (is_container) {
        if (!container_registered) {
            return 0;
        }
        return container_owner_matches ? 1 : 0;
    }
    if (host_root_exempt) {
        return 1;
    }
    if (host_exact_reserved) {
        return host_exact_owner_matches ? 1 : 0;
    }
    // A long-term protected card denies ordinary host callers unless their own
    // dynamic reservation was found above.  It is checked before the
    // historical major/unreserved fallbacks, but never before the container
    // branch or a verified host-root exemption.
    if (host_protected) {
        return 0;
    }
    if (host_major_reserved) {
        return 0;
    }
    return 1;
}

#endif

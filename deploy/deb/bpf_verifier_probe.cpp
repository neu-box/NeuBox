// One-shot verifier probe for the packaged BPF object.
//
// It loads (and immediately closes) the object with the same .rodata values as
// the native sandbox loader on the target node:
//   managed majors = 195
//   shared devices = 195:255
//   host_mnt_ns    = the caller's mount namespace inode
//   host_user_ns   = the caller's user namespace inode
//
// There is deliberately NO attach, NO pin, NO cgroup operation, and NO update
// to any map.  The kernel verifier still runs and can report helper/CO-RE
// incompatibilities before the old Worker is stopped.  The BPF C source and
// its policy/layout are not modified.
//
// Build (Ubuntu 20.04 example):
//   g++ -std=c++17 -O2 -D_GNU_SOURCE \
//       -I"$LIBBPF_UAPI_DIR" $(pkg-config --cflags libbpf) \
//       bpf_verifier_probe.cpp "$LIBBPF_A" \
//       $(pkg-config --libs --static libbpf | sed 's/-lbpf//g') \
//       -o /tmp/neubox-bpf-verify-load
//
// Run as root:
//   /tmp/neubox-bpf-verify-load /path/to/device_block.o

#include <bpf/bpf.h>
#include <bpf/libbpf.h>
#include <linux/bpf.h>

#include <sys/stat.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string_view>

namespace {

constexpr std::size_t kMaxManagedMajors = 16;
constexpr std::size_t kMaxSharedDevices = 16;

struct DeviceId {
    std::uint32_t major;
    std::uint32_t minor;
};

// Must stay byte-for-byte aligned with native/sandbox/src/sandbox.hpp's
// BpfConfig (and therefore with the BPF object's struct bpf_config).  The
// probe refuses to load if the object's .rodata value_size disagrees.
struct BpfConfig {
    std::uint32_t major_count;
    std::uint32_t majors[kMaxManagedMajors];
    std::uint32_t shared_count;
    DeviceId shared[kMaxSharedDevices];
    std::uint64_t host_mnt_ns;
    std::uint64_t host_user_ns;
};

static_assert(sizeof(DeviceId) == 8);
static_assert(sizeof(BpfConfig) ==
              4 + 4 * kMaxManagedMajors + 4 + 8 * kMaxSharedDevices + 8 + 8);

bool ends_with_rodata(std::string_view name) {
    return name.size() >= 7 && name.substr(name.size() - 7) == ".rodata";
}

std::uint64_t namespace_of_self(const char* name) {
    struct stat information {};
    if (::stat(name, &information) != 0) {
        std::perror("stat namespace");
        return 0;
    }
    return static_cast<std::uint64_t>(information.st_ino);
}

int fail(const char* operation) {
    std::fprintf(stderr, "probe failed: %s\n", operation);
    return 1;
}

} // namespace

int main(int argc, char** argv) {
    if (argc != 2) {
        std::fprintf(stderr, "usage: %s <device_block.o>\n", argv[0]);
        return 2;
    }

    bpf_object* object = bpf_object__open_file(argv[1], nullptr);
    const long open_error = libbpf_get_error(object);
    if (open_error != 0) {
        std::fprintf(stderr, "probe failed: open %s: %s\n", argv[1],
                     std::strerror(static_cast<int>(-open_error)));
        return 1;
    }

    int result = 1;
    bpf_program* program = bpf_object__find_program_by_name(object, "device_reserve");
    if (program == nullptr) {
        fail("device_reserve program missing");
        goto done;
    }
    for (const char* map_name :
         {"reserved_devices", "reserved_majors", "container_owner",
          "protected_devices"}) {
        if (bpf_object__find_map_by_name(object, map_name) == nullptr) {
            std::fprintf(stderr, "probe failed: map %s missing\n", map_name);
            goto done;
        }
    }

    {
        bpf_map* rodata = nullptr;
        bpf_map* map = nullptr;
        bpf_object__for_each_map(map, object) {
            if (ends_with_rodata(bpf_map__name(map))) {
                rodata = map;
                break;
            }
        }
        if (rodata == nullptr) {
            fail(".rodata map missing");
            goto done;
        }
        const std::uint32_t value_size = bpf_map__value_size(rodata);
        if (value_size != sizeof(BpfConfig)) {
            std::fprintf(stderr,
                         "probe failed: .rodata value_size %u != probe BpfConfig %zu\n",
                         value_size, sizeof(BpfConfig));
            goto done;
        }
        BpfConfig config {};
        config.major_count = 1;
        config.majors[0] = 195;
        config.shared_count = 1;
        config.shared[0] = DeviceId{195, 255};
        config.host_mnt_ns = namespace_of_self("/proc/self/ns/mnt");
        config.host_user_ns = namespace_of_self("/proc/self/ns/user");
        if (config.host_mnt_ns == 0 || config.host_user_ns == 0) {
            goto done;
        }
        if (bpf_map__set_initial_value(rodata, &config, sizeof(config)) != 0) {
            fail("bpf_map__set_initial_value(.rodata)");
            goto done;
        }
        std::printf("probe: .rodata majors=195 shared=195:255 protected=empty "
                    "host_mnt_ns=%llu host_user_ns=%llu\n",
                    static_cast<unsigned long long>(config.host_mnt_ns),
                    static_cast<unsigned long long>(config.host_user_ns));
    }

    if (bpf_object__load(object) != 0) {
        // libbpf has already printed the verifier log to stderr.
        fail("bpf_object__load (verifier rejected the object)");
        goto done;
    }

    {
        bpf_prog_info information {};
        __u32 size = sizeof(information);
        if (bpf_obj_get_info_by_fd(bpf_program__fd(program), &information,
                                   &size) == 0) {
            std::printf("probe: loaded program id=%u (verifier OK)\n",
                        information.id);
        } else {
            std::printf("probe: loaded (verifier OK)\n");
        }
    }
    result = 0;

done:
    // Closing unloads the transient program/maps.  No pin, attach, or map write
    // happened, so the old Worker's state is untouched.
    bpf_object__close(object);
    return result;
}

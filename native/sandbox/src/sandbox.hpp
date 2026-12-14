#ifndef NEU_BOX_NATIVE_SANDBOX_HPP
#define NEU_BOX_NATIVE_SANDBOX_HPP

#include <cstdint>
#include <filesystem>
#include <iosfwd>
#include <optional>
#include <string>
#include <string_view>
#include <sys/types.h>
#include <utility>
#include <vector>

namespace neu_box::sandbox {

inline constexpr std::string_view kCgroupRoot = "/sys/fs/cgroup";
inline constexpr std::string_view kCgroupPrefix = "sandbox_";

inline constexpr std::string_view kBpfProgramPin =
    "/sys/fs/bpf/device_block";
inline constexpr std::string_view kBpfMapDirectory =
    "/sys/fs/bpf/sandbox_maps";
inline constexpr std::string_view kReservedDevicesPin =
    "/sys/fs/bpf/sandbox_maps/reserved_devices";
inline constexpr std::string_view kReservedMajorsPin =
    "/sys/fs/bpf/sandbox_maps/reserved_majors";
inline constexpr std::string_view kContainerOwnerPin =
    "/sys/fs/bpf/sandbox_maps/container_owner";
inline constexpr std::string_view kProtectedDevicesPin =
    "/sys/fs/bpf/sandbox_maps/protected_devices";

inline constexpr std::string_view kLockFile =
    "/run/neu-box/sandbox.lock";

struct DeviceId {
    std::uint32_t major;
    std::uint32_t minor;
};

auto operator==(const DeviceId& left, const DeviceId& right) -> bool;
auto operator!=(const DeviceId& left, const DeviceId& right) -> bool;

struct CgroupMajorKey {
    std::uint64_t cgroup_id;
    std::uint32_t major;
    std::uint32_t padding;
};

// .rodata 中两份清单的容量。必须与 bpf/device_block.bpf.c 的
// BPF_CONFIG_MAX_MAJORS / BPF_CONFIG_MAX_SHARED 一致；超限清单在解析阶段
// 直接失败，不截断。
inline constexpr std::size_t kMaxManagedMajors = 16;
inline constexpr std::size_t kMaxSharedDevices = 16;
inline constexpr std::size_t kMaxProtectedDevices = 16;

// .rodata 布局，必须与 bpf/device_block.bpf.c 的 struct bpf_config 一致。
// 加载时会用 bpf_map__value_size() 复核，不一致直接拒绝加载；旧的 pinned
// 程序也会因为布局/关联不符被拒绝复用。
struct BpfConfig {
    std::uint32_t major_count;
    std::uint32_t majors[kMaxManagedMajors];
    std::uint32_t shared_count;
    DeviceId shared[kMaxSharedDevices];
    std::uint64_t host_mnt_ns;
    std::uint64_t host_user_ns;
};

// 一份规范化后的受管策略: 受管 major 清单 + 精确共享设备清单。
// 两份清单都去重升序，容量有界；行情来自用户态配置，native 侧不认识厂商
// 常量。它只决定 BPF 的判定覆盖范围，不代表可分配设备。
struct BpfPolicy {
    std::vector<std::uint32_t> managed_majors;
    std::vector<DeviceId> shared_devices;
    std::vector<DeviceId> protected_devices;
};

// 把一份策略规范化（去重升序）并校验容量；不合法时抛异常。容量按最终
// 规范化集合计算，超限一律失败，不截断。
auto normalize_bpf_policy(const BpfPolicy& policy) -> BpfPolicy;

// 私有 CLI 参数解析: "195,236" 形式的 major 清单与 "195:255,236:0" 形式的
// 精确共享清单。空串表示空清单（显式关闭），非法项或溢出抛异常。
auto parse_managed_majors(std::string_view text) -> std::vector<std::uint32_t>;
auto parse_shared_devices(std::string_view text) -> std::vector<DeviceId>;
auto parse_protected_devices(std::string_view text) -> std::vector<DeviceId>;

// BpfConfig 与 BpfPolicy 的互转。任一方向的容量/解析问题都抛异常：坏配置
// 不能被当成"范围外放行"。
auto policy_from_config(const BpfConfig& config) -> BpfPolicy;
auto config_from_policy(const BpfPolicy& policy, std::uint64_t host_mnt_ns,
                        std::uint64_t host_user_ns) -> BpfConfig;

// 比对 pinned .rodata 里的实际配置与期望策略；一致返回空串，不一致返回
// 可读差异描述。两个 host namespace 都是非零的信任身份；缺失一律不匹配。
auto describe_config_mismatch(const BpfConfig& actual, const BpfPolicy& expected,
                             std::uint64_t host_mnt_ns,
                             std::uint64_t host_user_ns) -> std::string;

static_assert(sizeof(DeviceId) == 8);
static_assert(sizeof(CgroupMajorKey) == 16);
static_assert(sizeof(BpfConfig) == 4 + 4 * kMaxManagedMajors + 4 +
                                   8 * kMaxSharedDevices + 8 + 8);
static_assert(sizeof(BpfConfig) % 8 == 0);

class ProcessLock {
public:
    ProcessLock();
    ~ProcessLock();

    ProcessLock(const ProcessLock&) = delete;
    auto operator=(const ProcessLock&) -> ProcessLock& = delete;

  private:
    int descriptor_;
};

void ensure_bpf_ready(const std::filesystem::path& object_path,
                      const BpfPolicy& policy);
void validate_bpf_list_ready(const std::filesystem::path& object_path);
void validate_bpf_status_ready(const std::filesystem::path& object_path);
void require_bpf_ready();
void unload_bpf();
void validate_reservation_conflicts(
    std::uint64_t cgroup_id,
    const std::vector<DeviceId>& requested,
    const std::vector<std::pair<DeviceId, std::uint64_t>>& existing);
void reserve_devices(std::uint64_t cgroup_id,
                     const std::vector<DeviceId>& devices);
void populate_protected_devices(const std::vector<DeviceId>& devices);
void release_all_devices(std::uint64_t cgroup_id);
void dump_bpf_maps(std::ostream& output);

// 容器归属登记: key = 容器 init 进程的 mount namespace inum。
// 容器不持有授权，登记只是把它挂到某个沙盒的授权上；沙盒销毁时一并清理。
void register_container_owner(std::uint64_t mount_namespace,
                              std::uint64_t cgroup_id);
void unregister_container_owner(std::uint64_t mount_namespace);
auto container_owner_of(std::uint64_t mount_namespace) -> std::optional<std::uint64_t>;
auto container_owners() -> std::vector<std::pair<std::uint64_t, std::uint64_t>>;

auto create_cgroup(std::string_view name, std::uint64_t cpu_count,
                   std::uint64_t memory_bytes) -> std::uint64_t;

// /proc/<pid>/ns/mnt 的 st_ino。与 BPF 里 CO-RE 读到的 ns.inum 是同一个数，
// 两侧不需要换算。
auto mount_namespace_of(pid_t pid) -> std::uint64_t;
auto user_namespace_of(pid_t pid) -> std::uint64_t;
void join_cgroup(std::string_view name, pid_t pid);
void destroy_cgroup(std::string_view name);
void show_cgroup_status(std::string_view name, std::ostream& output);
void show_cgroup_processes(std::string_view name, std::ostream& output);
auto cgroup_names() -> std::vector<std::string>;
auto state_names() -> std::vector<std::string>;
auto cgroup_exists(std::string_view name) -> bool;
auto cgroup_id(std::string_view name) -> std::uint64_t;

void validate_sandbox_name(std::string_view name);
void write_state_cgroup_id(std::string_view name, std::uint64_t cgroup_id);
auto read_state_cgroup_id(std::string_view name) -> std::uint64_t;
auto state_exists(std::string_view name) -> bool;
void remove_state(std::string_view name);
void remove_all_state();

}  // namespace neu_box::sandbox

#endif

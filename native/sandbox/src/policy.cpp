#include "sandbox.hpp"

#include <algorithm>
#include <charconv>
#include <cstring>
#include <limits>
#include <set>
#include <stdexcept>
#include <string>
#include <vector>

namespace neu_box::sandbox {
namespace {

auto parse_u32(std::string_view text, std::string_view description) -> std::uint32_t {
    if (text.empty()) {
        throw std::invalid_argument(std::string(description) + "不能为空");
    }
    std::uint64_t value = 0;
    const char* first = text.data();
    const char* last = first + text.size();
    const auto result = std::from_chars(first, last, value, 10);
    if (result.ec != std::errc() || result.ptr != last) {
        throw std::invalid_argument("非法" + std::string(description) + ": " +
                                    std::string(text));
    }
    if (value > std::numeric_limits<std::uint32_t>::max()) {
        throw std::invalid_argument(std::string(description) + "超出 uint32 范围: " +
                                    std::string(text));
    }
    return static_cast<std::uint32_t>(value);
}

auto split_tokens(std::string_view text) -> std::vector<std::string_view> {
    std::vector<std::string_view> tokens;
    std::size_t index = 0;
    while (index < text.size()) {
        while (index < text.size() &&
               (text[index] == ',' || text[index] == ' ' || text[index] == '\t' ||
                text[index] == '\n' || text[index] == '\r')) {
            ++index;
        }
        const std::size_t start = index;
        while (index < text.size() && text[index] != ',' && text[index] != ' ' &&
               text[index] != '\t' && text[index] != '\n' && text[index] != '\r') {
            ++index;
        }
        if (index > start) {
            tokens.push_back(text.substr(start, index - start));
        }
    }
    return tokens;
}

auto device_text(const DeviceId& device) -> std::string {
    return std::to_string(device.major) + ':' + std::to_string(device.minor);
}

auto major_list_text(const std::vector<std::uint32_t>& majors) -> std::string {
    std::string text = "[";
    for (std::size_t index = 0; index < majors.size(); ++index) {
        if (index != 0) {
            text += ", ";
        }
        text += std::to_string(majors[index]);
    }
    text += ']';
    return text;
}

auto device_list_text(const std::vector<DeviceId>& devices) -> std::string {
    std::string text = "[";
    for (std::size_t index = 0; index < devices.size(); ++index) {
        if (index != 0) {
            text += ", ";
        }
        text += device_text(devices[index]);
    }
    text += ']';
    return text;
}

void check_capacity(std::size_t majors, std::size_t shared,
                    std::size_t protected_count) {
    if (majors > kMaxManagedMajors) {
        throw std::invalid_argument("受管 major 清单超过上限 " +
                                    std::to_string(kMaxManagedMajors) + " 项: 实际 " +
                                    std::to_string(majors) + " 项");
    }
    if (shared > kMaxSharedDevices) {
        throw std::invalid_argument("共享设备清单超过上限 " +
                                    std::to_string(kMaxSharedDevices) + " 项: 实际 " +
                                    std::to_string(shared) + " 项");
    }
    if (protected_count > kMaxProtectedDevices) {
        throw std::invalid_argument("保护设备清单超过上限 " +
                                    std::to_string(kMaxProtectedDevices) + " 项: 实际 " +
                                    std::to_string(protected_count) + " 项");
    }
}

} // namespace

auto operator==(const DeviceId& left, const DeviceId& right) -> bool {
    return left.major == right.major && left.minor == right.minor;
}

auto operator!=(const DeviceId& left, const DeviceId& right) -> bool {
    return !(left == right);
}

auto normalize_bpf_policy(const BpfPolicy& policy) -> BpfPolicy {
    const auto device_less = [](const DeviceId& left, const DeviceId& right) {
        return left.major != right.major ? left.major < right.major
                                         : left.minor < right.minor;
    };
    BpfPolicy normalized;
    normalized.managed_majors = policy.managed_majors;
    normalized.shared_devices = policy.shared_devices;
    normalized.protected_devices = policy.protected_devices;
    // 先去重排序再校验容量: 容量按最终规范化集合计算，重复项不该占用名额。
    std::sort(normalized.managed_majors.begin(), normalized.managed_majors.end());
    normalized.managed_majors.erase(
        std::unique(normalized.managed_majors.begin(), normalized.managed_majors.end()),
        normalized.managed_majors.end());
    std::sort(normalized.shared_devices.begin(), normalized.shared_devices.end(),
              [](const DeviceId& left, const DeviceId& right) {
                  return left.major != right.major ? left.major < right.major
                                                   : left.minor < right.minor;
              });
    normalized.shared_devices.erase(
        std::unique(normalized.shared_devices.begin(), normalized.shared_devices.end(),
                    [](const DeviceId& left, const DeviceId& right) {
                        return left.major == right.major && left.minor == right.minor;
                    }),
        normalized.shared_devices.end());
    std::sort(normalized.protected_devices.begin(), normalized.protected_devices.end(),
              [](const DeviceId& left, const DeviceId& right) {
                  return left.major != right.major ? left.major < right.major
                                                   : left.minor < right.minor;
              });
    normalized.protected_devices.erase(
        std::unique(normalized.protected_devices.begin(), normalized.protected_devices.end(),
                    [](const DeviceId& left, const DeviceId& right) {
                        return left.major == right.major && left.minor == right.minor;
                    }),
        normalized.protected_devices.end());
    check_capacity(normalized.managed_majors.size(), normalized.shared_devices.size(),
                   normalized.protected_devices.size());
    const std::set<std::uint32_t> managed(normalized.managed_majors.begin(),
                                           normalized.managed_majors.end());
    const std::set<DeviceId, decltype(device_less)> shared(
        normalized.shared_devices.begin(), normalized.shared_devices.end(),
        device_less);
    for (const DeviceId& device : normalized.protected_devices) {
        if (managed.count(device.major) == 0) {
            throw std::invalid_argument(
                "保护设备的 major 不在受管清单内: " + device_text(device));
        }
        if (shared.count(device) != 0) {
            throw std::invalid_argument(
                "保护设备同时被声明为共享设备: " + device_text(device));
        }
    }
    return normalized;
}

auto parse_managed_majors(std::string_view text) -> std::vector<std::uint32_t> {
    std::vector<std::uint32_t> majors;
    for (const std::string_view token : split_tokens(text)) {
        majors.push_back(parse_u32(token, "受管 major"));
    }
    return majors;
}

auto parse_shared_devices(std::string_view text) -> std::vector<DeviceId> {
    std::vector<DeviceId> devices;
    for (const std::string_view token : split_tokens(text)) {
        const std::size_t colon = token.find(':');
        if (colon == std::string_view::npos) {
            // 只接受精确 major:minor: 通配（"major:*"）与裸 major 都不合法，
            // 否则"共享这些设备"会变成一条范围极大的放行规则。
            throw std::invalid_argument("非法共享设备（需要精确 major:minor）: " +
                                        std::string(token));
        }
        const std::uint32_t major = parse_u32(token.substr(0, colon), "共享设备 major");
        const std::uint32_t minor = parse_u32(token.substr(colon + 1), "共享设备 minor");
        devices.push_back({major, minor});
    }
    return devices;
}

auto parse_protected_devices(std::string_view text) -> std::vector<DeviceId> {
    std::vector<DeviceId> devices;
    for (const std::string_view token : split_tokens(text)) {
        const std::size_t colon = token.find(':');
        if (colon == std::string_view::npos) {
            throw std::invalid_argument("非法保护设备（需要精确 major:minor）: " +
                                        std::string(token));
        }
        const std::uint32_t major = parse_u32(token.substr(0, colon), "保护设备 major");
        const std::uint32_t minor = parse_u32(token.substr(colon + 1), "保护设备 minor");
        devices.push_back({major, minor});
    }
    return devices;
}

auto policy_from_config(const BpfConfig& config) -> BpfPolicy {
    if (config.major_count > kMaxManagedMajors) {
        throw std::runtime_error(".rodata 受管 major 数量超限: " +
                                 std::to_string(config.major_count) + " > " +
                                 std::to_string(kMaxManagedMajors));
    }
    if (config.shared_count > kMaxSharedDevices) {
        throw std::runtime_error(".rodata 共享设备数量超限: " +
                                 std::to_string(config.shared_count) + " > " +
                                 std::to_string(kMaxSharedDevices));
    }
    BpfPolicy policy;
    for (std::uint32_t index = 0; index < config.major_count; ++index) {
        policy.managed_majors.push_back(config.majors[index]);
    }
    for (std::uint32_t index = 0; index < config.shared_count; ++index) {
        policy.shared_devices.push_back(config.shared[index]);
    }
    // 内核里的配置应当已经是规范化形态；这里规范化只是为了比对，不掩盖
    // 容量或解析错误（上面已经拒过）。
    return normalize_bpf_policy(policy);
}

auto config_from_policy(const BpfPolicy& policy, std::uint64_t host_mnt_ns,
                        std::uint64_t host_user_ns) -> BpfConfig {
    if (host_mnt_ns == 0) {
        throw std::invalid_argument("宿主 mount namespace 不能为 0");
    }
    if (host_user_ns == 0) {
        throw std::invalid_argument("宿主 user namespace 不能为 0");
    }
    const BpfPolicy normalized = normalize_bpf_policy(policy);
    BpfConfig config{};
    config.major_count = static_cast<std::uint32_t>(normalized.managed_majors.size());
    for (std::size_t index = 0; index < normalized.managed_majors.size(); ++index) {
        config.majors[index] = normalized.managed_majors[index];
    }
    config.shared_count = static_cast<std::uint32_t>(normalized.shared_devices.size());
    for (std::size_t index = 0; index < normalized.shared_devices.size(); ++index) {
        config.shared[index] = normalized.shared_devices[index];
    }
    config.host_mnt_ns = host_mnt_ns;
    config.host_user_ns = host_user_ns;
    return config;
}

auto describe_config_mismatch(const BpfConfig& actual, const BpfPolicy& expected,
                              std::uint64_t host_mnt_ns,
                              std::uint64_t host_user_ns) -> std::string {
    // 比较必须对着**规范化后**的期望值做: 调用方给的清单可能乱序或带重复，
    // 那和内核里已经规范化过的清单是同一份策略，不能报成不一致。
    BpfConfig wanted{};
    BpfPolicy normalized;
    try {
        normalized = normalize_bpf_policy(expected);
        wanted = config_from_policy(normalized, host_mnt_ns, host_user_ns);
    } catch (const std::exception& error) {
        return std::string("期望策略不合法: ") + error.what();
    }
    if (actual.major_count > kMaxManagedMajors) {
        return ".rodata 受管 major 数量超限: " + std::to_string(actual.major_count) + " > " +
               std::to_string(kMaxManagedMajors);
    }
    if (actual.shared_count > kMaxSharedDevices) {
        return ".rodata 共享设备数量超限: " + std::to_string(actual.shared_count) + " > " +
               std::to_string(kMaxSharedDevices);
    }
    BpfPolicy observed;
    try {
        observed = policy_from_config(actual);
    } catch (const std::exception& error) {
        return std::string("无法解析 pinned 配置: ") + error.what();
    }
    if (observed.managed_majors != normalized.managed_majors) {
        return "受管 major 清单不一致: 期望 " + major_list_text(normalized.managed_majors) +
               "，实际 " + major_list_text(observed.managed_majors);
    }
    if (observed.shared_devices != normalized.shared_devices) {
        return "共享设备清单不一致: 期望 " + device_list_text(normalized.shared_devices) +
               "，实际 " + device_list_text(observed.shared_devices);
    }
    if (actual.host_mnt_ns != wanted.host_mnt_ns) {
        return "宿主 mount namespace 不一致: 期望 " + std::to_string(wanted.host_mnt_ns) +
               "，实际 " + std::to_string(actual.host_mnt_ns);
    }
    if (actual.host_user_ns != wanted.host_user_ns) {
        return "宿主 user namespace 不一致: 期望 " + std::to_string(wanted.host_user_ns) +
               "，实际 " + std::to_string(actual.host_user_ns);
    }
    return {};
}

} // namespace neu_box::sandbox

// BpfPolicy / pinned 读取路径的用户态行为测试。
//
// 这些用例跑的是生产代码本身（policy.cpp 的解析/规范化/比对，pinned.cpp 的
// 关联-map 读取路径），只把内核数据来源换成假实现。它们不加载、不 attach 任何
// BPF，也不需要 root、bpffs 或 pin。
//
// 真实对象名字来自本机 libbpf 1.2.2 对 device_block.o 的纯用户态 open:
// .rodata 在 kernel 里的名字是 "device_b.rodata"（文件名前缀 + 截断到
// BPF_OBJ_NAME_LEN）。这条用例直接用它做正向读取，避免再把"字面等于
// .rodata"的错误假设写回来。

#include "pinned.hpp"
#include "sandbox.hpp"

#include <linux/bpf.h>

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <exception>
#include <iostream>
#include <limits>
#include <string>
#include <string_view>
#include <vector>

namespace {

using neu_box::sandbox::BpfConfig;
using neu_box::sandbox::BpfInspection;
using neu_box::sandbox::BpfPolicy;
using neu_box::sandbox::BpfReloadRequired;
using neu_box::sandbox::DeviceId;

auto failures = 0;

void expect(bool condition, std::string_view name, std::string_view detail = {}) {
    if (condition) {
        return;
    }
    ++failures;
    std::cerr << name << ": expected true";
    if (!detail.empty()) {
        std::cerr << " (" << detail << ")";
    }
    std::cerr << '\n';
}

template <typename Function>
void expect_throws(std::string_view name, Function&& function) {
    try {
        function();
    } catch (const std::exception&) {
        return;
    }
    ++failures;
    std::cerr << name << ": expected an exception\n";
}

auto config_with(std::vector<std::uint32_t> majors, std::vector<DeviceId> shared,
                 std::uint64_t host_mnt = 4242,
                 std::uint64_t host_user = 5000) -> BpfConfig {
    return neu_box::sandbox::config_from_policy(
        BpfPolicy{std::move(majors), std::move(shared), {}}, host_mnt, host_user);
}

// ── 假的内核数据来源 ─────────────────────────────────────────────
//
// 只模拟查询接口的形状，判定逻辑仍然跑 pinned.cpp 里的生产代码。
struct FakeMap {
    __u32 id;
    bpf_map_info info;
    BpfConfig value{};
    bool lookup_fails = false;
};

class FakeInspection final : public BpfInspection {
  public:
    std::vector<__u32> ids;
    std::vector<FakeMap> maps;
    bool map_ids_fail = false;
    bool open_fail = false;
    bool info_fail = false;

    auto map_ids(int /*program_fd*/) -> std::vector<__u32> override {
        if (map_ids_fail) {
            throw std::runtime_error("map ids unavailable");
        }
        return ids;
    }

    auto open_map(__u32 id) -> int override {
        if (open_fail) {
            throw std::runtime_error("open failed");
        }
        for (std::size_t index = 0; index < maps.size(); ++index) {
            if (maps[index].id == id) {
                return static_cast<int>(index) + 1;
            }
        }
        throw std::runtime_error("unknown map id");
    }

    void close_map(int /*map_fd*/) override {}

    auto map_info(int map_fd) -> bpf_map_info override {
        if (info_fail) {
            throw std::runtime_error("info failed");
        }
        return maps[static_cast<std::size_t>(map_fd - 1)].info;
    }

    void read_value(int map_fd, const void* key, void* value) override {
        const FakeMap& map = maps[static_cast<std::size_t>(map_fd - 1)];
        if (map.lookup_fails) {
            throw std::runtime_error("lookup failed");
        }
        if (*static_cast<const __u32*>(key) != 0) {
            throw std::runtime_error("unexpected key");
        }
        std::memcpy(value, &map.value, sizeof(BpfConfig));
    }
};

auto rodata_info(const char* name, std::uint32_t id = 1,
                 __u32 value_size = sizeof(BpfConfig)) -> bpf_map_info {
    bpf_map_info info{};
    const std::size_t length = std::strlen(name);
    std::memcpy(info.name, name, std::min(length, sizeof(info.name)));
    info.type = BPF_MAP_TYPE_ARRAY;
    info.key_size = sizeof(__u32);
    info.value_size = value_size;
    info.max_entries = 1;
    info.map_flags = BPF_F_RDONLY_PROG;
    info.id = id;
    return info;
}

// ── 名字识别 ─────────────────────────────────────────────────────

void test_rodata_name_matching() {
    const auto matches = [](std::string_view name) {
        return neu_box::sandbox::is_rodata_map_name(name.data(), name.size());
    };
    expect(matches(".rodata"), "plain .rodata");
    // 本机实测名字。
    expect(matches("device_b.rodata"), "libbpf object-prefixed .rodata");
    expect(matches("long_object_name.rodata"), "long prefixed .rodata");
    // 截断到 BPF_OBJ_NAME_LEN（16 字节，含 NUL）之后仍然认得出来。
    const std::string truncated = "device_block.ro";
    expect(!matches(truncated), "truncated mid-suffix is not .rodata");
    expect(!matches(".bss"), ".bss is not .rodata");
    expect(!matches(".data"), ".data is not .rodata");
    expect(!matches("rodata"), "bare rodata is not .rodata");
    expect(!matches("xrodata"), "xrodata is not .rodata");
    expect(!matches(""), "empty name");
    // 名字字段是定长且可能不含 NUL 的，判定要按给定长度截断而不是越界。
    char packed[7] = {'.', 'r', 'o', 'd', 'a', 't', 'a'};
    expect(neu_box::sandbox::is_rodata_map_name(packed, sizeof(packed)),
           "unterminated .rodata inside a full buffer");
    char trailing[8] = {'.', 'r', 'o', 'd', 'a', 't', 'a', '.'};
    expect(!neu_box::sandbox::is_rodata_map_name(trailing, sizeof(trailing)),
           ".rodata followed by junk is not the rodata suffix");
}

// ── 真实读取路径 ─────────────────────────────────────────────────

void test_reads_prefixed_rodata_from_associated_map() {
    FakeInspection inspection;
    const BpfConfig expected = config_with({195}, {{195, 255}}, 4242);
    inspection.ids = {11, 12};
    FakeMap program_map{11, rodata_info("reserved_devices", 11), {}};
    program_map.info.key_size = 8;
    FakeMap rodata{12, rodata_info("device_b.rodata", 12), expected};
    inspection.maps = {program_map, rodata};

    const BpfConfig actual = neu_box::sandbox::read_associated_rodata_config(inspection, 3);
    expect(std::memcmp(&actual, &expected, sizeof(BpfConfig)) == 0,
           "reads key 0 from the associated device_b.rodata map");
}

void test_missing_rodata_is_rejected() {
    FakeInspection inspection;
    inspection.ids = {11};
    inspection.maps = {FakeMap{11, rodata_info("reserved_devices", 11), {}}};
    expect_throws("no associated .rodata", [&] {
        neu_box::sandbox::read_associated_rodata_config(inspection, 3);
    });
}

void test_multiple_rodata_candidates_are_rejected() {
    FakeInspection inspection;
    inspection.ids = {11, 12};
    inspection.maps = {
        FakeMap{11, rodata_info("a.rodata", 11), {}},
        FakeMap{12, rodata_info("b.rodata", 12), {}},
    };
    expect_throws("ambiguous .rodata", [&] {
        neu_box::sandbox::read_associated_rodata_config(inspection, 3);
    });
}

void test_wrong_shape_is_rejected() {
    const auto expect_rejected = [](std::string_view name, bpf_map_info info) {
        FakeInspection inspection;
        inspection.ids = {11};
        inspection.maps = {FakeMap{11, info, {}}};
        try {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        } catch (const BpfReloadRequired&) {
            return;
        }
        ++failures;
        std::cerr << name << ": expected BpfReloadRequired\n";
    };

    bpf_map_info old_layout = rodata_info("device_b.rodata", 11, sizeof(BpfConfig) / 2);
    expect_rejected("legacy value_size", old_layout);

    bpf_map_info wrong_key = rodata_info("device_b.rodata", 11);
    wrong_key.key_size = 8;
    expect_rejected("wrong key_size", wrong_key);

    bpf_map_info wrong_entries = rodata_info("device_b.rodata", 11);
    wrong_entries.max_entries = 2;
    expect_rejected("wrong max_entries", wrong_entries);

    bpf_map_info not_array = rodata_info("device_b.rodata", 11);
    not_array.type = BPF_MAP_TYPE_HASH;
    expect_rejected("not an array", not_array);

    bpf_map_info writable = rodata_info("device_b.rodata", 11);
    writable.map_flags = 0;
    expect_rejected("missing read-only flag", writable);
}

void test_map_id_count_reconciliation() {
    // 第二次查询报告得比缓冲少 → 按报告值收缩是正常的。
    expect(neu_box::sandbox::checked_map_id_count(8, 3) == 3, "shrinking list is accepted");
    expect(neu_box::sandbox::checked_map_id_count(8, 8) == 8, "equal count is accepted");
    // 报告得比缓冲多 → 清单不完整，必须失败而不是截断。
    expect_throws("growing map id list is rejected", [] {
        neu_box::sandbox::checked_map_id_count(8, 9);
    });
}

void test_associated_map_id_mismatch_is_rejected() {
    FakeInspection inspection;
    inspection.ids = {11};
    // fd 是按 ID 11 打开的，但元数据自称是别的 ID。
    inspection.maps = {FakeMap{11, rodata_info("device_b.rodata", 12), {}}};
    expect_throws("metadata id must match the associated map id", [&] {
        neu_box::sandbox::read_associated_rodata_config(inspection, 3);
    });
}

void test_metadata_and_lookup_failures_are_rejected() {
    {
        FakeInspection inspection;
        inspection.map_ids_fail = true;
        expect_throws("map id list unavailable", [&] {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        });
    }
    {
        FakeInspection inspection;
        inspection.ids = {11};
        inspection.maps = {FakeMap{11, rodata_info("device_b.rodata", 11), {}}};
        inspection.open_fail = true;
        expect_throws("associated map cannot be opened", [&] {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        });
    }
    {
        FakeInspection inspection;
        inspection.ids = {11};
        inspection.maps = {FakeMap{11, rodata_info("device_b.rodata", 11), {}}};
        inspection.info_fail = true;
        expect_throws("map metadata unavailable", [&] {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        });
    }
    {
        FakeInspection inspection;
        inspection.ids = {11};
        FakeMap map{11, rodata_info("device_b.rodata", 11), {}};
        map.lookup_fails = true;
        inspection.maps = {map};
        expect_throws("config lookup fails", [&] {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        });
    }
    {
        FakeInspection inspection;
        inspection.ids.clear();
        expect_throws("program without maps", [&] {
            neu_box::sandbox::read_associated_rodata_config(inspection, 3);
        });
    }
}

// ── 策略解析与规范化 ─────────────────────────────────────────────

void test_managed_major_parsing() {
    const auto parsed = neu_box::sandbox::parse_managed_majors("236, 195,195");
    expect(parsed.size() == 3, "parse keeps raw order (normalisation happens later)");
    expect(neu_box::sandbox::parse_managed_majors("").empty(), "empty list parses to no majors");
    expect(neu_box::sandbox::parse_managed_majors("  ").empty(), "blank list parses to no majors");
    expect_throws("non-numeric major", [] {
        neu_box::sandbox::parse_managed_majors("195,abc");
    });
    expect_throws("negative major", [] { neu_box::sandbox::parse_managed_majors("-1"); });
    expect_throws("uint32 overflow", [] {
        neu_box::sandbox::parse_managed_majors("4294967296");
    });
    expect(neu_box::sandbox::parse_managed_majors("4294967295").at(0) ==
               std::numeric_limits<std::uint32_t>::max(),
           "uint32 max is accepted");
}

void test_shared_device_parsing() {
    const auto parsed = neu_box::sandbox::parse_shared_devices("195:255,236:0");
    expect(parsed.size() == 2, "parses exact major:minor pairs");
    expect(parsed[0] == DeviceId{195, 255}, "keeps the major:minor values");
    expect(neu_box::sandbox::parse_shared_devices("").empty(), "empty list parses to none");
    expect_throws("wildcard minor", [] { neu_box::sandbox::parse_shared_devices("195:*"); });
    expect_throws("bare major", [] { neu_box::sandbox::parse_shared_devices("195"); });
    expect_throws("empty minor", [] { neu_box::sandbox::parse_shared_devices("195:"); });
    expect_throws("empty major", [] { neu_box::sandbox::parse_shared_devices(":255"); });
    expect_throws("double colon", [] { neu_box::sandbox::parse_shared_devices("195:255:1"); });
}

void test_normalisation_is_deduped_and_sorted() {
    const BpfPolicy normalized = neu_box::sandbox::normalize_bpf_policy(BpfPolicy{
        {236, 195, 195, 1},
        {{195, 255}, {236, 0}, {195, 255}},
        {},
    });
    expect(normalized.managed_majors == std::vector<std::uint32_t>({1, 195, 236}),
           "majors are deduped and sorted");
    expect(normalized.shared_devices ==
               std::vector<DeviceId>({DeviceId{195, 255}, DeviceId{236, 0}}),
           "shared devices are deduped and sorted");
}

void test_protected_policy_must_be_managed_and_not_shared() {
    expect_throws("protected major outside managed scope", [] {
        neu_box::sandbox::normalize_bpf_policy(BpfPolicy{
            {195}, {}, {{236, 0}},
        });
    });
    expect_throws("protected device also shared", [] {
        neu_box::sandbox::normalize_bpf_policy(BpfPolicy{
            {195}, {{195, 0}}, {{195, 0}},
        });
    });
    const BpfPolicy ok = neu_box::sandbox::normalize_bpf_policy(BpfPolicy{
        {195, 236}, {{195, 255}}, {{236, 0}},
    });
    expect(ok.protected_devices == std::vector<DeviceId>({DeviceId{236, 0}}),
           "valid protected policy is normalised");
}

void test_capacity_is_counted_after_normalisation() {
    // 恰好容量的重复项不该因为"原始条数"被拒。
    std::vector<std::uint32_t> majors;
    std::vector<DeviceId> shared;
    for (std::size_t index = 0; index < neu_box::sandbox::kMaxManagedMajors; ++index) {
        majors.push_back(static_cast<std::uint32_t>(100 + index));
        majors.push_back(static_cast<std::uint32_t>(100 + index));
        shared.push_back({static_cast<std::uint32_t>(100 + index), 0});
        shared.push_back({static_cast<std::uint32_t>(100 + index), 0});
    }
    const BpfPolicy normalized = neu_box::sandbox::normalize_bpf_policy(BpfPolicy{majors, shared, {}});
    expect(normalized.managed_majors.size() == neu_box::sandbox::kMaxManagedMajors,
           "exactly-at-capacity duplicate list is accepted");
    expect(normalized.shared_devices.size() == neu_box::sandbox::kMaxSharedDevices,
           "shared list at capacity is accepted");

    auto too_many_majors = majors;
    too_many_majors.push_back(999);
    expect_throws("majors over capacity fail instead of truncating", [&] {
        neu_box::sandbox::normalize_bpf_policy(BpfPolicy{too_many_majors, {}, {}});
    });
    auto too_many_shared = shared;
    too_many_shared.push_back({999, 0});
    expect_throws("shared over capacity fail instead of truncating", [&] {
        neu_box::sandbox::normalize_bpf_policy(BpfPolicy{{}, too_many_shared, {}});
    });
}

// ── 配置比对 ─────────────────────────────────────────────────────

void test_mismatch_matches_exact_policy() {
    const BpfPolicy policy{{195}, {{195, 255}}, {}};
    const BpfConfig actual = config_with({195}, {{195, 255}}, 4242);
    expect(neu_box::sandbox::describe_config_mismatch(actual, policy, 4242, 5000).empty(),
           "identical policy and namespaces compare equal");
}

void test_mismatch_accepts_unsorted_duplicate_expectation() {
    // 期望值乱序带重复、内核值是规范化后的同一份策略 —— 不是不一致。
    const BpfPolicy messy{{236, 195, 195}, {{236, 0}, {195, 255}, {195, 255}}, {}};
    const BpfConfig actual = config_with({195, 236}, {{195, 255}, {236, 0}}, 4242);
    expect(neu_box::sandbox::describe_config_mismatch(actual, messy, 4242, 5000).empty(),
           "unsorted/duplicate expectation is normalised before comparing");
}

void test_mismatch_detects_real_differences() {
    const BpfPolicy policy{{195}, {{195, 255}}, {}};
    const auto differs = [&policy](const BpfConfig& actual, std::uint64_t host_mnt = 4242,
                                   std::uint64_t host_user = 5000) {
        return !neu_box::sandbox::describe_config_mismatch(
                    actual, policy, host_mnt, host_user).empty();
    };
    expect(differs(config_with({195, 236}, {{195, 255}}, 4242)), "extra managed major differs");
    expect(differs(config_with({195}, {}, 4242)), "missing shared device differs");
    expect(differs(config_with({195}, {{195, 255}, {195, 0}}, 4242)), "extra shared differs");
    expect(differs(config_with({}, {}, 4242)), "empty scope differs from default-like scope");
    expect(differs(config_with({195}, {{195, 255}}, 99)), "host mount namespace differs");
    expect(differs(config_with({195}, {{195, 255}}, 4242, 99)),
           "host user namespace differs");

    // 旧布局的值不可能被当成新配置: 容量字段超限直接拒绝，而不是裁剪后比较。
    BpfConfig legacy{};
    legacy.major_count = neu_box::sandbox::kMaxManagedMajors + 1;
    expect(differs(legacy), "over-capacity kernel config is rejected");
    BpfConfig legacy_shared{};
    legacy_shared.shared_count = neu_box::sandbox::kMaxSharedDevices + 1;
    expect(differs(legacy_shared), "over-capacity shared list is rejected");
}

void test_config_roundtrip() {
    const BpfPolicy policy{{236, 195}, {{195, 255}}, {}};
    const BpfConfig config = config_with(policy.managed_majors, policy.shared_devices, 7, 8);
    expect(config.major_count == 2, "count matches normalised majors");
    expect(config.majors[0] == 195 && config.majors[1] == 236, "majors written in order");
    expect(config.shared_count == 1, "shared count matches");
    const BpfPolicy back = neu_box::sandbox::policy_from_config(config);
    expect(back.managed_majors == std::vector<std::uint32_t>({195, 236}), "roundtrip majors");
    expect(back.shared_devices == std::vector<DeviceId>({DeviceId{195, 255}}),
           "roundtrip shared devices");
}

void test_host_identity_abi_and_zero_rejection() {
    static_assert(sizeof(BpfConfig) ==
                  4 + 4 * neu_box::sandbox::kMaxManagedMajors + 4 +
                  8 * neu_box::sandbox::kMaxSharedDevices + 8 + 8);
    static_assert(offsetof(BpfConfig, host_mnt_ns) ==
                  4 + 4 * neu_box::sandbox::kMaxManagedMajors + 4 +
                  8 * neu_box::sandbox::kMaxSharedDevices);
    static_assert(offsetof(BpfConfig, host_user_ns) ==
                  offsetof(BpfConfig, host_mnt_ns) + 8);
    expect_throws("zero host mount namespace is rejected", [] {
        neu_box::sandbox::config_from_policy(BpfPolicy{}, 0, 5000);
    });
    expect_throws("zero host user namespace is rejected", [] {
        neu_box::sandbox::config_from_policy(BpfPolicy{}, 4242, 0);
    });

    const BpfPolicy policy{{195}, {{195, 255}}, {}};
    BpfConfig zero_user = config_with({195}, {{195, 255}}, 4242, 5000);
    zero_user.host_user_ns = 0;
    expect(!neu_box::sandbox::describe_config_mismatch(
                zero_user, policy, 4242, 5000).empty(),
           "pinned config without host user namespace is rejected");
}

} // namespace

auto main() -> int {
    test_rodata_name_matching();
    test_reads_prefixed_rodata_from_associated_map();
    test_missing_rodata_is_rejected();
    test_multiple_rodata_candidates_are_rejected();
    test_wrong_shape_is_rejected();
    test_map_id_count_reconciliation();
    test_associated_map_id_mismatch_is_rejected();
    test_metadata_and_lookup_failures_are_rejected();
    test_managed_major_parsing();
    test_shared_device_parsing();
    test_normalisation_is_deduped_and_sorted();
    test_protected_policy_must_be_managed_and_not_shared();
    test_capacity_is_counted_after_normalisation();
    test_mismatch_matches_exact_policy();
    test_mismatch_accepts_unsorted_duplicate_expectation();
    test_mismatch_detects_real_differences();
    test_config_roundtrip();
    test_host_identity_abi_and_zero_rejection();

    if (failures != 0) {
        std::cerr << failures << " policy test expectation(s) failed\n";
        return 1;
    }
    std::cout << "policy tests passed\n";
    return 0;
}

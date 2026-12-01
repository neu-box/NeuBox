#include "pinned.hpp"

#include <bpf/bpf.h>
#include <bpf/libbpf.h>
#include <fcntl.h>
#include <unistd.h>

#include <algorithm>
#include <cstring>
#include <memory>
#include <string_view>
#include <system_error>
#include <utility>

namespace neu_box::sandbox {
namespace {

[[noreturn]]
void throw_errno(const std::string& operation) {
    throw std::system_error(errno, std::generic_category(), operation);
}

// 生产实现: 全部走 libbpf 的内核查询，不打开 object，也不加载任何东西。
class KernelInspection final : public BpfInspection {
  public:
    auto map_ids(int program_fd) -> std::vector<__u32> override {
        bpf_prog_info first{};
        __u32 size = sizeof(first);
        if (bpf_obj_get_info_by_fd(program_fd, &first, &size) != 0) {
            throw_errno("读取 BPF program 信息");
        }
        if (first.nr_map_ids == 0) {
            return {};
        }
        std::vector<__u32> ids(first.nr_map_ids);
        bpf_prog_info request{};
        request.nr_map_ids = static_cast<__u32>(ids.size());
        request.map_ids = static_cast<__u64>(reinterpret_cast<std::uintptr_t>(ids.data()));
        __u32 request_size = sizeof(request);
        if (bpf_obj_get_info_by_fd(program_fd, &request, &request_size) != 0) {
            throw_errno("读取 BPF program 关联的 map ID");
        }
        ids.resize(checked_map_id_count(ids.size(), request.nr_map_ids));
        return ids;
    }

    auto open_map(__u32 id) -> int override {
        const int descriptor = bpf_map_get_fd_by_id(id);
        if (descriptor < 0) {
            throw_errno("打开 BPF map ID " + std::to_string(id));
        }
        return descriptor;
    }

    void close_map(int map_fd) override {
        ::close(map_fd);
    }

    auto map_info(int map_fd) -> bpf_map_info override {
        bpf_map_info info{};
        __u32 size = sizeof(info);
        if (bpf_obj_get_info_by_fd(map_fd, &info, &size) != 0) {
            throw_errno("读取 BPF map 信息");
        }
        return info;
    }

    void read_value(int map_fd, const void* key, void* value) override {
        if (bpf_map_lookup_elem(map_fd, key, value) != 0) {
            throw_errno("读取 BPF map 内容");
        }
    }
};

// 关联 map 的 fd 在候选筛选期间要一起活着: 选中之后再按 ID 打开一次会多出
// 一个"第二次打开失败"的窗口，而这里没有任何需要释放的资源。
class MapFd {
  public:
    MapFd(BpfInspection& inspection, int descriptor)
        : inspection_(&inspection), descriptor_(descriptor) {}
    ~MapFd() {
        inspection_->close_map(descriptor_);
    }

    MapFd(const MapFd&) = delete;
    auto operator=(const MapFd&) -> MapFd& = delete;

    auto get() const -> int {
        return descriptor_;
    }

  private:
    BpfInspection* inspection_;
    int descriptor_;
};

} // namespace

[[noreturn]]
void throw_reload_required(const std::string& detail) {
    throw BpfReloadRequired(detail + "；需要先执行 neubox node pause，再执行 neubox node setup "
                                     "重新加载 BPF");
}

auto checked_map_id_count(std::size_t allocated, __u32 reported) -> std::size_t {
    // 内核在两次查询之间报告了更多 map：这次拿到的清单不完整，不能悄悄
    // 截断后当成"全部关联 map"来用，否则漏掉的可能正是 .rodata。
    if (static_cast<std::size_t>(reported) > allocated) {
        throw std::runtime_error("BPF program 关联 map 清单在读取期间增长: " +
                                 std::to_string(reported) + " > " + std::to_string(allocated));
    }
    return reported;
}

auto is_rodata_map_name(const char* name, std::size_t length) -> bool {
    if (name == nullptr || length == 0) {
        return false;
    }
    const std::size_t actual = ::strnlen(name, length);
    // suffix 自带前导点，所以 libbpf 拼出来的 "device_b.rodata" 直接就能命中:
    // 再要求前一个字符是点会看到字母 'b'，把真实 map 拒掉。
    static constexpr std::string_view suffix = ".rodata";
    if (actual < suffix.size()) {
        return false;
    }
    const std::string_view text(name, actual);
    return text.substr(actual - suffix.size()) == suffix;
}

auto read_associated_rodata_config(BpfInspection& inspection, int program_fd) -> BpfConfig {
    std::vector<__u32> ids;
    try {
        ids = inspection.map_ids(program_fd);
    } catch (const std::exception& error) {
        throw_reload_required(std::string("无法读取 pinned BPF program 的关联 map 清单: ") +
                              error.what());
    }
    if (ids.empty()) {
        throw_reload_required("pinned BPF program 没有关联任何 map");
    }

    struct Candidate {
        __u32 id;
        bpf_map_info info;
        std::unique_ptr<MapFd> fd;
    };
    std::vector<Candidate> candidates;
    for (const __u32 id : ids) {
        int descriptor = -1;
        try {
            descriptor = inspection.open_map(id);
        } catch (const std::exception& error) {
            // 看不到一个关联 map，就无法排除它就是那份配置；不能跳过它。
            throw_reload_required("无法打开 pinned BPF program 关联的 map ID " +
                                  std::to_string(id) + ": " + error.what());
        }
        auto owned = std::make_unique<MapFd>(inspection, descriptor);
        bpf_map_info info{};
        try {
            info = inspection.map_info(owned->get());
        } catch (const std::exception& error) {
            throw_reload_required("无法读取关联 map ID " + std::to_string(id) + " 的元数据: " +
                                  error.what());
        }
        // fd 是按 ID 打开的，元数据里报告的 ID 必须与清单里那个一致；
        // 不一致说明清单本身已经不可信。
        if (info.id != id) {
            throw_reload_required("关联 map ID " + std::to_string(id) +
                                  " 的元数据报告了不同的 ID: " + std::to_string(info.id));
        }
        if (is_rodata_map_name(info.name, sizeof(info.name))) {
            candidates.push_back(Candidate{id, info, std::move(owned)});
        }
    }
    if (candidates.empty()) {
        throw_reload_required("pinned BPF program 关联的 map 中没有 .rodata");
    }
    if (candidates.size() > 1) {
        throw_reload_required("pinned BPF program 关联了多个 .rodata map，无法确定配置来源");
    }

    const bpf_map_info& info = candidates.front().info;
    if (info.type != BPF_MAP_TYPE_ARRAY) {
        throw_reload_required("BPF .rodata map 类型不是 ARRAY");
    }
    if (info.key_size != sizeof(std::uint32_t)) {
        throw_reload_required("BPF .rodata key 尺寸异常: " + std::to_string(info.key_size) +
                              " != " + std::to_string(sizeof(std::uint32_t)));
    }
    if (info.max_entries != 1) {
        throw_reload_required("BPF .rodata max_entries 异常: " +
                              std::to_string(info.max_entries) + " != 1");
    }
    if (info.value_size != sizeof(BpfConfig)) {
        throw_reload_required("BPF .rodata 布局与当前 native CLI 不一致: " +
                              std::to_string(info.value_size) +
                              " != " + std::to_string(sizeof(BpfConfig)));
    }
    // 要求只读程序属性。该标志限制 BPF 程序写入这个 map；
    // 它不能证明用户态的历史；实际配置仍需读取并与期望策略比较。
    // 下面的 key 0 读取与 describe_config_mismatch 就是那道比对。
    if ((info.map_flags & BPF_F_RDONLY_PROG) == 0) {
        throw_reload_required("BPF .rodata map 缺少只读属性");
    }

    const std::uint32_t key = 0;
    BpfConfig values{};
    try {
        inspection.read_value(candidates.front().fd->get(), &key, &values);
    } catch (const std::exception& error) {
        throw_reload_required(std::string("读取 pinned BPF .rodata 配置失败: ") + error.what());
    }
    return values;
}

auto kernel_inspection() -> BpfInspection& {
    static KernelInspection inspection;
    return inspection;
}

auto read_associated_rodata_config(int program_fd) -> BpfConfig {
    return read_associated_rodata_config(kernel_inspection(), program_fd);
}

auto program_map_ids(int program_fd) -> std::vector<__u32> {
    return kernel_inspection().map_ids(program_fd);
}

} // namespace neu_box::sandbox

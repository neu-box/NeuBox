#ifndef NEU_BOX_NATIVE_SANDBOX_PINNED_HPP
#define NEU_BOX_NATIVE_SANDBOX_PINNED_HPP

#include "sandbox.hpp"

#include <linux/bpf.h>

#include <cstddef>
#include <cstdint>
#include <stdexcept>
#include <string>
#include <vector>

// 只读地检查"内核里现在真正生效的那个程序"。
//
// 只用内核已有的查询 API（bpf_prog_info.nr_map_ids/map_ids、
// bpf_map_get_fd_by_id、bpf_map_lookup_elem），不加载、不 attach、不修改任何
// 东西。数据来源被抽到 BpfInspection 后面，因此同一条读取路径可以在纯用户态
// 用假数据跑测试，而不需要 root、内核 BPF 或 pin。
namespace neu_box::sandbox {

// 旧 pin 不能静默复用: 布局、关联或策略不符时抛这个，调用方提示走维护窗口。
class BpfReloadRequired : public std::runtime_error {
  public:
    using std::runtime_error::runtime_error;
};

[[noreturn]] void throw_reload_required(const std::string& detail);

// .rodata 的名字判定。libbpf/kernel 会把 ELF 文件名接在前面并截断到
// BPF_OBJ_NAME_LEN（实测 device_block.o → "device_b.rodata"），所以既认
// ".rodata"，也认带任意前缀的 "*.rodata"，绝不要求字面相等。
auto is_rodata_map_name(const char* name, std::size_t length) -> bool;

// 两次查询之间的 map 清单长度对账。内核报告的条目数比已分配的缓冲大时，
// 这次拿到的清单是不完整的，必须失败而不是截断: 被截掉的很可能正是
// .rodata 或某个授权 map。返回最终应当保留的条目数。
auto checked_map_id_count(std::size_t allocated, __u32 reported) -> std::size_t;

// 只读内核查询接口。生产实现直接问内核；测试用自己的实现驱动同一条读取
// 路径（不复制判定算法）。
class BpfInspection {
  public:
    BpfInspection() = default;
    virtual ~BpfInspection() = default;
    BpfInspection(const BpfInspection&) = delete;
    auto operator=(const BpfInspection&) -> BpfInspection& = delete;

    // 程序实际关联的 map ID 清单；读取失败抛异常。
    virtual auto map_ids(int program_fd) -> std::vector<__u32> = 0;
    // 按 ID 打开 map，返回 fd；失败抛异常。
    virtual auto open_map(__u32 id) -> int = 0;
    virtual void close_map(int map_fd) = 0;
    // 读取 map 元数据；失败抛异常。
    virtual auto map_info(int map_fd) -> bpf_map_info = 0;
    // 读取 key 对应的 value；失败抛异常。
    virtual void read_value(int map_fd, const void* key, void* value) = 0;
};

// 读关联 map 里的 .rodata 并取出 key 0 的实际配置。
// 候选缺失、候选多于一个、类型/尺寸/max_entries/只读属性不符、读取失败，
// 全部抛 BpfReloadRequired —— "看不见"绝不能当成"没问题"。
auto read_associated_rodata_config(BpfInspection& inspection, int program_fd) -> BpfConfig;

// 真实内核数据来源（libbpf）。
auto kernel_inspection() -> BpfInspection&;
auto read_associated_rodata_config(int program_fd) -> BpfConfig;
auto program_map_ids(int program_fd) -> std::vector<__u32>;

} // namespace neu_box::sandbox

#endif

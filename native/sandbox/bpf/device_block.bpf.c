// 设备独占控制 - eBPF CGROUP_DEVICE (libbpf)
//
// 授权模型
//   宿主机进程: 授权挂在沙盒 cgroup 上，按 reserved_devices / reserved_majors
//               逐卡判定（与历史行为一致）。
//   容器进程  : 容器不持有授权，只持有"受托身份"。判定分两步 —— 先用
//               mount namespace 认出"我是容器"，再用 container_owner 查出
//               委托方沙盒，最后确认该沙盒持有这张卡。
//
// 为什么容器不能沿用宿主机规则: 宿主机规则对"无人预留的设备"放行，而容器
// 必须一律拒绝（RFC 要求未经 neu-box 的容器不得访问任何 Ascend 设备）。
// 这条规则表达不出"这里本来就不该有容器"，因此容器需要正着判出来。
//
// 受管范围 (哪些设备参与判定) 不是本文件的知识: 它来自加载前写入的
// .rodata 配置，由用户态按部署配置算出。BPF 这边只有"清单里有这张卡吗"
// 和"这个 major 在受管清单里吗"两个有界查询，没有任何厂商常量。
//
// 编译: clang -O2 -g -target bpf -c device_block.bpf.c -o device_block.o
//       （-g 必须保留: 读取 mnt ns 需要 CO-RE，见下）

// #include "vmlinux.h"   // 本文件用手写类型，不引入 vmlinux.h

// ── 基础类型 (bpf_helpers.h 依赖这些类型，必须在 include 之前定义) ──

#ifndef __LINUX_TYPES_DEFINED__
#define __LINUX_TYPES_DEFINED__
typedef unsigned char __u8;
typedef unsigned short __u16;
typedef unsigned int __u32;
typedef unsigned long long __u64;
typedef signed char __s8;
typedef signed short __s16;
typedef signed int __s32;
typedef signed long long __s64;

// 网络字节序类型 (内核中用 __bitwise 标记，BPF 编译时等价于基础类型)
typedef __u16 __be16;
typedef __u32 __be32;
typedef __u32 __wsum;
#endif

// BPF map 类型枚举 (来自 include/uapi/linux/bpf.h，bpf_helpers.h 不提供)
#ifndef BPF_MAP_TYPE_HASH
#define BPF_MAP_TYPE_HASH 1
#endif

#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>
#include "device_policy_rules.h"

// ── 内核类型定义 (使用 vmlinux.h 时不需要，可删除以下全部) ──────────

#ifndef __bpf_cgroup_dev_ctx_defined
#define __bpf_cgroup_dev_ctx_defined
// struct bpf_cgroup_dev_ctx (来自 include/uapi/linux/bpf.h)
struct bpf_cgroup_dev_ctx {
    __u32 access_type;
    __u32 major;
    __u32 minor;
};
#endif

#ifndef BPF_DEVCG_DEV_BLOCK
#define BPF_DEVCG_DEV_BLOCK 1
#define BPF_DEVCG_DEV_CHAR 2
#endif

// CO-RE 用的最小内核类型声明。这里只声明判定需要的字段路径，偏移由
// libbpf 在加载时按目标内核的 BTF 重定位，因此不需要 vmlinux.h。
// 字段名必须与内核 BTF 一致: task_struct.nsproxy → nsproxy.mnt_ns →
// mnt_namespace.ns → ns_common.inum。
struct ns_common {
    unsigned int inum;
};

struct mnt_namespace {
    struct ns_common ns;
};

struct nsproxy {
    struct mnt_namespace* mnt_ns;
};

struct user_namespace {
    struct ns_common ns;
};

struct kuid_t {
    unsigned int val;
};

struct cred {
    struct kuid_t euid;
    struct user_namespace* user_ns;
};

struct task_struct {
    struct nsproxy* nsproxy;
    struct cred* cred;
};

char LICENSE[] SEC("license") = "GPL";

// ── 运行期配置 (const volatile，加载前由 native CLI 写入 .rodata) ────
//
// 结构与 device_policy_rules.h 共享；加载前 native CLI 会复核 .rodata
// value_size，旧的 host_mnt_ns-only 布局会因尺寸不符被拒绝复用。
const volatile struct bpf_config config = {};

// ── BPF maps ───────────────────────────────────────────────────────

// 设备预留表: key=(major,minor) → value=cgroup_id
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 256);
    __type(key, struct dev_key);
    __type(value, __u64);
} reserved_devices SEC(".maps");

// 预留涉及的 major 集合: key=(cgroup_id, major) → value=1
// 限制粒度到 major 级别: 沙盒进程只在该 major 内被限制，其他 major 不受影响
struct cg_major_key {
    __u64 cgid;
    __u32 major;
    __u32 __pad; // 显式 padding，确保 16 字节对齐，避免 map key 哈希不一致
};

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 256);
    __type(key, struct cg_major_key);
    __type(value, __u8);
} reserved_majors SEC(".maps");

// 长期保护池: key=(major,minor) → value=1。它不是动态预留，不写 owner，
// 释放沙盒也绝不删除这里；只有维护窗口重新加载才改变它。
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 256);
    __type(key, struct dev_key);
    __type(value, __u8);
} protected_devices SEC(".maps");

// 容器归属表: key=容器 init 的 mount namespace inum → value=委托方沙盒 cgroup_id
// 由 native CLI 在容器放行之前写入（bind-container），容器退出时删除。
// 容器不持有授权，它只是受托方: 沙盒结束即失去这条记录。
struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 1024);
    __type(key, __u64);
    __type(value, __u64);
} container_owner SEC(".maps");

// ── 内部辅助 ───────────────────────────────────────────────────────

// Read the current mount namespace without relying on BPF_CORE_READ's default
// zero on failure.  A failed read leaves the caller outside the trusted host
// mount namespace and therefore follows the container/fail-closed path.
static __always_inline int read_current_mount_namespace(__u64* value) {
    struct task_struct* task = (struct task_struct*)bpf_get_current_task_btf();
    if (!task) {
        return 0;
    }
    struct nsproxy* nsproxy = 0;
    if (bpf_core_read(&nsproxy, sizeof(nsproxy), &task->nsproxy) != 0 || !nsproxy) {
        return 0;
    }
    struct mnt_namespace* mnt_ns = 0;
    if (bpf_core_read(&mnt_ns, sizeof(mnt_ns), &nsproxy->mnt_ns) != 0 || !mnt_ns) {
        return 0;
    }
    __u32 inum = 0;
    if (bpf_core_read(&inum, sizeof(inum), &mnt_ns->ns.inum) != 0) {
        return 0;
    }
    *value = (__u64)inum;
    return 1;
}

// Read the effective host credential and user namespace.  This deliberately
// reads cred.euid.val and cred.user_ns.ns.inum rather than
// the legacy UID helper, which reports the real UID on current kernels.
static __always_inline int read_current_credentials(__u64* user_ns_id, __u32* euid) {
    struct task_struct* task = (struct task_struct*)bpf_get_current_task_btf();
    if (!task) {
        return 0;
    }
    struct cred* cred = 0;
    if (bpf_core_read(&cred, sizeof(cred), &task->cred) != 0 || !cred) {
        return 0;
    }
    __u32 effective_uid = 0;
    if (bpf_core_read(&effective_uid, sizeof(effective_uid), &cred->euid.val) != 0) {
        return 0;
    }
    struct user_namespace* user_ns = 0;
    if (bpf_core_read(&user_ns, sizeof(user_ns), &cred->user_ns) != 0 || !user_ns) {
        return 0;
    }
    __u32 inum = 0;
    if (bpf_core_read(&inum, sizeof(inum), &user_ns->ns.inum) != 0) {
        return 0;
    }
    *user_ns_id = (__u64)inum;
    *euid = effective_uid;
    return 1;
}

// ── BPF 程序入口 ───────────────────────────────────────────────────

SEC("cgroup/dev")
int device_reserve(struct bpf_cgroup_dev_ctx* ctx) {
    __u16 dev_type = ctx->access_type & 0xFFFF;

    // 只拦截字符设备，块设备直接放行
    if (dev_type != BPF_DEVCG_DEV_CHAR)
        return 1; // 1 = 允许

    // 原始早退顺序保持不变，且全部发生在 namespace/credential/map lookup
    // 之前：坏配置拒绝；范围外 major 与精确共享设备直接放行。
    if (!nb_config_capacity_valid(&config)) {
        return 0;
    }
    if (!nb_major_is_managed(&config, ctx->major)) {
        return 1;
    }
    if (nb_device_is_shared(&config, ctx->major, ctx->minor)) {
        return 1;
    }

    // 从这里开始只处理受管、非共享设备。mount namespace 读失败或得到 0
    // 要立即拒绝；绝不能拿 0 去查 container_owner[0] 把失败读成授权。
    __u64 my_mnt_ns = 0;
    const int mnt_ok = read_current_mount_namespace(&my_mnt_ns);
    if (!nb_mount_identity_ok(mnt_ok, my_mnt_ns)) {
        return 0;
    }
    const int is_container = my_mnt_ns != config.host_mnt_ns;

    struct dev_key exact_key = {.major = ctx->major, .minor = ctx->minor};
    __u64* owner = bpf_map_lookup_elem(&reserved_devices, &exact_key);
    int container_registered = 0;
    int container_owner_matches = 0;
    int host_exact_reserved = 0;
    int host_exact_owner_matches = 0;
    int host_major_reserved = 0;
    int host_protected = 0;
    int root_exempt = 0;

    if (is_container) {
        // 容器: 授权只来自委托方，不来自"设备空闲"，也不来自 cgroup 位置。
        __u64* sandbox = bpf_map_lookup_elem(&container_owner, &my_mnt_ns);
        if (sandbox) {
            container_registered = 1;
            container_owner_matches = owner && *owner == *sandbox;
        }
    } else {
        // 宿主机进程: 旧规则逐字保留。先于任何 root 例外读取凭据，且
        // 读取失败绝不产生豁免。
        __u64 my_user_ns = 0;
        __u32 euid = 0;
        const int credentials_ok = read_current_credentials(&my_user_ns, &euid);
        root_exempt = nb_host_root_exempt(&config, credentials_ok && mnt_ok,
                                          my_mnt_ns, my_user_ns, euid);

        __u64 my_cgid = bpf_get_current_cgroup_id();
        host_exact_reserved = owner != 0;
        host_exact_owner_matches = owner && *owner == my_cgid;
        struct cg_major_key mk = {.cgid = my_cgid, .major = ctx->major, .__pad = 0};
        __u8* has_major = bpf_map_lookup_elem(&reserved_majors, &mk);
        host_major_reserved = has_major && *has_major;
        __u8* protected_device =
            bpf_map_lookup_elem(&protected_devices, &exact_key);
        host_protected = protected_device && *protected_device;
    }

    return nb_device_access_decision(1, 1, 0, is_container,
                                     container_registered, container_owner_matches,
                                     root_exempt, host_exact_reserved,
                                     host_exact_owner_matches, host_protected,
                                     host_major_reserved);
}

# Rust 迁移

## 第一阶段范围

Worker 仍在同一个进程内完成调度。Python 维护队列、读设备状态、执行任务并写入
SQLite。`rust/scheduler` 负责阻塞队首后的派发决策和自动选卡。每轮只向 Rust
传入决策需要的资源、时间和顺序信息，任务命令、环境变量和用户凭据不参与计算。

1. Worker 在锁外获取可用设备。队首能直接分配时立即派发，无需打开试探窗口。
2. 队首阻塞时，调度器结合已运行任务的硬超时、实际开始时间和已分配设备，
   判断队首最早何时能运行。无法确定释放时间时使用有上限的试探窗口。
3. Rust 结合高优先级预留、纯 CPU 任务、队首保护和候选任务的超时，返回本轮
   候选。Python 在真正分配前重新检查可用设备。自动选择优先在同一 NUMA
   节点内完成，单节点容量不足时再跨节点。
4. Python 继续负责执行、超时终止和空闲回收。数据库格式、HTTP 接口、命令行
   和 eBPF C 程序保持原状。

调度库通过 `ctypes` 在进程内加载。这个接口用于过渡，后续将调度的调用方迁入
Rust 时可以直接链接同一 crate。

### 跨语言接口

`src/neu_box/scheduling/_native.py` 和 `rust/scheduler/src/ffi.rs` 定义同一套
结构体。Python 持有所有数组，Rust 只在函数调用期间借用。每轮将设备名映射为
紧凑整数，Rust 返回候选在本次队列快照里的下标，`-1` 表示暂不派发。没有候选
任务时也要同步窗口状态。请勿在不同轮次复用设备编号或队列下标。

修改字段类型、顺序或含义时，需要同步两端的 `ABI_VERSION` 并重编译。
边界检查目前允许每组最多 100,000 行、100,000 个设备以及 1,000,000 个设备
引用。超过范围会报错，切勿通过截断队列去适配这些限制。

## 本地开发

准备 Linux 原生 Rust 稳定版和 C 链接器。使用 rustup 安装在自定义目录时，
先在当前终端设置 `RUSTUP_HOME`、`CARGO_HOME`，并把 `$CARGO_HOME/bin`
放到 `PATH` 中。以下命令在仓库根目录执行。

```bash
rustc --version
cargo --version
cargo test --workspace --locked --offline
cargo build --release --locked --offline
uv run --frozen pytest -q tests/unit/test_trial_window.py \
  tests/unit/test_scheduler_order.py tests/unit/test_device_selection.py \
  tests/unit/test_rust_scheduler.py
```

源码模式使用 `target/release/libneubox_scheduler.so`。每次修改 Rust 后重新构建，
并让开发进程重新加载。完整的检查见[测试文档](testing.md)。

## 打包与故障定位

RPM 和 DEB 共用[构建入口](build.md#固定输入与离线材料)。Worker 启动时会在
打开数据库和加载 eBPF 前加载调度库。若 `neubox node status` 中的 `maintenance`
异常，可直接查看安装包的只读自检结果。

```bash
/usr/libexec/neu-box/neuboxd/neuboxd __node_maintenance__ self-check --json
```

若报告库缺失或符号不匹配，请确认 Worker 和 `_internal/libneubox_scheduler.so`
来自同一次构建。数据库维护命令仍可单独使用。

## 后续迁移顺序

建议先将队列状态和派发循环迁到 Rust，消除跨语言传递整条队列的开销。
然后按模块迁移 Worker 的执行器、存储、HTTP 与节点维护。客户端、遥测、OCI
runtime 和沙盒用户态工具可分别按现有命令行、JSON 和设备隔离测试验收。
内核侧 eBPF 保留 C。

# NeuBox 测试

## 开发机

在仓库根目录用普通用户运行。需要原生 Rust 工具链、libbpf 开发包、支持
BPF 的 clang、C++17 编译器和 Make。先构建程序，再执行黑盒测试。

```bash
cargo fetch --locked
cargo fmt --all -- --check
cargo build --workspace --bins --locked --offline
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --locked --offline
make -C native/sandbox bpf test-bpf
target/debug/neu-box-deployment-tests --self-check
```

- `crates/*` 内的测试覆盖客户端、控制面、设备、隔离、调度、执行、OCI 和驱动采集。
  单独验证保护卡变更时运行
  `cargo test --locked --offline -p neubox-devices -p neubox-sandbox`。
  测试覆盖设备占用、已打开的设备文件、沙盒分配和卡号映射校验。
- `tools/integration` 通过回环地址和临时数据库测试实际二进制，设备和沙盒使用测试替身。
  这些测试需要本机端口和启动子进程的权限。调试版 Worker 的 `--test-root` 只接受
  回环地址、独立数据库、零卡配置和独立的模拟沙盒路径。
- `tools/admin` 的测试使用临时目录和模拟命令。真实迁移前仍须验证备份。
- `make test-bpf` 在用户态验证共享的设备策略，不会挂载 BPF 程序。

### 节点配置

```bash
cargo test --locked --offline -p neubox-queue live_
cargo test --locked --offline -p neubox-integration --test worker live_node_settings
cargo test --locked --offline -p neubox-worker -p neubox-devices -p neubox-sandbox
```

本地使用内置 SQLite 3.51.1 时，队列并发测试偶尔卡在 WAL 连接关闭与重新打开之间。
在旧版队列也能复现。若遇到该问题，可以使用与 rusqlite 兼容的本地 SQLite 开发库，
设置 `SQLITE3_LIB_DIR` 和动态库搜索路径后运行
`cargo test --locked --offline --no-default-features -p neubox-queue`。本地已用 SQLite 3.41.1 验证。
发布包仍按仓库锁定版本构建。

覆盖策略切换与回队、保存失败、空闲回收重启、等待保护期间的设备调度、签名和管理员权限。
测试使用假设备和临时数据库，不会挂载 BPF。真机验收需在隔离测试节点检查一张忙卡和一张空闲卡，
确认忙卡任务未中断、释放后自动生效、普通宿主进程无法新开保护设备且调度任务仍可访问。
再反向取消保护、恢复启动配置并重启，核对 `/status` 和实际设备访问结果。

### 调度策略回归

在开发机上可单独运行下列测试。队列用临时 SQLite 和模拟设备验证三种策略、
共享卡、原位重排、用户取消及清理失败。执行器测试使用本地子进程和模拟 Docker 接口。

```bash
cargo test --locked --offline -p neubox-scheduler -p neubox-queue -p neubox-executor -p neubox-devices -- --test-threads=1
```

抢占式回填的回归用例覆盖下列边界。

- 自动选卡尽量避开队首指定卡，非冲突卡不足时只借必要数量，并检查 NUMA 选择。
- 短估时优先只影响回填。相同估时按 FIFO，未知估时可参与回填，抢占后恢复原队位。
- 按实际执行卡时选择抢占组合。覆盖入队与启动顺序相反、停止多个任务损失更小、
  代价相同和无法凑齐所需卡数的情况。

实机验收读取 `GET /status` 的 `scheduler.policy`，按当前节点检查混合优先级、
单卡阻塞和多卡等待。启用 `preemptive` 的双卡节点还会检查提前完成和抢占后重跑。
验收不会替管理员切换策略。

## 构建验证

[发布构建](build.md) 会检查待打包程序及动态库、默认配置和 SQLite 迁移。
验证包括创建新库、从 v2 升级至当前版本、重复执行和故意制造迁移失败后重试。
单独检查开发版 Worker 时传入它自检报告的 SQLite 版本。正式发布必须使用锁定版本。

## 已部署节点

先在维护窗口检查节点、备份数据并确认可用卡。以下命令会向真实节点提交任务。

```bash
sudo neubox node status
sudo neubox node test --help
sudo neubox node test
```

普通任务必须使用非 root 账户。从 root shell 调用时用 `--user` 指定执行账户。
容器用例需要本机已有适合的镜像，可通过 `NEU_BOX_CONTAINER_IMAGE` 指定。
验收能力与限制见 [验收工具](../tools/acceptance/README.md)。
硬件验收应分别覆盖 Ascend 和 NVIDIA，检查设备分配、空闲回收、超时、
容器归属和回收后的隔离，并比对已有任务记录及无关容器状态。

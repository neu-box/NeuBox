# NeuBox Rust 工作区

`neubox` 和 `neuboxd` 是两个进程。普通命令通过 HTTP API v2 访问 Worker。
`neubox node` 只管理本机。需要节点维护逻辑时，客户端执行
`neuboxd __node_maintenance__`，该模式不监听 HTTP，也不启动队列。

## 生产组件

| crate 目录 | 责任 | 产物或调用方 |
|---|---|---|
| `crates/client` | 命令行、HTTP 客户端、本机升级 | `neubox` |
| `crates/worker` | 进程入口、HTTP 路由、连接下列服务 | `neuboxd` |
| `crates/control` | 配置、节点维护、SQLite 迁移和检查 | Worker |
| `crates/queue` | 任务和会话、按节点选择策略、FIFO 派发和抢占重排、空闲回收 | Worker |
| `crates/scheduler` | 试探窗口、阻塞队首、抢占任务选择、NUMA 选卡 | 队列直接调用 |
| `crates/devices` | 设备清单、保护池、状态和采样 | Worker |
| `crates/isolation` | 沙盒生命周期、容器登记和回收 | Worker |
| `crates/executor` | 宿主机与 Docker 任务执行、日志和截止时间 | Worker |
| `crates/sandbox` | cgroup、libbpf 和预留状态 | `neu-box-sandbox` |
| `crates/runtime` | runc 包装、登记 hook、驱动策略 | `neu-box-runtime`、`neu-box-hook`、两个 guard |
| `crates/telemetry` | NVML 和 DCMI 的动态调用 | `neu-box-telemetry` |

内核程序和共享策略头文件位于 `native/sandbox/bpf`，使用 clang 编译。
设备采集的两个 shell 入口仍支持旧配置及自定义脚本。
SQLite 的历史 SQL 保留在 `crates/control/migrations`，随 Worker 编译。
`serve` 校验已有数据库。只有显式维护命令才会执行迁移。
`/healthz` 读取数据库中的实际迁移版本。版本不匹配或无法读取时返回 HTTP 503。

## 运行边界

- Worker 的 HTTP 请求体上限为 16 MiB，超过时返回 HTTP 413。
- 容器归属登记和恢复使用本机 Docker 的 Unix socket。请使用默认路径或
  `DOCKER_HOST=unix:///绝对路径`。远程 Docker TCP 和 TLS 连接不在验证范围内。

## 构建和测试

在 Linux 仓库根目录执行。使用支持 edition 2024 的稳定 Rust 工具链，开发机需要
C 链接器、libbpf 开发库、pkg-config、clang BPF 后端和 Make。自定义 rustup
安装目录时，先设置 `RUSTUP_HOME`、`CARGO_HOME` 和 `PATH`。

```bash
cargo fetch --locked
cargo build --workspace --bins --locked --offline
cargo test --workspace --locked --offline
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
make -C native/sandbox bpf test-bpf
target/debug/neubox --json version
target/debug/neuboxd __node_maintenance__ self-check --json
```

开发构建默认使用随 Rust 依赖构建的 SQLite。可移植 RPM 和 DEB 构建会禁用
默认 feature，链接发布环境提供的私有 SQLite，并在打包前验证实际版本和迁移。
使用 RPM 或 DEB 安装的节点无需编译工具链。详见[发布构建](build.md)。

## 工具和验收

所有工具也由根 Cargo 工作区管理。

| 目录 | 用途 |
|---|---|
| `tools/release`、`tools/portable` | 发布构建、ELF 依赖打包和 ABI 校验 |
| `tools/inputs` | 准备构建材料和离线缓存 |
| `tools/gate` | 运行实际 Worker 验证 SQLite 迁移 |
| `tools/admin` | 遥测采集器热替换、旧部署迁移 |
| `tools/integration` | 临时节点上的黑盒回归 |
| `tools/acceptance` | `neubox node test` 调用的实机验收工具 |

调度器以 Rust 库直接链接到 Worker。实机验收在维护窗口中单独运行，见[测试说明](testing.md)。

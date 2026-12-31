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
- `tools/integration` 通过回环地址和临时数据库测试实际二进制，设备和沙盒使用测试替身。
  这些测试需要本机端口和启动子进程的权限。调试版 Worker 的 `--test-root` 只接受
  回环地址、独立数据库、零卡配置和独立的模拟沙盒路径。
- `tools/admin` 的测试使用临时目录和模拟命令。真实迁移前仍须验证备份。
- `make test-bpf` 在用户态验证共享的设备策略，不会挂载 BPF 程序。

## 构建验证

[发布构建](build.md) 会检查待打包程序及动态库、默认配置和 SQLite 迁移。
验证包括创建新库、从 v2 升级至当前版本、重复执行和故意制造迁移失败后重试。
单独检查开发版 Worker 时传入它自检报告的 SQLite 版本。正式发布必须使用锁定版本。

## NeuOps 节点与任务页面

按 [NeuOps 说明](../thirds/webui/README.md) 准备后端虚拟环境和前端依赖后，在 NeuBox 仓库根目录运行以下命令。

```bash
(cd thirds/webui/backend && .venv/bin/pytest -q tests/unit/test_nodes*.py tests/unit/test_task*.py)
(cd thirds/webui/frontend && npm test && npm run build)
```

连接旧版 Worker 时，检查资源状态和任务提交仍可用。节点在线配置需要 Worker 支持管理接口并配对管理密钥。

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

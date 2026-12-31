<p align="center">
  <img src="docs/neu_box.png" alt="Neu Box Logo" width="168">
</p>

<h1 align="center">Neu Box</h1>

<p align="center">
  面向 Linux 异构计算节点的轻量级设备资源仲裁、沙盒隔离与任务执行系统
</p>

<p align="center">
  <img alt="Platform" src="https://img.shields.io/badge/platform-Linux-2d333b">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-b7410e">
  <img alt="Worker API" src="https://img.shields.io/badge/Worker%20API-v2-50d1b2">
  <a href="https://github.com/neu-box/NeuBox/releases"><img alt="Releases" src="https://img.shields.io/github/v/release/neu-box/NeuBox?display_name=tag&sort=semver"></a>
</p>

Neu Box 为 GPU、NPU 等异构设备节点提供统一的资源入口。它将设备分配、
cgroup v2 进程隔离、eBPF 访问控制、异步任务队列和发布运维组合为一个节点侧
Worker，同时提供 WebUI、命令行客户端和面向 Agent 的标准 HTTP 使用方式。

本仓库同时维护 Rust Worker、命令行客户端和 OCI runtime；WebUI 独立维护。

OCI runtime 通过 `NEU_BOX_DRIVER_HANDLER` 调用独立的驱动处理程序：默认使用
`neu-box-nvidia-guard`（NVIDIA），昇腾节点显式选 `neu-box-ascend-guard`
（Ascend 能力位守卫）。两者随同一个 RPM 安装。默认驱动目标是 NVIDIA：新装与
未显式指定 handler 时均回落 `neu-box-nvidia-guard`；旧昇腾节点若原来没写这个键，
升级前必须先补上 Ascend 配置（见[部署手册](docs/deployment.md)）。NVIDIA 容器
目前支持 Container Toolkit **legacy 模式的整卡分配**，配置与实机验收步骤见
[NVIDIA 节点说明](docs/gpu-nvidia.md)。

## 核心能力

| 能力 | 说明 |
|---|---|
| 任务沙盒 | 命令任务进程在 cgroup 中独占设备；容器不搬迁，按 mount namespace 登记归属、借用所在任务沙盒的授权 |
| 命令任务 | 异步提交、优先级排队、可选执行超时硬终止、持卡任务持续空闲自动回收、自动分配资源、隔离执行并持久化任务日志 |
| 设备仲裁 | 综合 Neu Box 分配记录与驱动侧外部占用信息，避免把忙碌设备重复分配 |
| 设备遥测 | 每张卡的显存占用/利用率、宿主机实际用户和 NeuBox 预留分开显示；指标未知不会显示成 0 |
| 内核访问控制 | 通过 cgroup v2 与 eBPF 限制未获授权进程后续打开已预留设备 |
| RPM 生命周期 | 使用架构相关 RPM 管理程序文件，以显式数据库迁移和健康检查完成部署 |
| Agent 接入 | Worker API v2 可直接通过 `curl` 使用；`neubox` 提供确定性的命令行接口 |

## 系统架构

```mermaid
flowchart LR
    Browser[浏览器] --> WebUI[Neu Box WebUI<br/>:25565]
    WebUI --> Worker[Neu Box Worker API<br/>:59075]
    CLI[neubox CLI] --> Worker
    Agent[Agent / curl] --> Worker
    Worker --> Queue[任务队列与日志]
    Queue --> Scheduler[Rust 调度决策与 NUMA 选卡]
    Worker --> Sandbox[cgroup v2 / eBPF 沙盒]
    Sandbox --> Device[GPU / NPU 设备]
```

Neu Box 由本仓库和 WebUI 仓库组成：

| 仓库 | 职责 | 部署方式 |
|---|---|---|
| **[NeuBox](https://github.com/neu-box/NeuBox)** | Worker、设备沙盒、`neubox` 客户端、OCI runtime 与聚合测试 | 单个 `neubox` RPM |
| **[NeuOps](https://github.com/neu-box/NeuOps)** | 节点池、任务转发、实验记录与 Web 界面 | Python 3.11+ 源码运行 |

本仓库通过 `thirds/webui` submodule 固定已验证的 WebUI 提交。

## 快速开始

### 环境要求

- Linux `x86_64` 或 `aarch64`，内核 5.10+，使用 systemd 与 cgroup v2
- 5.10 兼容性已在 HCE `5.10.0-182.0.0.95.r2220_156.hce2.aarch64` 上用完整
  `device_block.o` 验证；其他 5.10 发行版的 CGROUP_DEVICE helper 权限与 BTF
  支持可能不同，必须先按 [docs/debian.md](docs/debian.md) 运行只 load、
  不 attach/pin 的 verifier 预检
- glibc **2.31 或更新**（Debian 11 / Ubuntu 20.04 基线）；RPM 与 DEB 都按这个
  基线校验全部打包 ELF，目标机不再需要发行版的 libbpf1/libelf/libstdc++ 新版本
- 内核提供 `/sys/kernel/btf/vmlinux`（通常需要启用 `CONFIG_DEBUG_INFO_BTF=y`），供
  BPF CO-RE 读取当前任务和 mount namespace
- root 或可用的 `sudo`（安装、设备隔离与服务管理需要）
- `/bin/bash`（安装后的管理 CLI 使用；native sandbox 直接调用 libbpf）
- 对应厂商的设备驱动与只读查询库（NVIDIA `libnvidia-ml.so.1`、昇腾 `libdcmi.so`）；遥测由随包直连采集器通过 `dlopen` 查询，不调用 `nvidia-smi`/`npu-smi` 子进程（它们仅用于人工排查）
- Docker 仅在需要容器执行目标时需要

### 安装节点组件

从 [GitHub Releases](https://github.com/neu-box/NeuBox/releases) 下载与目标机器
架构匹配的 `neubox` 包（RPM 或 DEB，包名都是 `neubox`，文件名带默认配置
profile）包含 Worker、client 和 runtime。`<profile>` 是 `nvidia`（缺省）或
`ascend`：两者程序完全相同，只有出厂默认配置不同：

```bash
# RPM（RHEL 系）
sudo dnf install ./neubox-<profile>-<version>-<release>.<arch>.rpm
# DEB（Debian/Ubuntu；详细步骤见 docs/debian.md）
sudo apt-get install -y ./neubox-<profile>_<version>-<release>_amd64.deb
sudoedit /etc/neu-box/worker.env  # 包已提供默认配置；按节点需要修改
sudo neubox node setup
curl -fsS http://127.0.0.1:59075/healthz
# 维护窗口内运行验收
sudo neubox node test
```

安装后只有两个主要程序：`neuboxd`（Worker/守护进程）和 `neubox`（客户端，
`/usr/local/bin/neubox`）。`neubox node ...` 是本机维护入口，只作用于运行命令的
这台机器，不会根据 `NEU_BOX_URL` 去远程执行管理员操作。

`neubox node setup` 自动查找本机 runc，生成或迁移 runtime 配置，迁移并检查数据库，以暂停状态启动
Worker；同时合并并校验 Docker 配置。需要重启 Docker 时会询问 `y/N`，选 Y 则等待 Docker
启动并恢复调度；选 N 则让 Worker 保持暂停，按提示手动重启 Docker 后运行
`sudo neubox node resume`。默认等待 Worker 启动 60 秒，可用
`--timeout` 调整。仅当自动查找不到 runc，或需要指定另一实现时，
才使用 `sudo neubox node setup --real-runc /实际路径`；生成的配置可查看
`/etc/neu-box/runtime.env`。
Worker 默认监听 `0.0.0.0:59075`，运维入口是 `neubox node`；
客户端是 `/usr/local/bin/neubox`。RPM 安装脚本不改 `daemon.json`；`setup` 在安装后
设置 `default-runtime` 和 `runtimes.neu-box-runtime.path`。非交互环境默认暂缓重启，
可用 `sudo neubox node setup --restart-docker` 自动完成。详见 [部署手册](docs/deployment.md)。

`setup` 完成后，可以在维护窗口运行 `sudo neubox node test`。
验收程序随安装包放在 `/usr/libexec/neu-box/tests/`。它向 Worker 提交真实任务，
会使用设备，也可能启动容器或重启服务。普通命令任务不能使用
root/UID0 账户；通过 `sudo` 运行验收时默认使用 `SUDO_USER` 对应的非 root 用户，
从纯 root shell 运行或没有 `SUDO_USER` 时用 `--user <非root用户>` 指定。要在
维护窗口运行，参数见 `neubox node test --help`。详见
[部署与升级手册](docs/deployment.md#api-与实机验收)。

### 日常管理

服务与日志用 systemd 工具做**只读观察**（`status` / `is-active` / `journalctl`）；
服务的停/起属于维护动作，由运维入口负责：

```bash
/usr/libexec/neu-box/neuboxd/neuboxd --version  # 查看 Worker 版本
sudo systemctl status neuboxd.service          # 查看服务状态
sudo journalctl -u neuboxd.service -n 100 -f   # 跟踪 Worker 日志
sudo neubox node pause           # 唯一的停服路径：排空 → 备份 → cleanup → 停服
sudo neubox node setup           # 唯一的启动路径：迁移 → 拉起 → 健康检查 → 恢复调度
sudo neubox node db status       # 查看数据库 schema 状态
sudo neubox node db backup       # 创建一致的 SQLite 备份
```

`RefuseManualStop=yes` 是刻意的：`systemctl stop` 和 `systemctl restart` 会被
systemd 拒绝，因为直接停服务会跳过排空、备份和旧 BPF 清理。

日常升级用一条固定命令，它按顺序完成暂停、安装或重装、setup 和健康检查：

```bash
sudo neubox node update ./neubox-<profile>-latest.<arch>.rpm
```

发版产物同时包含带构建号的 `neubox-<profile>-<version>-<release>.<arch>.rpm` 与稳定别名
`neubox-<profile>-latest.<arch>.rpm`，用别名就不必手抄构建号。也可以显式给出任意包的
路径；不要用 `*.rpm` 通配符，它会一次展开成多个参数。

从旧包名 `neuboxd` 迁移到 `neubox` 不能直接 `node update`（旧包的 `%preun` 会
因 Docker 仍引用 `neu-box-runtime` 拒绝卸载，进而中止改名事务）：`node update`
会在停服前明确拒绝，按[部署手册](docs/deployment.md)做一次性人工迁移。

从带独立 `neuboxctl` 的旧包升级时，`node update` 会自动识别旧 daemon 并用旧
私有入口完成暂停这一步（旧入口可能是 `/usr/libexec/neu-box/bin/neuboxctl` 或
`/usr/libexec/neu-box/neuboxctl/neuboxctl`，按实际存在的那一个，不要假设版本
与路径的对应关系），装完新包后一律调用新程序的维护模式。新包不再包含
`neuboxctl`，也不提供它作为公开命令。

旧版 `pause` 暂停接收新任务及分配沙盒，等待运行任务和沙盒结束，再备份数据库与配置、
清理旧 BPF，全部成功后才停服；pending 任务保留，等待新版 `setup` 完成后继续执行。
`pause` 默认一直等待，`--timeout <秒>` 可限制等待时间；等待超时、备份或清理失败会报错，
Worker 保持在线且暂停，不会自动杀任务或继续升级。

完整的安装、升级、目录权限和 Release 资产规范见
[部署与升级手册](docs/deployment.md)；native helper、BPF maps 和设备预留语义见
[沙盒说明](docs/sandbox.md)。

## 使用 `neubox`

`neubox` 直连 Worker。运行 `neubox --help` 可离线查看完整命令、参数、默认值和示例。
脚本和 Agent 可以先读取本机帮助，再用 `neubox --json check` 检查目标 Worker。

```bash
neubox --help
neubox --json check
neubox --json devices

# 列出当前用户运行中的前 10 条任务，省略 command 字段
neubox --json tasks -u "$USER" --status running -k 10 --no-command

# 本机节点维护（只管理运行命令的这台机器）
sudo neubox node status
sudo neubox node update ./neubox-<profile>-latest.<arch>.rpm

# 提交四卡任务并增量跟踪日志；1 小时后仍未结束则硬杀任务进程树（仍受节点上限约束）
neubox submit --device-num 4 --priority 1 --timeout 1h --wait -- python train.py

# 提交多步脚本；按原文保存，任务在脚本退出后清理沙盒
neubox submit --device-num 2 --script - <<'SH'
set -e
cd /data/project
neubox docker run --rm -v /data:/data training:latest python /data/train.py
SH

# 项目和输出保留在宿主机
neubox submit --image training:v1 --project --output ./runs/exp1 \
  --wait -- python train.py

# 已有容器的授权状态；换卡需在命令任务里重启容器
neubox docker status my-container
neubox submit --wait --device-num 2 --script - <<'SH'
neubox docker restart my-container
SH
```

持卡工作统一使用 `submit`；面向终端的 `shell` / `acquire` / `join` /
`status` / `release` 入口已移除，不会再为终端或任意 PID 创建沙盒。

完整参数见 [客户端说明](native/client/README.md)。

## 按节点选择调度策略

NeuOps 管理员可在「节点管理」选中机器，在线调整调度策略、空闲任务回收时间和按 NUMA 分组的默认保护卡。保护变更会等待相关设备空闲。首次启用需在 Master 和 Worker 配对管理密钥，详见[节点配置热更新](docs/configuration.md#节点配置热更新)。

也可以在每台机器的 `/etc/neu-box/worker.env` 中设置 `NEU_BOX_SCHED_POLICY`。
未配置时沿用 `window`。通过 `GET /status` 的 `scheduler.policy` 查看实际策略。

| 策略 | 设备任务的启动规则 |
|---|---|
| `window` | 按优先级和入队顺序调度，允许有限时间窗口回填，不抢占 |
| `fifo` | 按入队顺序调度，队首缺卡时后续设备任务等待 |
| `preemptive` | 多卡队首缺卡时允许后续任务临时用卡，必要时终止回填任务并按原顺序重排 |

**抢占后原命令会从头执行**，任务 ID 和日志保留。启用前请确认节点上的任务可以安全重跑，
并自行保存和加载检查点。切换步骤及具体规则见[调度策略配置](docs/configuration.md#节点调度策略)。

## 持卡任务持续空闲回收

默认启用：真正开始执行、持有加速卡的 NeuBox 命令任务（Host 或 Docker）在**所有**
已分配卡连续 900 秒低于等于 1.0% 利用率时会被节点策略终止；执行开始后前 600 秒
为预热，每 30 秒做一次新鲜采样，空闲 600 秒起在任务日志/API/界面警告。阈值百分比
和连续空闲时长均可配置（见 [Worker 配置](docs/configuration.md)）。

CPU 忙碌、日志/IO 活跃、等待数据/请求、服务名、没有 TTY 都不豁免，也没有任务级
opt-out；管理员设置 `NEU_BOX_TASK_IDLE_TIMEOUT=0` 才能关闭全节点策略。未知/过期
指标、卡映射不确定、缺失卡或过长采样间隔会清零重新观察。终态是 `failed` +
`error="idle_timeout"`，与总执行超时 `execution_timeout` 区分；清理不能确认时保留
分配等待 reaper 重试。该策略不新增数据库表，Worker 重启后从零重新观察。

## HTTP API

Worker API v2 的基础地址默认为 `http://<worker-host>:59075`：

```bash
curl http://127.0.0.1:59075/healthz
curl http://127.0.0.1:59075/status
```

主要资源：

| 接口 | 用途 |
|---|---|
| `POST /tasks` | 提交异步任务 |
| `GET /tasks/<task_id>` | 查询任务状态与结果 |
| `GET /tasks/<task_id>/log` | 分段或完整读取任务日志 |
| `DELETE /tasks` | 删除或取消任务 |
| `GET /maintenance` | 查询暂停状态以及是否已可维护 |
| `POST /sandbox/acquire` | 已移除；固定返回 `410 interactive_terminal_removed` |
| `POST /sandbox/join` | 已移除；固定返回 `410 interactive_terminal_removed` |
| `POST /sandbox/release` | 历史/遗留沙盒收尾（不创建新沙盒） |
| `GET /sandbox/status` | 按 PID 或已登记容器查询当前任务沙盒 |
| `GET /sandbox/list` | 查询沙盒、设备与 PID 快照 |

请求格式、状态码、日志轮询方式和容器身份模型见
[Worker HTTP API](docs/worker-api.md)。

## 兼容性

兼容性由**协议与能力**决定，不比对业务版本字符串：

| 依据 | 说明 |
|---|---|
| `API_VERSION = 2` | Worker HTTP 契约；破坏性变更时才递增 |
| schema version | SQLite 迁移的最大编号 |
| 架构与原生 ABI | ELF 架构、OCI runtime spec、hook phase |
| 客户端能力 | `neubox --json version` 列出 `capabilities` |

Worker、客户端与 RPM 的展示版本可以不同。部署前用 `neubox check` 或 `/healthz`
核对真实的 API 版本与 schema；`neubox node status` 会同时给出本机安装的包、
服务状态、维护模式与健康摘要。

## 隔离边界

- eBPF 策略限制的是设备文件的后续打开，不会主动终止在设备预留前已经持有访问的进程。
- Worker 在每次分配前检测沙盒外设备占用；共享节点仍建议所有使用方统一通过 Neu Box 申请设备。
- Reaper 以内核 cgroup 的递归进程状态为准；只有沙盒内最后一个进程退出后才释放设备。
- Neu Box 提供节点内资源仲裁与隔离，不替代集群级身份认证、网络边界或厂商驱动安全机制。

## 开发与测试

源码构建执行 `cargo fetch --locked` 和 `cargo build --workspace --release --locked --offline --bins`。
服务和命令行程序在 `target/release/`，部署节点无需安装 Rust。
组件关系和本地回归命令见 [Rust 工作区](docs/rust.md)。

发布构建推荐用仓库自带的容器入口。它使用
`deploy/container/versions.lock.json` 里固定的基础镜像、SQLite 与 libbpf
版本/SHA256，材料缓存默认在 `build/portable-cache`（Git 忽略）：

```bash
git clone https://github.com/neu-box/NeuBox.git
cd NeuBox

# 仅首次需要联网：拉取固定版本输入与基础镜像，并构建 builder 镜像
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia

# 日常离线构建：材料不齐会直接失败，不会偷偷下载；产物写入 dist/
deploy/container/build_portable.sh --offline --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

容器内的打包运行默认 `--network none`，不安装宿主机依赖。离线机器用
`deploy/container/build_portable.sh --offline --import-bundle <bundle.tar>`
导入材料与 builder 镜像；导出用 `--export-bundle`。完整说明（静态
libbpf、私有运行库、离线材料、开发用降级开关）见
[构建与可移植发布](docs/build.md)。

不经过容器、直接在开发机构建只适合结构验证：默认 `--target-glibc 2.31`
会扫描**每一个**打包 ELF（含所有私有库），
高于基线的 GLIBC/GLIBCXX 要求会拒绝构建。确需本机开发包时显式使用
`--allow-incompatible-glibc`，产物会带 `.unportable` 标记且不更新 `latest`
别名，不能作为发布包。

构建原生沙盒还需要 GNU Make、C++17 编译器、支持 BPF target 的
Clang、`pkg-config`、libbpf 1.0+ 开发包（仅构建期），以及提供 `readelf`
的 binutils，详见
[部署与升级手册](docs/deployment.md#构建打包)。

本地回归使用 `cargo test --workspace --locked --offline`，先用
`cargo build --workspace --bins --locked --offline` 构建调试版程序。
实机验收程序单独运行，详见[测试说明](docs/testing.md)。

## 仓库结构

```text
crates/               Worker、客户端、调度、沙盒、采集器和 OCI 组件
crates/control/migrations/  随 Worker 编译的 SQL 迁移
tools/                发布构建、离线材料、运维和验收工具
deploy/info/          GPU、NPU 采集入口
native/sandbox/bpf/   eBPF C 设备访问策略
tools/integration/    客户端、Worker 和 hook 集成测试
deploy/               RPM/DEB 构建、配置和 systemd unit
docs/                 API、部署、配置、测试与数据库迁移文档
thirds/webui/         WebUI submodule
```

## 文档

| 文档 | 内容 |
|---|---|
| [部署与升级手册](docs/deployment.md) | RPM 安装、升级、权限与日志 |
| [构建与可移植发布](docs/build.md) | glibc 2.31 基线、静态 libbpf、私有运行库、固定输入与离线构建 |
| [Debian/Ubuntu 手册](docs/debian.md) | DEB 安装、升级、静态 libbpf 构建与旧 /opt 迁移 |
| [提交接口设计](docs/submit-interface-design.md) | 命令任务、容器与 submit 的交互约定；交互终端入口已移除 |
| [Worker 配置](docs/configuration.md) | `worker.env` 变量、旧键迁移与生效方式 |
| [Worker 测试](docs/testing.md) | 单元、集成、native 与发布前测试 |
| [Worker HTTP API](docs/worker-api.md) | API v2 契约、任务、日志、沙盒诊断与历史清理 |
| [容器归属登记](docs/container-registration.md) | `/container/register` 的 Worker 侧流程、锁序与失败语义；runtime 侧见 [runtime hook](native/runtime/docs/runtime-hook.md) |
| [设备隔离原理](docs/isolation.md) | 预留表 / mnt ns 委托 / 驱动 UDA 表三层怎么合起来保证隔离，以及 release、exec、stop→start 各条路径的结论 |
| [NVIDIA 节点](docs/gpu-nvidia.md) | 驱动处理程序配置、Toolkit legacy 注入、整卡支持范围与实机验收 |
| [数据库迁移手册](docs/database-migrations.md) | Schema 版本、迁移开发与部署检查 |

## 版本与发布

- 客户端和 Worker 从根目录 `Cargo.toml` 的 `workspace.package.version` 读取展示版本
- `API_VERSION` 与数据库 schema 版本是真正的兼容性依据
- 构建入口为 `deploy/build_release.sh --format rpm|deb`（缺省 rpm）；产物分别写入
  `dist/rpm/` 或 `dist/deb/`
- Release/revision 默认自动生成 UTC 构建标识，无需手工改号；`--release` 用于复现
- 产物包含带构建号的包和一份稳定别名（RPM 为
  `neubox-<profile>-latest.<arch>.rpm`，DEB 为
  `neubox-<profile>-latest_<arch>.deb`）
- 默认配置 profile 用 `--profile nvidia|ascend` 选择（缺省 `nvidia`），
  Worker/runtime 两份默认模板成对装进包；包名都是 `neubox`，不能并装
- 构建不会因为 Worker、客户端与 RPM 展示版本不同而拒绝工作；`manifest.json`
  记录实际值用于排错
- GitHub Release 使用 `v<version>` tag，并为每个架构、每个 profile 各发布 RPM/DEB

## 参与项目

问题与功能建议请提交到 [GitHub Issues](https://github.com/neu-box/NeuBox/issues)。
提交代码前请同步更新相关 API 或部署文档。

## License

许可条款见 [LICENSE](LICENSE)。

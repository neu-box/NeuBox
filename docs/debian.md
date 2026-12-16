# Debian/Ubuntu 安装、升级与构建

本仓库同时产出 RPM 和 DEB。两者装的是**同一份 payload**（Worker、`neubox`
客户端、OCI runtime/hook、驱动处理程序、native sandbox、BPF object、验收套件
和 systemd unit），只有包格式、默认配置文件选组和维护脚本不同。DEB 包名是
`neubox`，安装布局与 RPM 一致。

## 安装（Ubuntu 20.04 / amd64）

首次安装用包管理器直接装本地 DEB；此时还没有 `neubox` 命令，不能先 install
再 setup：

```bash
sudo apt-get install -y ./neubox-<profile>_<version>-<release>_amd64.deb
sudoedit /etc/neu-box/worker.env       # conffile，首次安装已放所选 profile 默认值
sudo neubox node setup
docker info --format '{{.DefaultRuntime}}'   # 应为 neu-box-runtime
curl -fsS http://127.0.0.1:59075/healthz
sudo neubox node test
```

`<profile>` 是 `nvidia`（缺省）或 `ascend`。两个 profile 装同一套程序，只有
`/etc/neu-box/worker.env` 和 `/usr/share/neu-box/runtime.env.example` 的默认值
不同；包名都是 `neubox`，不能并装。

DEB 维护脚本的边界：

| 阶段 | 行为 |
|---|---|
| `preinst`（安装/升级） | `neuboxd.service` 或旧 `neu-box-worker.service` 处于 active/enabled，或仍有 `__node_maintenance__` 子进程时**拒绝**，提示先 `neubox node pause` 或做旧部署迁移 |
| `postinst` | 只 `systemctl daemon-reload`；**不** enable/start Worker，**不**改 Docker 配置 |
| `prerm`（最终 remove） | Docker 仍引用 `neu-box-runtime`、Worker/旧 unit 仍在运行、或维护子进程存在时**拒绝**；升级路径不做这些卸载检查 |
| `postrm` | 不删除 `/var/lib/neu-box/worker`（数据库/任务日志）、`/var/log/neu-box`、`/var/backups/neu-box` 或站点配置 |

`/etc/neu-box/worker.env` 是 Debian conffile：`apt remove` 保留它，只有显式
`apt purge` 才按 Debian 语义删除未修改的 conffile。数据库、日志和备份永远不在
包文件清单里。

## 日常升级

已安装新包后，用同一条命令更新。它先做不改状态的预检（包名/架构、
`dpkg-deb`/`dpkg-query`/`apt-get`、已安装状态、旧 `/opt` 部署与节点组件），全部
通过后才 pause：

```bash
sudo neubox node update ./neubox-<profile>-latest_amd64.deb
```

- 包管理器选择：`.rpm` 仍走原来的 `dnf` + `rpm` 路径；`.deb` 走
  `dpkg-deb` + `dpkg-query` + `apt-get`。
- 同版本重装用 `apt-get install -y --reinstall --allow-downgrades <deb>`；不同
  版本用 `apt-get install -y --allow-downgrades <deb>`。不要求手工版本号，也不
  绑定 Cargo 的展示版本。
- 安装后重新用 `dpkg-query` 校验已装包名/版本/架构；不一致直接失败，不会继续
  setup。
- 旧 `/opt/neu-box/current` 或旧 `neu-box-worker.service` 没有 RPM/DEB 包记录。
  只要它仍存在且本机没有新包，或旧 unit 仍 active/enabled，`node update` 在
  停服**之前**明确拒绝（`legacy_opt_migration_required`），不会误判成新装后
  跳过 pause。
- 活服务但包数据库说“未安装”时也会 pause，避免手工安装的 Worker 被直接覆盖。

`setup` 退出 2 表示 Worker 已启动但 Docker 尚未加载 `neu-box-runtime`，调度仍
暂停。Docker 官方支持 `SIGHUP` reload `runtimes`/`default-runtime`，因此优先：

```bash
sudo systemctl reload docker
docker info --format '{{.DefaultRuntime}}'
sudo neubox node resume
```

本维护逻辑不需要重启 Docker；如果站点 Docker 不支持 reload，才在维护窗口按
原有边界重启并 resume。`setup` 的 `--restart-docker` 仍是“显式要求重启”的旧
选项。

## 构建（Ubuntu 20.04 / glibc 2.31 基线）

DEB 与 RPM 使用同一个 glibc 2.31 基线，并**默认都静态链接 libbpf**。目标机
不需要 libbpf1；libelf/libzstd/zlib/libstdc++/libgcc_s 以及固定为 3.55.0 的
SQLite 等非 glibc 运行库随包放在 `_internal/` 或 `/usr/libexec/neu-box/lib`。
新 SQLite 是迁移 0003 的硬要求（`ALTER TABLE DROP COLUMN` 需要 >= 3.35），
不再继承发行版自带的旧 SQLite（例如 Debian 11 的 3.34.1）。构建不要在 glibc 2.38 的开发机上“直接打一个
DEB 试试”：打包器会扫描全部 ELF（包括私有库），
高于 2.31 的 GLIBC/GLIBCXX 要求会直接拒绝。

构建机需准备[原生 Rust 工具链](build.md#固定输入与离线材料)。推荐使用仓库内的
容器入口，其他固定输入与 SHA256 见 `deploy/container/versions.lock.json`。

```bash
# 首次（联网）：校验/下载 SQLite、Rust 依赖与 libbpf 官方档案，拉固定基础镜像并构建 builder
deploy/container/build_portable.sh --prepare --format deb --profile nvidia

# 日常离线构建：默认 --network none；材料或 builder 镜像缺失直接失败
deploy/container/build_portable.sh --offline --format deb --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

容器 entry 用上游未修改的 libbpf 1.8.0 源码档案，以官方
`make -C src BUILD_STATIC_ONLY=1 PREFIX=... install` 生成 `libbpf.a`；UAPI
头只作为旧 bullseye 内核头文件的编译 include。SQLite 3.55.0 官方
`sqlite-autoconf-3550000.tar.gz` 也以未修改的 `configure/make/install` 构建为
私有 `libsqlite3.so.0`，并只对产物做 SONAME/`$ORIGIN` RUNPATH 归一化。依赖实现
源码不需要、也不会被阅读或修改。材料缓存默认 `build/portable-cache`（Git 忽略）；离线机器用
`--import-bundle` 和 `--export-bundle` 搬运档案和 builder 镜像。完整说明见
[构建与可移植发布](build.md)。

如果只在开发机上做结构验证，可直接调用构建入口，但必须显式面对基线：

```bash
deploy/build_release.sh \
    --format deb --libbpf static --libbpf-static-lib /path/to/libbpf.a
```

- 默认 `--target-glibc 2.31` 是发布门禁；`--allow-incompatible-glibc` 仅供
  开发，产物会带 `.unportable` 版本标记、元数据标记不可移植，且不更新
  `latest` 别名。
- `--libbpf dynamic` 只适合已确认目标发行版提供 libbpf1 的场景；DEB 会声明
  `libbpf1 (>= 1:1.0.0)`。发布默认是 static，DEB 的 `Depends` 只有
  `libc6 (>= 2.31)` 与 `systemd`。
- 构建架构由宿主机决定：`x86_64` → `amd64`，`aarch64` → `arm64`。两种架构都
  应在各自的原生 glibc 2.31 容器中构建；不要用 QEMU 代替实机验收。
- `--release` 可显式指定以复现构建；不指定时自动生成 UTC 构建标识。同一
  `--release` 重跑时 payload 时间戳和 `dpkg-deb` 的 `SOURCE_DATE_EPOCH` 归一，
  便于比较哈希。
- 产物是 `dist/deb/neubox-<profile>_<version>-<release>_<arch>.deb` 和稳定别名
  `dist/deb/neubox-<profile>-latest_<arch>.deb`。

构建自检会拒绝：架构/ELF 类型不匹配、
高于基线的 GLIBC/GLIBCXX、缺失 `DT_NEEDED` 闭包、非 `$ORIGIN` RUNPATH、
私有目录里的 glibc/loader、动态 libbpf 冒充静态包、实际冻结 Worker 加载的
SQLite 版本不是 lock 固定的 3.55.0 或真实迁移场景失败，以及私有库出现在系统级
RPM Provides/Requires 或错误的 DEB Depends 中。`portable-runtime.json`
记录实际库清单、来源包、SHA256、许可证通知与基线。

## 停旧 Worker 前的 BPF verifier 预检

目标内核（5.10+，例如 5.10/5.15 厂商内核）与构建机内核可能不同。停旧 Worker/切换前，先用静态 libbpf 1.x
对**已构建的同一个 `device_block.o`** 做只 load、不 attach、不 pin 的 verifier
预检。探针源码在 `deploy/deb/bpf_verifier_probe.cpp`，按当前 loader 设置
`.rodata`：managed major `195`、shared `195:255`、`host_mnt_ns`/`host_user_ns`
分别取探针自己的 mount/user namespace；`bpf_object__load()` 成功后立即 close。它不写 map、不创建
全局 pin、不修改 BPF C 源码或策略。

```bash
# 用构建缓存里的固定 libbpf prefix（或任何已验证的 prefix）
export LIBBPF_PREFIX="$PWD/build/portable-cache/libbpf-prefix"
export LIBBPF_UAPI_DIR="$PWD/build/portable-cache/libbpf-source/include/uapi"
mkdir -p build/bpf-verifier-probe
OUT="$PWD/build/bpf-verifier-probe/neubox-bpf-verify-load" \
    ./deploy/deb/build_bpf_verifier_probe.sh
sudo ./build/bpf-verifier-probe/neubox-bpf-verify-load ./device_block.o
```

探针输出目录由 `build_bpf_verifier_probe.sh` 决定，不依赖手工拷贝到 `/tmp`。
非 root 运行会在 libbpf 的 probe_loading 阶段得到 EPERM；那是权限不足，不是
verifier 结论。

## 旧 `/opt` 部署的一次性迁移

旧版（`/opt/neu-box/current -> releases/.../worker/neu-box-worker`，
`neu-box-worker.service`）没有 RPM/DEB 包记录，**不能**用 `neubox node update`
直接覆盖。在当前架构运行 `cargo build --release --locked -p neubox-admin`。先用默认的只读模式检查。

```bash
./target/release/neubox-migrate-legacy-opt --deb ./neubox-nvidia_<version>_amd64.deb
sudo ./target/release/neubox-migrate-legacy-opt --apply --deb ./neubox-nvidia_<version>_amd64.deb
```

如果旧 `/status` 的 `idle_devices` 因利用率采样抖动没有报满 4 张，但四张卡
`memory.used` 都 <=200 MiB、`nvidia-smi --query-compute-apps=pid` 为空、且没有
任务/沙盒/历史 acquire/cgroup，可显式放宽**仅空闲卡计数**：

```bash
./target/release/neubox-migrate-legacy-opt \
    --allow-busy-devices --deb ./neubox-nvidia_<version>_amd64.deb
sudo ./target/release/neubox-migrate-legacy-opt --apply --allow-busy-devices \
    --deb ./neubox-nvidia_<version>_amd64.deb
```

该开关仍要求 `total_devices==4`、至少 1 张空闲卡，并额外检查所有 GPU 当前
`memory.used <=200 MiB`、无 GPU 计算进程；`--allow-busy-devices` 下还会只读检查
现有 5 个业务容器没有 Docker GPU device request、没有 privileged、没有显式
`/dev/nvidia*` 挂载。任务/历史 acquire/沙盒/cgroup 检查不会放宽。

如果 busy 卡上确实有**独立的宿主训练进程**（不是 NeuBox 租约、不是容器），且必须
保留它们，可再显式加 `--preserve-host-gpu-jobs`（必须与
`--allow-busy-devices` 同时指定）：

```bash
./target/release/neubox-migrate-legacy-opt --allow-busy-devices \
    --preserve-host-gpu-jobs --deb ./neubox-nvidia_<version>_amd64.deb
sudo ./target/release/neubox-migrate-legacy-opt --apply --allow-busy-devices \
    --preserve-host-gpu-jobs --deb ./neubox-nvidia_<version>_amd64.deb
```

它用“逐个 GPU compute PID 证明归属”替代 `memory.used<=200/无 compute-app`：
每个 PID 必须与 PID 1 同一 mount namespace、cgroup 不含
`neu-box-worker.service`/`neuboxd.service`/`sandbox_` 前缀、进程非僵尸且
`/proc/<pid>/stat` 的 starttime 可读。任何容器或归属未知的 GPU PID 都会拒绝；
快照写入备份目录的 `gpu-jobs.json`，迁移后复核同 PID 的 starttime/cgroup/mnt ns。
自然结束的 PID 记录为“已结束，不声称未受影响”，不会 kill/move 进程。默认仍要求
4 张卡全部空闲；`--allow-busy-devices` 单独使用时仍是“低显存且无 GPU 计算进程”。

`--apply` 只在 root 下执行，顺序固定：

1. 校验 Ubuntu 20.04/amd64/glibc 2.31、kernel/cgroup v2/BTF、包名/架构、旧部署
   与旧 unit；
2. 通过本机 Worker `/status` 固定 idle：无 running/pending 任务、无沙盒、无
   dispatching/maintenance error；GPU 数量/空闲数符合预期（默认 4/4）；
3. 用 SQLite backup API 备份数据库并做 `PRAGMA integrity_check`，复制配置、
   unit 和旧部署树；记录 Docker PID 与全部业务容器的 ID/PID/StartedAt/
   RestartCount；
4. stop/disable 旧 unit，运行旧版 `sandbox.sh cleanup`，确认旧 BPF pins 和旧
   cgroups 已清；脚本要求 `bpftool` 在 PATH 上，用来证明旧 `device_reserve`
   已从 root cgroup 分离，缺失时会在安装 DEB 前拒绝。随后把
   `/opt/neu-box/current` 稳定符号链接改名为
   `current.pre-deb-<时间戳>`（旧 releases 和备份保留，避免 DEB preinst 把
   首次安装误判为覆盖旧部署）；
5. `apt-get install` 本地 DEB，恢复 `/etc/neu-box/worker.env`（以及存在的
   `runtime.env`）；
6. 用新维护入口 `neubox node setup`（不自动重启 Docker）；若退出 2，则
   `systemctl reload docker`，确认 live `neu-box-runtime` 后 `neubox node resume`；
7. 对比 Docker PID 和 5 个业务容器的 ID/PID/StartedAt/RestartCount，必须完全
   一致；再检查新版 `/status` 的 GPU 数量/空闲数与沙盒数。

脚本只清理本次旧部署的 sandbox/BPF 状态，不删除 snap、其他用户资源或业务
容器；任何 GPU 数据不一致都会明确报失败，不会假报成功。GPU 的“host 外部 open
被拒绝 / 释放后恢复”、官方 hook 登记和 CUDA 小算子属于迁移后的实机验收，按
`docs/gpu-nvidia.md` 在维护窗口单独执行。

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
  绑定 `__version__`。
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

目标机是 Ubuntu 20.04（glibc 2.31），**不要**用新发行版上编译的 PyInstaller
产物冒充兼容包。构建可以使用私有 prefix，不升级系统 Python/Go，也不安装
Docker builder：

| 依赖 | 用途 |
|---|---|
| Python 3.11/3.12（带 `os.pidfd_open`） | PyInstaller Worker/验收套件；构建脚本会显式检查 |
| Go 1.21.4+ | `neubox` 客户端与 OCI runtime |
| GCC/G++ 9+、Make | native sandbox |
| Clang（支持 BPF target） | 仅编译现有 `device_block.bpf.c`，不修改 BPF 源码 |
| `pkg-config`、libelf/zlib/zstd 开发头 | 构建 libbpf 1.x 静态库与 native helper |
| libbpf 1.x 的 `lib/libbpf.a` + `lib/pkgconfig/libbpf.pc` | 静态链接 native sandbox |
| libbpf 源码的 `include/uapi`（必要时） | Ubuntu 20.04 的 `linux/bpf.h` 可能比 libbpf 1.8 的 `bpf/libbpf.h` 旧；用匹配的 UAPI 头只补 C++ 编译 include |
| `dpkg-deb` | 生成 DEB |

远程私有 prefix 示例（路径按站点替换）：

```bash
export PATH=/home/hdd2/pengyt/tools/go/bin:$PATH
export PYTHON=/home/hdd2/pengyt/tools/python/bin/python3.11
export LIBBPF_PREFIX=/home/hdd2/pengyt/tools/libbpf-prefix
# 仅当宿主 linux/bpf.h 太旧（libbpf 1.8 报 enum bpf_link_type 未声明）时：
export LIBBPF_UAPI_DIR=$LIBBPF_PREFIX/src/libbpf/include/uapi
export PKG_CONFIG_PATH="$LIBBPF_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
# 系统盘紧张时把 PyInstaller/Go/native 中间产物放到数据盘：
export NEU_BOX_BUILD_ROOT=/home/hdd2/pengyt/neubox-build

$PYTHON -c 'import os, sqlite3; assert hasattr(os, "pidfd_open")'
$PYTHON deploy/build_release.py \
    --format deb \
    --profile nvidia \
    --libbpf static \
    --static-libbpf "$LIBBPF_PREFIX/lib/libbpf.a" \
    --libbpf-uapi-dir "$LIBBPF_UAPI_DIR" \
    --output-dir /home/hdd2/pengyt/neubox-deb
```

也可以直接用包装脚本：

```bash
PATH=/home/hdd2/pengyt/tools/go/bin:$PATH \
PYTHON=/home/hdd2/pengyt/tools/python/bin/python3.11 \
LIBBPF_PREFIX=/home/hdd2/pengyt/tools/libbpf-prefix \
LIBBPF_UAPI_DIR=/home/hdd2/pengyt/tools/libbpf-prefix/src/libbpf/include/uapi \
NEU_BOX_BUILD_ROOT=/home/hdd2/pengyt/neubox-build \
./deploy/deb/build_on_ubuntu2004.sh --profile nvidia \
    --output-dir /home/hdd2/pengyt/neubox-deb
```

说明：

- `--format rpm`（缺省）保持原有 RPM 行为和**动态 libbpf** 链接；`--format deb`
  的 `--libbpf auto` 默认选择静态链接。显式 `--libbpf static` 需要
  `lib/libbpf.a`；`--libbpf dynamic` 生成的 DEB 会声明 `libbpf1`，只适合已有
  libbpf1 的目标发行版。
- `LIBBPF_UAPI_DIR` 只把 libbpf 源码的 `include/uapi` 放到 C++ 用户态编译的
  `CPPFLAGS` 前面，解决旧宿主 UAPI 头与 libbpf 1.8 头文件不匹配；BPF target
  的编译规则不使用这个 include，因此不会改变 BPF object。
- `LIBBPF_STATIC_LIB=/path/libbpf.a` 只是 Makefile 的链接开关：把 libbpf.a
  链进 native helper，不改 BPF C 源码、程序/map/`.rodata` 布局或授权策略。
  Ubuntu 20.04 的系统 libbpf0 不会被替换。
- 构建架构由宿主机决定：`x86_64` → `amd64`，`aarch64` → `arm64`。在 amd64
  Ubuntu 20.04 上构建得到目标 DEB；不要在本机用 QEMU 假装实机验收。**DEB 的
  glibc 兼容性由构建基线决定**：在 glibc 2.38 的 ARM 开发机上构建的包只能做
  包结构/payload contract 验证，不能称为 Ubuntu 20.04 兼容；实际 amd64 包必须
  在 glibc 2.31 基线上构建，并在安装前用 `readelf`/`ldd` 检查。
- `--release` 可显式指定以复现构建；不指定时自动生成 UTC 构建标识。同一
  `--release` 重跑时 payload 时间戳和 `dpkg-deb` 的 `SOURCE_DATE_EPOCH` 归一，
  便于比较哈希。
- 产物是 `dist/deb/neubox-<profile>_<version>-<release>_<arch>.deb` 和稳定别名
  `dist/deb/neubox-<profile>-latest_<arch>.deb`。

构建自检会拒绝：没有 `os.pidfd_open` 的 Python、架构不匹配的 PyInstaller/Go/
native 产物、错误的 Worker 角色/API/schema、错误 profile 配置、动态链接的
libbpf 冒充静态包，以及静态包仍 NEEDED `libbpf.so` 的情况。

## 停旧 Worker 前的 BPF verifier 预检

目标内核 5.15 与构建机内核可能不同。停旧 Worker/切换前，先用静态 libbpf 1.x
对**已构建的同一个 `device_block.o`** 做只 load、不 attach、不 pin 的 verifier
预检。探针源码在 `deploy/deb/bpf_verifier_probe.cpp`，按当前 loader 设置
`.rodata`：managed major `195`、shared `195:255`、`host_mnt_ns`/`host_user_ns`
分别取探针自己的 mount/user namespace；`bpf_object__load()` 成功后立即 close。它不写 map、不创建
全局 pin、不修改 BPF C 源码或策略。

```bash
export LIBBPF_PREFIX=/home/hdd2/pengyt/tools/libbpf-prefix
export LIBBPF_UAPI_DIR=$LIBBPF_PREFIX/src/libbpf/include/uapi
./deploy/deb/build_bpf_verifier_probe.sh
sudo /tmp/neubox-bpf-verify-load ./device_block.o
```

（远程审阅也可以用 `/tmp/neubox-bpf-verify-load.cpp` 与
`/tmp/build-neubox-bpf-probe.sh` 两份拷贝。）非 root 运行会在 libbpf 的
probe_loading 阶段得到 EPERM；那是权限不足，不是 verifier 结论。

## 旧 `/opt` 部署的一次性迁移

旧版（`/opt/neu-box/current -> releases/.../worker/neu-box-worker`，
`neu-box-worker.service`）没有 RPM/DEB 包记录，**不能**用 `neubox node update`
直接覆盖。仓库提供审阅用脚本，先在 dry-run 模式下检查：

```bash
python3 /tmp/neubox-migrate-gpu.py --deb ./neubox-nvidia_<version>_amd64.deb
sudo python3 /tmp/neubox-migrate-gpu.py --apply --deb ./neubox-nvidia_<version>_amd64.deb
```

如果旧 `/status` 的 `idle_devices` 因利用率采样抖动没有报满 4 张，但四张卡
`memory.used` 都 <=200 MiB、`nvidia-smi --query-compute-apps=pid` 为空、且没有
任务/沙盒/历史 acquire/cgroup，可显式放宽**仅空闲卡计数**：

```bash
python3 /tmp/neubox-migrate-gpu.py \
    --allow-busy-devices --deb ./neubox-nvidia_<version>_amd64.deb
sudo python3 /tmp/neubox-migrate-gpu.py --apply --allow-busy-devices \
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
python3 /tmp/neubox-migrate-gpu.py --allow-busy-devices \
    --preserve-host-gpu-jobs --deb ./neubox-nvidia_<version>_amd64.deb
sudo python3 /tmp/neubox-migrate-gpu.py --apply --allow-busy-devices \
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

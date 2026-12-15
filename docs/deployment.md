# Neu Box 节点组件部署与升级手册

Debian/Ubuntu（含 Ubuntu 20.04 amd64 与静态 libbpf 构建）见
[Debian/Ubuntu 安装、升级与构建](debian.md)。本页其余内容以 RPM 为例；两种包
装的是同一份 payload，维护入口和升级语义相同。

## 部署（RPM）

```bash
# 首次安装：一个 RPM（包名 neubox）装两个主要程序：守护进程 neuboxd 与客户端
# neubox。这时 neubox 命令还不存在，所以用 dnf 直接装包。
sudo dnf install ./neubox-<profile>-<version>-<release>.<arch>.rpm
sudoedit /etc/neu-box/worker.env          # RPM 已装所选 profile 的默认配置，按节点需要修改
sudo neubox node setup                    # 配置 runtime 与 Docker、迁移数据库、启动 Worker
docker info --format '{{.DefaultRuntime}}'  # 应为 neu-box-runtime
curl -fsS http://127.0.0.1:59075/healthz
sudo neubox node test

# 日常升级：一条固定命令，不需要手改版本号
sudo neubox node update ./neubox-<profile>-latest.<arch>.rpm
```

`<profile>` 是 `nvidia`（缺省）或 `ascend`。两个 profile 的包**装的是同一份
程序**，只有出厂默认配置不同，RPM `Name` 都是 `neubox`，所以同一台机器上只能
装其中一个。构建命令见[构建打包](#构建打包)。

`neubox node update` 先做不改状态的预检（包、架构、`dnf`/`rpm`、节点组件），
任何一项缺失都在停服前失败。通过后是有序编排：暂停旧 Worker（排空、备份、清理
设备、停服）→
用 `dnf reinstall` 或本地 RPM `install` 换上用户指定的包 → 用**新程序**的维护
模式 `setup` 并做健康检查。安装后会用 `rpm -q` 确认装上的正是用户给的那个包，
所以"包管理器返回成功但什么都没换"不会被当成升级成功。若 `setup` 因为 Docker
配置需要重启而保持暂停，命令以非 0 退出并提示重启 Docker 后执行
`neubox node resume`，不会假报已就绪。

发版时构建会同时输出带构建号的 `neubox-<profile>-<version>-<release>.<arch>.rpm`
和一份稳定别名的 `neubox-<profile>-latest.<arch>.rpm`（内容相同）。日常升级用
别名就有一条固定命令；带构建号的产物保留用于排错与复现。显式指定包路径同样
可用，不会用通配符一次传入多个包。

## 遥测采集器热替换（不改 Worker/DB/BPF）

随包的 `gpu_info.sh` / `npu_info.sh` 是薄包装；默认调用
`/usr/libexec/neu-box/neu-box-telemetry`。需要在不重启旧 Worker、不改数据库/
配置/BPF 的情况下切换采集器时，使用仓库维护的
`deploy/hot_replace_telemetry.py`（自包含、兼容 Python 3.8+）：

```bash
# 1) 先把新采集器按内容/版本安装为
#    /usr/libexec/neu-box/telemetry/neu-box-telemetry-<version>
# 2) 备份旧包装脚本和旧 unversioned 二进制
# 3) 原子替换 /usr/share/neu-box/info/{gpu_info,npu_info}.sh，
#    让薄包装直接 exec 该 versioned 采集器
sudo python3 deploy/hot_replace_telemetry.py apply \
    --collector ./neu-box-telemetry --version <version>
# 回滚：原子恢复旧包装脚本/旧二进制（新 versioned 文件保留）
sudo python3 deploy/hot_replace_telemetry.py rollback --backup-id <id>
```

工具在写入任何目标路径前会校验候选采集器是匹配本机架构的 ELF 并通过有界
`--self-check`；包装脚本用 shell 单引号字面量固定采集器路径（避免路径中的 shell
展开）。工具只操作上述版本化采集器和包装脚本，不执行
`systemctl`/`docker`/BPF/数据库动作，也不依赖新安装的 Worker Python 模块。测试/演练应使用 `--root <临时根>`
并只对临时根执行；真实安装/切换属于维护窗口的外部操作。旧版本 Worker 下一次
调用现有脚本路径即可用上新采集器，输出协议保持向后兼容。

`pause` 是升级前必须执行的停服路径：排空任务和沙盒、备份数据库和配置、清理旧 BPF pins 后停止 Worker；`setup` 是唯一启动路径：迁移旧配置和 SQLite schema，加载新版 BPF，`/healthz` 通过后恢复调度。启动和停止统一走 `neubox node setup` / `pause`，只读观察使用 `systemctl status`、`journalctl`；等待超时可用 `--timeout <秒>` 调整。

本机维护命令对 Worker 的 HTTP 请求固定直连 `127.0.0.1`，不经过
`HTTP_PROXY` / `HTTPS_PROXY` 等代理。旧版本维护程序尚未包含此修复时，迁移进程
可设置 `NO_PROXY=*` 和 `no_proxy=*`，避免本机请求被代理转发；这不会修改
Worker 服务的代理配置。

### 从 `neuboxd` 包名迁移到 `neubox`（一次性，人工）

包名从 `neuboxd` 改成了 `neubox`（守护进程、服务与私有目录仍叫 `neuboxd`）。
旧包可能已经在机器上，**不要**用 `neubox node update` 直接换：旧包的 `%preun`
在最终卸载时（改名事务也走这条）一旦发现 `/etc/docker/daemon.json` 仍引用
`neu-box-runtime` 就会拒绝，从而中止整个事务。绕过它只能改 Docker 配置或者
`--noscripts`，两者都不该由一条更新命令替你决定。所以 `node update` 会在停服
**之前**识别出"已装的是旧包名"并明确拒绝（`legacy_package_migration_required`）。

`neubox.spec` 里带了 `Provides: neuboxd` / `Obsoletes: neuboxd < 本次版本`，
依赖解析和 `dnf` 的改名语义都认识这次更名；卡住的只是旧 `%preun` 的
Docker 引用检查。因此按下面的顺序手工迁移一次（维护窗口，root）：

```bash
# 1. 先停旧的 Worker（旧客户端，或旧私有入口，见下一节）
sudo neubox node pause

# 2. 备份站点配置 —— remove 不会替你保住它们：
#    %config(noreplace) 只保证**升级安装**时不覆盖；`dnf remove` 会删掉未被
#    修改过的 worker.env，被本地修改过的可能被改名为 worker.env.rpmsave。
sudo install -d -m 0700 /root/neubox-migrate
sudo cp -a /etc/neu-box/worker.env /root/neubox-migrate/
# runtime.env 是可选文件（从没跑过 setup 的节点可能没有）：只按存在性判断，
# 不要用 || true 吞掉真实复制失败。/etc/neu-box 是 0750，所以判断本身也要走
# sudo。
if sudo test -f /etc/neu-box/runtime.env; then
    sudo cp -a /etc/neu-box/runtime.env /root/neubox-migrate/
fi

# 3. 亲自把 Neu Box 从 Docker 里摘掉并重启 dockerd（旧 %preun 的拒绝条件）
sudo cp /etc/docker/daemon.json /etc/docker/daemon.json.bak
sudoedit /etc/docker/daemon.json     # 删掉 default-runtime 与 runtimes["neu-box-runtime"]
# 若 default-runtime 是 neu-box-runtime，改成 runc 再保存
sudo systemctl restart docker
docker info --format '{{.DefaultRuntime}}'   # 此时不应再是 neu-box-runtime

# 4. 卸载旧包，再用新包名安装（Docker 已不引用，旧 %preun 不再拒绝）
sudo dnf remove neuboxd
sudo dnf install ./neubox-<profile>-<version>-<release>.<arch>.rpm

# 5. 把第 2 步备份的现有配置恢复到原路径，再跑 setup
sudo install -m 0640 -o root -g root /root/neubox-migrate/worker.env /etc/neu-box/worker.env
# 同上：只有当初真有 runtime.env 才恢复，别把"没有这个文件"变成安装失败。
# /root/neubox-migrate 是 0700（root 私有），普通 shell 的 test -f 看不到里面，
# 判断同样必须走 sudo。
if sudo test -f /root/neubox-migrate/runtime.env; then
    sudo install -m 0640 -o root -g root /root/neubox-migrate/runtime.env /etc/neu-box/runtime.env
fi
sudo neubox node setup
```

数据库（`/var/lib/neu-box/worker/neu_box.db`）、任务日志与备份目录不在这条迁移
里被卸载删除；`setup` 照常做 schema 迁移。恢复配置这一步是必须的：装上新包后
`/etc/neu-box/worker.env` 是**新包的默认 profile**，不恢复就会悄悄换掉站点原有
的 filter/信息脚本/辅助清单。之后同一包名（`neubox`）之间的日常升级继续用
`neubox node update <package.rpm>`，不需要再碰 Docker 配置。

### 旧私有 `neuboxctl` 暂停入口

旧版本把管理命令装成独立的 `neuboxctl` 程序。新包不再包含它，也不会把它作为
公开命令。

需要注意顺序：**已装旧包名 `neuboxd` 的机器不能直接用 `neubox node update`**
（见上一节，会在停服前被拒绝）。这种情况请走上一节的一次性人工迁移，`neuboxctl`
只在其中"停旧 Worker"这一步作为 `neubox node pause` 的替代入口使用：

```bash
# 只有当旧客户端不可用/还不可信时才需要；按实际存在的那个路径执行，
# 同一个安装不会两者都有，不要假设版本号与路径的对应关系。
sudo /usr/libexec/neu-box/bin/neuboxctl pause
# 上面不存在时改用 bundle 内的入口：
sudo /usr/libexec/neu-box/neuboxctl/neuboxctl pause
```

已经装的是新包名 `neubox` 的机器，日常升级直接 `neubox node update
<package.rpm>` 即可。兼容检测只保留在升级窗口里：`neubox node` 会用真实的
维护模式探测判断本机 daemon 是否支持内嵌维护；只有旧 daemon 不认识它时，才
回退到旧私有 `neuboxctl` 完成**暂停**这一步。新包的安装清单里绝不包含
`neuboxctl`。

`pause` 备份数据库时，也会把现有的 `worker.env` 和 `runtime.env` 复制到同一备份目录；
runtime 配置备份以 `.runtime.env` 结尾。

`setup` 从 `worker.env` 的 `NEU_BOX_PORT` 配置 runtime 的 Worker 地址，并生成或迁移
`/etc/neu-box/runtime.env`。它默认自动查找本机 runc；若找不到，
或需要显式选择另一个 runtime，使用
`sudo neubox node setup --real-runc /实际路径`。没有 Docker 的宿主机任务节点可以直接
运行 `setup`。`setup` 每次都会同步 Worker 地址；runtime 的其他手工配置保持不变。
`setup` 会打印实际使用的 Worker URL、hook、runc 和驱动处理程序路径；需要检查文件内容时，
查看 `/etc/neu-box/runtime.env`。RPM 安装脚本不编辑 Docker 配置、不启动 Worker、
不重启 dockerd；这些动作由显式的 `neubox node setup` 完成。

出厂默认配置随包选择：`nvidia` profile（缺省）装 NVIDIA 那一套，`ascend`
profile 装昇腾那一套。**新装** ascend profile 时昇腾默认值直接生效：缺
`NEU_BOX_DRIVER_HANDLER` 由包内 `runtime.env.example` 补成
`neu-box-ascend-guard`，缺 `NEU_BOX_AUXILIARY_DEVICES` 由包内
`worker.env.example` 补成三个管理设备；setup 会验证启用的 handler 存在且可执行。

取值顺序按组件区分：Go runtime 是"内置常量 < 包内 `runtime.env.example` <
`/etc/neu-box/runtime.env` < 该进程环境变量"；`neubox node setup` 只读
`runtime.env` 的现有值，缺失的 handler 用包内模板补，不把环境变量持久化到
文件。GPU 节点还需要安装官方 Container Toolkit（legacy 模式），见
[NVIDIA 节点说明](gpu-nvidia.md)。

> **已有配置不会被 profile 覆盖。** `/etc/neu-box/worker.env` 是
> `%config(noreplace)`、`runtime.env` 由 setup 保留，所以换 profile 不会自动
> 改写已存在文件里的显式值：装 `ascend` 包**不会**把运行中的 NVIDIA 节点改成
> 昇腾。反过来，一个旧昇腾节点如果原来就从没写过 `NEU_BOX_DRIVER_HANDLER`，
> 它在缺键时得到的是**包内所选 profile** 的默认值 —— 装的是 `nvidia` 包就是
> NVIDIA handler，装的是 `ascend` 包才是 Ascend handler。所以这种节点要在
> 升级前显式写上：
>
> ```bash
> # /etc/neu-box/runtime.env
> NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard
> # /etc/neu-box/worker.env（这两个键没有任何 fallback，必须显式写）
> NEU_BOX_DEVICE_FILTER=davinci[0-9]+
> NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/npu_info.sh
> # 装的是 nvidia 包、又不想换包时，辅助清单也要显式写
> NEU_BOX_AUXILIARY_DEVICES=davinci_manager,devmm_svm,hisi_hdc
> ```
>
> 完整样例见[配置说明](configuration.md)。setup 不会为了兼容去读
> `NEU_BOX_CAP_GUARD` 猜厂商：它只看 `NEU_BOX_DRIVER_HANDLER`。已经显式写过
> 的 handler、filter、信息脚本、辅助清单及其注释一律原样保留。

`setup` 自动将下面两个键合并进 `/etc/docker/daemon.json`，保留其他键和值。
写入前调用 `dockerd --validate`，并备份旧文件。没有 Docker 的节点跳过这一步。
如果原本配置了其他默认运行时，`setup` 会停止并提示人工核对调用链：

```json
{
  "default-runtime": "neu-box-runtime",
  "runtimes": {
    "neu-box-runtime": {"path": "/usr/libexec/neu-box/neu-box-runtime"}
  }
}
```

若 Docker 已加载该配置，`setup` 不重启。否则交互终端会询问是否重启 Docker：选 Y
则等待 Docker 启动、验证默认运行时，再恢复 Worker 调度；选 N 则退出并保持 Worker
暂停。此时在维护窗口手动运行 `sudo systemctl restart docker`，确认
`docker info --format '{{.DefaultRuntime}}'` 输出 `neu-box-runtime`，最后运行
`sudo neubox node resume`。非交互环境默认选择 N；可用 `neubox node setup --restart-docker` 自动重启。
Docker 重启可能停止当前运行的容器，请先检查 `docker ps`。

## API 与实机验收

`neubox node test` 会访问真实 API、运行任务、占用设备、
启动容器，最后的维护用例还会停/起 Worker。必须在维护窗口以 root 执行，
但**命令任务不能以 root/UID0 账户提交**：通过 `sudo` 运行时套件默认使用
`SUDO_USER` 对应的宿主机非 root 账户；从纯 root shell 运行或没有可用
`SUDO_USER` 时，用 `--user <非root用户>` 显式指定一个真实存在、可写的执行账户，
否则前置检查会明确失败。套件不自动拉取镜像。没有 Docker 或本机没有镜像时跳过
容器用例；Worker、设备等核心前置条件缺失时仍报告失败。

普通容器用例默认使用本机已有镜像；需要指定时，用 `NEU_BOX_CONTAINER_IMAGE`
选择带 `/bin/sh` 的镜像。

```bash
sudo neubox node test
```

如需指定普通容器镜像，可在命令前设置 `NEU_BOX_CONTAINER_IMAGE`。套件还覆盖 CLI 的
`neubox submit --script` 文件快照、stdin 脚本退出码，以及脚本中执行
`neubox docker run --rm` 后的容器和设备清理。

## 部署依赖

目标节点机器要求：

| 项目 | 要求 | 必选/可选 |
|---|---|---|
| 操作系统 | Linux | 必选 |
| 架构 | `x86_64` / `aarch64` | 必选 |
| init | systemd | 必选 |
| cgroup | cgroup v2 | 必选 |
| 内核 | 5.10+，启用 cgroup device BPF | 必选 |
| BTF | `/sys/kernel/btf/vmlinux` 存在（`CONFIG_DEBUG_INFO_BTF=y`） | 必选 |
| 权限 | root 或可用的 sudo | 必选 |
| C 运行库 | glibc **2.31+**（包内 ELF 按该基线校验） | 必选 |
| 必需工具 | `/bin/bash` | 必选 |
| 设备驱动与库 | 对应厂商驱动及只读查询库（NVIDIA `libnvidia-ml.so.1`；昇腾 `libdcmi.so`）由采集器 `dlopen`；`nvidia-smi`/`npu-smi` 仅用于人工排查，遥测不调用 | 必选 |
| 容器场景 | Docker、OCI wrapper、登记 hook 与选中的驱动处理程序；NVIDIA 还需官方 Toolkit legacy 模式 | 可选 |

5.10 兼容性已用完整 `device_block.o` 在 HCE
`5.10.0-182.0.0.95.r2220_156.hce2.aarch64` 上验证。其他 5.10 发行版的
CGROUP_DEVICE helper 权限与 BTF 支持可能不同，必须先按
[docs/debian.md](debian.md) 运行只 load、不 attach/pin 的 verifier 预检。

检查系统依赖：

```bash
uname -m
systemctl --version
test -f /sys/fs/cgroup/cgroup.controllers   # cgroup v2
test -f /sys/kernel/btf/vmlinux             # BPF CO-RE 必需
# 不需要系统 libbpf1：native sandbox 静态链接 libbpf，其余非 glibc
# 运行库随包放在 /usr/libexec/neu-box/lib（见 docs/build.md）。

# 容器场景（可选）
command -v docker
test -x /usr/libexec/neu-box/neu-box-hook
docker info --format '{{.DefaultRuntime}}'   # 期望 neu-box-runtime
```

`/sys/kernel/btf/vmlinux` 缺失时 BPF CO-RE 无法加载，Worker `setup` 健康检查会失败。

## 构建打包

构建机需要 Linux，架构通常与目标机一致。依赖如下：

发布构建不依赖宿主机的 Python/Go/libbpf 版本：固定输入在
`deploy/container/versions.lock.json`，构建在 glibc 2.31 的 bullseye 容器中
执行。构建机需要 Docker、标准的 `python3` 和[原生 Rust 工具链](build.md#固定输入与离线材料)。
运行节点无需安装 Rust。

```bash
# 首次（联网）：校验并下载固定输入，拉固定基础镜像，构建 builder
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia

# 离线构建（默认 --network none；材料不齐直接失败）
deploy/container/build_portable.sh --offline --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile nvidia
deploy/container/build_portable.sh --offline --format rpm --profile ascend
```

材料缓存在 `build/portable-cache`（Git 忽略）。离线机器先执行
`python3 deploy/container/portable_inputs.py import --bundle <bundle.tar>`；
导出用同文件的 `export`。`--prepare` 是唯一可能访问网络/代理的步骤，打包
运行不继承代理，也不会执行 `docker build`/`apt`/`pip`。完整基线、私有运行库
与离线材料说明见[构建与可移植发布](build.md)。

直接在开发机构建（`uv run --frozen --group build deploy/build_release.py`）
只适合结构验证。默认 `--target-glibc 2.31` 会扫描全部打包 ELF，高于基线的
GLIBC/GLIBCXX 会拒绝；开发降级需显式 `--allow-incompatible-glibc`，产物带
`.unportable` 且不能发布。直接构建需要 GNU Make、C++17 编译器、支持 BPF
target 的 Clang、`pkg-config`、libbpf 1.0+ 开发包和 `readelf`，但它们都只
用于构建，不会成为目标机依赖。

RPM 和 DEB 的发布默认都把 libbpf.a 静态链接进 native sandbox；非 glibc 的
libelf/libzstd/zlib/libstdc++/libgcc_s 等随包放在
`/usr/libexec/neu-box/lib`，通过 `$ORIGIN` RUNPATH 解析，不写入
`LD_LIBRARY_PATH`。目标机只需要 glibc 2.31+ 与 systemd，不再需要系统
libbpf1。`--libbpf dynamic` 仅用于目标发行版已具备 libbpf1 的显式开发场景。

两个 profile 用同一个 `--release` 构建时，源档、spec、RPM 文件名与 `latest`
别名都带 profile，不会互相覆盖。`--source-only` 导出的 spec 已经把 profile、
glibc 基线和私有 soname 固化进宏，可以脱离 `--define` 直接 `rpmbuild`。

开发后、构建发布前需确保测试通过，详见[测试文档](testing.md)。

### 版本与构建标识

| 字段 | 来源 | 作用 |
|---|---|---|
| RPM `Version` | `src/neu_box/__init__.py` 的 `__version__` | 低频信息，包格式要求 |
| RPM `Release` | 默认自动生成的 UTC 构建标识 | 区分同版本的多次构建 |
| `API_VERSION` | `src/neu_box/__init__.py` | **真实兼容性依据**：HTTP 协议版本 |
| schema version | `src/neu_box/migrations/` 的最大编号 | **真实兼容性依据**：数据库结构 |

`Release` 默认形如 `20250304T050607Z.1a2b3c4d`：精确到秒再加 8 位十六进制随机后缀，同一构建链只
生成一次并透传给 RPM 打包。两个构建入口（`deploy/build_release.py` 与
`deploy/rpm/build_rpm.py`）行为一致，都不需要人工改号；需要复现某次构建时用
`--release <值>` 显式指定。

Worker、客户端与 RPM 的业务版本字符串**可以不同**，构建、启动和验收都不会因此
拒绝工作：打包时会把三者实际值写进 `/usr/share/neu-box/manifest.json` 供排错，
真正的检查只有角色、API 版本、schema、架构、原生 ABI、所需能力与二进制来源。
`build_rpm.py` 会用只读自检探测**实际待打包的 Worker**（`__node_maintenance__
self-check --json`）来确认角色、API、schema 与维护模式，而不是只看退出码。

构建完成后检查产物：

```bash
ls -l dist/rpm/neubox-*.rpm          # 带构建号的产物（文件名带 profile）
ls -l dist/rpm/neubox-*-latest.*.rpm # 稳定别名副本（内容相同）

rpm -qpi dist/rpm/neubox-<profile>-latest.<arch>.rpm
rpm -qpl dist/rpm/neubox-<profile>-latest.<arch>.rpm | grep -E 'neubox|neu-box-(runtime|hook|ascend-guard|nvidia-guard|deployment-tests)'
# 包内选中的默认 profile：两份模板必须来自同一个 profile
rpm -qp --qf '%{NAME} %{VERSION}-%{RELEASE}\n' dist/rpm/neubox-<profile>-latest.<arch>.rpm
# 新包不应再包含任何独立的管理 CLI 程序
rpm -qpl dist/rpm/neubox-*-latest.*.rpm | grep -c neuboxctl   # 期望 0
rpm -qpR dist/rpm/neubox-<profile>-latest.<arch>.rpm
```

构建产物本地自检：

```bash
build/release/pyinstaller-dist/neu-box-deployment-tests/neu-box-deployment-tests --self-check
```

## 程序的运行时组织

升级时按类别处理：程序文件由 RPM 管理，配置和数据库由 `setup` 迁移，BPF 和运行时状态由 `pause` 清理、`setup` 重建。路径如下：

```shell
# 程序文件：RPM/DEB 安装和管理，不迁移
/usr/libexec/neu-box/neuboxd/                   neuboxd bundle（Worker + 本机维护模式）
/usr/libexec/neu-box/device_block.o             预编译 BPF object
/usr/libexec/neu-box/neu-box-sandbox            native sandbox
/usr/local/bin/neubox                            Go client，唯一公开命令
/usr/libexec/neu-box/neu-box-runtime             OCI runtime wrapper
/usr/libexec/neu-box/neu-box-hook                OCI hook
/usr/libexec/neu-box/neu-box-nvidia-guard        NVIDIA 驱动处理程序（默认）
/usr/libexec/neu-box/neu-box-ascend-guard        Ascend 驱动处理程序（显式选择）
/usr/lib/systemd/system/neuboxd.service         systemd unit

# 配置：setup 迁移旧键；runtime 的 Worker URL 跟随 NEU_BOX_PORT
/etc/neu-box/worker.env                         Worker 配置
/etc/neu-box/runtime.env                        OCI runtime 配置，由 setup 生成或迁移

# 数据库：setup 迁移 schema，pause 备份，pending 任务保留
/var/lib/neu-box/worker/neu_box.db              SQLite 数据库
/var/lib/neu-box/worker/neu_box.db.paused       暂停标记

# 数据与日志：不迁移、不删除；pause 备份数据库和配置
/var/lib/neu-box/worker/task-logs/              任务日志
/var/log/neu-box/                               Worker 日志
/var/backups/neu-box/                           数据库和配置备份

# 运行时状态：pause 清理，setup 重建
/run/neu-box/sandbox-state/                     沙盒运行时状态
```

BPF 的 `.rodata` 布局与受管策略属于 native ABI。升级到携带新布局的版本后，
旧 pin 不会被复用：`setup` 加载时若发现 pinned 程序的 `.rodata` 布局、关联
map 或实际策略（受管 major 清单、共享设备清单、宿主 mount/user namespace）与当前
配置不一致，会明确报错，要求走 `neubox node pause` → `neubox node setup`
重新加载，而不是就地替换或自动 detach。因此升级必须照常经过 pause/setup，
不能只重启服务。

安装后只有两个主要程序：`neuboxd`（Worker/守护进程）和 `neubox`（客户端，
`/usr/local/bin/neubox`，唯一的公开命令）。

`neuboxd` 作为 systemd 服务时只跑 `serve`，不暴露 `setup`/`pause`/`resume`/
`db`/`sandbox`/`test` 这些公开子命令。同一份程序另有一个隐藏的、一次性的维护
模式（`__node_maintenance__`），只由本机 `neubox node ...` 调用：它是独立短进程，
不启动后台服务，也不产生任何远程管理员 API。维护实现随 `neuboxd` 一起打包
（`src/neu_box/node_maintenance.py`），所以**服务与维护共用同一份 Python 运行时**
（取消了原来独立的 ctl 运行时）。验收套件仍是单独的 PyInstaller 产物，自带一份
运行时，不算在这一次合并里。

所有 `neubox node ...` 动作只管理**运行命令的这台机器**：它们不读 `NEU_BOX_URL`，
`node status` 的健康检查只连本机 `worker.env` 里的端口。需要 root 的动作请按命令
自己使用 `sudo`，客户端不会自动提权。`--config` 可写在动作前或后，缺值会报用法
错误且不执行动作。目前只有 `node status` 支持 `--json`，其他 node 动作会明确拒绝
而不是输出伪 JSON。客户端仍可独立安装，用于远程 `submit`/`list`/`wait` 等日常操作。
配置变量见 [配置文档](configuration.md)。

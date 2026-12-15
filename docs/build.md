# 构建与可移植发布

本文件定义 NeuBox RPM/DEB 的发布构建契约。目标不是“在构建机上能跑”，而是
**声明一个运行时基线，并证明包里的每一个 ELF 都满足它**。

## 运行时基线

| 项目 | 发布默认值 |
|---|---|
| 架构 | `arm64`、`amd64`（原生构建，不做交叉/QEMU 验收） |
| glibc | **≤ 2.31**（Debian 11 bullseye / Ubuntu 20.04） |
| libbpf | **静态链接**进 native sandbox（RPM 与 DEB 相同） |
| SQLite | **3.55.0**，私有 `libsqlite3.so.0`；不依赖目标机自带的 3.34.1 |
| 非 glibc 运行库 | 随包放在私有目录 `/usr/libexec/neu-box/lib` 或 PyInstaller `_internal/` |
| PyInstaller 运行库 | 已由 `_internal/` 私有携带 |
| 目标机系统依赖 | glibc + systemd；不再要求系统 libbpf1/libelf/libzstd/libstdc++ 的新版本 |

包内所有 ELF 在打包时统一扫描：架构、`ELF64`/小端、`GLIBC_*`、`GLIBCXX_*`、
`DT_RELR`、`DT_NEEDED` 闭包与 `$ORIGIN` RUNPATH。任何一个新 glibc 符号要求都
会让构建失败。**不会**通过删除依赖或伪造版本“通过”检查。

明确不做的三件事：

- 不打包/替换 glibc、`ld-linux` 或 `libnss_*`；它们始终由目标系统提供。
- 不修改宿主机全局 linker 配置，不写 `/etc/ld.so.conf`。
- 不把私有库声称为系统级 RPM Provides，也不留下指向系统包的虚假 Requires。

## 为什么需要私有运行库

在 glibc 2.31 基线上构建出的 Worker，其 PyInstaller bootloader 可能只需要
`GLIBC_2.17`，但 `_internal/libpython3.11.so.1.0`、C 扩展或 native sandbox 可能
需要更高的 GLIBC/GLIBCXX。只在 2.17 的 bootloader 上做检查会漏掉这些内部
ELF，因此校验范围是**整个 rootfs**。

非 glibc 的普通共享库（libelf、libzstd、zlib、libstdc++、libgcc_s、SQLite 等）
从构建环境收集后复制到：

```
/usr/libexec/neu-box/lib/
```

- 打包器为 native sandbox 设置 `$ORIGIN/lib`，为私有库自身设置 `$ORIGIN`；
  间接依赖也通过各自 RUNPATH 解析。
- PyInstaller onedir 使用既有 `_internal/` 私有目录，不额外引入环境变量。
- 这些路径**不会**被写进 `LD_LIBRARY_PATH` 交给用户任务/厂商工具。Worker
  在启动任务、设备信息脚本和 native helper 时会过滤掉自己的私有目录，同时
  保留 unit/用户显式设置的 `LD_LIBRARY_PATH` 条目。
- 许可证通知按私有库复制到 `/usr/share/neu-box/licenses/<soname>/`；静态
  libbpf 没有 `DT_NEEDED`，容器 entry 会把 opaque 归档顶层的
  `LICENSE`/`COPYING` 文本复制到 `<prefix>/licenses`，打包器再放进
  `/usr/share/neu-box/licenses/libbpf/` 并在 `static_linkage.libbpf` 记录版本
  与文件清单。发布构建缺少这些通知会失败。完整依赖、来源包、SHA256、
  GLIBC/GLIBCXX 上界记录在
  `/usr/share/neu-box/portable-runtime.json`，并摘要进 `manifest.json` 的
  `runtime_baseline`。
- 静态 libbpf 的声明会被实测：native sandbox 的 `DT_NEEDED` 里不允许出现
  `libbpf.so*`；`--libbpf-link dynamic` 是仅供已具备 libbpf1 的发行版使用的
  开发选项。
- SQLite 3.55.0 以未修改的上游 `configure --enable-shared --disable-static
  --disable-readline` / `make` / `make install` 构建，再仅对产物 ELF 元数据做
  `patchelf --set-soname libsqlite3.so.0` 与 `patchelf --set-rpath '$ORIGIN'`
（分两次调用，避开基线 patchelf 0.12 同时编辑丢失一项的问题）归一化，并用
patchelf/readelf 断言 SONAME 与唯一 RUNPATH。私有
  `libsqlite3.so.0` 会进入 PyInstaller `_internal/` 或私有运行库目录，冻结
  Worker 的 `_sqlite3` 和 CLI 驱动的数据库命令都加载它，而不是构建镜像自带的
  SQLite 3.34.1（后者不支持迁移 0003 的 `ALTER TABLE ... DROP COLUMN`）。

## 固定输入与离线材料

构建机需要与目标架构匹配的独立 Rust 工具链（包含 Cargo、rustc 和标准库）。
容器入口默认通过 `rustc --print sysroot` 定位它，也可显式设置
`NEUBOX_RUST_SYSROOT`，指向含 `bin/cargo` 的工具链目录。使用 rustup 时，
该目录通常位于 `$RUSTUP_HOME/toolchains/` 下。仅选定的工具链目录只读挂载到
`/opt/neubox-rust`，容器使用独立的 `CARGO_HOME`。系统级 `/usr` 不适合作为挂载源。

调度库仅用 Rust 标准库。打包时 Cargo 在容器内以 `--locked --offline` 编译，
PyInstaller 把 `libneubox_scheduler.so` 放入 Worker 的 `_internal/`，
`self-check` 在构建时检查库是否能加载。当前工具链由构建机提供，
**不含在离线材料包里**。转移到另一台构建机时，请一并准备对应架构的 Rust 工具链。

以下输入由 `deploy/container/versions.lock.json` 固定：

| 输入 | 固定方式 |
|---|---|
| Python 基础镜像 | `python:3.11-bullseye@sha256:…`（glibc 2.31，含 `os.pidfd_open`） |
| Go | `1.27.5` 官方二进制 tarball，arm64/amd64 各自 SHA256 |
| libbpf | `1.8.0` 官方 API tarball，SHA256；未修改，按上游 `make` 构建 |
| SQLite | `3.55.0` 官方 `sqlite-autoconf-3550000.tar.gz`，固定 URL/SHA256/官方 SHA3-256；未修改，按上游 `configure`/`make` 构建 |
| Python 构建依赖 | `python-requirements.lock` 全量 freeze（含传递依赖），安装后按 metadata 校验版本 |

材料缓存默认在 **`build/portable-cache/`**，已被 `.gitignore` 的 `build/`
覆盖；Git 只跟踪脚本、锁文件和文档，不跟踪大档案或依赖实现源码。

```bash
# 联网准备（唯一允许联网的步骤）：下载/校验档案，拉固定基础镜像，
# 并构建包含 apt/pip 依赖的 builder 镜像。
python3 deploy/container/portable_inputs.py prepare --with-image
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia

# 打包运行：默认 --network none；材料或 builder 镜像缺失会直接失败。
deploy/container/build_portable.sh --offline --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

`--offline` **不会**执行 `docker build`、`apt` 或 `pip`。builder 镜像必须已经
存在（本地构建或从 offline bundle 导入）。只有 `--prepare` 会读取宿主的
`HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY` 并作为 Docker build args 使用；仓库里
没有任何站点代理地址或机器路径。打包运行不继承代理环境。

### 离线 bundle

```bash
# 导出：档案 + builder 镜像 + 锁 + 清单
python3 deploy/container/portable_inputs.py --arch arm64 export \
    --builder-image neubox-portable-bullseye:arm64 \
    --output build/offline/neubox-portable-arm64.tar

# 另一台机器导入后即可离线构建
python3 deploy/container/portable_inputs.py import \
    --bundle build/offline/neubox-portable-arm64.tar
deploy/container/build_portable.sh --offline --format rpm --profile nvidia
```

导入会拒绝 `..`、绝对路径、符号链接、设备节点和 SHA256 不匹配的档案；
`verify` 在每次构建前重新校验缓存档案。离线 bundle 包含 Go、libbpf 和 SQLite
三个固定档案；SQLite 档案名保持 lock 中的 `sqlite-autoconf-3550000.tar.gz`。 离线材料、builder 镜像、checksum/报告与源码只保存在本地
`build/`，不作为公开 release 附件；发布资产只包含 8 个 RPM/DEB 安装包
（arm64/amd64 × nvidia/ascend × RPM/DEB）。需要重新制作 builder 镜像时，必须
在联网环境重新执行 `--prepare`（或导入包含 builder 镜像的 bundle），这是
唯一的“需要准备”的重建操作。

可选：`prepare --with-wheels` 会把全量 Python wheel freeze 下载到
`build/portable-cache/wheels/<arch>/`，用于审计或离线 wheelhouse；正常发布
构建使用已导出的 builder 镜像，不需要在运行期访问 PyPI。

## 容器

`deploy/container/Dockerfile.bullseye` 固定使用 bullseye 的
`archive.debian.org` 源（`Check-Valid-Until=false`，签名校验保持开启），因为
bullseye 已从 `deb.debian.org` 下线。Docker build context 由
`portable_inputs.py context` 生成，**只**包含 `Dockerfile`、
`versions.lock.json`、`install_python.py`；不会把 `thirds/`、`deploy/local/`、
`.git`、`build/`、`dist/` 或任何第三方/私有材料发给 Docker daemon。

`Dockerfile` 的 apt 源使用 `https://archive.debian.org` 并设置
`Acquire::Retries=3`（保留签名校验，只关闭归档套件的 Valid-Until）。
`container_entry.sh` 从 `NEUBOX_INPUTS`（缓存内的 `links-<arch>/`）读取固定
档案；libbpf 用官方
`make -C src BUILD_STATIC_ONLY=1 PREFIX=... LIBDIR=<prefix>/lib install`
构建（显式 LIBDIR，避免上游默认装到 `lib64`），UAPI 头只作为编译 include。
SQLite 用官方 `./configure --prefix=... --libdir=... --enable-shared
--disable-static --disable-readline`、`make`、`make install` 构建，构建解释器
和 PyInstaller 子进程通过容器内的 `LD_LIBRARY_PATH` 选择新私有副本。构建脚本
不读取也不修改依赖实现源码，只归一化产物的 SONAME/RUNPATH 元数据。
期望 SQLite 版本始终来自当前 `versions.lock.json`（宿主通过环境变量传入并
由 entry 再次核对）；如果缓存里的 prefix/pkg-config 版本与 lock 不一致，构建
直接失败并提示清理/重建缓存，旧 prefix 不能悄悄改写发布版本。

Builder 镜像带 provenance LABEL：schema、glibc 基线、`versions.lock.json`
的 SHA256、固定 base image 引用。离线构建和导入 bundle 都会用
`portable_inputs.py validate-image` 校验这些标签、架构与镜像 ID；任意同名
preexisting tag 不会被信任。导出的 offline bundle 会记录 builder image
archive 的 SHA256、镜像 ID、架构与 lock 摘要，导入时逐项校验并拒绝路径
越界/链接/设备节点。

## 本机构建与开发降级

直接在开发机构建仍然可行（例如只验证包结构），但必须显式面对基线：

```bash
uv run --frozen --group build deploy/build_release.py \
    --format rpm --libbpf static --libbpf-static-lib /path/libbpf.a
```

- 默认 `--target-glibc 2.31` 会拒绝在新 glibc（例如 2.38）上构建的
  PyInstaller/libpython 产物。
- `--allow-incompatible-glibc` 只用于开发：构建继续，但 Release/版本会加
  `.unportable` 后缀、`portable-runtime.json` 标记 `"portable": false`、RPM/DEB
  元数据标记不可移植，且不会更新 `latest` 别名。不要发布这种包。
- `--libbpf dynamic` 同样只用于已确认目标发行版提供 libbpf1 的场景；DEB 会声明
  `libbpf1 (>= 1:1.0.0)`。
- 静态 libbpf 发布需要 attribution：用 `--libbpf-license-dir <prefix>/licenses`
  （或 `NEU_BOX_LIBBPF_LICENSE_DIR`）提供 LICENSE/COPYING；构建入口也会自动
  探测 `<prefix>/licenses`。缺少通知时发布构建失败。

## 构建自检与测试

打包器在写出包之前会拒绝：

- 架构/ELF 类型不符、高于基线的 GLIBC/GLIBCXX、需要 2.36 loader 的 `DT_RELR`；
- 缺失 `DT_NEEDED` 闭包、非 `$ORIGIN` 的 RUNPATH、私有目录里的 glibc/loader；
- 静态 libbpf 声明与 sandbox 实际 `DT_NEEDED` 不符；
- RPM 私有库出现在 `Provides`/`Requires`，DEB `Depends` 与真实系统基线不符；
- RPM BuildHost 泄漏构建机主机名，或出现 `/usr/lib*/` 下的私有 `.so`；
- 实际冻结 Worker 的自检 SQLite 版本不是当前 lock 固定的 `3.55.0`；
- 实际冻结 Worker 用临时库跑真实迁移失败：新库到 schema 9、带 priority
  0/1/5 与历史字段的 v2 库升到 schema 9 并把 5 钳制为 1、任务身份/数据保留、
  重跑幂等、迁移中途失败完整回滚后重试可恢复。

强制门禁由每个包的 `_compose_rootfs` 执行：对实际冻结 Worker 跑 SQLite 版本
自检和全部临时库迁移场景。`build_portable.sh --cli-smoke` 是可选的主机侧
Go 客户端 smoke（在临时非特权 mount+user namespace 中把临时 worker 目录绑定到
`/usr/libexec`，不写宿主、不改 HOME，需宿主支持 user namespace）；它不是发布
构建的前置条件，宿主没有该能力时只记录 skipped，不阻断有效构建。父发布流程在
干净 Docker 用户空间里用安装后的实际 CLI 独立验收新库/升级路径。

对应测试在 `tests/unit/test_portable_runtime.py`、
`tests/unit/test_frozen_sqlite_gate.py`、`tests/unit/test_pyinstaller_resources.py`
与 `tests/unit/test_deb_contract.py`：使用真实的小型 ELF 样本验证闭包/RUNPATH/
实际执行、私有 libpython 的符号版本门禁、禁止打包 glibc、静态/动态 libbpf
不匹配、固定输入锁（含 SQLite 精确档案/版本）与离线 bundle 的安全性，并用
真实 PyInstaller 冻结 Worker 跑 SQLite 版本与真实迁移场景。

## 仍然存在的边界

- 内核/驱动前置条件：内核 5.10+、cgroup v2、BTF、对应厂商驱动与状态工具；完整 `device_block.o` 仅在 HCE `5.10.0-182.0.0.95.r2220_156.hce2.aarch64` 验证通过，其他 5.10 发行版需先按 docs/debian.md 运行只 load、不 attach/pin 的 verifier 预检。
- 包不携带 glibc/loader，也不承诺 glibc 2.31 以下的系统。
- SELinux 主机如阻止 bind mount 写入（即使当前 namespace 报 Disabled），
  可显式加 `--disable-selinux-label`（默认关闭）让 `docker run` 使用
  `--security-opt label=disable`；不会修改宿主 SELinux。
- 私有库只覆盖用户态普通共享库；内核 ABI、BPF 程序/map/`.rodata` 布局、
  任务认证、超时/空闲策略与数据库 schema 都不属于本次打包改动。
- 硬件矩阵、实机验收与发布签名由发布流程单独完成；构建通过不等于硬件验收。

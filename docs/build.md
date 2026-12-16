# 构建与可移植发布

发布环境以 glibc 2.31 为基线，打包器检查每个 ELF 文件和它依赖的共享库。

## 运行时基线

| 项目 | 发布默认值 |
|---|---|
| 架构 | `arm64`、`amd64`（原生构建，不做交叉/QEMU 验收） |
| glibc | **≤ 2.31**（Debian 11 bullseye / Ubuntu 20.04） |
| libbpf | **静态链接**进 native sandbox（RPM 与 DEB 相同） |
| SQLite | **3.55.0**，私有 `libsqlite3.so.0`；不依赖目标机自带的 3.34.1 |
| 非 glibc 运行库 | 随包放在私有目录 `/usr/libexec/neu-box/lib` |
| 目标机系统依赖 | glibc + systemd；不再要求系统 libbpf1/libelf/libzstd/libstdc++ 的新版本 |

包内所有 ELF 在打包时统一扫描：架构、`ELF64`/小端、`GLIBC_*`、`GLIBCXX_*`、
`DT_RELR`、`DT_NEEDED` 闭包与 `$ORIGIN` RUNPATH。任何一个新 glibc 符号要求都
会让构建失败。**不会**通过删除依赖或伪造版本“通过”检查。

明确不做的三件事：

- 不打包/替换 glibc、`ld-linux` 或 `libnss_*`；它们始终由目标系统提供。
- 不修改宿主机全局 linker 配置，不写 `/etc/ld.so.conf`。
- 不把私有库声称为系统级 RPM Provides，也不留下指向系统包的虚假 Requires。

## 为什么需要私有运行库

Rust 程序、私有 SQLite 和部署验收套件中的 ELF 各有独立的动态依赖。
打包时对整个 rootfs 做兼容性校验，覆盖动态库、解释器和可执行文件。

非 glibc 的普通共享库（libelf、libzstd、zlib、libstdc++、libgcc_s、SQLite 等）
从构建环境收集后复制到：

```
/usr/libexec/neu-box/lib/
```

- 打包器为 native sandbox 设置 `$ORIGIN/lib`，为私有库自身设置 `$ORIGIN`；
  间接依赖也通过各自 RUNPATH 解析。
- Worker 和实机验收程序通过 `$ORIGIN/../lib` 加载同一套库。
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
  `libbpf.so*`；`--libbpf dynamic` 是仅供已具备 libbpf1 的发行版使用的
  开发选项。
- SQLite 3.55.0 以未修改的上游 `configure --enable-shared --disable-static
  --disable-readline` / `make` / `make install` 构建，再仅对产物 ELF 元数据做
  `patchelf --set-soname libsqlite3.so.0` 与 `patchelf --set-rpath '$ORIGIN'`
（分两次调用，避开基线 patchelf 0.12 同时编辑丢失一项的问题）归一化，并用
patchelf/readelf 断言 SONAME 与唯一 RUNPATH。私有
  `libsqlite3.so.0` 随包放在私有运行库目录。Worker 和 CLI 触发的数据库维护
  通过同一个二进制加载它，避免旧 SQLite 不支持迁移 0003 的 `DROP COLUMN`。

## 固定输入与离线材料

在与目标架构一致的 Linux 主机上准备 Docker 和原生 Rust 工具链，工具链位置默认取
`rustc --print sysroot`，也可以设置 `NEUBOX_RUST_SYSROOT`。工作目录是仓库根目录。
`deploy/container/versions.lock.json` 固定 Debian bullseye-slim 镜像摘要、SQLite 和
libbpf。根目录 `Cargo.lock` 固定各个 crate 的依赖。

```bash
deploy/container/build_portable.sh --prepare --format rpm --profile nvidia
deploy/container/build_portable.sh --offline --format deb --profile ascend
```

准备时下载并校验档案，在最小构建上下文内创建 builder 镜像，并填充专用
`build/portable-cache/cargo-<arch>`。后续打包容器默认禁用网络，使用
`cargo build --offline --locked`。需要同时生成 AMD64 和 ARM64 时分别在两种
架构的构建机执行。默认产物位于 `dist/rpm/` 或 `dist/deb/`。

### 离线 bundle

联网机可给准备命令附加 `--export-bundle /path/to/materials.tar`。
离线机使用相同的源码、锁文件和工具链。若离线机缺少 Cargo 主机缓存，
可在同架构联网机上编译并复制 `neubox-inputs`。

```bash
cargo build --locked --release -p neubox-inputs
# 在离线机上使用预先复制的工具
NEUBOX_INPUTS_BIN=/path/to/neubox-inputs deploy/container/build_portable.sh \
  --offline --import-bundle /path/to/materials.tar --format rpm --profile nvidia
```

材料包只用于内部构建，公开发行时仅上传经过验收的 RPM 和 DEB。
旧缓存中的镜像若不匹配新锁文件，需要重新准备。不要在专用缓存里存放个人凭据。

## 本机构建与开发降级

`deploy/build_release.sh` 调用 `tools/release` 中的 `neubox-build`。
它需要完整的 Cargo 缓存、Make、clang、libbpf 开发库、binutils、patchelf、
目标包管理器构建工具，以及符合锁定版本和 SONAME 的私有 SQLite。
`NEU_BOX_SQLITE_PREFIX` 指向含 `lib/libsqlite3.so` 和 `lib/libsqlite3.so.0` 的目录。
静态 libbpf 的许可材料由 `--libbpf-license-dir` 提供。

```bash
deploy/build_release.sh --help
deploy/build_release.sh --format rpm --profile ascend \
  --libbpf-static-lib /path/to/lib/libbpf.a --libbpf-license-dir /path/to/licenses
```

默认静态链接 libbpf。仅开发时可选 `--libbpf dynamic`。
显式允许高于目标 ABI 的开发包会带有 `.unportable` 后缀，且不会刷新稳定别名。
`--source-only` 只适用于 RPM，可导出包含已构建程序的源档和 spec 文件。

## 构建自检与测试

构建入口编译 BPF 程序和用户态程序，验证驱动处理程序拒绝非法输入、Worker
维护模式、客户端 API、实机验收程序自检、ELF 架构和私有依赖闭包。
`tools/gate` 使用临时数据运行实际 Worker 的 SQLite 检查，覆盖新库、
v2 迁移、幂等和失败恢复。命令见[测试说明](testing.md)。

## 仍然存在的边界

- 内核/驱动前置条件：内核 5.10+、cgroup v2、BTF、对应厂商驱动与状态工具；完整 `device_block.o` 仅在 HCE `5.10.0-182.0.0.95.r2220_156.hce2.aarch64` 验证通过，其他 5.10 发行版需先按 docs/debian.md 运行只 load、不 attach/pin 的 verifier 预检。
- 包不携带 glibc/loader，也不承诺 glibc 2.31 以下的系统。
- SELinux 主机如阻止 bind mount 写入（即使当前 namespace 报 Disabled），
  可显式加 `--disable-selinux-label`（默认关闭）让 `docker run` 使用
  `--security-opt label=disable`；不会修改宿主 SELinux。
- 私有库只覆盖用户态普通共享库；内核 ABI、BPF 程序/map/`.rodata` 布局、
  任务认证、超时/空闲策略与数据库 schema 都不属于本次打包改动。
- 硬件矩阵、实机验收与发布签名由发布流程单独完成；构建通过不等于硬件验收。

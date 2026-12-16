# 构建、测试与打包

面向改这个仓库的人。装机步骤在 [`../README.md`](../README.md)，运行时行为契约在
[`runtime-hook.md`](runtime-hook.md)。

正式发布只使用仓库根目录的 `deploy/build_release.py`，产物是包含 Worker、client、
runtime 的单个 `neubox` RPM。

## 构建与测试

在仓库根目录执行下列命令，将四个程序构建到 `target/release`。

```bash
cargo build --locked -p neubox-runtime --bins --release
cargo test --locked -p neubox-runtime
NEU_BOX_HOOK_BIN="$PWD/target/release/neu-box-hook" uv run --frozen pytest -q tests/integration/test_runtime_hook_binary.py
```

## 打包

正式发布从仓库根运行：

```bash
uv run --frozen --group build deploy/build_release.py
```

它构建一个 `neubox` RPM，其中包含 Worker、client、OCI wrapper、登记 hook
与两个驱动处理程序。

正式发布的 RPM 文件清单见 [`../../../deploy/rpm/neubox.spec`](../../../deploy/rpm/neubox.spec)；
本目录中 runtime 的主要安装路径为：

| 路径 | 权限 | 说明 |
|---|---|---|
| `/etc/neu-box` | 0750 root:root | `worker.env` 归包；`runtime.env` 由 `neubox node setup` 生成 |
| `/usr/libexec/neu-box/neu-box-runtime` | 0755 | wrapper |
| `/usr/libexec/neu-box/neu-box-hook` | 0755 | OCI hook |
| `/usr/libexec/neu-box/neu-box-nvidia-guard` | 0755 | 默认 NVIDIA 驱动处理程序 |
| `/usr/libexec/neu-box/neu-box-ascend-guard` | 0755 | Ascend 驱动处理程序（显式选择） |

包里**没有** `runtime.env`：执行 `neubox node setup` 时生成或迁移它。
键的说明模板安装在 `/usr/share/neu-box/runtime.env.example`，它是**包内选中的
profile**（`--profile nvidia|ascend`，缺省 `nvidia`）的版本，同时装的还有同一
profile 的 `/usr/share/neu-box/worker.env.example`（Worker 补缺用）。两个 profile
的 `Name` 都是 `neubox`，只有默认配置不同；发布文件名带 profile。

### 私有路径与 Docker 配置

Docker `daemon.json` 的 path 和 `NEU_BOX_HOOK` 都由 `neubox node setup` 指向
RPM 内的私有二进制。升级旧包时，`setup` 同步更新曾由包安装的旧 hook 路径与
Docker runtime 路径；手工指定的 hook 路径保留。`NEU_BOX_REAL_RUNC` 指向宿主机
实际安装的 runc，不是 Neu Box 私有程序。

### 为什么不声明 Docker 和 runc 依赖

四个 runtime 私有程序都是静态的（`CGO_ENABLED=0`），自身没有动态库依赖。
合并 RPM 仍声明 Worker 需要的 systemd 等依赖。

runc 和 Docker **故意不写**：装 Docker 的机器上 runc 往往是它自带的普通文件
（本机是 `/usr/local/bin/runc`，`rpm -qf` 说不属于任何软件包），`Requires: runc` /
`Requires: docker` 只会让包装不上。`setup` 在修改 `daemon.json` 前会确认
`NEU_BOX_REAL_RUNC`、`NEU_BOX_HOOK` 与启用的 `NEU_BOX_DRIVER_HANDLER` 指向的程序
确实存在且可执行。NVIDIA handler 另外依赖宿主机安装的 NVIDIA 驱动与官方
Container Toolkit；仅在该节点需要 GPU 容器时由管理员配置。

### 包脚本做了什么（很少）

- `%post`：刷新 systemd unit；`%posttrans` 在事务末尾提示运行 `sudo neubox node setup`
  （以及日常升级用 `neubox node update`）。脚本不碰 daemon.json、不生成
  `runtime.env`、不重启 dockerd。
- `%preun`：最终卸载时，如果 daemon.json 还指着 neu-box-runtime 就拒绝 `rpm -e`；
  Worker 仍在运行也拒绝卸载，要求先用 `neubox node pause`。
- `%pre`：Worker 服务运行中、或仍有 `__node_maintenance__` 维护子进程时拒绝升级。
  替换 PyInstaller onedir 时不能有旧 Python 进程还在延迟加载模块；日常升级由
  `neubox node update` 保证"暂停子进程退出后才装包"的顺序。

`neubox node ...` 的实现在 `neuboxd` 的隐藏维护模式里（随同一个 onedir 打包），
所以**服务与维护共用一份 Python 运行时**：取消了原来独立的 ctl 运行时，包内没有
`neuboxctl` 程序和私有 `bin/` 软链。部署验收套件仍是独立的 PyInstaller 产物，自带
一份运行时（部署机因此不需要装 Python），这一份另计。

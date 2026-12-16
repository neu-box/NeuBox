# Neu Box OCI runtime

实现位于 [crates/runtime](../../crates/runtime)。仓库根目录的
`deploy/build_release.sh` 一起构建 Worker、客户端和 runtime，
随 `neubox` RPM 或 DEB 安装。

容器接入 neu-box 沙盒的 **runtime 侧**。合包安装以下四个私有程序：

| 二进制 | 干什么 |
|---|---|
| `neu-box-runtime` | runc wrapper，占 Docker `default-runtime` 的位置：给带 annotation 的容器注入 hook、调用配置的厂商 handler，其余 argv 原样转发给真 runc |
| `neu-box-hook` | OCI hook：在容器 ENTRYPOINT 之前向 Worker 登记；登记失败或 Worker 不可达时拒绝受管容器启动 |
| `neu-box-nvidia-guard` | 驱动处理程序（默认）：按 Worker 租约收敛 `NVIDIA_VISIBLE_DEVICES` 并排好官方 NVIDIA prestart hook（[`../../docs/gpu-nvidia.md`](../../docs/gpu-nvidia.md)） |
| `neu-box-ascend-guard` | 驱动处理程序（显式选择）：昇腾能力位守卫，剪 `CAP_AUDIT_READ` |

厂商相关的 OCI 处理一律在独立的 handler 里，runtime 主路径只按
`NEU_BOX_DRIVER_HANDLER` 调用它们（协议见 `internal/driver`）。加一个厂商等于加
一个 handler，不用改 wrapper。

行为契约、hook phase 验证记录、边界 → [`docs/runtime-hook.md`](docs/runtime-hook.md)
构建与打包细节 → [`docs/packaging.md`](docs/packaging.md)
登记接口契约（字段、状态码）→ [`../../docs/worker-api.md`](../../docs/worker-api.md)

## 安装

```bash
# 单个 RPM 安装 Worker、client、runtime 的程序文件
sudo dnf install ./neubox-<profile>-<version>-<release>.<arch>.rpm
sudoedit /etc/neu-box/worker.env  # RPM 已安装默认配置；按需修改
sudo neubox node setup
docker info --format '{{.DefaultRuntime}}'   # 应当输出 neu-box-runtime
```

单个 RPM 用仓库根的 `deploy/build_release.sh` 构建。`setup` 会自动合并
`daemon.json`，需要重启时询问 `y/N`；选择 N 后按提示手动重启 Docker 并运行
`sudo neubox node resume`。详见 [部署手册](../../docs/deployment.md)。
`setup` 会打印实际使用的 Worker URL、hook、runc 和驱动处理程序路径；配置文件位于
`/etc/neu-box/runtime.env`。

## 升级

日常升级用一条固定命令（暂停 → 安装或重装 → 新程序 setup + 健康检查）：

```bash
sudo neubox node update ./neubox-<profile>-latest.<arch>.rpm
```

也可以手工分三步：`neubox node pause`、`sudo dnf install ./neubox-<profile>-<具体版本>.<arch>.rpm`、
`neubox node setup`。Docker 未加载目标配置时，`setup` 会询问是否重启；非交互环境
可用 `neubox node setup --restart-docker`。

`neuboxd` 与 `neubox` 是安装后的两个主要程序；`neubox node` 是本机维护入口（不跟随
远程 Worker 地址）。业务版本号不同不影响升级，兼容性只看 API、schema、架构与 ABI。

## 卸载

```bash
sudo neubox node pause
sudoedit /etc/docker/daemon.json  # 手动移除 default-runtime 和 runtimes.neu-box-runtime
sudo systemctl restart docker
sudo dnf remove neuboxd
```

移除 Docker 配置时保留文件里的其他键。RPM 不拥有 `runtime.env`，卸载不会清除它。

## 配置

`/etc/neu-box/runtime.env` 由 `neubox node setup` 生成和迁移。
除 `NEU_BOX_WORKER_URL` 每次按 Worker 的 `NEU_BOX_PORT` 同步外，手工改过的值会
保留；没有 `NEU_BOX_CONFIG_VERSION` 的文件按配置 schema 版本 0 迁移。

| 键 | 默认值 | 说明 |
|---|---|---|
| `NEU_BOX_WORKER_URL` | `http://127.0.0.1:59075` | Worker 地址，hook 往这里登记 |
| `NEU_BOX_HOOK` | `/usr/libexec/neu-box/neu-box-hook` | 注入进 config.json 的 hook 路径 |
| `NEU_BOX_HOOK_PHASE` | `createRuntime` | 注入到哪个 OCI 阶段（`prestart` 是退路） |
| `NEU_BOX_REAL_RUNC` | `/usr/local/bin/runc` | wrapper 后面真正接的 runtime |
| `NEU_BOX_DRIVER_HANDLER` | 由包内 profile 模板给出（缺省 `nvidia`） | 厂商驱动处理程序（绝对路径 / `none` / 留空用默认值） |
| `NEU_BOX_DRIVER_TIMEOUT` | `10` | 单次 handler 调用超时（秒） |

`/usr/share/neu-box/runtime.env.example` 是**包内选中的 profile 模板**：它提供
出厂默认值，优先级高于编译进二进制的兜底常量，低于 `/etc/neu-box/runtime.env`
与进程环境变量。RPM 用 `--profile nvidia|ascend` 选择，两个 profile 装的是同一
份程序。

`NEU_BOX_CAP_GUARD` 不再是通用 runtime 配置：它是 **Ascend handler 自己**的键
（由 `crates/runtime/src/ascendguard.rs` 通过同一套 dotenv 规则读取，默认
`drop`）。`neubox node setup` 不读、不校验、不写它；选 NVIDIA handler 的机器上
文件里残留的旧值不会拦住 setup，也不会被改写。Ascend 模式下需要 `deny`/`off`
时在 `runtime.env` 里自己加这个键，setup 会把它当站点配置原样保留。

两个值需要和这台机器对上：

- `NEU_BOX_WORKER_URL` 的端口跟 Worker 的 `NEU_BOX_PORT` 一致，`neubox node setup`
  每次同步它。
- `NEU_BOX_REAL_RUNC` 指向本机真正的 runc。`setup` 自动查找；若 Docker
  已安装但找不到 runc，执行 `sudo neubox node setup --real-runc /实际路径`。

NVIDIA 节点还需要选择 `neu-box-nvidia-guard`，并配置 Worker 的设备过滤器、
状态脚本与辅助设备清单；官方 Container Toolkit 必须使用 legacy 模式。
完整配置与支持范围见 [NVIDIA 节点说明](../../docs/gpu-nvidia.md)。

## 安装检查和调试

安装单个 RPM 后运行 `sudo neubox node setup`。修改 `/etc/neu-box/worker.env` 的
`NEU_BOX_PORT` 后，先用 `neubox node pause` 停止运行中的 Worker，再运行 `setup`，
让 runtime 的 Worker 地址保持一致。
容器场景中，`setup` 备份并校验 `/etc/docker/daemon.json`，合并
`default-runtime` 和 `runtimes["neu-box-runtime"]` 两个键；需要重启 Docker 时
会询问。参见[部署手册](../../docs/deployment.md)。

看现状：

| 现象 | 看什么 |
|---|---|
| 这台机器上所有容器都起不来 | 查看 `/etc/neu-box/runtime.env` 的 `NEU_BOX_REAL_RUNC` 是否指向本机真正的 runc |
| 容器起得来，但里面设备全被拒 | 登记没成功。hook 的失败原因在 runc 的 stderr，也就是 `journalctl -u docker` |
| `docker info` 里的 DefaultRuntime 不对 | 查看 `setup` 提示，重启 Docker 后运行 `sudo neubox node resume` |
| 想退回原生 runc | 手动移除 `daemon.json` 中 Neu Box 的两个键，再手动重启 dockerd |

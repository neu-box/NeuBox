# Neu Box Worker 测试

构建完成、发布前必须执行测试。以下命令假设已执行 `uv sync --frozen --all-groups`，
并且本机有 [Rust 构建工具](rust.md)。

## 单元测试

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --locked --offline
cargo build --release --locked --offline
uv run --frozen pytest -q tests/unit
```

`cargo test` 只运行 Rust 测试。Python 测试会直接加载
`target/release/libneubox_scheduler.so`，修改 Rust 后需要重新执行上面的 release 构建。

## 集成测试

```bash
uv run --frozen pytest -q tests/integration
```

未提供 hook 二进制时，跨仓库用例会 skip；发布前建议显式指定：

```bash
NEU_BOX_HOOK_BIN=/path/to/neu-box-hook uv run --frozen pytest -q tests/integration
```

## 调度模拟实验（可选研究，不参与默认测试/发布门禁）

生产调度器的回归由 `tests/unit/test_trial_window.py` 与
`tests/unit/test_scheduler_order.py` 持续覆盖（以及队列、超时相关的单元测试），
发布前单元测试不依赖任何调度模拟脚本。

历史上的调度策略比较是独立的 stdlib 模拟器，用于研究工作负载与策略差异，
不是生产调度器的回归测试，也不在默认 `pytest` 路径（`tests/unit`）或发布门禁内。
这些脚本、冻结协议和生成结果只保留在本地，`/tests/experiments/` 与可选的还原目录
`/experiments/` 均被 `.gitignore` 忽略，不要提交多 MB 的生成结果。
如需查阅历史版本，可从发布标签 `build-20261215T022646Z.16f3b741` 恢复脚本与冻结协议文件。

## 客户端与 runtime

```bash
(cd native/client && go vet ./... && go test ./...)
(cd native/runtime && go vet ./... && go test ./...)
```

客户端测试覆盖 `neubox node ...` 的帮助、参数转发（含 `--config` 位置）、退出码、
本机提权路径、缺失组件报错，以及 `node update` 的子进程序列与各条失败路径——
全部使用替身，不执行真实 `dnf`/`systemctl`/`docker`。

直连遥测采集器有独立的 Go+cgo ABI 集成测试：

```bash
(cd native/telemetry && CGO_ENABLED=1 go vet ./... && CGO_ENABLED=1 go test ./...)
```

这些测试用 GCC 临时编译本项目自写的 C 假 `libnvidia-ml`/`libdcmi` 共享库（只按
官方文档的 ABI 类型声明），覆盖缺失库/符号、权限/不支持/部分指标、0 与未知、
NVML N/A 哨兵与进程计数竞态重试上限、昇腾 32 条进程容量/SVM 语义、多芯片/冲突/
物理映射缺口等。薄包装、零 SMI 调用、精确最小协议、热替换/回滚临时根测试见
`tests/unit/test_device_info_scripts.py`；`deploy/hot_replace_telemetry.py` 保持
Python 3.8 语法兼容且只由维护窗口显式执行。

## 打包与部署契约

`tests/unit/test_build_contract.py` 校验版本解耦与打包契约：默认构建标识、Worker
探针（错误角色/API/缺维护模式仍失败）、包内不再有 `neuboxctl`、spec 的安装与提示。
`tests/unit/test_node_maintenance.py` 校验隐藏维护模式不会 serve、自检只读（含
当前加载的 `sqlite_version` 诊断），以及 `setup` 健康校验只看 role/API/schema。
`tests/unit/test_frozen_sqlite_gate.py` 校验 SQLite 固定版本来自当前
`versions.lock.json`、v2 fixture 精确边界，以及打包契约确实调用冻结运行时门禁。
`tests/unit/test_pyinstaller_resources.py` 在 PyInstaller 可用时会真的冻结 Worker
并执行 SQLite 版本/迁移场景（新库、v2 priority 0/1/5 升级、幂等、失败回滚重试）。

`tests/unit/test_deb_contract.py` 校验 DEB 的共享 payload、conffiles、preinst/
prerm/postinst/postrm 的升/卸载边界、静态/动态 libbpf 依赖和 profile 文件名。
`tests/unit/test_deb_dpkg_contract.py` 在装有 `dpkg-deb` 的机器上创建真实最小 DEB，
验证 `--showformat` 读取的是裸 Package/Version/Architecture 值（没有 dpkg 时跳过）。
`tests/unit/test_bpf_probe_contract.py` 锁定只 load 不 attach/pin 的 verifier 探针。
`tests/unit/test_bpf_host_root_contract.py` 锁定有效 UID 读取、5.10 兼容的
`bpf_get_current_task()`（helper #35）选择与失败关闭分支。
`tests/unit/test_migration_script.py` 覆盖旧 /opt 迁移脚本的配置恢复、Docker
快照比较与 Python 3.8 约束。

客户端测试包含 RPM 与 DEB 两条后端路径：包名/架构预检先于 pause、同版本
`--reinstall`、`dpkg-query` 的 `${Status}` 只接受 `install ok installed`（
config-files/half-installed 不能算已安装）、安装失败/目标不匹配不 setup。

## native sandbox 单测

```bash
make -C native/sandbox BUILD_DIR="$PWD/build/native-sandbox" test
```

`test` 跑两组用户态用例：设备预留冲突（`tests/reservation_test.cpp`），以及
BPF 受管范围策略与 pinned 配置读取路径（`tests/policy_test.cpp`）。后者把内核
查询接口换成假实现，直接跑生产的解析/规范化/比对代码和 `.rodata` 读取路径，
不需要 root、bpffs 或 pin，也不会加载或 attach 任何 BPF。

完整构建会执行 native `make all test`、PyInstaller 打包和验收套件 `--self-check`：

```bash
uv run --frozen --group build deploy/build_release.py
```

构建不需要手工改版本号：RPM Release 默认是自动生成的 UTC 构建标识，产物里还会
有一份 `neubox-<profile>-latest.<arch>.rpm` 稳定别名。打包会用只读自检探测实际待打包的
Worker（角色、API、schema、维护模式），所以错误的 Worker bundle 或 `/bin/true`
这类同架构可执行文件都会被拒绝。

## 部署后验收

默认部署验收覆盖 Worker、设备调度、CLI 和容器路径。没有 Docker 或本机没有
镜像时，容器用例跳过；核心服务或设备前置缺失仍报告失败。套件不会拉取镜像。

在维护窗口以 root 执行：

```bash
sudo neubox node test
```

套件还验证真实 `neubox submit --script`：文件脚本在提交时保存快照、stdin 脚本
保留退出码、脚本中的 `neubox docker run --rm` 在任务结束后释放容器和设备。
完整前置条件和运行说明见[部署与升级手册](deployment.md#api-与实机验收)。

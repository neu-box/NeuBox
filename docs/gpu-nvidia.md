# NVIDIA GPU 节点

这份文档讲**在 NVIDIA 机器上用 Neu Box** 需要什么、`neu-box-nvidia-guard`
这个驱动处理程序到底做什么、以及哪些东西**本轮没有实现**。

> 本轮**没有在 GPU 实机上验证过**。下面写的
> "注入由官方工具链完成"来自 NVIDIA 官方文档与源码，行为本身由假 Worker +
> 假 procfs + 临时 OCI fixture 的单元/集成测试覆盖，但"真的把卡给进去、
> CUDA 跑起来"这一步必须在你的 GPU 机器上按本文末尾的步骤走一遍。
> Ascend 的 `CAP_AUDIT_READ` 掩码**不适用于** GPU：不要以为剪掉某个 capability
> 就隔离了 CUDA。

## 1. 需要什么

| 组件 | 要求 |
|---|---|
| NVIDIA 驱动 | 正常安装，`/proc/driver/nvidia/gpus/*/information` 可读（里面有 `Device Minor` 与 `GPU UUID`），且宿主机有 `libnvidia-ml.so.1`（由采集器通过 `dlopen` 使用；包内不携带，遥测也不调用 `nvidia-smi`） |
| NVIDIA Container Toolkit | 必须以 **legacy** 模式工作（见下） |
| Neu Box RPM | 提供 `neu-box-runtime`、`neu-box-hook`、`neu-box-nvidia-guard` |

### 必须切成 legacy 模式

NVIDIA Container Toolkit 的模式默认可能是 `auto`，而官方文档明确写了
`auto` 在有 NVML 的机器上会选 **JIT-CDI**
（[cdi-support.html](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/cdi-support.html)）。
JIT-CDI 走 `nvidia-cdi-hook` 与 CDI 清单，**不读** `NVIDIA_VISIBLE_DEVICES`，
所以我们按租约收敛选择的那套机制不成立。切 legacy：

```bash
# 人工执行，不要在本仓库的构建/测试流程里跑
sudo nvidia-ctk config --in-place --set nvidia-container-runtime.mode=legacy
sudo systemctl restart docker
```

`neu-box-nvidia-guard` 检测到 CDI 形式（`NVIDIA_VISIBLE_DEVICES=nvidia.com/gpu=…`、
spec 里已注入 `nvidia-cdi-hook`、或 `cdi.k8s.io/...` annotation）会**直接拒绝**
容器启动并给出上面这条命令，而不是假装注入成功。

## 2. 官方链路与我们的位置

NVIDIA 官方在 legacy 模式下的流程（见
[arch-overview.html](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/arch-overview.html)
与 `nvidia-container-toolkit/internal/modifier/stable.go`）：

```
nvidia-container-runtime（runc wrapper）
  → 往 OCI spec 注入 hooks.prestart:
        {path: /usr/bin/nvidia-container-runtime-hook,
         args: [nvidia-container-runtime-hook, prestart]}
  → runc 跑 prestart
  → nvidia-container-runtime-hook 读 spec 里的 NVIDIA_VISIBLE_DEVICES 等环境变量
  → 调 nvidia-container-cli configure --device=... --pid=... <rootfs>
  → libnvidia-container 注入设备节点与驱动库
```

**设备注入我们一行都不复制**：交给官方工具链。`neu-box-nvidia-guard` 只负责
两件事：

1. 把 `NVIDIA_VISIBLE_DEVICES` 收敛到 **Worker 确认过的那份租约**上
   （`GPU-UUID` 列表；CPU-only 租约写 `void`）；
2. 保证 spec 里的三条 prestart hook 顺序正确（见下）。

### 为什么必须三条 prestart

runc 1.3.3 在 create 里**先跑 `prestart`、再跑 `createRuntime`**
（`libcontainer/process_linux.go`），所以"我们的登记 hook 用 createRuntime 就
一定比 NVIDIA 的 prestart 早"是错的。三条 hook 只能排在同一个 phase 里：

```
hooks.prestart[0]  neu-box-hook                     登记：选定有效租约、写 BPF 授权
hooks.prestart[1]  neu-box-nvidia-guard select      查 Worker → 写 GPU UUID 列表
hooks.prestart[2]  nvidia-container-runtime-hook    官方注入（自己重读 spec）
```

### 为什么选择放在 select 阶段而不在 create 时决定

`docker start` / `restart` 带不了 annotation，容器 `config.json` 里的
`sandbox_cgroup` 可能是**上一个**（已释放的）沙盒。真正的授权由 Worker 的
start 借条在登记 hook 里选定。所以 prepare 阶段**不查租约**（查了就是猜），
只在 prestart 里、登记 hook 之后按容器 ID 问 Worker：

```
GET /sandbox/status?container=<id>
```

Worker 是授权的唯一事实源。本 handler **不写任何租约账本**，也不需要新 API。

### 一条必须记住的边界

同一 phase 只保证**三条 hook 的执行顺序**。官方 hook 之所以用更新后的选择，
是因为它自己重新读了一遍 spec 文件；而 runc 在 prestart 之前就把 spec 解析进
内存了，容器 init 进程实际拿到的环境变量仍是**原值**。所以：

> `NVIDIA_VISIBLE_DEVICES` 在 `neu-box-nvidia-guard` 这条链上的作用是
> **告诉官方注入器选择哪些设备**，不是"容器内进程看到的运行时授权"。
> 别把容器里的 `env` 当作权限事实。

## 3. 配置

安装 RPM 后，首次运行 `neubox node setup` 前先确认下面的配置（这些就是默认值，
通常不用改）；已有 Worker 的节点先执行 `sudo neubox node pause`，修改后再用
`sudo neubox node setup` 恢复。
`runtime.env` 由 setup 生成并维护，手工指定的 handler 与厂商配置会保留。

`/etc/neu-box/runtime.env`（`nvidia` profile 是缺省包，下面只是显式写法）：

```bash
# nvidia profile 的包内默认值就是它；缺键/留空回落包内模板（ascend profile
# 的同一位置是 neu-box-ascend-guard）
NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-nvidia-guard
NEU_BOX_DRIVER_TIMEOUT=10

# 官方 hook 与 NVIDIA 驱动 procfs 的位置（默认值就是下面的值）
NEU_BOX_NVIDIA_HOOK=/usr/bin/nvidia-container-runtime-hook
NEU_BOX_NVIDIA_PROC_ROOT=/proc/driver/nvidia
# 设备节点目录，只用来核对租约里的 major/minor
NEU_BOX_NVIDIA_DEV_ROOT=/dev
```

`NEU_BOX_REAL_RUNC` 保持指向本机真正的 runc。NVIDIA handler 直接调用官方
prestart hook，设备选择与 hook 排序由本仓库完成。

`NEU_BOX_CAP_GUARD` 与 NVIDIA 无关：那是昇腾 handler 自己的键（由
`native/runtime/internal/ascendguard` 读取，默认 `drop`），既不在通用 Config 里，
也不由 `neubox node setup` 读写。NVIDIA handler 不读它，也不会用 Linux
capabilities 隔离 GPU；文件里残留的旧值（哪怕无效）不会拦住 setup，也不会被改写。

`/etc/neu-box/worker.env`：

```bash
NEU_BOX_DEVICE_FILTER=nvidia[0-9]+
NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/gpu_info.sh
# GPU 脚本在负载高时可能超过 3s；展示/空闲观测的采集上限设为 10s。
# 注意：冷启动或显式 force 刷新的 HTTP 等待上限会变成约 12s。
NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT=10
# 官方 ToolKit 自己注入 /dev/nvidia* 与驱动库，不需要额外的辅助节点
# （nvidia profile 的包内模板就是空；不写这个键也等同于空）
NEU_BOX_AUXILIARY_DEVICES=
```

`NEU_BOX_AUXILIARY_DEVICES` 只影响**挂载口径**（容器 `--device` 挂哪些节点），
永远不影响分配口径（`NEU_BOX_DEVICE_FILTER` 匹配到的才算卡）。`nvidia` profile
的包内模板是空清单，"没有辅助节点"不等于"没有卡"。昇腾节点用 `ascend` profile
的包（模板里是 `davinci_manager,devmm_svm,hisi_hdc`）或自己显式写这三个节点，
它们不是引擎的泛用默认值。

eBPF 的受管范围也不用为 NVIDIA 改动：默认 `NEU_BOX_BPF_EXTRA_MAJORS=195` 与
`NEU_BOX_BPF_SHARED_DEVICES=195:255` 正好是 NVIDIA 的卡 major 和
`/dev/nvidiactl`，与旧版硬编码行为等价。只有在这台机器的卡或 control device
用了别的设备号时才显式改写它们（精确 `major:minor`，没有通配），并且只在维护窗口
（`neubox node pause` → 改配置 → `neubox node setup`）生效。

## 4. 行为清单

| 场景 | 行为 |
|---|---|
| 普通 CPU 容器（无 annotation、无 GPU 请求） | **完全不碰**：不加 hook、不查 Worker、不要求工具链 |
| 受管容器（有 `sandbox_cgroup`）但没有 GPU 请求 | 不注入 NVIDIA 链路 |
| 无 annotation 但要 GPU（`--gpus`、`/dev/nvidia0`、`NVIDIA_VISIBLE_DEVICES`） | **拒绝**：没有沙盒就没有租约 |
| 受管 + GPU 请求 + 有效租约 | 写 GPU UUID 列表，官方 hook 注入 |
| 受管 + 租约里 `devices: []`（显式 CPU-only） | 写 `void` |
| **Worker 上查不到这个容器 / 沙盒非 ACTIVE** | **拒绝**（不能降级成 CPU 容器悄悄起） |
| 查 Worker 失败/超时 | 拒绝 |
| 找不到官方 hook / procfs / 设备节点 | 拒绝 |
| 租约里出现多个 major，或 major/minor 与 `/dev/nvidiaN` 的 rdev 对不上 | 拒绝（防止把昇腾的 `236:0` 当成 NVIDIA 的 0 号卡） |
| CDI / JIT-CDI 形式 | 拒绝并提示切 legacy |
| MIG（`NVIDIA_MIG_*`、`0:0`、`MIG-GPU-…`） | 拒绝（本轮按整卡建模） |
| IMEX（`NVIDIA_IMEX_CHANNELS`） | 拒绝 |
| `docker exec` | **不重新注入**，只做校验与记录（设备在 create 时注入好） |

`--device /dev/nvidiaN`、`--gpus` 及上游工具链可能预先把 NVIDIA 设备写进
`linux.devices`、mounts 与 device cgroup 规则。prepare 阶段会把这些
**NVIDIA 相关**的条目清掉（其它设备、其它
规则、未知 JSON 字段原样保留），否则容器在 ToolKit 注入之前就已经看得见卡，我们
后面的选择就没意义了。

## 5. 装完怎么验（在你的 GPU 机器上）

```bash
# 1. Docker 用的是我们的 wrapper
docker info --format '{{.DefaultRuntime}}'        # neu-box-runtime

# 2. 处理程序与工具链都在
ls -l /usr/libexec/neu-box/neu-box-nvidia-guard
nvidia-smi -L                                     # GPU-UUID 列表

# 3. 起一个普通容器：不该被碰
docker run --rm ubuntu:22.04 echo ok

# 4. 提交一个命令任务，在任务沙盒里创建测试容器；替换为本机可用的 CUDA 镜像
neubox submit --wait --device-num 2 --script - <<'SH'
set -e
neubox docker run -d --name neubox-gpu-check --gpus all <cuda-image> sleep infinity
docker exec neubox-gpu-check nvidia-smi -L          # 只该看见租约里的两张卡
docker exec neubox-gpu-check env | grep NVIDIA_VISIBLE_DEVICES
neubox docker status neubox-gpu-check
SH

# 5. 任务结束会停止它登记的容器并清理任务沙盒；容器只停不删
```

遥测/状态读取由 `/usr/share/neu-box/info/gpu_info.sh` 薄包装调用
`/usr/libexec/neu-box/neu-box-telemetry`（直接 NVML 查询 + 驱动 procfs 物理映射），
不再依赖 `nvidia-smi` 输出。上面的 `nvidia-smi -L` 仅作为人工排查命令保留。

已有 Neu Box 受管容器可在命令任务中通过 `neubox docker start <容器>` 借卡启动；
原生 Docker 创建、没有 Neu Box annotation 的旧容器需要用 `neubox docker run` 重建。
面向终端的 `neubox acquire/shell/join/release` 已移除。

第 4、5 步检查真实设备注入与租约是否一致（假 Worker/假 procfs 证明不了真驱动
的行为）；CUDA 任务还需用实际工作负载验证。如果失败，先看
`journalctl -u docker` 里 runc 转述的错误 ——
handler 与官方 hook 的原因都在那里。

## 6. 本轮没做的

* **CDI / JIT-CDI**：明确不支持，检测到就拒绝。
* **MIG 切片**（`NVIDIA_MIG_CONFIG_DEVICES`、`0:0`、`MIG-GPU-…`）：按整卡建模，
  不做切片；检测到就拒绝，绝不把切片请求悄悄放成整卡。
* **IMEX 通道**。
* **`NVIDIA_REQUIRE_*` 约束**：不处理，原样留给官方 hook。
* **驱动 ioctl 层的绕过**：官方注入只保证"容器里有这些节点"，容器内的进程能不能
  通过驱动 ioctl 访问到别的卡属于驱动与 BPF 的事，本文不作承诺。
* **GPU 实机验证**：见文首的说明。

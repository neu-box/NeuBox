# Neu Box Worker 配置

Worker 从 `/etc/neu-box/worker.env` 读取配置，读取 `NEU_BOX_*` 变量和 `LOG_LEVEL`；旧 shell 配置键不兼容。安装与升级流程见 [部署与升级手册](deployment.md)。

## 配置变量

| 变量 | 默认值 | 含义 |
|---|---|---|
| `NEU_BOX_PORT` | `59075` | Worker 监听端口 |
| `NEU_BOX_LISTEN` | `0.0.0.0` | Worker 监听地址 |
| `NEU_BOX_HTTP_THREADS` | `8` | Waitress HTTP 线程数 |
| `NEU_BOX_DEVICE_FILTER` | `nvidia[0-9]+` | 设备名完整匹配正则；昇腾 NPU 节点设为 `davinci[0-9]+` |
| `NEU_BOX_DB_PATH` | `/var/lib/neu-box/worker/neu_box.db` | SQLite 数据库 |
| `NEU_BOX_TASK_LOG_DIR` | `/var/lib/neu-box/worker/task-logs` | 任务日志目录 |
| `NEU_BOX_LOG_DIR` | `/var/log/neu-box` | 服务日志目录 |
| `NEU_BOX_BACKUP_DIR` | `/var/backups/neu-box` | 数据库及维护时的配置备份目录 |
| `NEU_BOX_SANDBOX_EXECUTABLE` | `/usr/libexec/neu-box/neu-box-sandbox` | 沙盒管理 CLI |
| `NEU_BOX_DEVICE_INFO_SCRIPT` | `/usr/share/neu-box/info/gpu_info.sh` | 设备状态脚本；昇腾 NPU 节点设为 `npu_info.sh` |
| `NEU_BOX_AUXILIARY_DEVICES` | 空 | 容器要额外挂载、但**不算卡**的辅助设备节点名（逗号/空白分隔）。默认空（NVIDIA：官方 Container Toolkit 自己注入设备与驱动库）。昇腾节点显式写 `davinci_manager,devmm_svm,hisi_hdc`。它只影响挂载口径，分配口径永远只认 `NEU_BOX_DEVICE_FILTER` |
| `NEU_BOX_BPF_EXTRA_MAJORS` | `195` | eBPF 额外管控的设备 major（逗号/空白分隔）。见下方「eBPF 受管范围」 |
| `NEU_BOX_BPF_SHARED_DEVICES` | `195:255` | 精确共享（不隔离）的设备 `major:minor` 清单，无通配。见下方「eBPF 受管范围」 |
| `NEU_BOX_SANDBOX_REAPER_INTERVAL` | `30` | Reaper 扫描间隔（秒） |
| `NEU_BOX_COMMAND_TIMEOUT` | `0` | 可选全节点执行上限（秒）；`0` 表示不设上限。请求自己不设时限时仍受此上限约束 |
| `NEU_BOX_SCHED_WINDOW_INITIAL` | `300` | 调度试探窗口初值（秒）；默认 5 分钟 |
| `NEU_BOX_SCHED_WINDOW_MAX` | `1200` | 试探窗口上限（秒）；默认 20 分钟 |
| `NEU_BOX_SCHED_WINDOW_GROWTH` | `1.5` | 窗口到期后的增长倍数，必须大于 1 |
| `NEU_BOX_SCHED_WINDOW_MARGIN` | `30` | 有限运行任务释放预测的安装/清理余量（秒） |
| `NEU_BOX_COMMAND_MAX_COMPLETED` | `200` | 已完成任务保留上限 |
| `NEU_BOX_COMMAND_QUEUE_RECENT` | `30` | 状态接口返回的近期任务上限 |
| `LOG_LEVEL` | `INFO` | 日志级别 |

## 默认配置 profile（nvidia / ascend）

默认配置模板按 profile 分成两份，各含一对 `worker.env.example` +
`runtime.env.example`：

```
deploy/config/nvidia/{worker,runtime}.env.example   # 缺省 profile
deploy/config/ascend/{worker,runtime}.env.example
```

构建入口 `deploy/build_release.py --profile nvidia|ascend`（缺省 `nvidia`，
`deploy/rpm/build_rpm.py` 同样支持）选一组**成对**装进包。选中 profile 的
**两份模板**被装到三个路径：

- `/etc/neu-box/worker.env`（同一份 worker 模板；`%config(noreplace)`，升级
  安装时保留现有文件）
- `/usr/share/neu-box/worker.env.example`（Worker 补缺用）
- `/usr/share/neu-box/runtime.env.example`（runtime 补缺用）

两个 profile 装的是**同一份程序**（Worker、client、wrapper、hook、两个
handler 全都在），只有装进去的默认配置不同，RPM `Name` 都是 `neubox`，
不能并装。发布文件名带 profile（`neubox-<profile>-<ver>-<rel>.<arch>.rpm`），
稳定别名是 `neubox-<profile>-latest.<arch>.rpm`，两个 profile 用同一个
`--release` 构建也不会互相覆盖。

取值顺序按组件区分（不要当成一套统一规则）：

- **Go runtime**（wrapper/hook/两个 handler，`config.Load`）：内置兜底常量
  < 包内 `runtime.env.example` < `/etc/neu-box/runtime.env` < 该进程的环境
  变量。所以 Ascend profile 的包在没有任何显式配置时得到 Ascend handler，
  而环境变量或文件里显式写的 `NEU_BOX_DRIVER_HANDLER`（含 `none`）永远赢。
- **Python setup**（`neubox node setup`）：只读 `/etc/neu-box/runtime.env` 的
  现有值；缺失的 handler 用包内 `runtime.env.example` 补，再没有才用内置
  常量。它不把对应的进程环境变量持久化进文件，`NEU_BOX_WORKER_URL` 仍然由
  `NEU_BOX_PORT` 算出来。文件里已有的 handler/超时（含 `none`、自定义路径、
  注释）原样保留。
- **Worker**（`src/neu_box/config.py`）：仍是 `load_role_environment`
  （`/etc/neu-box/worker.env`，环境变量优先且不覆盖已存在值）。唯一的例外是
  `NEU_BOX_AUXILIARY_DEVICES`：进程环境/worker.env 都没给时才读
  `/usr/share/neu-box/worker.env.example`，**不写回** `os.environ` —— 旧
  `worker.env` 的小写别名迁移由 `setup` 的 `migrate_config` 负责，先塞
  canonical 默认值进去会挡住它。

`NEU_BOX_DEVICE_FILTER` 与 `NEU_BOX_DEVICE_INFO_SCRIPT` **没有**运行时补缺层：
它们只来自 `/etc/neu-box/worker.env`。旧文件里缺这两个键的节点（无论装哪个
profile）都要自己补上，否则受管设备集合为空。

## 任务执行超时与调度窗口

任务执行时限可以来自请求：HTTP `timeout`（秒）或
`neubox submit --timeout 30m`；省略/`null` 表示不设任务级时限。节点管理员还可设置
`NEU_BOX_COMMAND_TIMEOUT`（秒，`0`=不设上限）作为全节点上限。两者都存在时取
**有限值中的较小者**；请求省略时，非 0 节点上限仍然生效。示例：节点上限 3600 秒，
请求 `timeout=300` → 实际 300 秒；请求省略 → 实际 3600 秒；节点上限 0 且请求省略 →
不限制。提交时会把请求值和生效值一起持久化；调度器和执行器只使用生效值，运行中
不会因环境变量被重读而改变。排队时间不计入执行时限。

上面的 `NEU_BOX_SCHED_WINDOW_*` 只控制默认调度器的有界试探窗口，不是任务超时。
初始值 300 秒、上限 1200 秒、增长倍数 1.5 是实际秒数，不是模拟里的抽象单位。
增长只发生在窗口到期时；提前结束、新任务到达或每次派发都不会滑动窗口。上限表示
"试探窗口宽度"，不承诺单个任务的 FIFO 实际等待上界。

## eBPF 受管范围

`NEU_BOX_BPF_EXTRA_MAJORS` 和 `NEU_BOX_BPF_SHARED_DEVICES` 决定
**BPF 设备过滤判定哪些设备号**。它们不决定这台机器有几张卡，也不决定任务拿到
哪张卡 —— 分配口径仍然只由 `NEU_BOX_DEVICE_FILTER` 扫出来的卡决定；辅助节点
（`NEU_BOX_AUXILIARY_DEVICES`）永远不算卡，也不会因为是辅助节点就被管控。

BPF 程序本身不认识任何厂商常量：加载时把两份规范化清单写进 `.rodata`，程序只
回答"这个 major 受管吗"和"这张卡是否被显式共享"。实际生效的受管集合是

```
受管 major = {NEU_BOX_DEVICE_FILTER 扫出来的单一 major（如果有）} ∪ NEU_BOX_BPF_EXTRA_MAJORS
```

两个键的默认值刻意选成**与旧版硬编码行为完全等价**：旧程序无论发现的 major
是什么都管控 `195`、都放行 `195:255`。所以不含这两个键的旧 `worker.env` 升级后
策略不变，不需要任何操作。

两个键的取值语法一致：

- 未配置（键不存在）→ 用默认值；
- 显式空值（`NEU_BOX_BPF_EXTRA_MAJORS=`）→ **空清单**，即"这台机器没有额外受管
  major / 没有共享例外"。这与"删掉键"是两件事：删掉会回落到默认值；
- 受管 major 是十进制 uint32；共享设备必须是精确 `major:minor`，没有通配
  （`195:*`、裸 `195` 都会被拒绝）；
- 重复项会被去掉、清单排序；去掉重复后仍然超过 16 项会**失败**（Worker 启动
  报错），不会截断 —— 被截掉的设备会变成"范围外放行"，静默削弱隔离。

改这两个键只在维护窗口生效：`neubox node pause` → 修改配置 →
`neubox node setup`。已经 pin 的 BPF 程序如果携带旧布局或与当前配置不同的
策略，会被明确拒绝并要求重载，而不是就地替换或自动 detach。

## GPU 节点（nvidia profile）与昇腾 NPU 节点（ascend profile）

`nvidia` profile（缺省）：`NEU_BOX_DEVICE_FILTER=nvidia[0-9]+`、设备信息脚本
`gpu_info.sh`、`NEU_BOX_AUXILIARY_DEVICES=` 空，`NEU_BOX_DRIVER_HANDLER`
指向 `neu-box-nvidia-guard`。完整步骤与边界见 [`gpu-nvidia.md`](gpu-nvidia.md)。

`ascend` profile 的包已经带着昇腾默认值（filter、`npu_info.sh`、三个辅助
节点、Ascend handler）。**新装** ascend profile 时这些值直接可用：

- `NEU_BOX_DRIVER_HANDLER` 缺键 → 由包内 `runtime.env.example` 补成
  `neu-box-ascend-guard`；
- `NEU_BOX_AUXILIARY_DEVICES` 缺键 → 由包内 `worker.env.example` 补成三个
  昇腾管理设备。

已有配置不会被 profile 覆盖：`/etc/neu-box/worker.env` 是
`%config(noreplace)`，`runtime.env` 由 setup 保留，所以从 `nvidia` profile 换
到 `ascend`（或反过来）**不会**自动改写一个已经存在的文件里的显式值。旧
`worker.env` 里没写 `NEU_BOX_DEVICE_FILTER` / `NEU_BOX_DEVICE_INFO_SCRIPT` 的
节点，这两个键没有任何 fallback，必须自己补。完整样例：

```bash
# /etc/neu-box/worker.env
NEU_BOX_DEVICE_FILTER=davinci[0-9]+
NEU_BOX_DEVICE_INFO_SCRIPT=/usr/share/neu-box/info/npu_info.sh
NEU_BOX_AUXILIARY_DEVICES=davinci_manager,devmm_svm,hisi_hdc

# /etc/neu-box/runtime.env
NEU_BOX_DRIVER_HANDLER=/usr/libexec/neu-box/neu-box-ascend-guard
# 可选：NEU_BOX_CAP_GUARD=drop|deny|off（Ascend handler 私有，默认 drop）
```

`NEU_BOX_BPF_EXTRA_MAJORS=195` / `NEU_BOX_BPF_SHARED_DEVICES=195:255` 两种节点
都保持默认值，不需要改。

## 旧配置迁移

`setup` 会把旧配置迁移到新键：

- 旧版小写键转换为 `NEU_BOX_*`；
- `db_dir` 转换为 `NEU_BOX_DB_PATH`；
- 旧 `/opt` 或 `sandbox.sh` 路径指向 RPM 提供的 native sandbox 和设备信息脚本。

迁移是幂等的；命令行显式环境变量优先，未知或自定义配置会保留。修改配置后按“暂停、修改、`setup`”的顺序恢复，不能直接重启服务。

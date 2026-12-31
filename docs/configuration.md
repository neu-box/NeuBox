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
| `NEU_BOX_DEVICE_INFO_SCRIPT` | `/usr/share/neu-box/info/gpu_info.sh` | 设备状态脚本；昇腾 NPU 节点设为 `npu_info.sh`。默认脚本是调用内置直连采集器的薄包装；自定义脚本保持原语义 |
| `NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT` | `3` | 展示/空闲观测的遥测单次上限（秒，1..30）。nvidia profile 模板为 `10`，ascend 为 `3` |
| `NEU_BOX_AUXILIARY_DEVICES` | 空 | 容器要额外挂载、但**不算卡**的辅助设备节点名（逗号/空白分隔）。默认空（NVIDIA：官方 Container Toolkit 自己注入设备与驱动库）。昇腾节点显式写 `davinci_manager,devmm_svm,hisi_hdc`。它只影响挂载口径，分配口径永远只认 `NEU_BOX_DEVICE_FILTER` |
| `NEU_BOX_BPF_EXTRA_MAJORS` | `195` | eBPF 额外管控的设备 major（逗号/空白分隔）。见下方「eBPF 受管范围」 |
| `NEU_BOX_BPF_SHARED_DEVICES` | `195:255` | 精确共享（不隔离）的设备 `major:minor` 清单，无通配。见下方「eBPF 受管范围」 |
| `NEU_BOX_PROTECTED_DEVICES` | 空/未配置（关闭） | 固定保护卡池的物理 minor（逗号/空白分隔）。新装 profile 使用 `auto`；缺失或空值关闭该功能。见下方「保护卡池」 |
| `NEU_BOX_SANDBOX_REAPER_INTERVAL` | `30` | Reaper 扫描间隔（秒） |
| `NEU_BOX_COMMAND_TIMEOUT` | `0` | 可选全节点执行上限（秒）；`0` 表示不设上限。请求自己不设时限时仍受此上限约束 |
| `NEU_BOX_TASK_IDLE_TIMEOUT` | `900` | 加速卡持续空闲回收的连续空闲上限（秒）；`0` 关闭整个节点策略。默认启用 |
| `NEU_BOX_TASK_IDLE_WARMUP` | `600` | 从实际执行开始算起的观察预热期（秒），期间不累计空闲 |
| `NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL` | `30` | 后台新鲜利用率采样间隔（秒），至少 1 秒且不大于空闲上限 |
| `NEU_BOX_TASK_IDLE_WARNING` | `300` | 到期前多久写任务日志并在任务 API/界面显示倒计时（秒） |
| `NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD` | `1.0` | 低利用率阈值（百分比，0..100）；所有已分配卡都小于等于该值才算空闲 |
| `NEU_BOX_ADMIN_KEY_FILE` | 未配置 | 该节点的管理密钥文件，缺省拒绝所有在线配置请求 |
| `NEU_BOX_SCHED_POLICY` | `window` | 节点调度策略，可选 `window`、`fifo`、`preemptive` |
| `NEU_BOX_SCHED_WINDOW_INITIAL` | `300` | 调度试探窗口初值（秒）；默认 5 分钟 |
| `NEU_BOX_SCHED_WINDOW_MAX` | `1200` | 试探窗口上限（秒）；默认 20 分钟 |
| `NEU_BOX_SCHED_WINDOW_GROWTH` | `1.5` | 窗口到期后的增长倍数，必须大于 1 |
| `NEU_BOX_SCHED_WINDOW_MARGIN` | `30` | 有限运行任务释放预测的安装/清理余量（秒） |
| `NEU_BOX_COMMAND_MAX_COMPLETED` | `200` | 已完成任务保留上限 |
| `NEU_BOX_COMMAND_QUEUE_RECENT` | `30` | 状态接口返回的近期任务上限 |
| `LOG_LEVEL` | `INFO` | 日志级别 |

## 遥测采集超时

`NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT` 只控制**展示与持卡空闲观测**所用的遥测
（包装脚本/直连采集器或自定义脚本）单次采集上限，默认 `3` 秒；读取发生在 `worker.env` 加载之后，取值必须是
`1..30` 的有限秒数，非法值会让该次遥测按 `available=false` /
`vendor_config_invalid` 失败，而不是把未知指标当成空闲或可分配。它不改变调度
准入的 `info_script_data` 收集路径，也不改变 BPF/设备预留。

包内 profile 模板：nvidia 为 `10`（GPU 脚本在负载高时可能超过 3 秒），ascend
为 `3`。采集仍由过期后的第一个请求同步刷新、同一时刻只跑一次，等待上限为
**配置的采集上限 + 2 秒**；因此调大到 `10` 会让冷启动或显式 `force` 刷新的
HTTP 等待可能延长到约 12 秒。调用方的 HTTP 超时必须大于“采集上限 + 余量”；
缓存等待仍有界，失败/未知指标不会推进空闲计时，也不会被当成空闲。

## 直连驱动遥测采集器

随包的 `gpu_info.sh` / `npu_info.sh` 是薄包装，实际调用
`/usr/libexec/neu-box/neu-box-telemetry`（Rust，按需加载驱动）。它用 `dlopen` 动态加载宿主机已安装的 `libnvidia-ml.so.1` / `libdcmi.so`
等驱动库，只调用只读查询函数；包里不携带 NVML/DCMI/驱动 `.so`，也不调用
`nvidia-smi` / `npu-smi` 子进程，没有文本/CSV/XML 回退解析。

- 无参数（或 `NEU_BOX_DEVICE_INFO_DETAILS=0`）时输出保持精确旧协议
  `{"total":N,"idle":N,"busy_ids":[...]}`，不附加其他键。
- `--details` 或 `NEU_BOX_DEVICE_INFO_DETAILS=1` 时保留原有明细核心字段，并附加
  可选诊断：`collected_at`、`provenance`（采集器版本、实际加载的库/符号/初始化
  结果）、`diagnostics`、每卡 `field_status`（每字段的 known/unknown/unsupported/
  permission/error 状态、来源与时间戳）、`memory_regions` 与 `provenance`。
- 未知/不支持/权限不足/部分数据一律为显式 `null`/未知并保守判定忙闲，不把未知
  当 0；NVML 的 `N/A` 哨兵同样处理。明确的 0 读数保持为 0。
- NVIDIA 用 NVML API 返回的物理 minor（以及驱动 procfs 的 `Device Minor` + PCI
  BDF/UUID）做映射，不假设枚举序号等于 `/dev/nvidiaN` minor。昇腾用
  `dcmi_get_device_logic_id` + `dcmi_get_device_phyid_from_logicid` 显式映射到
  `/dev/davinciN`，输出以物理 `minor` 为准；`npu_id` 与物理 minor 保持一致，
  厂商 card/device ID 只作为可选附加字段（如 `vendor_card_id`），不冒充 minor。
  重复/冲突/多芯片同 BDF/缺节点/无法证明的虚拟设备标 `mapping_certain=false`，
  指标与进程不参与可信读数并保持忙。
- 显存语义不变：NVIDIA `memory_total_mb`/`memory_used_mb` 是 framebuffer，
  昇腾是 HBM（`dcmi_get_device_hbm_info`）。不累加其它显存域，也不把其它显存域
  当作 HBM 回退或忙闲依据。
- 昇腾利用率只使用 `dcmi_get_device_utilization_rate` 的 AI core 语义
  （type 2），不拿 overall（type 13）顶替；NVIDIA 使用 `utilization.gpu`。
- 昇腾进程来自 `dcmi_get_device_resource_info`：最多 32 条、宿主机 PID，覆盖
  范围是 SVM 业务进程（`processes_coverage="svm"`），**不是**所有 open-fd/纯图形
  进程的通用覆盖；查询失败/溢出/权限不足时 `processes_known=false`。进程明细
  只保留旧的 PID/`chip_id` 字段，不把 SVM 字节口径的 `proc_mem_usage` 输出成
  `memory_mb`；厂商负错误码与缺失符号分开诊断。
- 准入（每次最小采集）、展示缓存（单飞/TTL）和持续空闲回收仍是三条独立路径；
  空闲回收只看可信利用率，不因 CPU 忙或显存被持有而豁免。

`NEU_BOX_DEVICE_INFO_SCRIPT` 指向自定义脚本时保持原有行为，包装脚本与采集器
不会改写或绕过该配置。

## 默认配置 profile（nvidia / ascend）

默认配置模板按 profile 分成两份，各含一对 `worker.env.example` +
`runtime.env.example`：

```
deploy/config/nvidia/{worker,runtime}.env.example   # 缺省 profile
deploy/config/ascend/{worker,runtime}.env.example
```

构建入口 `deploy/build_release.sh --profile nvidia|ascend`（缺省 `nvidia`）选一组**成对**装进包。选中 profile 的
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

- **Rust runtime**（wrapper/hook/两个 handler，`config.Load`）：内置兜底常量
  < 包内 `runtime.env.example` < `/etc/neu-box/runtime.env` < 该进程的环境
  变量。所以 Ascend profile 的包在没有任何显式配置时得到 Ascend handler，
  而环境变量或文件里显式写的 `NEU_BOX_DRIVER_HANDLER`（含 `none`）永远赢。
- **Rust setup**（`neubox node setup`）：只读 `/etc/neu-box/runtime.env` 的
  现有值；缺失的 handler 用包内 `runtime.env.example` 补，再没有才用内置
  常量。它不把对应的进程环境变量持久化进文件，`NEU_BOX_WORKER_URL` 仍然由
  `NEU_BOX_PORT` 算出来。文件里已有的 handler/超时（含 `none`、自定义路径、
  注释）原样保留。
- **Worker**（`crates/control`）：使用 `load_worker_env`
  （`/etc/neu-box/worker.env`，环境变量优先且不覆盖已存在值）。唯一的例外是
  `NEU_BOX_AUXILIARY_DEVICES`：进程环境/worker.env 都没给时才读
  `/usr/share/neu-box/worker.env.example`，**不写回** `os.environ` —— 旧
  `worker.env` 的小写别名迁移由 `setup` 的 `migrate_config` 负责，先塞
  canonical 默认值进去会挡住它。

`NEU_BOX_DEVICE_FILTER` 与 `NEU_BOX_DEVICE_INFO_SCRIPT` **没有**运行时补缺层：
它们只来自 `/etc/neu-box/worker.env`。旧文件里缺这两个键的节点（无论装哪个
profile）都要自己补上，否则受管设备集合为空。

## 节点调度策略

每个 Worker 启动时读取一次 `NEU_BOX_SCHED_POLICY`。省略时使用 `window`，
空值或未知值会阻止启动。只有 `window` 读取并校验 `NEU_BOX_SCHED_WINDOW_*`。

| 取值 | 优先级 | 队首等待设备时 |
|---|---|---|
| `window`（默认） | 1 先于 0，同级 FIFO | 沿用设备预留和有界试探窗口，不抢占 |
| `fifo` | 只按入队顺序 | 后续设备任务等待，即使申请的卡与队首不重叠 |
| `preemptive` | 正常派发按入队顺序 | 多卡队首等待时，优先回填预计时长短的任务，必要时抢占 |

三种策略都允许纯 CPU 任务绕过等待设备的请求。两种 FIFO 策略保留提交的
`priority` 字段，调度和排名忽略它。指定设备必须全部可用。正常派发自动选卡时优先同一 NUMA 节点。

### 节点配置热更新

在 NeuOps「节点管理」选择一台在线机器，修改设置后点「保存配置」。每次只提交改动的字段。Worker 在数据库路径后追加 `.settings.json`，用原子替换保存覆盖值、版本和保护变更记录，重启后继续使用。该文件首次保存时创建，备份时应与数据库一起保留。未覆盖的字段沿用启动配置，已有数据库无需手工迁移。配置文件仍须有效。点「恢复启动配置」可以撤销该节点的全部覆盖，设备变更仍会等待空闲。

**首次启用**

1. 在维护窗口升级 Worker、配套的原生 sandbox 和 NeuOps。每台机器分别生成随机密钥，例如用 `openssl rand -hex 32`，仅保存在服务账号可读的文件中，建议权限 `0600`。
2. Worker 的 `worker.env` 设置 `NEU_BOX_ADMIN_KEY_FILE=/etc/neu-box/admin.key`。该文件只有一行密钥，去掉首尾空白后至少 32 字节。
3. Master 的 `runtime/config/webui.env`（或实际加载的配置文件） 设置 `NEU_BOX_ADMIN_KEYS_FILE=/etc/neu-box/admin-keys.json`。文件是一个 JSON 对象，键与 `nodes.json` 中的 `host:port` 一致，值为对应的密钥字符串。格式示意为 `{"gpu-01:59075":"<替换为该节点的随机密钥>"}`。密钥不要放进节点列表或前端。
4. 重新加载服务使首次配置生效，确保两台机器时钟误差不超过 60 秒。此后从界面调整策略无需重启。未配密钥时可继续按原流程管理节点和提交任务。移除密钥只会关闭远程入口，若需撤销历史覆盖请先恢复启动配置。

**保存后的行为**

- 策略在调度轮次之间切换。保留原入队顺序和优先级信息，切换本身不终止任务。离开抢占策略时，正在回填的任务转为普通任务。已发出抢占信号时，待回队处理结束后切换。切入抢占策略只标记之后提前派发的任务。
- 空闲回收默认连续 15 分钟，任务启动预热 10 分钟，采样间隔 30 秒，提前 5 分钟预警，阈值 1%。更新回收参数会清空旧采样，运行中的任务从新采样开始累计，预热仍从执行开始计。关闭对应 `timeout_seconds=0`。修改调度策略不会重置空闲计时。
- 「默认保护卡」按 NUMA 分组展示物理 minor，可逐卡选择、整组选取、自动选择或关闭。未知拓扑单列。自动模式保存时选定半数卡（向上取整），优先保留已有保护，其次选择可确认空闲的卡。最多 16 张，不能与共享例外冲突。保护限制普通宿主进程直接打开设备，NeuBox 仍可分配这些卡。NUMA 分组只用于选卡，不修改任务的共享模式或 CPU 绑定。
- 增减保护都先暂停相关卡的新分配，不打断运行中的作业。Worker 在任务释放后及每隔约 15 秒检查沙盒、厂商进程、占用和打开的设备文件。空闲的卡逐张应用，其他卡显示待生效。新增保护后复查，出现竞争则回退重试。无法确认空闲时不强制处理，可重新保存目标取消等待。若持续失败，检查 Worker 日志、采集器和配套 sandbox 版本。
- 只允许变更保护卡 map 的指定键。管理范围、共享例外、程序或 map 结构的修改仍需维护窗口。升级回旧版前，先恢复启动配置并确认没有待生效的设备。

### 通过配置文件切换

如果已在界面覆盖策略，先恢复启动配置。

在目标节点的维护窗口内执行下列命令。例中将配置文件里的策略设为
`NEU_BOX_SCHED_POLICY=preemptive`，切回默认时设为 `window`。

```bash
sudo neubox node pause
sudoedit /etc/neu-box/worker.env
sudo neubox node setup
curl -fsS http://127.0.0.1:59075/status
```

在返回值里检查 `scheduler.policy`。维护暂停会等待运行任务排空，保留的排队任务
会按新策略恢复。启用抢占前请确认这些已有任务也能安全重跑。

### 抢占式回填

1. **选择回填任务。** 仅当多卡队首缺卡时，才从能用完全空闲卡启动的后续设备任务中
   选择回填任务。优先选择 `est_time`（分钟）最小的正值，估时相同按原入队顺序。
   未提供或为 0 的任务排在有估时的候选之后，仍可回填。估时只影响这次选择，
   不改变队位、超时或抢占代价。独占任务无需设置 `timeout`，共享任务仍需生效硬超时。
   正常派发仍允许共享任务加入已共享的卡。
2. **分配空闲卡。** 回填任务指定的卡号保持不变。自动选卡时优先避开队首指定的卡，
   不足时只借用必要的张数。冲突数相同时优先选能容纳整个任务且剩余空闲卡最少的
   已知 NUMA 节点，尽量留下完整的空闲卡组。例如队首等待 0、1 号卡，当前 1、2 号卡
   空闲，单卡回填任务会用 2 号卡。
3. **选择要中断的任务。** 每轮先尝试直接派发队首。只有空闲卡加可收回的卡能满足整个请求
   时才抢占。指定卡只收回缺失卡的持有者。按数量申请时，选择总损失卡时最小的组合。
   每个任务的损失按本次实际执行时长乘以全部分配卡数计算。仍有其他持有者的卡不计入
   可回收数量。代价相同时依次优先少释放多余的卡、少停任务、停止入队更晚的任务。
   正常派发的任务不会被抢占。设备探测失败时不发起抢占。
4. 抢占期间停止新的设备派发，纯 CPU 请求仍可执行。执行器退出且沙盒清理确认成功后，
   被中断的任务以原 ID 和原入队顺序排回去。下一轮重新探测设备并分配，
   队首仍需等待清理完成。清理失败会报告失败并保留待清理的资源。
5. 提前完成的任务直接结束。提前运行的任务轮到自己时继续执行并取消可抢占标记。
   同一 Worker 进程内，被抢占过一次的任务只等待正常派发。用户取消、执行超时、
   空闲回收和任务自身失败都不会触发抢占重排。

**重排后会重新执行整个命令或脚本，未保存的进度会丢失。** 任务需要自行处理检查点、
重复写入等副作用。重新执行可能分配到不同的卡，执行时限和空闲观测重新计时。
日志按同一任务 ID 追加。抢占次数和标记仅保存在内存中，Worker 重启后清零。
重启时已排队的任务按原提交时间恢复，同一时间以任务 ID 排序。意外退出时仍为
`running` 的任务沿用原有失败处理，包括尚未完成重排的任务。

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

任务提交的 `share_mode`（HTTP 字段 / `submit --share-mode`）默认为 `exclusive`。
`shared` 任务必须具有生效硬超时（请求 `timeout` 或非 0 的 `NEU_BOX_COMMAND_TIMEOUT`
节点上限），否则在提交时返回 400。shared 任务可在调度层与其他 shared 任务共用
共享资源计数，但不能与 exclusive 任务共用同一张物理卡。BPF 使用多 owner 预留
成员表与独立计数表支持多个 shared cgroup 同卡访问，同时保持独占隔离、容器委托、
保护池和 major reservation 的既有语义；旧版 pinned map 形状不匹配会要求维护重载。
默认 `window` 的排空状态会阻止所有新的 exclusive/shared 设备任务，仅 CPU-only 任务继续调度；
排空只在队首多卡任务获得设备并启动、队首变化或队列清空后解除。

## 持续空闲回收（默认启用）

NeuBox 管理的命令任务（Host 或 Docker）只要**实际开始执行**并且持有至少一张分配
的加速卡，就受节点持续空闲策略约束。所有已分配卡每轮都有已知、可信的利用率且
**全部小于等于** `NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD` 时，连续空闲计时推进；
任一张卡高于阈值就清零。默认：空闲 900 秒、执行开始后预热 600 秒、每 30 秒采样、
到期前 300 秒（即空闲 600 秒起）警告，低利用率阈值 1.0%。

这是**回收策略**，不是"进程已死"的证明。WAITING FOR DATA 的训练任务、WAITING
FOR REQUEST 的推理服务、CPU 忙碌、日志/IO 活跃、没有 TTY、命令名像服务等都不豁免；
也没有每任务/每用户 opt-out，客户端不能提交参数关闭。管理员只能把
`NEU_BOX_TASK_IDLE_TIMEOUT` 设为 `0` 在节点范围关闭。

- 采样由 Worker 后台按间隔做一次**新鲜的、有界的**厂商采集，供所有合格任务复用；
  不读取 WebUI 轮询缓存，也不依赖请求触发。
- 预热从实际执行开始计时，排队/派发准备不算。预热结束后的**第一个有效低利用率
  样本**才启动空闲计时，不回填预热结束到样本之间的时间。
- 未知/不可用/过期指标、采样或评估异常、卡映射不确定、重复或缺失的已分配卡、
  卡身份变化、过长的采样间隔都会清空已累计的空闲/警告时间，从新的观察重新开始。
  采样必须仍然是"新鲜"的；延迟很久才处理的旧样本不会被用来终止任务。
- 多卡任务只有所有分配卡都可信且都低利用率才推进；任何一张已知高于阈值都会重置。
- Worker 重启丢弃内存中的观察计数并从零重新观察，不新增表/迁移，schema 不变。
- 到期时复用既有任务执行器和沙盒 scope 硬终止路径（cgroup.kill/pidfd 与已登记的
  容器身份校验），不裸杀 PID；终态为 `failed`、`returncode=124`、
  `timed_out=true`、`error="idle_timeout"`，与 `execution_timeout` 和用户取消可区分。
  硬杀/清理不能确认时保留 sandbox 与设备预留，标记清理问题交给现有 reaper 重试。
- 运行中的任务在 `GET /tasks` / `GET /tasks/<id>` 中带只读 `idle_watchdog`
  倒计时（phase/observed_idle_seconds/remaining_seconds 等）；到期前的警告同时写入
  任务日志并在现有 CLI/WebUI 任务视图显示。旧客户端忽略新增字段即可。
- 配置值必须是有限、有界数值；非法值让 Worker 启动失败，不会静默当作关闭或截断。

该策略不改变 `timeout` / `NEU_BOX_COMMAND_TIMEOUT` 的总执行时限语义：总时限仍是
独立的硬截止。已经到达/超过总时限时，空闲回收不会抢占 `execution_timeout` 的
终止权。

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

## 保护卡池

`NEU_BOX_PROTECTED_DEVICES` 是一份**持久隔离策略**，不是假的占用，也不是
sandbox/task：保护池里的卡仍然出现在遥测里、仍然可被 NeuBox 正常调度，空闲时
也不减少 `idle_devices` / `scheduler_free`。区别只在宿主机普通调用者：没有实际
动态预留这张卡的普通 host 进程不得再 `open` 它；实际分配了这张卡的沙盒所有者
照旧可以访问，验证过的宿主 root 例外也照旧。容器分支语义完全不变，仍然只认
显式委托 + 实际设备预留，容器 root 不能绕过。

配置值是物理 **minor**，必须唯一、十进制且当前存在；不存在、重复、歧义、非法
值都会让 Worker 启动失败。保护卡不能同时出现在
`NEU_BOX_BPF_SHARED_DEVICES`（共享设备在 BPF 早期分支就被放行，保护会被绕过）。
未配置或显式空值 = 关闭，既有 `worker.env` 不需要改动；两个新装 profile 使用
`NEU_BOX_PROTECTED_DEVICES=auto`，启动时要求有至少半数可验证空闲卡（向上取整）。

保护状态单独存在 `protected_devices` BPF map（`dev -> 1`），**不写**
动态预留表（`reserved_devices` 成员表 / `reserved_device_counts` 计数表），也没有
sentinel owner。普通任务/沙盒释放只删除自己的动态成员并递减计数，绝不删除长期
保护。启动时 Worker 先读取实际动态预留成员与 cgroup 身份，确认
可恢复的 NeuBox 所有者；若保护卡已有沙盒外 FD/外部 busy 作业，启动失败并保持
维护暂停，不会杀死外部作业。保护生效后还会再检查一次，覆盖 check/attach 竞态。
无法确认身份时 fail closed。

在线调整见[节点配置热更新](#节点配置热更新)。直接编辑启动文件中的这个键只在维护窗口生效：`neubox node pause` → 修改配置 →
`neubox node setup`。pin 里的 map 内容/程序 tag 不匹配会明确拒绝并要求维护重载，
不会就地改写。维护窗口里卸载 BPF 后保护自然暂时消失，直到下一次 setup 重新加载。
这个策略阻止**新**打开，不能撤销已经存在的 FD；发布稳定的最终判定仍以真机验收
为准。

## 自动选卡与 NUMA

自动分配（只给 `device_num`）优先把请求完整放在一个已知 NUMA 节点上；没有单节点
能容纳时立即按确定性顺序跨节点取卡，不会等待同一节点凑齐。显式 `device_ids`
完全不变。物理卡到 PCI BDF 的解析优先走通用 sysfs，厂商脚本的 `pci_bus_id` 只
作为独立 fallback；`/sys/bus/pci/devices/<BDF>/numa_node` 缺失、不可读或 `-1`
都视为未知，绝不把未知卡归成一个假 NUMA 节点。拓扑映射可缓存（稳定），占用
集合每次决策都重新采样。该功能只读拓扑，不做 cpuset/CPU/内存绑定、NVLink/HCCS
优化或调度窗口/优先级改造。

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

``NEU_BOX_BPF_EXTRA_MAJORS=195` / `NEU_BOX_BPF_SHARED_DEVICES=195:255` 两种节点
都保持默认值，不需要改。新装 profile 另带保护池示例
`NEU_BOX_PROTECTED_DEVICES=0,1`；旧 `worker.env` 没有这个键时功能关闭，升级不
会自动获得保护池。

## 旧配置迁移

`setup` 会把旧配置迁移到新键：

- 旧版小写键转换为 `NEU_BOX_*`；
- `db_dir` 转换为 `NEU_BOX_DB_PATH`；
- 旧 `/opt` 或 `sandbox.sh` 路径指向 RPM 提供的 native sandbox 和设备信息脚本。

迁移是幂等的；命令行显式环境变量优先，未知或自定义配置会保留。修改配置后按“暂停、修改、`setup`”的顺序恢复，不能直接重启服务。

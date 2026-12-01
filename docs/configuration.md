# Neu Box Worker 配置

Worker 从 `/etc/neu-box/worker.env` 读取配置，读取 `NEU_BOX_*` 变量和 `LOG_LEVEL`；旧 shell 配置键不兼容。安装与升级流程见 [部署与升级手册](deployment.md)。

## 配置变量

| 变量 | 默认值 | 含义 |
|---|---|---|
| `NEU_BOX_PORT` | `59075` | Worker 监听端口 |
| `NEU_BOX_LISTEN` | `0.0.0.0` | Worker 监听地址 |
| `NEU_BOX_HTTP_THREADS` | `8` | Waitress HTTP 线程数 |
| `NEU_BOX_DEVICE_FILTER` | `davinci[0-9]+` | 设备名完整匹配正则；GPU 可设为 `nvidia[0-9]+` |
| `NEU_BOX_DB_PATH` | `/var/lib/neu-box/worker/neu_box.db` | SQLite 数据库 |
| `NEU_BOX_TASK_LOG_DIR` | `/var/lib/neu-box/worker/task-logs` | 任务日志目录 |
| `NEU_BOX_LOG_DIR` | `/var/log/neu-box` | 服务日志目录 |
| `NEU_BOX_BACKUP_DIR` | `/var/backups/neu-box` | 数据库及维护时的配置备份目录 |
| `NEU_BOX_SANDBOX_EXECUTABLE` | `/usr/libexec/neu-box/neu-box-sandbox` | 沙盒管理 CLI |
| `NEU_BOX_DEVICE_INFO_SCRIPT` | `/usr/share/neu-box/info/npu_info.sh` | 设备状态脚本；GPU 节点改为 `gpu_info.sh` |
| `NEU_BOX_AUXILIARY_DEVICES` | `davinci_manager,devmm_svm,hisi_hdc` | 容器要额外挂载、但**不算卡**的辅助设备节点名（逗号/空白分隔）。换厂商时替换它，设成空值表示没有辅助节点。它只影响挂载口径，分配口径永远只认 `NEU_BOX_DEVICE_FILTER` |
| `NEU_BOX_BPF_EXTRA_MAJORS` | `195` | eBPF 额外管控的设备 major（逗号/空白分隔）。见下方「eBPF 受管范围」 |
| `NEU_BOX_BPF_SHARED_DEVICES` | `195:255` | 精确共享（不隔离）的设备 `major:minor` 清单，无通配。见下方「eBPF 受管范围」 |
| `NEU_BOX_SANDBOX_REAPER_INTERVAL` | `30` | Reaper 扫描间隔（秒） |
| `NEU_BOX_COMMAND_TIMEOUT` | `0` | 命令超时（秒），`0` 表示不限制 |
| `NEU_BOX_COMMAND_MAX_COMPLETED` | `200` | 已完成任务保留上限 |
| `NEU_BOX_COMMAND_QUEUE_RECENT` | `30` | 状态接口返回的近期任务上限 |
| `LOG_LEVEL` | `INFO` | 日志级别 |

RPM 默认配置模板见 `deploy/config/worker.env.example`。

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

## GPU 节点

NVIDIA 机器需要改几个键（`NEU_BOX_DEVICE_FILTER=nvidia[0-9]+`、设备脚本换成
`gpu_info.sh`、`NEU_BOX_AUXILIARY_DEVICES=` 留空），并在 `runtime.env` 里把
`NEU_BOX_DRIVER_HANDLER` 指向 `neu-box-nvidia-guard`。完整步骤与边界见
[`gpu-nvidia.md`](gpu-nvidia.md)。

## 旧配置迁移

`setup` 会把旧配置迁移到新键：

- 旧版小写键转换为 `NEU_BOX_*`；
- `db_dir` 转换为 `NEU_BOX_DB_PATH`；
- 旧 `/opt` 或 `sandbox.sh` 路径指向 RPM 提供的 native sandbox 和设备信息脚本。

迁移是幂等的；命令行显式环境变量优先，未知或自定义配置会保留。修改配置后按“暂停、修改、`setup`”的顺序恢复，不能直接重启服务。

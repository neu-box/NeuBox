# Worker HTTP API

本文面向不使用 `neubox`、直接接入 Neu Box Worker 的后端系统，适用于
Neu Box `0.5.0`。Worker 默认监听 `http://<worker-host>:59075`，所有接口均
返回 UTF-8；除纯文本日志接口外，请求和响应使用 JSON。

`neubox` 是这些接口的客户端封装；后端系统也可以直接调用 Worker。

接口总览：

| 方法 | 路径 | 用途 |
|---|---|---|
| `GET` | `/` | 查询服务名称和版本 |
| `GET` | `/healthz` | 健康检查、API 版本和数据库 schema 版本 |
| `GET` | `/status` | 查询 CPU、内存、设备和沙盒状态 |
| `GET` | `/maintenance` | 查询 Worker 暂停及静止状态 |
| `POST` | `/maintenance/pause` | 暂停接收新任务及分配 sandbox（仅本机） |
| `POST` | `/maintenance/resume` | 恢复创建新 sandbox（仅本机） |
| `POST` | `/tasks` | 异步提交命令任务 |
| `GET` | `/tasks` | 查询队列和最近任务 |
| `GET` | `/tasks/<task_id>` | 查询任务状态和退出结果 |
| `GET` | `/tasks/<task_id>/log` | 读取实时任务日志 |
| `DELETE` | `/tasks` | 删除或取消任务 |
| `POST` | `/sandbox/acquire` | 已移除；固定 `410 interactive_terminal_removed` |
| `GET` | `/sandbox/acquire/<acquire_id>` | 查询历史终端沙盒申请（不新建） |
| `POST` | `/container/register` | 容器归属登记（由节点 OCI runtime hook 调用，非用户接口） |
| `POST` | `/container/intent` | 登记 start 借条（由 `neubox docker start/restart` 调用） |
| `GET` | `/container/intent` | 查询借条有没有被认领（`neubox docker start/restart` 用它确认） |
| `POST` | `/sandbox/release` | 释放已有沙盒（历史/遗留清理，不创建新沙盒） |
| `POST` | `/sandbox/join` | 已移除；固定 `410 interactive_terminal_removed` |
| `GET` | `/sandbox/status` | 按 PID 或已登记容器查询任务沙盒 |
| `GET` | `/sandbox/list` | 查询沙盒诊断信息 |

## 接入前须知

- 仅下述节点配置接口校验管理签名。其余 Worker API 沿用原有访问限制，仍须部署在可信内网。
- Worker 服务以 root 运行。`user_id` 是任务的执行身份，不是认证凭据；调用方
  可以指定 Worker 宿主机上任意已存在的用户。
- 直接调用 Worker 时不传 `node_id`。`node_id` 是 WebUI 转发请求时使用的字段，
  不属于 Worker API。
- 命令任务使用 `/tasks` 资源接口并持久化；新的持卡工作只能通过 `POST /tasks`
  提交。面向终端的 `POST /sandbox/acquire` 与 `POST /sandbox/join` 已移除，
  固定返回 `410 interactive_terminal_removed`，不会排入队列或改动 PID。
- `/sandbox/status`、`/sandbox/list` 和 `/sandbox/release` 保留用于命令任务
  Docker 路径、诊断与历史沙盒收尾；它们不创建新的终端授权。
- 当前没有 API 版本前缀、幂等键、回调或 Webhook。接入方应记录 `task_id` 并
  轮询结果；不要在响应不确定时盲目重试提交，否则可能产生重复任务。

以下示例统一使用：

```bash
WORKER=http://127.0.0.1:59075
```

如果机器配置了 HTTP 代理，访问内网 Worker 时应绕过代理，例如使用
`curl --noproxy '*'`。

## API 版本

`/healthz` 与 `/status` 均返回 `api_version`（当前 `2`）：

- 仅破坏性变更（删除字段、改变语义）时 +1；新增字段/端点不升版本
- 接入方应拒绝 `api_version < 2` 的连接；v1 使用的 `/command/*` 路径已移除
- 旧版 worker 不上报该字段；由于缺少 `/tasks`，接入方应拒绝连接

## 队列接入流程

推荐的最小接入流程是：

```text
GET /healthz
  → POST /tasks
  → 持久化响应中的 task_id
  → GET /tasks/<task_id> 轮询状态
  → completed/failed 后读取 /tasks/<task_id>/log
```

任务提交接口只负责入队，正常返回 HTTP `202`，不会等待命令执行完成。因此 HTTP
客户端本身只需设置较短的请求超时，任务运行时间由 Worker 单独管理。
Worker 暂停期间返回 HTTP `503`，响应中的 `code` 为 `worker_paused`，不创建任务记录或入队。

## 命令任务 API

### 提交任务

```http
POST /tasks
Content-Type: application/json
```

Host 任务示例（兼容原有 `command` 入口）：

```bash
curl --noproxy '*' -sS \
  -H 'Content-Type: application/json' \
  -d '{
    "user_id": "yuxd",
    "command": "python train.py",
    "device_num": 1,
    "cpu": 4,
    "memory": 8,
    "mem_unit": "GB",
    "est_time": 30,
    "timeout": 3600,
    "target": {"type": "host"}
  }' \
  "$WORKER/tasks"
```

默认 `window` 策略下的赶论文（高优先级）任务示例，加上 `"priority": 1` 即可。

提交多行脚本时使用 `script`。Worker 保存提交时的完整文本，排队期间修改
客户端文件不会改变任务：

```json
{
  "user_id": "yuxd",
  "script": "set -e\ncd /data/project\nneubox docker run --rm training:latest python train.py\n",
  "device_num": 2,
  "target": {"type": "host"}
}
```

不需要 Shell 解释命令参数时使用 `command_argv`，例如
`["python", "train.py", "--output", "a b"]`。它保留每个参数的边界。
`command`、`script`、`command_argv` 必须且只能提供一个；后两者只支持 Host
目标。容器任务可在 Host 脚本中调用 `neubox docker run/start`，由包装命令在
容器启动时借卡；原生 `docker exec` 只能沿用容器已有授权。

请求字段：

| 字段 | 必填 | 默认值 | 含义 |
|---|---:|---:|---|
| `user_id` | 是 | — | Worker 宿主机上已存在的 Linux 用户；Host 命令以该用户运行 |
| `command` / `script` / `command_argv` | 三选一 | — | Shell 命令字符串、原文脚本，或保留参数边界的字符串数组 |
| `device_num` | 否 | `0` | 自动分配的设备数量，非负整数；`0` 表示不申请设备 |
| `device_ids` | 否 | `[]` | 指定设备；推荐只传 minor，如 `["0","2"]`；也接受与本机设备完全一致的 `major:minor`；非空时优先于 `device_num` |
| `cpu` | 否 | `0` | CPU 核数，非负整数；`0` 表示不限制 |
| `memory` | 否 | `0` | 内存数量，非负整数；`0` 表示不限制 |
| `mem_unit` | 否 | `GB` | `GB` 或 `MB`，大小写不敏感 |
| `est_time` | 否 | `0` | 预计运行分钟数，用于 ETA 展示和 `preemptive` 回填排序。0 表示未知，不设置执行时限 |
| `timeout` | 否 | 不限制 | 可选任务执行时限，**秒**；必须是有限正数。省略/`null` 表示不设任务级时限（仍可能被 `NEU_BOX_COMMAND_TIMEOUT` 节点上限约束）；`0`、负数、布尔值、字符串、`NaN`/`Infinity` 或超大值返回 400。排队等待不计入，到点强制终止任务进程树（见下） |
| `priority` | 否 | `0` | 队列优先级，取值 `0` 或 `1`（0=普通、1=赶论文）；仅 `window` 按优先级调度（同级 FIFO）；超范围（<0、>1）或非整数由数据层拒绝，返回 400 |
| `share_mode` | 否 | `exclusive` | 任务共享模式，取值 `exclusive` 或 `shared`；其他值返回 400。`shared` 任务必须具有生效的硬超时（请求 `timeout` 或非 0 节点 `NEU_BOX_COMMAND_TIMEOUT` 至少提供其一），否则返回 400。任务查询与提交响应也会返回该字段 |
| `target` | 否 | `{"type":"host"}` | 执行目标，见“执行目标”一节 |

`user_id` 会在入队前通过宿主机用户数据库校验。用户不存在时返回 HTTP `400`
和 `{"error":"系统用户 <name> 不存在"}`，任务不会进入队列。普通命令任务还禁止
解析到 UID 0 的账户：`root`、以及任何 `pwd.getpwnam()` 返回 `pw_uid == 0` 的别名
都会返回 HTTP `403`，不会创建记录或入队。这是任务提交入口的限制；本机
`neubox node setup/pause/db/sandbox` 维护命令仍按原有 root 管理流程运行。

### 执行超时（可选，硬终止）

`timeout` 是请求值。节点还可以用 `NEU_BOX_COMMAND_TIMEOUT`（秒，`0`=无上限）
设置管理员上限；实际限制取**两者有限值中的较小者**。请求省略时，非 0 节点上限仍
生效，所以"省略"不等于在配置了节点上限的机器上完全无限。

响应/查询里：

- `timeout_seconds` = 请求值（可空）；
- `effective_timeout_seconds` = 实际硬限制（可空；已包含节点上限）；
- 另有 `execution_started_at`、`deadline_at` 两个墙钟元数据。

调度器和执行器只使用 `effective_timeout_seconds`；提交时持久化，运行中不会重读
节点配置。计时从**任务真正开始执行**时开始，不包含排队等待、HTTP 请求超时、节点
维护等待或 Docker API 超时；实际看门狗使用单调时钟。

`timeout` 是**总执行硬上限**，不是 GPU 空闲阈值。它不替代、也不豁免默认启用的
持卡任务持续空闲回收（默认所有已分配卡连续 900 秒低利用率即终止），也不豁免
节点管理员上限。请预留足够时间并在长任务中主动保存检查点；硬终止后未保存的结果
或检查点可能丢失。默认 `window` 策略下，显式有限时限在试探窗口与空闲设备允许时可能让后续任务
提前执行/回填，不保证启动顺序、不抢占，也不会自动设置 `priority=1` 或绕过已有
高优先级/设备约束；需要优先级请显式提交 `priority`。

`share_mode=shared` 表示任务属于共享组：shared 任务可以与其他 shared 任务共用
同一张物理卡，但绝不能与 exclusive 任务共用同一张物理卡。提交时必须能解析出
有效的生效硬超时（请求 `timeout` 或节点上限），否则拒绝。默认 `window` 策略在排空时等待已有任务
退出。`preemptive` 下，提前执行的 shared 任务也可能被抢占。BPF 预留表采用多 owner 成员
关系（`reserved_devices[(major,minor,cgroup_id)]=1`）和独立设备成员计数
（`reserved_device_counts[(major,minor)]`）来支持多个 shared cgroup 同时成为
同一张卡的预留成员；现有 exclusive 独占隔离、宿主 root 例外、容器委托、保护池
与 major reservation 语义保持不变。旧版 pinned BPF map 会因形状/关联校验失败
被拒绝复用，升级必须走 `neubox node pause` → `neubox node setup` 重载。

到点后 Worker 执行硬终止：

- Host 任务：向任务自己的 cgroup 写 `cgroup.kill`；不可用时对 cgroup 内 PID
  打开 pidfd、在打开后复核成员关系，再通过 pidfd 发 `SIGKILL`（不裸杀可能复用的
  PID；pidfd 不可用时失败并保留资源）。同时硬杀本任务登记过的容器；不是只发
  `SIGTERM`，也不会因为入口 shell 退出或后台进程 `setsid` 而放过它们；
- Docker 目标任务：向目标容器发送 `SIGKILL` 并确认容器停止，不会把
  `docker exec`/启动器的退出当作工作负载已结束；
- 只作用于本任务沙盒和它登记的容器，不会按全局 Docker 列表停别人的容器。

超时任务的终态是 `failed`，`result.returncode=124`、`result.timed_out=true`、
`result.error="execution_timeout"`。取消与超时竞争时，显式用户取消优先记录为
`cancelled`。宿主入口正常退出时也会先硬终止仍留在任务 scope 里的后台子进程和
本任务容器，再排空日志管道，避免后台进程继承 stdout 后拖住结束流程。

若硬杀后 sandbox/容器清理仍失败，结果会追加 `sandbox_cleanup_failed`，sandbox
记录和设备预留保留给 reaper 重试，**不会**提前把卡放回空闲池。

Worker 重启不会恢复运行中的任务：排队任务重新入队，重启前 `running` 的任务标记
为失败；持久化的执行开始/截止时间仅用于结果和排障，不重建后台看门狗。升级前遗留
的 queued 行若没有生效超时元数据，恢复时会用请求值 + 当前节点上限计算并持久化一次；
已经是新格式的行不会被后续配置变更刷新。

### 持续空闲回收（节点策略，默认启用）

持有至少一张已分配加速卡、并且已经实际开始执行的 NeuBox 命令任务（Host 或 Docker）
受节点持续空闲回收约束。默认 `NEU_BOX_TASK_IDLE_TIMEOUT=900` 秒、
`NEU_BOX_TASK_IDLE_WARMUP=600` 秒、`NEU_BOX_TASK_IDLE_SAMPLE_INTERVAL=30` 秒、
`NEU_BOX_TASK_IDLE_WARNING=300` 秒、`NEU_BOX_TASK_IDLE_UTILIZATION_THRESHOLD=1.0`%。
管理员设置 timeout `0` 才在节点范围关闭；客户端没有每任务豁免参数。

Worker 后台每轮做一次新鲜的有界厂商采集，供所有合格任务复用；不依赖本 API 被轮询，
也不读 WebUI 遥测缓存。预热从任务真正开始执行算，排队和派发准备不算。预热后的
第一个有效低利用率样本才启动空闲计时，不回填更早时间。多卡任务必须所有分配卡都有
已知、可信且 `<=` 阈值的利用率才推进；任一张已知高于阈值即重置。未知/不可用/过期
指标、采样或评估异常、映射不确定、重复/缺失卡、卡身份变化或过长采样间隔都会清空
累计空闲/警告并从新的观察开始。Worker 重启不继承旧计时，也不新增表或迁移。

运行中任务的 `GET /tasks` 与 `GET /tasks/<task_id>` 响应可带只读
`idle_watchdog` 对象（老客户端忽略即可）：

```json
"idle_watchdog": {
  "phase": "warning",
  "observed_idle_seconds": 604.2,
  "remaining_seconds": 295.8,
  "warmup_remaining_seconds": 0,
  "timeout_seconds": 900,
  "warning_seconds": 300,
  "sample_interval_seconds": 30,
  "utilization_threshold_percent": 1.0,
  "last_observation_at": 1786740604.2,
  "idle_since_at": 1786740000.2,
  "expires_at": 1786740900.2,
  "reason": "idle_warning"
}
```

`phase` 可能是 `warmup`、`active`、`idle`、`warning`、`unknown`、`terminating`。
`GET /status` 的 `maintenance.idle_watchdog` 另外给出节点策略是否启用及各项配置值。
这只是低利用率回收策略，不能据此断言进程已死。到期时复用既有任务 scope 硬终止和
已登记容器清理路径；终态为 `failed`、`returncode=124`、`timed_out=true`、
`error="idle_timeout"`（清理或硬杀未确认时可能追加
`;sandbox_cleanup_failed` / `;hard_kill_failed`），与 `execution_timeout` 及
`cancelled` 区分。不能确认清理时保留 sandbox/设备预留给现有 reaper 重试。总执行
时限仍然是独立的硬截止；已到达总时限时不会让空闲回收覆盖 `execution_timeout`。

设备节点的 major 不是 API 常量。Worker 根据 `NEU_BOX_DEVICE_FILTER` 匹配本机
实际设备节点，并通过 `stat(2)` 取得设备号。调用方应优先只传 minor；若传
`major:minor`，必须与 Worker 当前发现的完整设备号一致。非空的 `device_ids`
必须是数组；包含不存在的设备时返回 HTTP `400`。

成功响应：

```http
HTTP/1.1 202 Accepted
```

```json
{
  "task_id": "7c65d5ac21f4",
  "position": 1,
  "priority": 0,
  "target": {"type": "host"},
  "message": "任务已提交，队列位置 #1"
}
```

`devices` 在真正开始运行、资源分配完成后才会出现在任务状态中，格式为 Linux
设备号 `major:minor`，例如 `<actual-major>:0`；其中 major 是 Worker 本机动态发现
的实际值，调用方不能假设它固定为 `235`。

### 执行目标

#### Host

省略 `target` 时沿用用户 HOME 目录和 Worker 的基础环境；CLI `neubox submit`
会显式传入提交时的工作目录。也可以传入：

```json
{"type": "host", "workdir": "/home/yuxd/project", "env": {"RUN_ID": "trial-1"}}
```

命令通过 `bash -i -c` 执行，会加载目标用户的交互 Shell 环境，工作目录为该用户
的 HOME，除非显式提供 `target.workdir`。工作目录必须是 Worker 节点上存在的
绝对目录；`target.env` 可显式覆盖或补充环境变量。Worker 在启动进程前将其加入
资源沙盒并切换到 `user_id`。

`command` 是完整 Shell 命令，调用方不得把未经处理的外部输入直接拼接进去。
`script` 使用交互式 Bash 执行，保留换行、缩进、注释和 heredoc；即使首行写了
shebang，当前仍由 Bash 解释。`command_argv` 在加载 Bash 环境后直接执行给定
参数数组，不把参数重新拼成 Shell 源码。任务运行时的标准输入是 `/dev/null`；
脚本内部仍可自行使用管道或 heredoc。入口进程或脚本退出后，Worker 清理该
沙盒中的宿主进程和已登记容器，再释放资源。
Worker 在进程管道层合并 stdout 和 stderr，因此 Bash 初始化错误、语法解析错误、
`command not found`、权限错误及程序写入 stderr 的内容都会进入任务日志。Shell
返回非零时任务状态为 `failed`，具体报错读取日志，退出码读取 `result.returncode`。

#### 一次性 Docker 容器

```json
{
  "user_id": "yuxd",
  "command": "python train.py --epochs 10",
  "device_ids": ["0"],
  "cpu": 4,
  "memory": 8,
  "mem_unit": "GB",
  "target": {
    "type": "docker",
    "image": "pytorch/pytorch:2.4.0-cuda12.1-cudnn9-runtime",
    "workdir": "/workspace",
    "user": "1000:1000",
    "env": {
      "RUN_ID": "experiment-42",
      "PYTHONUNBUFFERED": "1"
    },
    "mounts": [
      {"source": "/home/yuxd/project", "target": "/workspace", "read_only": true},
      {"source": "/home/yuxd/runs/42", "target": "/outputs", "read_only": false}
    ]
  }
}
```

`docker` 目标的字段：

| 字段 | 必填 | 含义 |
|---|---:|---|
| `type` | 是 | 固定为 `docker` |
| `image` | 是 | 镜像名，可带 registry / tag / digest |
| `workdir` | 否 | 容器内绝对路径 |
| `user` | 否 | 容器内以哪个用户运行 |
| `env` | 否 | 环境变量对象，最多 128 项 |
| `mounts` | 否 | bind mount 数组；`source` 为 Worker 节点上已存在的绝对路径，`target` 为容器内绝对路径，`read_only` 默认 `true` |

容器任务还有以下要求：

- `user_id` 仍必须是 Worker 宿主机上存在的用户，用作任务和沙盒 owner；
- 必须通过 `device_num` 或 `device_ids` 申请至少一个设备 —— 没有设备的容器拿不到
  任何 NPU 授权，起容器没有意义；
- 容器是一次性的：Worker 用 `docker run` 起、跑完删除。**不支持在已有容器里
  执行**：容器的归属登记必须发生在它第一个 NPU 进程之前，别人已经起好的容器
  没有这个时机，只能拒绝；
- 任务的代码和数据可通过 `mounts` 进入容器，输出要写到可写挂载目录才会在容器
  删除后保留。挂载源必须存在于 Worker 节点或共享文件系统；API 不传输文件；
- `mounts` 由节点上的 rootful Docker 打开宿主路径。Worker API 应只对受信任的
  调用方开放；当前请求中的 `user_id` 不是挂载路径的权限边界；
- `command` 是**参数表**不是 shell 字符串：Worker 把它交给 Docker 时会按 shell
  引用规则拆成 argv（docker-py 的 `split_command`）。要跑多语句或重定向，自己写
  `sh -c '...'`，例如 `"sh -c 'echo hi; sleep 1'"`；直接写裸脚本会被拆成
  `["out=$(", "(", …]` 去 exec，报 `executable file not found`；
- 全部受管设备节点都会挂进容器 —— 限制由 BPF 逐卡判定，不靠 `/dev` 里有没有
  节点，而驱动本身又必须拿到 manager / hdc 才能初始化；
- 容器里不需要任何客户端：Worker 只把沙盒名写成 `sandbox_cgroup` annotation，
  由节点级 OCI runtime hook 在容器 ENTRYPOINT 之前登记 mount namespace。Worker
  自己**不补登记** —— 登记晚了驱动已经按空权限建过 UDA 设备表，补也修不回来；
- cpu/memory 限额落在容器的 docker flag 上，语义是"每个容器一份"，与 Host 目标的
  "整个沙盒合计一份"不同；
- 镜像不存在、Docker 不可用、容器没在 runtime hook 里登记（`docker_runtime_not_registered`）
  等错误出现在异步执行阶段：提交仍可能返回 `202`，随后任务状态变成 `failed`。

### 查询队列

```http
GET /tasks
```

```bash
curl --noproxy '*' -sS "$WORKER/tasks"
```

响应示例：

```json
{
  "queue": [
    {
      "task_id": "7c65d5ac21f4",
      "user_id": "yuxd",
      "command": "python train.py",
      "mode": "command",
      "status": "queued",
      "position": 1,
      "priority": 0,
      "cpu": 4,
      "est_time": 30,
      "eta": 0,
      "mem": "8G",
      "device_num": 1,
      "devices": [],
      "target": {"type": "host"},
      "created_at": 1786740000.25,
      "started_at": null,
      "finished_at": null
    }
  ],
  "total_pending": 1
}
```

`queue` 是**统一队列视图**：命令任务 + 历史 acquire 会话，两类条目都在里面，靠
`kind`（`task` / `acquire`）区分。新的 acquire 已经不能创建；`acquire` 条目
用于查看/收尾旧会话。顺序是"在跑的"（任务的 `running`、历史会话的 `active`）→
"排队中的"（任务的 `queued`、历史会话的 `queued`/`allocating`，两类一起按节点策略
计算 `position`/`eta`）→ 最近结束的（两类各取最近
`NEU_BOX_COMMAND_QUEUE_RECENT` 条，按结束时间倒序合并）。

可用 `?kind=task|acquire`、`?state=<状态>` 过滤。任务条目沿用原来的字段（另加
`kind`/`id`）；acquire 条目没有 `command`/日志/`returncode`，它的字段是
`id`(=request_id)、`status`(会话状态)、`user_id`、`pid`、`device_num`、
`device_ids`、`devices`、`priority`、`sandbox_name`、`code`、`created_at`、
`started_at`(=借出时间)、`finished_at`。消费方按 `kind` 分支渲染即可 ——
以前 acquire 根本不在这个列表里（排队中的会话甚至没有列表接口）。

`queue` 包含所有用户的 running、queued 任务以及最近 completed/failed 任务，不含
日志和退出结果。`total_pending` 统计排队中的 task 和历史 acquire，不包含 running。

`eta` 的单位是分钟，只在 queued 任务上计算；它是前方排队任务 `est_time` 的
简单累加，不包含正在运行任务的剩余时间，因此只能用于展示，不能作为调度保证。

默认 `window` 的排队顺序按 `priority` 降序、`created_at` 升序排列。当前优先级为 0=普通、
1=赶论文，同优先级内按提交时间 FIFO；`position` 保留原有全局数字排位，
`queue_position` 给出 `{ "priority": 1, "rank": 2 }`，其中 rank 从 1 开始，
**任务和历史 acquire 会话一起编号**。新客户端将其显示为
`position: priority 1, rank 2`。

在 `fifo` 和 `preemptive` 下，`priority` 仍回显提交值，`rank` 与 `position` 都是
等待队列中的全局顺序。正在提前执行的任务计入 running，重排后才重新计入 queued。
具体调度规则见[队列行为](#队列行为)。

### 查询单个任务

```http
GET /tasks/<task_id>
```

```bash
curl --noproxy '*' -sS \
  "$WORKER/tasks/7c65d5ac21f4"
```

完成后的响应示例：

```json
{
  "task_id": "7c65d5ac21f4",
  "user_id": "yuxd",
  "command": "python train.py",
  "mode": "command",
  "status": "completed",
  "position": 1,
  "priority": 0,
  "cpu": 4,
  "est_time": 30,
  "eta": null,
  "mem": "8G",
  "device_num": 1,
  "devices": ["<actual-major>:0"],
  "target": {"type": "host"},
  "created_at": 1786740000.25,
  "started_at": 1786740002.1,
  "finished_at": 1786740120.8,
  "timeout_seconds": 3600,
  "effective_timeout_seconds": 3600,
  "execution_started_at": 1786740002.15,
  "deadline_at": 1786743602.15,
  "result": {
    "returncode": 0,
    "timed_out": false,
    "error": null
  }
}
```

任务状态有五种：

| 状态 | 含义 |
|---|---|
| `queued` | 已持久化，等待有可用资源时被调度 |
| `running` | 已分配沙盒并开始执行 |
| `completed` | 进程正常结束且退出码为 `0` |
| `failed` | 非零退出、超时、Docker 错误或沙盒清理失败 |
| `cancelled` | 被用户取消（排队中取消或运行中取消）；记录与日志**保留** |

时间字段是 Unix 时间戳（秒，可能带小数）。任务不存在时返回 HTTP `404`。
标准输出和标准错误不放在此响应中，应通过日志接口读取。
`mode` 为 `command`、`script` 或 `argv`。脚本任务另有 `script` 字段，值为
提交时的原文；argv 任务另有 `command_argv` 数组。两种任务也保留可读的
`command` 展示字段；argv 任务执行时以 `command_argv` 为准。

### 读取任务日志

```http
GET /tasks/<task_id>/log
```

日志在任务运行期间持续写入，可以边运行边读取。

| Query | 含义 |
|---|---|
| 无参数 | 返回当前完整日志的 JSON |
| `tail=N` | 返回末尾 N 字节 |
| `offset=N&limit=M` | 从字节偏移 N 开始，最多读取 M 字节 |
| `raw=1` | 返回 `text/plain`，可与 `tail`、`offset`、`limit` 组合 |

```bash
# 完整 JSON
curl --noproxy '*' -sS \
  "$WORKER/tasks/7c65d5ac21f4/log"

# 末尾 4096 字节纯文本
curl --noproxy '*' -sS \
  "$WORKER/tasks/7c65d5ac21f4/log?tail=4096&raw=1"

# 分段读取
curl --noproxy '*' -sS \
  "$WORKER/tasks/7c65d5ac21f4/log?offset=0&limit=65536"
```

JSON 响应：

```json
{
  "data": "epoch 1...\n",
  "offset": 0,
  "total_size": 123456
}
```

范围参数按字节计算。日志尚未创建时返回空内容和 HTTP `200`；日志接口本身不会
判断任务是否存在，因此查询错误的 `task_id` 也会得到空日志。

### 删除或取消任务（批量兼容入口）

```http
DELETE /tasks
Content-Type: application/json
```

```bash
curl --noproxy '*' -sS \
  -X DELETE \
  -H 'Content-Type: application/json' \
  -d '{"task_ids":["7c65d5ac21f4","1d835e5f721a"]}' \
  "$WORKER/tasks"
```

```json
{
  "deleted": 2,
  "message": "已删除 2 个任务"
}
```

- **queued / running：取消**。终态是 `cancelled`，**记录与日志都保留**（取消是
  历史的一部分，不再"删掉就当没发生"）；running 的任务会异步取消并销毁沙盒；
- **completed / failed / cancelled：删除**记录与对应日志（这才是真正的"删除"）；
- `deleted` 表示本次请求处理的 ID 数量，不应被用来证明每个 ID 原来都存在。

### 取消单个条目（任务或历史 acquire 会话）

```http
DELETE /tasks/<id>?kind=task|acquire
Content-Type: application/json
```

```bash
# 取消一个还在排队的命令任务
curl --noproxy '*' -sS -X DELETE "$WORKER/tasks/7c65d5ac21f4?kind=task"

# 历史 acquire 会话收尾：还没拿到卡就摘出队列，已经拿到卡就就地释放
curl --noproxy '*' -sS -X DELETE \
  -H 'Content-Type: application/json' \
  -d '{"host_pid": 12345}' \
  "$WORKER/tasks/9f0a1b2c3d4e?kind=acquire"
```

`kind` 缺省为 `task`。响应 `{"status": ...}`：

| status | 含义 |
|---|---|
| `cancelled` | 排队中的条目被摘出队列（任务留痕 `cancelled`；会话账本写 `cancelled`），永远不会被执行 |
| `cancelling` | 运行中的任务已发取消信号，终态由执行体落成 `cancelled` |
| `released` | 历史 acquire 已经拿到卡：**在同一个调用里**完成释放（归还借出的进程、收掉长出来的进程与容器、还卡），响应里带 `sandbox_name` |
| `deleted` | 该任务已经是终态，按"删除"处理（记录与日志删除） |

id 既不在队列里也不在运行中 → `404`；`kind` 不是 task/acquire 或 `host_pid`
不是整数 → `400`。重复取消天然幂等（第二次得到 404）。

`host_pid` 只有历史 acquire 会话用得上，而且只在"已经拿到卡"时起作用：旧版
`neubox acquire` 阻塞期间按下 Ctrl-C 的 neubox 可能是被借出去的 shell 的**子
进程**（cgroup 成员身份随 fork 继承），Worker 会先把它搬回父进程的 origin 再销毁
沙盒 —— 否则它会被这次释放的 `cgroup.kill` 一起带走。新客户端不再产生这种会话。

## 队列行为

各 Worker 独立调度。`GET /status` 返回 `scheduler` 对象，例如

```json
{"scheduler": {"policy": "preemptive", "preemptible_tasks": 2, "preempting_tasks": 0}}
```

两个计数分别表示可抢占和正在抢占的任务数。节点策略由管理员在
[配置文件或节点管理页面](configuration.md#节点调度策略)选择。所有策略都允许纯 CPU 任务绕过缺卡的队首。

### FIFO 与抢占式回填

- `fifo` 下设备任务按原始入队顺序启动，队首无法获得全部设备时，后续设备请求等待。
- `preemptive` 在多卡队首等待时允许后续任务提前使用空闲卡。独占任务无需有限时限，
  共享任务仍需有效硬超时。提前执行时只用完全空闲的卡。
  只有回收后足以满足队首时才抢占。正常派发的任务和已转为正常执行的任务不受影响。
- 回填时优先选择 `est_time` 较短的可运行设备任务。同估时按入队顺序，未知估时排在
  有估时的候选之后。估时不改变正常 FIFO 顺序和 `position`，也不保证任务能在抢占前完成。
  回填自动选卡尽量避开队首指定卡。按数量申请的队首需要回收卡时，优先中断累计
  损失卡时最少的组合，详见[抢占式回填](configuration.md#抢占式回填)。
- 此策略下，`GET /tasks` 及 `GET /tasks/<task_id>` 的活动任务附带 `preemptible`
  （可抢占）、`preempting`（正在抢占）和 `preempt_count`（本次 Worker 运行期间已重排次数）。
  正在抢占时仍为 `running`。已中断且确认清理成功后，可观察到 `running → queued → running`。
  跟踪方应继续使用相同的 ID 和日志 offset，直到收到终态。重跑从原始命令开始，
  每次执行独立计算时限。任务在同一 Worker 进程中最多因抢占重排一次。

### 在线管理节点配置

首次启用和生效时机见[节点配置热更新](configuration.md#节点配置热更新)。这些路径即使从本机请求也要求签名。

| 方法 | 路径 | 作用 |
|---|---|---|
| GET | `/admin/config` | 返回 `policy`、`pending_policy`、`idle`、`devices`、`draining`、`protection` |
| PATCH | `/admin/config` | 部分更新，必须带当前 `protection.revision` 作为顶层 `revision` |
| POST | `/admin/config/reset` | 传入 `{"revision":当前版本号}` 以恢复启动配置 |

PATCH 示例（时间单位为秒，物理卡号为数字）：

```json
{"revision":0,"policy":"preemptive","idle":{"timeout_seconds":1800},"protected_devices":[0,1,3]}
```

`protected_devices` 也接受 `"auto"` 或 `"off"`。`idle` 还接受 `warmup_seconds`、
`sample_interval_seconds`、`warning_seconds` 和 `utilization_threshold_percent`。
`protection` 提供 `revision/mode/target/active/pending/error`。成功保存只确认目标已持久化，
应检查 `pending_policy` 和 `protection.pending` 判断是否完全生效。`GET /status` 也提供保护摘要。

Master 在 `X-NeuBox-Time` 填 Unix 秒，`X-NeuBox-Signature` 填 HMAC-SHA256 的十六进制值。
签名输入为大写方法、路径、时间戳三行（每行以 LF 结束），再拼接原始请求体字节，GET 请求体为空。
超出 60 秒、未启用或签名错误返回 403。参数错误或版本冲突返回 400，需重新获取配置再提交。
签名不提供传输加密。不要将 Worker 直接暴露到公网。

### 默认 window 策略

- 高优先级先找可运行条目；若仍在等待设备，其所需设备会为它保留。普通任务可用
  不相交的设备；纯 CPU 任务仍可运行。已有任务不会被抢占。
- 默认调度是有界试探窗口：队首能放下就正常执行；队首被卡住时，只从运行中任务的
  有限硬超时推导最早的保守释放时间 T，或使用固定初值 W0 的试探窗口。候选任务必须
  自带有限 `timeout`，且 `timeout + 配置余量` 能在 T/窗口内完成；没有 `timeout` 的
  候选不会被试探性放入，但可以作为 FIFO 队首正常开始。
- 无有限 T 时窗口初值 5 分钟，只在窗口到期时按 1.5 倍增长，上限 20 分钟；上限后
  继续使用固定 20 分钟窗口。窗口不会因为派发、轮询、提前完成或新任务到达而滑动。
- 运行中但尚未收到"执行真正开始"回调的任务按**未知占用**处理，不发布猜测的有限
  释放时间；只有实际执行起点 + 生效超时 + 清理余量才用于 T。
- 候选准入用派发时刻 + 生效超时 + 配置余量做规划。余量用于覆盖安装/清理；若实际
  启动超过余量，候选的真实截止可能晚于预测窗口。调度器看到真实执行起点后会停止
  把更早的猜测当作有限 T，但不能撤销已经发生的准入。因此窗口宽度不是硬性完成保证；
  运维应把余量配置得高于正常最坏启动时间。
- 队首需要至少 2 张设备且被阻塞时，如果有后续设备候选会使队首预计等待超过当前
  插队预算/安全窗口（候选无法在 T/窗口内完成、没有有限硬超时，或后来运行者使
  等待超出当前安全窗口），调度器进入排空状态。排空状态禁止所有新的设备任务，
  无论 exclusive 还是 shared；纯 CPU 任务仍可调度。已有任务继续运行，shared
  任务依靠硬超时退出。只有队首多卡任务获得所需设备并启动、队首变化或队列清空
  后才解除排空。这个规则防止持续试探把老队首饿死；上限是**试探窗口宽度**，不是
  单个任务 FIFO 实际等待时间的保证。
- shared 任务与 shared 任务可共用调度层的共享资源计数，但 exclusive 与 shared
  不能共用同一张物理卡；显式设备、外部占用未知、纯 CPU 任务和高优先级保留语义
  不变；纯 CPU 任务即使不申请卡也遵守自己的执行超时（如果提供）。
- 调度窗口参数见[配置](configuration.md)中的 `NEU_BOX_SCHED_WINDOW_*`。

### 所有策略的状态恢复

- queued 和 running 状态持久化在 Worker SQLite 中。
- Worker 重启后，queued 任务重新入队；重启前处于 running 的任务标记为
  `failed`，错误信息为 Worker 可能在执行过程中重启。
- 完成记录和队列返回数量分别受 `NEU_BOX_COMMAND_MAX_COMPLETED`、
  `NEU_BOX_COMMAND_QUEUE_RECENT` 控制。

## 节点状态 API

### 服务信息

```http
GET /
```

```json
{"service":"neuboxd","version":"0.5.0"}
```

### 健康检查

```http
GET /healthz
```

```json
{
  "status": "ok",
  "role": "worker",
  "api_version": 2,
  "version": "0.5.0",
  "schema_version": 10
}
```

`200` 只表示 HTTP 服务和数据库 schema 已就绪，不表示一定有空闲设备。

### 资源状态

```http
GET /status
```

```json
{
  "status": "online",
  "total_cpu": 192,
  "idle_cpu": 98.7,
  "total_mem": 1080688844800,
  "idle_mem": 1030851747840,
  "total_devices": 8,
  "idle_devices": 7,
  "dev_status": {"0": 1, "1": 0},
  "active_sandboxes": 1,
  "maintenance": {
    "pending_tasks": 0,
    "pending_acquires": 0,
    "running_tasks": 1,
    "running_acquires": 0,
    "running_total": 1,
    "running": 1,
    "dispatching": 0,
    "maintenance_errors": {},
    "pause_in_progress": false,
    "paused": false,
    "allocations_in_flight": 0,
    "sandbox_lifecycle": {
      "active": 1,
      "creating": 0,
      "destroying": 0,
      "residuals": []
    },
    "quiet": false
  },
  "device_telemetry": {
    "available": true,
    "reason": null,
    "vendor": "nvidia",
    "collected_at": 1786740000.5,
    "age_seconds": 0.2,
    "stale": false,
    "reservations_known": true,
    "protected_pool_known": true,
    "protected_devices": [0, 1],
    "devices": [
      {
        "minor": 0,
        "path": "/dev/nvidia0",
        "device": "195:0",
        "vendor": "nvidia",
        "pci_bus_id": "3b:00.0",
        "uuid": "GPU-...",
        "numa_node": 0,
        "protected": true,
        "protected_idle": false,
        "npu_id": null,
        "chip_id": null,
        "vendor_visible": true,
        "busy": true,
        "scheduler_free": false,
        "memory_total_mb": 24576,
        "memory_used_mb": 1024,
        "memory_used_percent": 4.2,
        "utilization_percent": 37,
        "metrics_available": true,
        "mapping_certain": true,
        "identity_ambiguous": false,
        "processes_known": true,
        "processes_coverage": "compute",
        "processes": [
          {"pid": 1234, "uid": 1000, "user": "alice", "name": "python",
           "alive": true, "memory_mb": 512}
        ],
        "users": ["alice"],
        "reservations": [
          {"sandbox": "sbx_alice_task-1.slice", "owner": "alice",
           "kind": "task", "task_id": "task-1", "created_at": 1786739000.1,
           "devices": ["195:0"]}
        ],
        "reservations_known": true
      }
    ]
  },
  "api_version": 2
}
```

内存单位是字节；`idle_cpu` 是百分比；`dev_status` 中 `0` 表示空闲，`1` 表示
忙碌，JSON 对象中的设备号键为字符串。

`dev_status` 现在是**展示口径**：由缓存的 `device_telemetry` 加当次数据库分配记录
派生。厂商脚本失败、缓存过期/未知或预留读不到时，对应卡一律报 `1`（忙），保持
原有整数字段形状。真正的分配准入仍在调度器内部每次干净重采
`devices.external_busy()`；`device_telemetry`/`dev_status` 的缓存不会放松准入。
因此 `idle_devices` 适合展示和选卡提示，不应作为调度正确性的唯一证据。

`device_telemetry` 是附加的可选字段，旧客户端可以忽略：

- `memory_used_mb / memory_total_mb / memory_used_percent` 是显存占用，
  与 `utilization_percent`（NVIDIA `utilization.gpu` / 昇腾 `AICore%`）是两件事；
  任一字段未知时为 `null`，不会用 `0` 或“空闲”代替。越界/错位数据也按未知处理。
- `busy` 是厂商侧忙闲，`scheduler_free` 还叠加 NeuBox 预留；二者都不确定时为 `null`。
  `reservations` 是 NeuBox 沙盒/任务预留人，`processes` 是宿主机实际进程，
  `users` 只是进程里能解析出的 Linux 账户，三者不合并。
- `numa_node` 是通用 sysfs（缺失时可用厂商 `pci_bus_id` fallback）解析出的真实
  NUMA 节点；未知或 `-1` 为 `null`，不会被当成节点 0。
- `protected` 表示这张卡属于当前已生效的保护池；
  `protected_idle` 区分“保护池空闲卡”（true）与“保护池但已分配/忙”（false），
  未知为 `null`。池成员身份本身不是占用，不减少 `idle_devices`，也不改变
  `scheduler_free`。顶层 `protected_devices` / `protected_pool_known` 给出配置
  清单与是否读取成功；旧 Worker 不返回这些字段。
- 进程账户/名称来自 `/proc/<pid>/status` 的真实 UID；PID 已退出或不可读时保留
  `pid`，`alive=false` 或 `user/name=null`。不采集完整命令行或环境变量。
- `processes_known=false` 表示进程表未查询/查询失败/卡被隔离，**不表示没有用户**；
  `processes_coverage` 说明覆盖范围：NVIDIA 是 `compute`（NVML 计算进程表，不含
  纯图形进程），昇腾是 `svm`（DCMI `dcmi_get_device_resource_info` 的 SVM 业务
  进程，最多 32 条、宿主机 PID；不是所有 open-fd 的通用证明）。昇腾进程只保留
  旧 PID/`chip_id` 字段，不把 SVM 字节口径的 `proc_mem_usage` 当作 `memory_mb`。
- `mapping_certain=false`（例如昇腾多芯片共用 Bus-Id、BDF 重复/冲突、缺物理
  设备节点）或 `identity_ambiguous=true`（重复/矛盾 ID）时，该行的显存/进程/忙闲
  不参与可信读数，页面会提示卡号映射待确认。
- 昇腾明细以显式物理 `minor` 为准，`npu_id` 与之一致；厂商 card/device ID 是
  附加元数据（如 `vendor_card_id`/`vendor_device_id`），不拿来冒充 `/dev`
  minor。NVIDIA 同样使用 NVML/驱动返回的物理 minor，不假设枚举序号等于 minor。
- `memory_total_mb`/`memory_used_mb` 对 NVIDIA 是 framebuffer，对昇腾只表示 HBM；
  不累加其它显存域，也不以其它显存域作为 HBM 缺失时的回退。新增的
  `memory_regions` 只列实际查询的厂商显存域（可选字段）。
- 直连采集器的明细还附带可选 `collected_at`、`provenance`、`diagnostics` 和每卡
  `field_status`（值、状态、原因、来源符号与时间戳）；未知/不支持/权限不足/部分
  数据是显式 `null`/未知并保守报忙，不把未知写成 0。旧 Worker/客户端忽略这些
  附加字段即可。

### 设备明细

```http
GET /devices
GET /devices?refresh=1
```

返回与上面 `device_telemetry` 相同的对象。默认读缓存（TTL 8 秒，单飞采集，脚本
单次上限由 `NEU_BOX_TELEMETRY_SCRIPT_TIMEOUT` 配置，范围为 1–30 秒；NVIDIA
profile 为 10 秒，Ascend 为 3 秒），不会每个 HTTP 请求都启动厂商工具；`refresh=1` 供管理员/CLI 显式
同步刷新。`collected_at` 是 Unix 秒，`age_seconds`/`stale` 给出新鲜度。

设备脚本默认只输出旧的 `total/idle/busy_ids`（分配路径每次仍干净重采，且不多跑
NVIDIA 进程查询）。遥测采集时通过环境变量 `NEU_BOX_DEVICE_INFO_DETAILS=1` 请求
明细，argv 始终只有脚本路径；分配路径显式设 `0`，不会被父进程环境意外打开。
随包脚本是调用 `/usr/libexec/neu-box/neu-box-telemetry` 的薄包装，也支持手动
`--details`；采集器通过 dlopen 只读查询宿主机 NVML/DCMI，不调用
`nvidia-smi`/`npu-smi`，没有文本/CSV/XML 解析回退。只接受无参数调用的旧自定义
脚本可以忽略该环境变量：此时 `devices` 明细为空、每卡指标显示 Unknown，但旧
`total/idle/busy_ids` 仍可用于展示与状态计数，分配不受影响。

`maintenance` 是队列的维护快照：`pending_*` / `running_*` 分别是排队中和运行中
的任务与 acquire 数量，`dispatching` 是正在调度中的请求数，`sandbox_lifecycle`
按数据库状态统计沙盒数量，`residuals` 是数据库或 cgroup 里还看得见的沙盒名。

`active_sandboxes` 来自原生 sandbox CLI 的 `list` 输出；查询失败时当前实现返回
`0`，因此它只适合状态展示，不能单独作为部署或升级时的隔离层验收依据。

### 维护暂停

```http
POST /maintenance/pause
GET /maintenance
POST /maintenance/resume
```

pause/resume 只接受 loopback 请求，只设置暂停状态并返回，不等待任务结束，也不
停服、备份或清理 BPF。pause 不清空 tasks 的 pending 队列，不中断已经运行的任务，
但会取消仍在排队的历史 acquire 会话（以 `worker_paused` 失败结束）；
`POST /tasks` 在暂停时拒绝新建请求并返回 `503 worker_paused`。已移除的
`POST /sandbox/acquire` 始终返回 `410 interactive_terminal_removed`。
显式调用过 `POST /maintenance/pause` 后，`POST /maintenance/resume` 返回
`409 maintenance_in_progress`，直到 Worker 重启。

`quiet=true` 表示 Worker 已暂停，且没有运行任务、分配或调度中的请求，也没有
DB/cgroup/native state 残留沙盒；pending 任务不参与该判断。查询生命周期失败时
`quiet` 保持 `false`。全局 BPF 程序及 pins 不参与 `quiet` 判断，升级前仍需清理。

暂停标记持久化在数据库路径加 `.paused` 的文件中，Worker 重启后仍保持暂停，
resume 删除该标记并恢复调度。直接以 root 调用 `neubox node sandbox create`
属于管理操作，不经过 Worker 的 pause 闸门。

安装后的 `neubox node pause` 在调用暂停接口后，还会等待 `quiet=true`、备份数据库
及配置、执行 BPF cleanup，全部成功后才停服，供 RPM 升级使用。这些动作由本机
`neubox node` 驱动；`/maintenance` 接口本身只是 Worker 上的暂停开关，不是远程
管理员入口。等待超时、备份或 cleanup
失败时，Worker 保持在线且暂停。该命令默认无限等待，可用 `--timeout <秒>` 限时，
不自动杀任务。完成后用 `neubox node setup` 启动新版 Worker；setup 在健康检查
通过后调用 resume。健康检查比对 `status`、`role`、`api_version` 与 schema 版本，
业务版本字符串不同不影响通过。`neubox node resume` 本身不启动服务。

日常升级不需要逐条执行这些命令：`neubox node update <package.rpm>` 会按
暂停 → 安装或重装 → 新程序 setup + 健康检查 的顺序完成。

## 沙盒诊断与历史清理 API

新的持卡工作只能提交 `POST /tasks`。下面这些接口不再创建终端授权：
`POST /sandbox/acquire` 与 `POST /sandbox/join` 固定返回
`410 interactive_terminal_removed`；`GET /sandbox/acquire/<acquire_id>`、
`GET /sandbox/status`、`GET /sandbox/list` 只读；`POST /sandbox/release`
只释放已有沙盒，供历史会话和任务清理使用。

### 已移除：申请终端沙盒与加入沙盒

```http
POST /sandbox/acquire
POST /sandbox/join
```

两个入口在解析请求体之前就拒绝，任何负载（包括畸形 JSON）都返回 HTTP `410`：

```json
{
  "code": "interactive_terminal_removed",
  "error": "交互终端沙盒入口已移除……请在 Worker 节点提交命令任务：neubox submit ..."
}
```

它们不会写入队列、创建沙盒、修改 cgroup/BPF 或搬动 PID。旧客户端和 WebUI 应改为
`POST /tasks`；本仓库不提供替代的交互式终端 API。

历史 acquire 申请仍可用 `GET /sandbox/acquire/<acquire_id>` 查询；查询完成时会消费
一次内存结果，但不会创建新授权。没有历史记录的 ID 返回 `404`。

### 释放已有沙盒

```http
POST /sandbox/release
```

```json
{"sandbox_name":"sbx_yuxd_45678.slice"}
```

`release` 只接收沙盒名，销毁整个沙盒：归还历史 acquire 借出去的那个终端（若有
origin 记录）、收掉沙盒里长出来的进程，并**停掉**挂靠的容器（撤登记 → `docker stop` → 等容器真的退出 →
放 pin）。**只停不删** —— 删容器会连可写层一起销毁，用户可能还要 commit / cp
出来；容器留着，下次 `docker start` 重新走 hook，登记被拒就起不来。是否涉及容器
由 Worker 在内部判断，调用方不需要报容器。

历史 acquire 会话在 Worker 侧有一份**账本**（`sessions` 表）：`queued` → `allocating`
→ `active` → `released`，旁路 `cancelled`（客户端取消 / 停机维护批量取消）与
`failed`（校验或 join 失败，`code` 说明原因）。中间态照记，但**运行时逻辑不依赖
它** —— 调度看的是内存队列与沙盒的实际状态；进程异常退出后只做"修表"：把没有
终态的行标成 `interrupted`（不重建请求、不重跑校验），而 `active` 且沙盒仍在的
会话保持原样并在启动时重新装载为"运行中的 acquire"。账本可以用
`GET /tasks?kind=acquire` 查询（含历史）。

可选的 `host_pid` 是**调用方自己的 PID**（`{"sandbox_name":"…","host_pid":45678}`）：
调用方可能是旧版被借出去的那个 shell 的**子进程**（cgroup 成员身份随 fork
继承），而销毁的最后一步是 `cgroup.kill` —— 不先把它搬出去，它会跟着自己这次
release 一起被杀（表现为 `zsh: killed`、退出码 137）。
给了 `host_pid` 时 Worker 会在销毁前把它搬回**它父进程的 origin**（也就是被借
进程原来的 cgroup），只搬它自己：它的子树与"沙盒里长出来的进程"照旧随沙盒
一起收掉。搬不动（不在本沙盒、父进程没有 origin）不算错误，不影响 release
本身的语义。

### 登记容器归属（runtime hook 专用）

```http
POST /container/register
```

```json
{
  "container_id": "5f1c…",
  "host_pid": 1316,
  "sandbox_cgroup": "sbx_yuxd_12345.slice",
  "container_cgroup": "/system.slice/docker-5f1c….scope",
  "mount_namespace": 4026533001
}
```

这个端点**不是给用户调的**：调用方是节点上的 OCI runtime hook（`neu-box-hook`），
它在容器 ENTRYPOINT 之前把可信的运行时身份交上来，Worker 才是唯一写 BPF map 和
数据库的一方。沙盒名来自 Docker 的 `sandbox_cgroup` annotation，而容器侧的
annotation 由谁写、怎么走，见 `docs/container-registration.md`；**本节是接口的
准**（字段、状态码、错误码），那份文档讲 Worker 侧的流程，不复述这里的表。

容器只报身份，不报归属：cgroup 路径、mount namespace 和 init host PID 都由
Worker 自己读 `/proc/<pid>` 解析（**不查 Docker API** —— hook 跑在 Docker 的
create 路径里，从那里调 Docker 会重入授权插件）。`container_cgroup` /
`mount_namespace` 只做交叉验证，与 Worker 读到的不一致返回 `409`；与宿主机共用
mount namespace 的 PID 一律拒绝，否则等于把整机登记成受托方。

容器不持有授权，只是**受托方**：它借的是它挂上的那个沙盒那一份。归属从两个地方
来，**start 借条优先**：

1. 这个 `container_id` 有一张没过期的借条（`neubox docker start` 存的，见下一节）
   → 按借条里的沙盒登记，annotation 只当没看见；
2. 否则按 `sandbox_cgroup` annotation 解析沙盒名。

借条只在属主一致时生效：借条的属主取自它存的沙盒名 `sbx_<属主>_<id>.slice`，
必须和 annotation 里的属主相同 —— 别人的容器借不走你的沙盒。借条是一次性的，
hook 先认领，完整登记成功后才将状态标为 `consumed`。认领中的重复登记返回
`409 start_intent_busy`；若同一容器有其他属主尚未确认的借条，则返回
`409 start_intent_owner_mismatch`。两者都不能悄悄回退到旧 annotation。

同一个 mount namespace 已经登记在**别的 container_id** 下时返回 `409`；如果是
**同一个容器**重复登记（例如 hook 重试），
以既有绑定为准、幂等返回，不跟着这次报上来的沙盒改 —— 否则按借条改绑过的容器
可能被旧 annotation 搬走授权。`docker exec` 不走归属登记 hook。成功返回 HTTP `201`：

```json
{
  "sandbox_name": "sbx_yuxd_12345.slice",
  "container_id": "5f1c…",
  "mount_namespace": 4026533001,
  "container_cgroup": "/system.slice/docker-5f1c….scope",
  "status": "registered"
}
```

同一身份重复登记是幂等的（hook 可能重试）：返回 HTTP `200` 和
`"status":"already_registered"`，不会重复写入。登记必须发生在容器里第一个 NPU
进程之前 —— 驱动在第一次初始化时按当时权限建 UDA 设备表并按 mount namespace
缓存复用，登记晚了会建出一张空表且事后无法修复。注销不设端点：容器退出由 Worker
的 pidfd 监听即时发现，沙盒销毁时也会一并停掉它名下的容器（不删，可写层留给
用户；见 [`isolation.md`](isolation.md)）。

错误响应：

| 状态 | `code` | 含义 |
|---:|---|---|
| `400` | — | `container_id` / `host_pid` / `sandbox_cgroup` 缺失或非法 |
| `404` | `sandbox_not_found` | 沙盒名不是数据库里的精确沙盒名；hook 拒绝本次受管启动 |
| `409` | `sandbox_not_active` | 沙盒正在销毁或借条对应的沙盒已不可用；hook 拒绝本次受管启动 |
| `409` | `start_intent_busy` | 该容器的借条正在被另一次登记处理 |
| `409` | `start_intent_owner_mismatch` | 同一容器有其他属主尚未确认的借条，拒绝沿用旧 annotation |
| `409` | `start_intent_changed` | 登记期间借条失效或被另一次启动替换 |
| `500` | `start_intent_rollback_failed` | 借条失效后无法确认本次新登记已撤销，须检查授权记录 |
| `409` | `docker_container_registered_elsewhere` | 该 mount namespace 已登记给另一个容器 |
| `409` | `docker_container_same_mount_namespace` | PID 与宿主机共用 mount namespace |
| `409` | `runtime_identity_changed` | hook 报的 cgroup / mnt ns 与 Worker 读到的不一致 |
| `409` | `docker_container_pid_invalid` | PID 不存在或已退出 |

hook 只在 Worker 完成登记并返回 2xx 后放行。**任何非 2xx（包括沙盒不存在、
正在销毁、超时、连不上或身份冲突）**都让 hook 退非 0，使 `runc create` 失败，
容器不执行 ENTRYPOINT。已释放沙盒上的旧容器仍然保留可写层；要借新沙盒的卡，
需从新沙盒中使用 `neubox docker start`，不能直接原生 `docker start`。

### 登记 / 查询 start 借条（`neubox docker start/restart`）

```http
POST /container/intent
GET  /container/intent?container_id=<64 位十六进制>&username=<用户>&pid=<宿主机 PID>
```

```json
// POST 请求体
{
  "username": "yuxd",
  "pid": 1443967,
  "container_id": "79c7c22eb5c7…"
}
```

用途只有一个：`docker start` 带不了 annotation、也看不到调用方，所以由
`neubox docker start` 在真 start **之前**声明"把我在的这个沙盒借给这个容器"，
hook 随后报上来的 register 认领它。**借条不是给用户直接调的**，它是那一个子命令
的后半截；字段、状态码以本节为准，流程与边界见
[`container-registration.md`](container-registration.md)「start 借条」。

借条按 `(container_id, 属主)` 存，一次性、10 秒过期。同一容器已有未完成或尚未
被原 CLI 确认的借条时，新的 POST 会被拒绝。沙盒名由 Worker 从 `pid`
自己反查（`/proc/<pid>/cgroup`），并校验 `pid` 的属主、沙盒属主都等于
`username` —— 客户端说不出一个不属于自己的沙盒名。POST 成功返回 HTTP `200`：

```json
{
  "container_id": "79c7c22eb5c7…",
  "sandbox_name": "sbx_yuxd_1443967.slice",
  "owner": "yuxd",
  "state": "pending",
  "expires_in": 10.0
}
```

POST 的错误响应：

| 状态 | `code` | 含义 |
|---:|---|---|
| `400` | — | `username` / `container_id` / `pid` 缺失或非法（容器 ID 必须 64 位十六进制） |
| `409` | `pid_owner_mismatch` | PID 不属于该用户或进程不存在 |
| `409` | `not_in_sandbox` | PID 不在任何沙盒里，没有可借的东西 |
| `409` | `sandbox_owner_mismatch` | PID 所在的沙盒不是该用户的 |
| `409` | `sandbox_not_active` | 沙盒正在销毁 |
| `409` | `start_intent_busy` | 同一容器已有待启动、登记中或尚未由原 CLI 确认的借条 |
| `409` | `container_still_bound` | 容器仍在运行并持有已有沙盒登记 |
| `409` | `container_binding_unknown` | 无法确认已有登记是否仍存活；为避免误借卡而拒绝 |

GET 返回同一形状，`state` 为 `pending`（未登记完成，包括已认领但登记仍在进行）、
`consumed`（完整登记成功）或 `null`（没有借条 / 已过期）。同一个字段校验照做，
所以查询也要带 `pid`。借条只有在完整登记成功后才变为 `consumed`；借出它的
CLI 用原来的 `pid` 查询到这个状态时，Worker 将其标为已确认。此后容器退出且
旧登记不再存活，才能再次借卡。`neubox docker start` 启动后轮询它，仅在
`consumed` 且返回的沙盒与本次预期一致时确认借卡成功；否则返回非零并尝试停止容器。

### 查询沙盒

宿主进程可用 `GET /sandbox/status?pid=<host-pid>` 查询；容器内使用私有 PID
namespace 时，应传已登记的 `GET /sandbox/status?container=<container-id>`，Worker
按容器登记记录返回所属 sandbox。CLI `neubox docker status <name-or-id>` 先用
`docker inspect` 把名称解析成完整 ID。两种形式均返回：

```json
{"sandbox_name": "sbx_yuxd_45678.slice", "sandbox": {...}}
```

```http
GET /sandbox/list
GET /sandbox/list?username=yuxd
```

```json
{
  "sandboxes": [
    {
      "name": "sbx_yuxd_45678.slice",
      "owner": "yuxd",
      "cpu": 4,
      "mem": "8G",
      "devices": ["<actual-major>:0"],
      "created_at": 1786740000.25,
      "pids": [45678],
      "state": "ACTIVE"
    }
  ]
}
```

`username` 只过滤返回列表（比对沙盒名的 owner 段），不改变返回内容。沙盒列表来自
Worker SQLite 记录；查询接口不会自动删除记录。

## HTTP 状态码与错误格式

普通错误：

```json
{"error":"user_id 不能为空"}
```

沙盒和容器登记相关的错误还可能包含机器可读的 `code`：

```json
{
  "error": "无法完整扫描或清理 sandbox sbx_yuxd_12345.slice 的 Docker 容器",
  "code": "docker_container_cleanup_failed"
}
```

| 状态码 | 含义 |
|---:|---|
| `200` | 查询、释放或删除成功 |
| `201` | 容器归属登记成功（或历史 acquire 结果） |
| `202` | 命令任务成功入队（或历史 acquire 仍在排队） |
| `400` | JSON 字段缺失、类型错误或目标参数不合法 |
| `403` | 任务执行用户不合法，或维护接口非本机访问 |
| `404` | 任务不存在，或沙盒名对不上（`sandbox_not_found`） |
| `409` | 沙盒正在销毁、容器身份冲突或历史会话状态冲突 |
| `410` | 交互终端入口已移除（`interactive_terminal_removed`） |
| `500` | cgroup、日志读取或沙盒销毁失败 |
| `503` | Worker 处于暂停维护，或 Docker 服务不可用 |

对于 `POST /tasks`，HTTP `202` 只代表成功入队。执行阶段的非零退出码、超时、
Docker 错误和清理错误都通过任务的 `status=failed`、`result.returncode` 和
`result.error` 报告。

## Rust 接入示例

[可编译示例](../crates/client/examples/submit.rs) 使用工作区内的 `ureq` 和
`serde_json`。它禁用环境代理，向指定 Worker 提交一个零卡任务，保存返回的
`task_id`，定期查询状态，最后读取原始日志。以下命令会在目标节点实际运行
一次 `/usr/bin/printf`。请选择节点上已存在的非 root 用户。

```bash
cargo run --locked -p neubox-client --example submit -- http://127.0.0.1:59075 "$USER"
```

轮询次数用尽时客户端退出，已提交的任务仍由 Worker 管理。可以用输出的
`task_id` 查询它。单次 HTTP 请求的超时与 Worker 执行时限互相独立。

生产接入还应持久化 Worker 地址、`task_id`、业务任务 ID 的对应关系，并为查询请求
增加有限重试和退避。当前 API 没有服务端业务幂等键，业务系统应在自身数据库中
避免重复提交。

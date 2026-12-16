# Neu Box CLI (neubox)

Neu Box 的命令任务与设备沙盒客户端。Rust 命令行程序，
**直连 Worker**（不经过 WebUI）。与 Worker 和 OCI runtime 同仓，由同一个
`neubox` 包交付（RPM 或 DEB）：装出的用户程序只有 `neuboxd` 和 `neubox` 两个。

`neubox` 有两大类用途：面向 Worker 的日常操作（`submit`/`list`/`wait`/
`check`/`docker` 等，走 `NEU_BOX_URL`），以及只作用于**本机**的 `neubox node ...`
维护命令（见下文）。客户端也能独立安装，用于远程节点上不装 Worker 的操作。
持卡工作统一使用 `submit`；面向终端的 `shell` / `acquire` / `join` / `status` /
`release` 入口已经移除，不会再为终端或任意 PID 创建或加入沙盒。

## 查看本机命令参考

`neubox --help` 直接显示完整帮助，包含命令别名、参数组合、默认值、输出格式和示例。
直接运行 `neubox`、`neubox help`、`neubox -h` 或旧的 `neubox help verbose` 也能读取这份说明。
只查本机维护命令时用 `neubox node --help`。这些帮助入口无需连接 Worker。

自动化调用可以先运行以下只读命令。将 `--json` 放在子命令前，检查退出码后再解析标准输出。

```bash
neubox --help
neubox --json version
neubox --json check
neubox --json devices
neubox --json tasks --user "$USER" --status running --topk 10 --no-command
```

## 命令

```
neubox submit [选项...] -- CMD 异步提交命令任务
neubox submit [选项...] --script FILE|-
                               提交脚本快照（- 从标准输入读取）
neubox cancel <id> [--kind task|acquire]
                               取消任务；--kind acquire 只用于历史会话收尾
neubox docker run DOCKER_ARGS 透传 docker run，自动补沙盒 annotation
neubox docker start 容器 [参数] 启动停止容器并借当前任务沙盒；-a 等原程序结束
neubox docker restart 容器    停止运行中容器并借当前任务沙盒重新启动
neubox docker status 容器     查询 Docker 状态与 Worker 当前授权
neubox docker exec 容器       报错并提示使用原生 docker exec
neubox devices                 每张卡的显存/利用率/实际用户/NeuBox 预留
neubox list                    所有用户的活跃任务、历史申请和沙盒
neubox list --history          加入近 2h 的结束记录
neubox list --since 4h         自定义结束记录时间窗
neubox list --sandboxes        只查看沙盒
neubox tasks                   list 的别名
neubox tasks -u USER --status running -k 10 --no-command
                               按用户、状态和条数筛选，省略 command 字段
neubox tasks --command REGEX   按命令正则筛选
neubox --json tasks --task-id ID --health
                               任务结果与日志末尾 1500 字节
neubox {result|log} TASK_ID    结果快照 / 完整日志
neubox wait TASK_ID [ID...]    增量跟踪日志并等待任务结束
neubox check                   检查 worker 可达性与 API 版本兼容性
neubox node <action>           本机节点维护（只管理这台机器）
neubox [--json] version        展示版本 + api_version + capabilities
neubox help                    完整命令参考与示例
neubox help node               本机节点维护命令
```

## 本机节点维护：`neubox node`

`node` 下的所有动作都只作用于运行命令的这台机器：它们**不读** `NEU_BOX_URL`，
`node status` 的健康检查只连本机 `worker.env` 里 `NEU_BOX_PORT` 对应的 loopback
地址。需要 root 的动作请自己加 `sudo`；客户端**不会**自动提权，缺少节点组件或
权限时直接报清楚错误。

目前只有 `node status` 支持 `--json`。其他 `node` 动作的输出来自子进程，没有
机器可读协议，因此带 `--json` 时会明确拒绝（退出码 2），不会输出看似 JSON 的
半成品。

```
neubox node status                  组件路径、服务状态、维护模式、健康摘要
neubox node setup [--timeout N] [--real-runc PATH] [--restart-docker]
                                    配置 runtime 与 Docker、迁移数据库、启动 Worker
neubox node pause [--timeout N]     排空任务、备份数据、清理设备后停服
neubox node resume                  恢复仍在运行 Worker 的调度
neubox node db <status|migrate|check>
neubox node db backup [--output-dir DIR]
neubox node db restore --input FILE [--output-dir DIR]
neubox node sandbox <参数...>        native sandbox 管理命令
neubox node test [验收参数...]   部署后实机验收套件
neubox node update [--timeout N] [--skip-pause] <package.rpm|deb>
                                    暂停 → 安装或重装 → setup 并健康检查
```

`node` 的 `--config PATH` 可写在动作前后。配置路径依次取显式参数、
`NEU_BOX_CONFIG`、`/etc/neu-box/worker.env`。缺值会报用法错误且不执行任何动作。
`setup --real-runc PATH` 指定实际的 runc 路径。`--restart-docker` 允许在需要时
重启 Docker，可能中断现有容器。维护命令的 `--timeout` 以整数秒为单位。
客户端转发维护命令时保留参数、环境、TTY、退出码和信号。

实现方式：这些动作由 `neuboxd` 随包发布的隐藏维护模式
（`neuboxd --config CFG __node_maintenance__ <action> ...`）执行。它是一次性短
进程：不启动后台服务，也不提供远程管理员 API。`neuboxd` 作为 systemd 服务时
仍然只跑 `serve`。

### 日常升级

```bash
sudo neubox node update ./neubox-<profile>-latest.<arch>.rpm
```

`node update` 在客户端里编排。开始前先做**不改状态的预检**（安装包、架构、
`dnf`/`rpm` 或 `dpkg-deb`/`dpkg-query`/`apt-get`、节点组件），任何一项不满足
都会在停服之前失败，不会白白停掉 Worker。`.rpm` 仍走 RPM 后端，`.deb` 走
Debian 后端；旧 `/opt` 部署没有包记录，会在停服前明确拒绝并指向一次性迁移。
之后顺序固定：

1. 暂停旧 Worker（排空、备份、清理设备、停服）。内嵌维护是否可用由只读探测
   决定，只有旧版确实不支持时才用旧私有入口；真正的 pause 失败（超时、取消、
   权限）直接保留退出码，不重试、不回退；
2. 安装用户指定的本地包 —— 已装的 NVR 与包完全相同时用 `dnf reinstall`，
   DEB 同版本用 `apt-get install --reinstall`，否则用 `dnf install` /
   `apt-get install --allow-downgrades`（不要用通配符，避免一次传入多个包）；
3. 用 `rpm -q` 确认装上的正是用户给的那个包，包管理器"成功却没换文件"会失败；
4. 用**新程序**的维护模式 `setup` 并做健康检查。

客户端等待旧版 `neuboxd __node_maintenance__ pause` 成功退出后再替换包。
`setup` 若因 Docker 待重启而保持
暂停，命令以非 0 退出并提示重启 Docker 后执行 `neubox node resume`，不会假报已
就绪。

首次安装时 `neubox` 还不存在，用 `dnf install` / `apt-get install` 装 `neubox`，再用
`neubox node setup` 启动。

资源选项用于 `submit`：

| 选项 | 说明 |
|---|---|
| `--device 1` | 指定一张卡，可重复 |
| `--devices 1,3` | 指定卡号（与 --device-num 互斥） |
| `--device-num 2` | 自动分配卡数量；不指定任何设备选项时默认 1，`--device-num 0` 表示不申请卡 |
| `--cpu 4` / `--mem 8` | 宿主沙盒资源上限，0 = 不限 |

未指定任何设备选项（`--device`/`--devices`/`--device-num`）时，设备数默认为 1；
显式传 `--device-num 0` 表示不申请设备。

命令任务统一使用 `submit`，其专属选项为：

| 选项 | 说明 |
|---|---|
| `--priority 1` | Worker 只接受普通优先级 `0`（默认）和高优先级 `1`。高优先级不会抢占已运行任务 |
| `--timeout 30m` | 可选任务级执行时限（如 `30m`/`90s`）。到点是硬截止：强制杀死整个任务进程树和本任务容器，**未保存结果/检查点可能丢失**；请预留时间并主动保存检查点。排队时间不计入；省略不设用户时限，但仍受节点 `NEU_BOX_COMMAND_TIMEOUT` 上限和独立的持卡任务空闲回收策略（默认 900 秒连续低利用率）约束。显式有限时限可在资源窗口允许时让后续任务回填，但不保证启动顺序、不抢占、也不等于 `--priority 1`。 |
| `--image IMAGE` | 使用 Worker 创建并登记的一次性容器 |
| `--wait` | 提交后直接跟踪日志和退出状态；中断跟踪不取消任务 |
| `--workdir PATH` | 工作目录；Host 默认提交时所在目录 |
| `--container-user USER` | 容器命令用户 |
| `--env KEY[=VALUE]` | 显式传入环境变量；省略值时取提交终端的值（可重复） |
| `--project` | Docker：把当前目录可写挂载到 `/workspace`，并默认在其中运行 |
| `--mount HOST:CONTAINER[:ro|rw]` | Docker：挂载已有宿主路径；默认只读（可重复） |
| `--output HOST[:CONTAINER]` | Docker：创建并挂载可写输出目录；容器内默认 `/outputs` |
| `--command "..."` | 命令字符串；也可把命令及参数放在 `--` 后 |
| `--script FILE|-` | 提交时读取脚本原文并保存快照；`-` 从标准输入读取；与 `--command` / `--` 互斥 |

宿主机任务将 `--` 后的命令按参数数组提交，保留每个参数的边界。使用
`--image` 直接提交容器任务时，客户端将参数转义后拼接为命令字符串。
`--script` 保留脚本的换行、
缩进、注释和 heredoc；修改本地脚本文件不会改变已经排队的任务。脚本里引用的
其他文件仍须存在于执行节点，客户端只上传脚本本身。脚本按宿主机任务运行，
由 Bash 解释（首行 shebang 不切换解释器），执行时 stdin 是 `/dev/null`；
可在脚本里使用管道、heredoc 和 `neubox docker run/start`。

默认输出为顶格、标签对齐的两列 `key: value`，没有标题或 `next` 提示；
CPU / 内存无限制显示为 `unlimited`，没有设备显示为 `none`，查询失败则显示
`unknown`，不能把未知当成无卡。自动化调用可将
`--json` 放在子命令前或紧跟子命令；成功结果写入 stdout，失败对象写入
stderr。

## 容器

容器快捷命令使用同仓的 Worker API 和 OCI runtime/hook。部署时要安装
单个 RPM，再运行 `neubox node setup` 配置 Docker 默认 runtime；需要重启 Docker 时
按提示选择，步骤见 [部署手册](../../docs/deployment.md)。

容器要拿到设备，**必须带 `sandbox_cgroup` annotation**：Worker 靠它把容器登记到
沙盒名下，没登记的容器即使卡空着也一律拿不到设备（fail-closed）。annotation 是
传输通道不是凭证，真正的校验在 Worker 侧。

`neubox docker run` 只做一件事 —— 把这行 annotation 拼出来，剩下的参数原样
透传给 docker。它必须运行在命令任务里（任务入口的 cgroup 决定沙盒）：

```bash
neubox submit --wait --device-num 2 -- neubox docker run --rm -it ubuntu bash
```

展开后是：

```bash
docker run --annotation sandbox_cgroup=<沙盒名> --rm -it ubuntu bash
```

沙盒名按本进程 PID 反查（`GET /sandbox/status?pid=<自己>`）；查不到直接报错，
不会退化成"不加 annotation 照样起"。

`neu-box-runtime` 随同一个 `neubox` RPM 安装；`neubox node setup` 配置 Worker
地址，在 Docker 节点查找真正的 runc，并设置 Docker 的 `default-runtime`。

`run` / `start` / `restart` / `status` 以外的 docker 子命令（build / ps / compose / …）不支持，
这些操作直接使用原生 Docker 命令。提交容器任务时，推荐在 `submit` 的命令或
脚本中调用 `neubox docker run/start`；Docker 业务参数照原样透传。

`docker start` 面向**已经停着**的容器：annotation 在建容器时就写死了、改不了，
所以 start 走"借条"模型 —— 启动前把当前命令任务所在沙盒借给这个容器
（`POST /container/intent`，10 秒内有效、一次性），容器启动后 Worker 的
create/启动 hook 登记成功后确认借条；客户端随后回查状态（`GET
/container/intent`）。借卡或确认失败时，`neubox docker start` 返回非零，并在
已经启动容器时尝试停止它。在另一个命令任务里换沙盒继续使用同一个受管容器要走
`neubox docker start`。原生 `docker start` 不建立新的借条，不能用它换卡。

`neubox docker start CONTAINER -a` 会附着并等待原来的 ENTRYPOINT/CMD 结束。
客户端在等待期间确认授权，随后把 Docker 的业务退出码返回给调用者。容器必须
在创建时带有受管 annotation；正在运行的容器不能通过 `start` 重新借卡。
`start --checkpoint` 恢复不经过当前的设备登记路径，因此受管启动会拒绝。

`neubox docker status CONTAINER` 把 Docker 的运行状态和 Worker 的当前登记合并显示。
已停止容器没有当前授权；运行中但未登记的容器也没有 NeuBox 授权。
Worker 查询失败显示 `unknown`。设备列表是授权记录，不代表驱动健康状况。

运行中的受管容器要换卡，先在持有目标设备授权的命令任务中执行
`neubox docker restart CONTAINER`，例如
`neubox submit --wait --device-num 2 --script -` 脚本里调用它。它先检查容器创建时的 annotation 和 Worker
可达性，然后 `docker stop`，等旧登记撤销，再存借条并 `docker start`，最后确认
借条被认领。重启会中断容器里的工作；没有 annotation 的普通容器无法靠重启
获得设备，需用 `neubox docker run` 新建。已停止容器使用 `neubox docker start`。

运行中的容器执行新命令，直接用 `docker exec -it CONTAINER bash`。这不会改变
容器的设备授权。`neubox docker exec` 只报错并指向原生命令和
`neubox docker status`，不会转发 Docker 参数。

## 任务日志

`list` 默认显示所有用户的活跃任务、申请和沙盒；`tasks` 是同义命令。
排队条目的 `position` 同时给出优先级和该优先级内的排位；排队中的任务或申请
还显示请求的设备（`requested 234:0, 234:3` / `requested 8`）。
`--history` 加入近 2h 的结束记录，`--since 4h` 可自定义时间窗，
`--all` 显示 Worker 返回的全部最近记录，`--sandboxes` 只显示沙盒。

`--task-id`（别名 `--hash`）可重复指定。`--status`、`--user`（`-u`）和
`--command REGEX` 用于筛选，`--topk`（`-k`）限制筛选后的条数。
显式 `--status` 也会纳入时间窗内的终态记录。客户端先执行 `--topk`，
再追加未关联到可见任务的沙盒，因此最终行数可能多于指定数量。
`--color` 和 `--no-color` 控制文本颜色。

**`--no-command` 只影响列表展示。** 它省略文本中的命令行和 JSON 队列条目的
`command` 字段。正则仍按完整命令匹配，JSON 中的 `script` 或 `command_argv`
可能保留原文，日志也可能包含命令。转发给其他人或外部服务前，请只选取需要的字段。

`--health` 显示任务结果与日志末尾 1500 字节，跳过历史 acquire 会话。
与 `--task-id` 或 `--hash` 同用时直接按指定 ID 查询，跳过队列筛选、时间窗和条数限制。

`result` 返回调用时的状态与完整日志快照。长任务应使用：

```bash
neubox wait TASK_ID
neubox wait TASK_ID --interval 5s --timeout 2h
neubox wait TASK_ID OTHER_TASK_ID
neubox --json wait TASK_ID OTHER_TASK_ID --timeout 10m
```

`wait` 使用日志接口的字节 offset 只读取新增部分，同时轮询任务状态；进入终态后
再拉取一次剩余日志。日志写到 stdout，状态变化写到 stderr，任务 `completed`
退出 0，`failed` 或单任务文本跟踪超时退出 1，`cancelled` 退出 130。中断或本地超时只停止跟踪，
不会取消远端任务。

指定多个任务 ID 或使用 `--json` 时，`wait` 会在状态、结果或日志末尾 1500 字节
变化时输出快照。JSON 模式每次输出一行 JSON 数组。全部任务退出码为 0 时退出 0，
任一任务失败时退出 1，监控超时退出 124。轮询间隔默认为 2 秒，`--timeout 0`
表示不限时。

`submit` 默认返回任务 ID。`submit --wait` 会在提交后直接执行增量跟踪，不能与
`--json` 合用。自动化程序可以先用 `neubox --json submit` 取得 `task_id`，
再用 `neubox --json wait TASK_ID` 逐行读取状态快照。
`--timeout` 是任务执行时限，与 `wait --timeout`（只限制本地跟踪等待）不是同一个
参数；任务超时后 `result` 显示 `timed_out=true`、退出码 124。
Host 任务会从提交时的工作目录启动，不会自动复制提交终端的所有环境变量；
需要的变量用 `--env KEY` 或 `--env KEY=VALUE` 明确传入。

容器任务的常用写法是把已有的 `docker run` 命令前加上 `neubox`：

```bash
neubox submit --device-num 2 -- neubox docker run --rm \
  -v /data:/data -w /data training:latest python train.py
```

已有停止容器原来的启动命令就是业务时：

```bash
neubox submit --device-num 2 -- neubox docker start train-1 -a
```

需要在已有常驻容器中顺序运行额外命令时：

```bash
neubox submit --device-num 2 --script - <<'SH'
set -e
neubox docker start dev
docker exec dev python /workspace/prepare.py
docker exec dev python /workspace/train.py
SH
```

这个脚本要求 `dev` 原来的主程序保持运行，并且运行它本身符合用户意图。
`docker exec` 沿用容器启动时得到的授权，不能给已经运行的容器换卡。
任务以入口命令或脚本退出为结束点；结束后 Worker 停止本任务登记的容器并
清理沙盒。单独的 `neubox docker start C` 或 `neubox docker run -d ...` 会很快
返回，随后任务开始清理。`--rm` 由 Docker 负责删除容器；没有 `--rm` 的容器
停止后保留。

`submit --cpu/--mem` 约束宿主任务沙盒内的进程。脚本启动的 Docker 容器有
自己的 cgroup；需要限制其 CPU、内存时，在 `docker run` 中写 Docker 原生参数。

旧的 `--image` 形式仍可使用项目和持久化输出：

```bash
neubox submit --image training:v1 --project --output ./runs/exp1 \
  --mount /datasets:/datasets:ro --wait -- python train.py
```

`--project` 映射当前目录到 `/workspace` 且可写；`--output` 映射创建好的宿主目录
到容器内 `/outputs`。这些路径必须位于 Worker 节点或共享文件系统上，客户端不会
上传文件。容器默认用户如果是 root，写回宿主的文件也可能由 root 拥有；可用
`--container-user "$(id -u):$(id -g)"` 指定用户。任务结束时一次性容器会删除，
bind mount 里的输出文件会保留。

## 环境变量

| 变量 | 说明 |
|---|---|
| `NEU_BOX_URL` | worker 地址，默认 `http://127.0.0.1:59075` |
| `NEU_BOX_USER` | 用户名（默认取 $USER） |

## 与 worker 的兼容

客户端展示版本来自仓库根目录 `Cargo.toml` 的 `workspace.package.version`。
在完整仓库中可用 `native/client/scripts/build.sh` 单独构建客户端。

展示版本只用于排错。兼容性以协议与能力为准，`neubox --json version` 同时给出
`api_version` 与 `capabilities`，自动化应据此判断而不是比较 semver。

`neubox check` 查询 worker `/healthz`：

- `api_version >= 2` → 兼容
- 有 `api_version` 但 < 2 → 退出码 1（不兼容）
- 无 `api_version` 字段（旧版 worker）→ 退出码 1（不支持 `/tasks`）

单条取消、按 PID 查询任务沙盒、容器登记与 start 借条均在本仓库的 Worker
API v2 中实现；面向用户的终端 acquire/join 已移除（`POST /sandbox/acquire`
与 `/sandbox/join` 固定返回 `410 interactive_terminal_removed`）。接口细节见
[Worker API](../../docs/worker-api.md)。

## 构建与安装

在仓库根目录执行 `cargo build --release --locked --bin neubox`。
运行测试使用 `cargo test --locked -p neubox-client`。部署时安装统一的
`neubox` 包，详见 [Rust 工作区](../../docs/rust.md)。

## 示例

```bash
# 提交高优先级任务（4 卡）
neubox submit --device-num 4 --priority 1 -- python train.py

# 提交带硬执行时限的任务；到点会杀任务树，先保存检查点
neubox submit --device-num 2 --timeout 30m -- python train.py

# 队列 / 结果
neubox list                  # 所有用户的活跃任务、申请和沙盒
neubox list --history        # 加入近 2h 的结束记录
neubox list --all            # 包含 Worker 返回的全部最近记录
neubox wait <task_id>
neubox result --json <task_id>

# 容器任务
neubox submit --device-num 2 -- neubox docker run --rm ubuntu echo done

# 运行中的受管容器：查看授权，进入容器，或在命令任务里换卡后重启
neubox docker status my-container
docker exec -it my-container bash
neubox submit --wait --device-num 2 --script - <<'SH'
neubox docker restart my-container
SH
```

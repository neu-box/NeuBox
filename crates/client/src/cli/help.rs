use super::App;

const HELP: &str = r#"neubox — 命令任务与设备沙盒完整参考

本手册是默认帮助，覆盖全部公开命令、别名、选项、环境变量、示例、限制和常见错误。
neubox help verbose、neubox docker help verbose 等旧入口仍可使用，并显示同一份完整内容。

一、运行模型与安全边界
    持卡工作统一通过 submit 提交为命令任务。任务沙盒由 Worker 创建，并随任务结束清理。
    面向终端的 shell、acquire、join、status、release 入口已移除，不会为终端或任意 PID
    新建或加入沙盒。历史 acquire 记录仍可用 list 查看，必要时由 Worker 的 legacy release
    路径收尾。
    submit 返回成功只表示任务已进入队列，默认不等待执行。使用 wait 或 submit --wait
    跟踪日志与结果。
    宿主机任务以入口命令或脚本退出为结束点，随后清理任务沙盒及其容器。任务结束时 Worker
    会停止本任务登记的容器并清理沙盒。
    命令任务使用统一调度队列。历史 acquire 会话与任务共用优先级顺序，position 的 priority
    是优先级，rank 是该优先级内的排位，从 1 开始。
    priority 1 高于普通的 0。高优先级等待设备时，新普通任务不能占用它所需的设备。已运行
    任务不会被抢占，不需要这些设备的任务仍可运行。
    neubox docker run 的 Docker 参数原样传递，客户端只补充沙盒标注。
    neubox docker start 仅启动已停止的受管容器，在启动时绑定当前任务沙盒。
    neubox docker restart 会先停止容器，再在当前任务沙盒中重新启动创建时配置的程序，
    现有工作会中断。任务不会自动接管运行中容器。
    已运行容器不能通过 docker exec 更换设备授权。原生 docker exec 沿用容器已有的授权。
    脚本由 Bash 执行，脚本快照在提交时保存，其他引用文件仍须存在于 Worker 节点。

二、常用示例
    宿主机命令，--wait 持续跟踪日志和结果
        neubox submit --wait --device-num 2 -- python train.py
        neubox submit --wait --device-num 2 --script train.sh

    新容器，Docker 参数直接写在 run 后，任务结束后删除容器
        neubox submit --wait --device-num 2 -- neubox docker run --rm \
            -v /data:/data -e EPOCHS=10 training:latest python /data/train.py

    已停止的受管容器，运行创建时指定的程序并等待它结束
        neubox submit --wait --device-num 2 -- neubox docker start train-1 -a

    已停止的受管容器，启动后依次执行命令，脚本结束后停止并保留容器
        neubox submit --wait --device-num 2 --script - <<'SH'
set -e
neubox docker start dev
docker exec dev python /workspace/prepare.py
docker exec dev python /workspace/train.py
SH

    已运行容器，查看当前授权，exec 沿用该授权且不能换卡
        neubox docker status train-1
        docker exec train-1 sh -c 'echo ready'

    已运行容器需要换卡，在同一个任务里中断并重启原程序
        neubox submit --wait --device-num 2 --script - <<'SH'
neubox docker restart train-1
SH

    查看与控制
        neubox list
        neubox list --history
        neubox list --sandboxes
        neubox tasks -u USER --status running -k 10 --no-command
        neubox tasks --command REGEX
        neubox --json tasks --task-id ID --health
        neubox check
        neubox wait TASK_ID
        neubox wait TASK_A TASK_B --interval 2s --timeout 30m
        neubox result TASK_ID
        neubox cancel TASK_ID
        neubox cancel OLD_ID --kind acquire
        neubox devices
        neubox version
        neubox node status

    本机节点维护动作会改变服务或容器状态，完整说明见下方的 neubox node 章节。
    需要 root 的动作请在维护窗口执行。

三、全部公开命令与别名
    命令入口
        neubox submit | sub [选项] -- <命令...>
        neubox list | ls [筛选与输出选项]
        neubox tasks | t [筛选与输出选项]
        neubox result | res | log | l <task_id>
        neubox wait | w <task_id> [<task_id> ...]
        neubox cancel | c <id> [--kind task|acquire]
        neubox devices | dv
        neubox check | ck
        neubox docker | dk <run|start|restart|status|help>
        neubox node <status|setup|pause|resume|db|sandbox|test|update|help>
        neubox version | -v | --version
        neubox help | -h | --help [verbose|docker|node]
        docker exec 是明确拒绝的入口，仍会在 Docker 章节说明。

    帮助入口
        不带参数以及 neubox help、-h、--help、help verbose、docker help、
        help docker、docker --help、docker help verbose、help docker verbose
        都显示本手册。
        neubox node、node help、node -h、node --help、help node
        显示节点维护帮助。
        neubox help 的其他参数组合按用法错误处理，退出码 2。

    已移除的终端命令
        acquire、a、shell、join、j、release、r、status、st 均已移除，不会调用 Worker。
        这些入口返回退出码 2 和 interactive_terminal_removed 错误。
        新工作请使用 neubox submit。status 改为 neubox tasks 或 neubox node status。
        release 对应历史沙盒由 Worker 收尾，不会为终端或任意 PID 创建或加入沙盒。

四、全局选项与 JSON 位置
    --json
        可写在子命令前，例如 neubox --json tasks，也可紧跟在子命令名之后，例如
        neubox tasks --json。node 会把 --json 作为自己的全局选项解析，可写在
        node 动作前或后。
        支持机器可读输出的主要入口有 version、submit、list、tasks、result、wait、
        cancel、devices、check、docker start、docker restart、docker status 和
        node status。帮助输出始终是文本。
        submit --wait 会连续输出日志，不能与 --json 同时使用。
        列表与健康查询的 JSON 形状可能受筛选、--no-command 和 --sandboxes 影响。
        解析失败或参数错误时，--json 输出机器可读错误字段。node setup、pause、
        resume、db、sandbox、test、update 明确拒绝 --json。
    -h、--help
        顶层帮助入口显示本手册。node 相关帮助入口显示节点维护帮助。
        子命令后紧跟帮助参数的常见形式也会显示对应帮助，但命令后的字面命令应放在
        submit 的 -- 之后，避免被上层当作选项解析。

五、submit 提交任务
    用法
        neubox submit [选项] -- <命令及参数...>
        neubox submit [选项] --command "命令字符串"
        neubox submit [选项] --script FILE
        neubox submit [选项] --script -

    命令来源
        -- <命令及参数...>
            宿主机任务以 argv 形式提交命令并保留参数边界。命令必须放在 -- 之后。
            配合 --image 时，客户端会把 -- 后的参数按 shell 风格转义后合并成一个
            命令字符串提交，不再以 argv 字段发送。
            未使用 -- 的裸位置参数会被拒绝，提示命令必须放在 -- 后。
        --command "命令字符串"
            以单个字符串指定命令，首尾空白会被去掉。与 -- 和 --script 互斥。
        --script FILE|-
            FILE 为脚本文件，- 表示从标准输入读取。提交时保存原始脚本快照。
            脚本必须是 UTF-8 文本，不能包含 NUL 字节，内容不能为空。
            脚本由 Bash 执行，脚本引用的其他文件仍须存在于 Worker 节点。
            --script 仅用于宿主机任务，不能与 --image 同时使用。
            脚本中的 neubox docker start 负责借卡，后续 docker exec 只执行命令并沿用
            授权。容器创建时配置的主程序也会运行，必须能持续到 exec 结束。脚本退出后
            本任务启动的容器会停止，带 --rm 的容器由 Docker 删除。
        也就是说，--、--command、--script 只能选择一个，且 submit 只能指定一个命令。

    目标与工作目录
        --image IMAGE
            旧的直接 Docker 目标入口，仍可用。新任务建议改用
            neubox submit -- neubox docker run <Docker 参数...>
            使用 --image 时，--workdir 是容器内工作目录，节点不会把相对路径改写为
            客户端当前目录。
        --workdir PATH
            宿主机任务的工作目录，默认当前目录，相对路径按客户端当前目录解析。
            直接 Docker 目标下作为容器工作目录。
        --container-user USER
            仅配合 --image，指定直接 Docker 目标内的执行用户。
        --project
            仅配合 --image，把客户端当前目录可写挂载到容器 /workspace。
            未同时给出 --workdir 时，容器工作目录设为 /workspace。
        --mount SRC:DST[:ro|rw]
            仅配合 --image，可重复。SRC 是客户端可访问的源路径，相对路径按当前目录
            解析，源路径不可访问会报错。DST 必须是容器内绝对路径。模式只接受 ro 或
            rw，默认 ro。
        --output HOST[:DST]
            仅配合 --image，挂载可写输出目录。HOST 是宿主机输出目录，相对路径按当前
            目录解析，不存在时会递归创建。DST 默认 /outputs，必须是容器内绝对路径。
            该挂载始终可写。

    资源选项
        --device ID
            指定要申请的设备标识，可重复。客户端按原值传递标识。
            只要使用了 --device 或 --devices，device_num 自动记为 0。
        --devices ID1,ID2,...
            用逗号分隔指定多个设备标识，可重复，也可与 --device 混用。
            空清单会被拒绝。使用后 device_num 自动记为 0。
        --device-num N
            自动分配 N 张卡，N 必须是非负整数。默认值为 1。
            N 为 0 表示不申请卡。与 --device 或 --devices 互斥，同时使用会报错。
        --cpu N
            限制 CPU 核数，N 必须是非负整数，默认 0，表示不限。
        --mem N
            限制内存，N 必须是非负整数，单位为 GB，默认 0，表示不限。
        --priority N
            调度优先级，只接受 0 或 1，默认 0。0 是普通优先级，1 是高优先级。
            其他整数即使通过客户端数字格式检查，也会被 Worker 拒绝。
            已有任务不会被抢占。高优先级等待设备时，新普通任务不能占用它所需的设备，
            不需要这些设备的任务仍可运行。
            显式有限 --timeout 不等于 --priority 1，也不会自动提高优先级。

    环境、等待与时限
        --env KEY[=VALUE]
            显式传入环境变量，可重复，同一个 KEY 以后出现者为准。
            写成 KEY=VALUE 时直接使用。只写 KEY 时读取客户端当前环境中的同名变量，
            本地不存在会报错。适用于宿主机任务和直接 Docker 目标。
        --wait
            提交后立即持续跟踪该任务，输出日志与结束状态。不能与 --json 同用。
            失败或取消的退出码与 wait 的单任务流式模式一致。
        --timeout DURATION
            任务级总执行硬时限，必须是正的 Go duration，例如 30m、90s、1h30m。
            0、负数和非法格式都会被拒绝。排队等待时间不计入。
            到达时限会强制终止整个受控任务进程树以及本任务登记或启动的容器。
            这是硬截止，不是优雅停止。未保存的结果或检查点可能丢失。
            请预留足够时间并主动保存检查点。
            这里的 submit --timeout 与 wait --timeout 不同。wait --timeout 只是本地
            监控等待上限，不会终止远端任务，submit --timeout 会强制终止任务。
            持卡任务空闲回收有节点默认的 600 秒预热期。预热后若所有已分配卡连续
            900 秒利用率都不超过 1%，即使 CPU 很忙也会按低利用率触发回收，具体数值
            由节点管理员配置。无论是否设置 --timeout 都不会豁免该策略或管理员上限。
            省略 --timeout 只表示不设用户任务级时限，仍受节点管理员
            NEU_BOX_COMMAND_TIMEOUT 上限和独立空闲回收约束。
            显式有限时限只在当前试探窗口与空闲设备允许时，可能让后续任务提前执行或
            回填。这不保证启动顺序，不抢占已运行任务，也不会自动设置 --priority 1
            或绕过已有高优先级与设备约束。关心优先级请显式使用 --priority。

    submit 的组合与错误
        --container 已明确拒绝。新容器请在 -- 后运行 neubox docker run，已有停止容器
        请在脚本中使用 neubox docker start。
        --container-user、--mount、--project、--output 必须配合 --image，否则报错。
        --image 与 --script 不能同时使用。
        缺少命令、重复指定命令来源、未知选项、裸位置参数、非法整数或非法 duration
        都返回用法错误，退出码 2。
        submit --wait 与 --json 同时使用返回用法错误，退出码 2。
        submit 成功时显示 result、task、position 等字段，使用 --json 时输出 Worker
        返回的响应 JSON。

六、list 与 tasks 列表、筛选和健康查询
    list 和 tasks 完全等价，默认显示当前活跃条目 queued、allocating、running、active，
    并补充未被可见任务关联的沙盒。默认时间窗为最近 2 小时，用于已结束记录筛选。

    时间窗与范围
        --history
            在默认列表中加入最近 2 小时内结束的记录。
        --since DURATION
            使用正的 Go duration 改变时间窗，例如 --since 30m、--since 6h。
            同时隐含 --history。非正数或非法格式返回用法错误。
        --all
            显示 Worker 返回的全部最近记录，忽略时间窗，并隐含 --history。
        --sandboxes
            只显示沙盒，直接读取沙盒列表，不请求任务队列。
            不能与 --history、--since、--all、--status 或 --health 同时使用，
            组合时会报错。任务筛选选项在这种模式下不参与任务请求。

    筛选选项
        --task-id ID
            按任务 ID 精确筛选，可重复。别名 --hash ID。空 ID 会被拒绝。
        --status STATUS
            按状态字符串精确筛选，例如 running、completed、failed。
            显式 --status 也会把时间窗内的终态记录纳入候选。
        --user USER
            按 user_id 精确筛选。别名 -u USER。
        --command REGEX
            按完整原始命令做正则筛选。正则语法错误返回用法错误。
        --topk N | -k N
            限制筛选后的条目数量，N 必须是大于等于 -1 的整数，默认 -1 表示不限。
            0 表示不保留条目。截断发生在其他筛选之后，并且发生在未关联沙盒追加到列表
            之前，因此 -k 只限制选中的队列条目，不会限制随后追加的沙盒条目。
            也影响 --health 未指定 ID 时的查询对象。小于 -1 或非整数返回用法错误。
            带 --health 且显式给出 --task-id 或 --hash 时不会读取任务队列，也不应用
            --topk 或 -k。

    输出控制
        --no-command
            只控制 list/tasks 输出是否省略 command 字段，不是脱敏，也不能当作隐藏命令
            内容的保证。它不改变筛选，也不修改 Worker 数据。
            文本模式下隐藏 task 类条目的 command 字段，其他条目本来就不显示命令。
            JSON 模式下输出包含 queue 和 total_pending 的筛选结构，并移除每个可见
            条目中的 command 字段。但 script、command_argv 等字段仍可能包含原始脚本
            或参数内容，日志中也可能出现原始命令或参数。
            --command REGEX 始终匹配完整原始命令，--no-command 不会缩小正则匹配范围。
            --sandboxes 的沙盒列表与 --health 的健康输出本来就不包含 command 字段，
            该选项不改变它们的内容结构。该选项不影响 result、wait、submit 或 Worker
            端记录。
        --color | --no-color
            控制 list/tasks 文本输出中的颜色，作用于任务 ID、状态和用户等字段。
            --color 强制开启，--no-color 强制关闭，同时出现时以后出现者为准。
            未显式指定时，仅在标准输出是终端、TERM 不是 dumb 且未设置 NO_COLOR 时
            自动开启。JSON 输出不受影响。
        --health
            仅用于 list/tasks。带 --task-id 或 --hash 时跳过任务队列请求、默认时间窗、
            --history/--since/--all/--status/--user/--command 等队列筛选以及
            --topk/-k，直接按给定 ID 查询健康。
            未指定 ID 时先按其他筛选条件与默认时间窗或 --history/--since/--all/--status
            的可见性规则筛出 task 类条目，跳过 acquire 历史记录，再查询健康。
            文本显示任务 ID、状态、CPU、内存、设备和结果字段，并显示日志末尾最多
            1500 字节。JSON 输出是任务健康行的紧凑数组，不会包成 queue 对象，每行
            包含 task_id、status、cpu、mem、devices、result 和 log_tail。
            不能与 --sandboxes 同时使用。--health 不会把历史 acquire 记录当成任务 ID
            请求任务详情。

    列表错误与限制
        未知选项、缺少选项值、非法 --since、非法 regex、非法 --topk、空任务 ID
            都返回用法错误，退出码 2。
        --sandboxes 与历史记录、状态筛选或 --health 的组合会被明确拒绝。
        list/tasks 只读观察，不会创建、取消或修改任务。

七、查看任务、等待、取消、设备和健康检查
    result | res | log | l <task_id>
        读取单个任务详情和原始日志。必须且只能提供一个非空 task_id。
        文本输出任务、状态、返回码、超时、错误、用户、命令、资源、空闲回收状态、时间
        以及日志正文。使用 --json 时在任务 JSON 中增加 log 字段。
        缺少 ID、多余参数或空 ID 返回用法错误，退出码 2。

    wait | w <task_id> [<task_id> ...]
        用法为 neubox wait <task_id> [<task_id> ...] [--interval DURATION]
        [--timeout DURATION]。至少需要一个任务 ID。
        --interval DURATION
            轮询间隔，必须是正的 Go duration，默认 2s。
        --timeout DURATION
            本地监控超时，必须是非负 Go duration，默认 0 表示不限制。0 也接受字面值 0。
            这是客户端等待上限，不是 submit --timeout 的任务执行硬截止，不会取消或
            终止远端任务。超时后远端任务仍继续运行。
        单任务且未使用 --json 时，持续把新增日志写入标准输出，状态变化写入标准错误，
        最终结果字段也写入标准错误。任务 completed 时退出 0，不论 result.returncode
        是多少，failed 退出 1，cancelled 退出 130。本地 --timeout 超时退出 1，未知
        状态也按客户端错误退出 1。
        多任务或 --json 时进入快照模式。状态、结果或日志末尾变化时输出快照，相同
        快照不会重复输出。使用 --json 时每次变化输出一行紧凑 JSON 数组，数组元素是
        每个任务的健康行，包含 task_id、status、cpu、mem、devices、result 和
        log_tail。
        快照模式全部 status 为 completed 且每个 result.returncode 都为 0 时退出 0。
        任一 failed、cancelled、canceled 或 completed 但返回码非 0 时退出 1。其余
        状态继续等待。
        快照模式本地监控超时输出 wait_timeout 错误并退出 124。两种模式都不会停止
        远端任务。

    cancel | c <id> [--kind task|acquire]
        --kind 默认 task，只接受 task 或 acquire。--kind acquire 仅用于历史 acquire
        会话收尾。必须且只能提供一个任务或记录 ID。
        成功文本显示 result、id、kind、state，若有沙盒则显示 sandbox。--json 输出
        Worker 响应。未知选项、多余 ID、空 ID 或非法 kind 返回用法错误，退出码 2。

    devices | dv
        不接受额外参数，接受 --json。读取 Worker 的设备遥测与预留信息，并刷新采集。
        文本显示设备总数、status 与采集时间，并按卡显示 card、device、identity、
        memory、utilization、users、reservations、state。遥测不可用时 status 为
        unknown 并显示 reason，过期时为 stale。设备状态包括 free、busy、reserved、
        protected 系列和 unknown。--json 输出 Worker 原始响应。

    check | ck
        不接受额外参数，接受 --json。访问 Worker 的 /healthz，读取并显示 role、
        version、schema_version、api_version。当前客户端只验证 api_version 是否至少
        为 2 来判断兼容性，不校验 role 或 schema_version 是否为客户端支持的值。
        HTTP 非 200、缺少 api_version 或 api_version 过旧返回 1，并在标准错误说明
        原因。--json 输出 worker、version、schema、api_version、compatible 字段。
        check 只检查 Worker 连通性与 api_version 兼容性，不检查本机节点组件、systemd
        服务或维护模式。本机节点状态请使用 neubox node status。

八、Docker 容器命令
    顶层入口为 neubox docker | dk，有效子命令为 run、start、restart、status 和 help。
    exec 是明确拒绝的入口，仍在下文说明。其他子命令不会透传给 Docker，会返回用法错误
    和建议。

    neubox docker run <docker run 参数...>
        在已获得设备授权的命令任务中运行新容器。请在宿主机终端的 submit 任务里执行，
        例如 neubox submit --wait --device-num 2 -- neubox docker run --rm IMAGE CMD。
        客户端按当前进程 PID 向 Worker 查询所属沙盒，缺少授权时返回错误并提示 submit。
        在容器内执行会被拒绝，要求回到宿主机终端。
        参数原样传给 docker run，客户端只在最前面补充沙盒标注，不会添加
        runtime，也不会解析或改写 --、-it、--rm、--sandbox、--annotation 等后续参数。
        docker run 会把容器命令的标准输出与标准错误直接转发到当前终端，即使顶层带
        --json 也不会提供干净的 JSON 封装。
        找不到 docker 可执行文件返回 1。列出子命令的 docker ps、docker compose 等
        不是有效 neubox 入口。

    neubox docker start <容器> [docker start 的参数...]
        仅用于已停止且受 Neu Box 管理的容器，必须在宿主机终端执行。
        容器正在运行时会拒绝并提示使用 neubox docker restart。
        容器缺少受管标注时会拒绝并提示使用 neubox docker run 创建。
        支持的 docker start 参数
            -a、--attach、-ai、-ia、-i、--interactive 会进入附加等待模式。
            -a=true、--attach=true、-i=true、--interactive=true 也会进入附加等待模式。
            -a=false、--attach=false、-i=false、--interactive=false 保持非附加。
            --detach-keys VALUE 和 --detach-keys=VALUE 会被接受并原样传递。
            独立的 --checkpoint 与 --checkpoint-dir 会立即被拒绝，不支持从 checkpoint
            恢复。--checkpoint=VALUE、--checkpoint-dir=VALUE 与 --detach-keys=VALUE
            当前会原样传给 docker start，不会被客户端额外检查。
            其他以连字符开头的选项被拒绝。只能指定一个容器，额外位置参数会被拒绝。
        通常在 submit 的任务脚本中调用，以便绑定该任务沙盒。启动时向 Worker 申请把
        容器绑定到当前任务沙盒，随后运行 docker start 并确认 Worker 已消费绑定意图，
        确认窗口为 3 秒。绑定失败或无法确认时会尝试停止容器。
        容器内执行会被拒绝，要求回到宿主机终端。
        单独使用 docker start 而不加 -a，或使用 docker run -d，会很快返回，不会延长
        任务寿命。需要等待原程序结束时使用 docker start -a，否则任务可能提前结束并
        触发容器停止与沙盒清理。
        附加模式（-a、--attach、-i、--interactive 等）会继承容器的标准输入输出流，
        容器日志可能与客户端输出混杂。即使使用 --json，started 的 JSON 字段也可能
        与容器标准输出或标准错误穿插，不能当作单一干净的 JSON 文档。
        --json 成功时输出 container、container_id、sandbox、bound 字段。

    neubox docker restart <容器>
        仅用于正在运行且受 Neu Box 管理的容器，必须在宿主机终端执行且当前进程已有
        自己的任务沙盒授权。容器已停止时拒绝并提示改用 neubox docker start。
        不受管容器会被拒绝。
        执行顺序是先停止容器，再向 Worker 申请绑定当前任务沙盒，再启动创建时配置的
        程序，并在 3 秒内确认设备授权。现有程序和工作会被中断。授权失败或无法确认时
        会再次尝试停止容器，失败时返回 1 或客户端错误。
        --json 成功时输出 container、container_id、sandbox、result 字段。

    neubox docker status <容器>
        只读检查容器状态和当前设备授权，不会停止、重启或更换授权。需要一个容器名。
        显示 container、container_state、managed、sandbox、devices、state、cpu、
        memory 等字段。授权属于未知状态或记录不完整时返回 1。
        --json 输出 container、container_id、container_state、managed、sandbox、
        devices、authorization 等字段，授权状态可为 bound、none 或 unknown。
        已运行容器不能通过 docker exec 更换设备授权。原生 docker exec 只沿用容器
        已有授权。需要换卡时，在同一个任务里用 neubox docker restart 中断并重新绑定。

    neubox docker exec
        明确不支持，并返回用法错误。该入口不提供更换设备授权的能力。请先用
        neubox docker status <容器> 查看授权，再使用原生 docker exec <容器> <命令>。
        已有授权保持不变。

    neubox docker help | -h | --help
        docker help、help docker、docker --help 显示主手册。docker help verbose、
        help docker verbose 也显示主手册并保持旧入口兼容。
        新增容器、授权绑定、重启中断、任务结束清理和绑定确认失败时的停止行为都需要
        按上述安全语义处理。任务结束后 Worker 会停止本任务登记的容器，带 --rm 的
        容器由 Docker 删除。

九、环境变量
    NEU_BOX_URL
        Worker 地址，尾随斜杠会被去掉，空值回退到默认 http://127.0.0.1:59075。
        不影响 neubox node 的本地维护动作和 node status 的本地健康检查。
    NEU_BOX_USER
        任务与沙盒使用的用户名。未设置或为空时依次尝试 USER、LOGNAME、当前用户
        的 passwd 记录，最后回退到数字 uid。
    NO_COLOR
        只要存在，就关闭 list/tasks 未显式指定颜色时的自动着色。显式 --color 优先。
    TERM
        值为 dumb 时关闭 list/tasks 未显式指定颜色时的自动着色。显式 --color 优先。
    PATH
        用于查找 docker、systemctl、rpm、dpkg-query、dpkg-deb、apt-get、dnf 等本机工具。
    NEU_BOX_COMMAND_TIMEOUT
        节点管理员用于命令任务时限上限的服务端配置。省略 submit --timeout 不会
        豁免该上限或独立的 GPU 空闲回收策略。
    submit --env KEY
        只写 KEY 不写 =VALUE 时读取客户端当前环境中的同名变量，不存在则报错。
    节点相关环境变量 NEU_BOX_CONFIG、NEU_BOX_BACKUP_DIR 以及配置文件项 NEU_BOX_PORT
    见下方节点维护完整参考。

十、退出码与错误处理
    0
        命令成功。submit 返回 0 只表示已进入队列。wait 单任务文本流式模式在
        completed 时返回 0，不论 result.returncode 是多少。wait 快照模式要求全部
        completed 且每个 result.returncode 都为 0 才返回 0。node 动作透传成功退出码。
    1
        Worker 请求失败、HTTP 错误、客户端内部错误、check 的 HTTP 非 200 或
        api_version 缺失过旧、wait 单任务 failed 或本地 --timeout 超时、wait 快照
        失败取消或返回码非 0、docker 未找到或绑定确认失败等。
    2
        用法错误，包括未知命令、未知选项、缺少参数、非法整数、非法 duration、
        互斥选项组合、已移除的终端命令和被拒绝的 docker 子命令或 submit 选项。
    130
        wait 单任务文本流式模式遇到任务 cancelled 时返回 130。
    124
        多任务或 --json 快照模式本地监控 --timeout 超时返回 124，远端任务继续运行。
    node update 的 setup 子步骤返回 2
        表示新版 setup 已完成迁移和启动，但 Docker 配置需要重启 Docker 才生效。
        按提示重启 Docker 后执行 neubox node resume，并用 neubox node status 确认
        状态。不要假定更新失败后 Worker 一定处于某个固定的运行或暂停状态。
    --json
        错误输出机器可读 JSON 字段，例如 code 与 error。Worker 错误还可能包含
        http_status 与 code。普通文本错误输出到标准错误。

"#;

const NODE_HELP: &str = r#"neubox node — 本机节点维护完整参考

只作用于运行命令的这台机器，不会根据 NEU_BOX_URL 到远程节点执行管理员操作。
node status 的健康检查只连接本机 Worker 配置文件中的 NEU_BOX_PORT 端口，默认 59075。
需要 root 的动作请自己加 sudo，客户端不会自动提权。缺少节点组件会直接报错。
node 维护动作由本机节点组件执行，不启动远程管理员接口。

帮助入口
    neubox node、neubox node help、neubox node -h、neubox node --help、neubox help node
    都显示本帮助。

全局选项
    --config PATH 或 --config=PATH
        Worker 环境配置文件。可写在动作前或动作后。
        优先级为显式 --config > 环境变量 NEU_BOX_CONFIG > /etc/neu-box/worker.env。
        空值、只有空白或以连字符开头的值会被拒绝。
    --json
        机器可读输出，目前仅 node status 支持。node setup、pause、resume、db、
        sandbox、test、update 会明确拒绝 --json，不会输出伪 JSON。

节点动作
    neubox node status [--config PATH]
        只读查看本机节点状态，不需要 root。显示节点组件路径是否存在、worker 配置
        文件状态、systemd 服务状态、维护模式状态、已安装包版本和架构、本地 Worker
        端口以及本地健康检查结果。健康检查只访问本地端口，不使用 NEU_BOX_URL。
        会识别旧包名 neuboxd 和旧部署并提示迁移。--json 输出 mode=local 以及
        daemon、worker_config、service、maintenance、maintenance_detail、installed、
        local_worker_port、health 字段。

    neubox node setup [--timeout N] [--real-runc PATH] [--restart-docker]
        需要 root 且本机已安装节点组件。配置 runtime 与 Docker，迁移数据库，启动
        Worker。--timeout N 是正整数秒数，默认 60，非正数会被拒绝，也可写成
        --timeout=N。--real-runc PATH 指定真实 runc 可执行文件路径。
        --restart-docker 请求 setup 在需要时重启 Docker，使 Docker 配置生效。
        这可能中断正在运行的容器或任务，应在维护窗口使用。

    neubox node pause [--timeout N]
        需要 root 且本机已安装节点组件。排空任务、备份数据、清理设备后停止服务。
        --timeout N 默认 0，表示一直等待现有工作结束，也可写成 --timeout=N，负数会被
        拒绝。暂停不会强制杀死正在运行的任务，排队中的任务会保留，不会被取消。
        运行前确认节点业务可以暂停，建议在维护窗口执行。

    neubox node resume
        需要 root 且本机已安装节点组件。恢复仍在运行 Worker 的调度。
        如果 Worker 正在等待 Docker 配置生效，先重启 Docker 再执行 resume。

    neubox node db <子命令>
        需要 root 且本机已安装节点组件。子命令如下。
        status
            显示数据库 schema 状态。
        migrate
            执行数据库迁移并显示结果。
        check
            检查数据库状态与 schema。
        backup [--output-dir DIR]
            备份数据库。未指定 --output-dir 时使用 NEU_BOX_BACKUP_DIR，仍为空则使用
            默认备份目录。参数可用 --output-dir=DIR 形式。
        restore --input FILE [--output-dir DIR]
            从备份恢复。--input 必填，也可写成 --input=FILE，服务仍在运行时会拒绝，要求先执行
            neubox node pause。恢复前会自动创建安全备份。--output-dir 可用 = 形式。
        status、migrate、check 不接受额外参数。未知子命令或多余参数会报错。

    neubox node sandbox <参数...>
        需要 root 且本机已安装节点组件。把参数转发给 native sandbox 管理命令。
        高层选项
            -h、--help                       显示 sandbox 命令帮助
            --bpf-object PATH                指定 BPF 对象路径
            --managed-majors LIST            受管设备 major 清单，逗号分隔，可为空
            --shared-devices LIST            精确共享设备清单 major:minor，逗号分隔
            --protected-devices LIST         长期保护设备清单 major:minor，逗号分隔
            --device-major MAJOR             追加单个受管 major
        sandbox 子命令
            load
            create <name> <cpu> <mem> [major:minor ...]
            join <name> <PID>
            bind-container <name> <mnt-ns>
            unbind-container <mnt-ns>
            status <name>
            destroy <name>
            list
            cleanup
        create 的 cpu 为非负整数，0 表示不限。mem 支持 K、M、G 后缀，0 表示不限。
        设备用 major:minor 表示。显式使用 --shared-devices 时需要同时给出
        --managed-majors 或 --device-major。load 与 create 需要 --managed-majors 或
        --device-major。sandbox 操作涉及 cgroup、BPF 和设备预留，属于高权限本机操作，
        不要在无关机器上执行 cleanup 或 destroy。

    neubox node test [验收参数...]
        需要 root 且本机已安装节点组件。把参数转发给部署验收套件，开头的 -- 会被去掉。
        --url、--deployment-url URL           Worker 地址，默认 http://127.0.0.1:59075
        --user、--deployment-user USER        非 root Linux 任务用户，默认当前用户或 SUDO_USER
        --deployment-config PATH               Worker 环境文件，默认 /etc/neu-box/worker.env
        --deployment-manifest PATH             安装清单，默认 /usr/share/neu-box/manifest.json
        --deployment-service UNIT              systemd 单元，默认 neuboxd.service
        --deployment-neubox、--deployment-ctl PATH
                                               neubox 二进制路径，默认 /usr/local/bin/neubox
        --task-timeout SECONDS                 单任务超时秒数，默认 60，必须为正数
        --reaper-timeout SECONDS               清理等待超时秒数，默认 120，必须为正数
        --collect-only                         只列出选中测试，不访问 Worker 或宿主
        -k EXPR                                选择测试，支持子串、and、or、not 和括号
        -q、--quiet                            精简输出
        -v、--verbose                          详细输出
        --junit-xml PATH、--junitxml PATH      写入 JUnit XML 报告
        --self-check                           只校验套件与二进制元数据，不做实机操作
        --version                              显示验收套件版本
        -h、--help                             显示验收套件帮助
        长选项也接受 --选项=值 形式，-k 也支持紧凑写法 -kEXPR。普通运行会先做只读
        安全预检，然后执行真实任务，可能停止或重启 Worker 或容器。应在维护窗口执行，
        并确认可以影响目标节点和容器。--collect-only、--self-check 和帮助不会执行实机
        操作。

    neubox node update [--timeout N] [--skip-pause] <package.rpm|package.deb>
        需要 root。日常升级入口，流程是暂停旧 Worker、安装或同版本重装、用新程序
        setup 并健康检查。不支持 --json，输出面向人的装机过程。
        --timeout N 是 setup 的正整数超时秒数，默认 60，也可写成 --timeout=N。
        --skip-pause 跳过暂停旧 Worker。仅在本机 Worker 已经停止或明确确认可以跳过时
        使用，否则安装期间旧 Worker 仍在运行。
        参数与安全检查
            安装包路径必须存在且是普通文件，扩展名必须是 .rpm 或 .deb。
            RPM 使用 dnf，DEB 使用 apt-get，安装后校验包名、版本和架构。
            包名必须是 neubox。安装包架构必须与本机匹配。
            旧包名 neuboxd 不能用 node update 直接改名升级，会在停服前拒绝并要求按部署
            手册完成一次性人工迁移。
            旧 /opt 部署也不能直接用 node update 覆盖，会在停服前拒绝并要求人工迁移。
            缺少节点组件、包管理器或安装包信息无效时会在停服前报错。
        若本机尚未安装 neubox，先用 dnf 或 apt 安装 neubox 包，再执行 neubox node setup。
        日常升级使用 neubox node update，不需要手改版本号。
        安装或 setup 失败时不要假定 Worker 一定处于运行或暂停状态，先查看
        neubox node status，再按提示修复或执行 neubox node setup。
        若 setup 退出码为 2，表示迁移和启动已完成但 Docker 配置需要重启 Docker 才
        生效。按提示重启 Docker 后执行 neubox node resume，并用 node status 确认状态。

本机环境变量与配置
    NEU_BOX_CONFIG
        Worker 配置文件路径，显式 --config 会覆盖它，默认 /etc/neu-box/worker.env。
    NEU_BOX_BACKUP_DIR
        node db backup 与 restore 未传 --output-dir 时使用的备份目录。
    配置文件中的 NEU_BOX_PORT
        node status 本地健康检查使用的端口，默认 59075。
    PATH
        用于查找 docker、systemctl、rpm、dpkg-query、dpkg-deb、apt-get、dnf 等本机工具。

常见错误
    非 root 执行 setup、pause、resume、db、sandbox、test、update 会提示使用 sudo。
    node status 之外的 node 动作带 --json 会被明确拒绝。
    --config 缺少参数、值为空或以连字符开头会返回用法错误，退出码 2。
    未知 node 动作会返回用法错误，列出合法动作，退出码 2。
    节点组件缺失会提示安装匹配架构的 neubox 包，不会自动安装或提权。
"#;

impl<'a> App<'a> {
    pub(crate) fn print_help(&mut self) {
        let _ = self.out.write_all(HELP.as_bytes());
        let _ = self.out.write_all(b"\n");
        let _ = self.out.write_all(NODE_HELP.as_bytes());
    }

    pub(crate) fn print_verbose_help(&mut self) {
        self.print_help();
    }

    pub(crate) fn print_node_help(&mut self) {
        let _ = self.out.write_all(NODE_HELP.as_bytes());
    }
}

use super::App;

const HELP: &str = r#"neubox — 命令任务与设备沙盒

持卡工作统一通过 submit 提交为命令任务；任务沙盒由 Worker 创建并随任务结束清理。
面向终端的 shell / acquire / join / status / release 入口已移除。

任务示例（--wait 持续跟踪日志和结果）:
    宿主机命令:
        neubox submit --wait --device-num 2 -- python train.py
        neubox submit --wait --device-num 2 --script train.sh

    新容器；Docker 参数直接写在 run 后，任务结束后删除容器:
        neubox submit --wait --device-num 2 -- neubox docker run --rm \
            -v /data:/data -e EPOCHS=10 training:latest python /data/train.py

    已停止的受管容器；运行创建时指定的程序，并等待它结束:
        neubox submit --wait --device-num 2 -- neubox docker start train-1 -a

    已停止的受管容器；启动后依次执行命令，脚本结束后停止并保留容器:
        neubox submit --wait --device-num 2 --script - <<'SH'
set -e
neubox docker start dev
docker exec dev python /workspace/prepare.py
docker exec dev python /workspace/train.py
SH

    已运行容器；查看当前授权，exec 沿用该授权、不能换卡:
        neubox docker status train-1
        docker exec train-1 sh -c 'echo ready'

    已运行容器需要换卡；在同一个任务里中断并重启原程序:
        neubox submit --wait --device-num 2 --script - <<'SH'
neubox docker restart train-1
SH

查看与控制:
    neubox list                            查看所有用户的活跃任务、历史申请和沙盒
    neubox list --history                  加入最近 2 小时的结束记录
    neubox list --sandboxes                只查看沙盒（历史/任务沙盒诊断）
    neubox tasks                           list 的别名
    neubox tasks -u USER --status running -k 10 --no-command
                                           按用户、状态和条数筛选，隐藏命令
    neubox tasks --command REGEX           按命令正则筛选
    neubox --json tasks --task-id ID --health
                                           查看任务结果与日志末尾 1500 字节
    neubox check                           检查 Worker 连接与版本
    neubox wait <task_id> [<task_id> ...]  跟踪任务日志和结束状态
    neubox result <task_id>                查看任务结果与日志
    neubox cancel <id> [--kind task|acquire] 取消任务或收尾历史申请
    neubox docker restart <container>      在任务沙盒中重启运行中容器；会中断原程序
    neubox docker status <container>       查看容器状态与设备授权

本机节点（只作用于运行命令的这台机器，不跟随远程 Worker 地址）:
    neubox node status                     节点组件、服务与维护模式概览
    neubox node setup                      配置 runtime 与 Docker、迁移数据库、启动 Worker
    neubox node pause / resume             停服（排空→备份→清理）／恢复调度
    neubox node update <package.rpm|deb>   日常升级：暂停 → 安装或重装 → setup 并健康检查
    neubox node db / sandbox / test        数据库、设备沙盒与实机验收

常用选项:
    --device-num N      自动分配 N 张卡；默认 1；0 表示不申请卡
    --device ID         指定卡号，可重复；也可用 --devices 1,3
    --cpu N / --mem N   限制 CPU 核数 / 内存 GB；0 表示不限
    --priority 1        submit 高优先级；已有任务不会被抢占
    --timeout 30m       submit 可选的总执行硬时限；到点强制杀死整个任务进程树
                        及本任务容器，未保存结果/检查点可能丢失；排队不计入。
                        它不同于持卡任务空闲回收（默认 900s，按卡利用率），
                        设置或省略都不豁免空闲回收或管理员上限。
                        显式有限时限只在当前试探窗口与空闲设备允许时可能让
                        后续任务提前执行/回填；不保证启动顺序、不抢占，
                        也不等于 --priority 1。
    --wait              submit 后持续跟踪任务
    --json              输出机器可读 JSON

运行原理与完整选项: neubox help verbose
"#;

const VERBOSE_HELP: &str = r#"neubox — 运行原理与完整选项

命令任务与沙盒:
    submit 创建并持有任务沙盒；neubox docker run/start 在任务进程里按自己的
    cgroup 反查该沙盒并补 annotation。任务结束时 Worker 停止本任务登记的容器
    并清理沙盒。面向终端的 shell / acquire / join / status / release 已移除，
    不会为终端或任意 PID 新建、加入沙盒；历史会话记录仍可用 list 查看，必要时
    由 Worker 的 legacy release 路径收尾。
    neubox docker run 的 Docker 参数原样传递；客户端只补充沙盒标识。
    neubox docker start 仅启动已停止的受管容器，在启动时绑定当前任务沙盒。
    已运行容器不能通过 docker exec 更换设备授权；原生 docker exec 沿用
    容器已有的授权。neubox docker restart 会先停止容器，再在当前任务沙盒中
    重新启动创建时配置的程序；现有工作会中断。任务不会自动接管运行中容器。

排队与位置:
    命令任务使用统一调度队列。历史 acquire 会话与任务共用优先级顺序，
    position 的 priority 是优先级，rank 是该优先级内的排位，从 1 开始。
    priority 1 高于普通的 0；高优先级等待设备时，新普通任务不能占用它所需的
    设备。已运行的任务不被抢占；不需要这些设备的任务仍可运行。
    list 默认显示活跃条目；--history 加入最近 2 小时结束的记录，
    --since 4h 指定时间窗，--all 显示 Worker 返回的全部最近记录。
    list --sandboxes 只显示沙盒。tasks 与 list 相同。
    --task-id（别名 --hash）可重复指定；--status、--user（-u）和
    --command REGEX 用于筛选，--topk（-k）限制筛选后的条数。
    显式 --status 也会纳入时间窗内的终态记录；--no-command 只隐藏输出，
    筛选始终按完整命令进行。--health 只查询任务，历史 acquire 记录不会被
    当成任务 ID 请求 /tasks/<id>。

查看与控制:
    neubox submit [选项] -- <command>         提交命令任务（唯一持卡入口）
    neubox submit [选项] --script FILE|-      提交时保存脚本快照
    neubox cancel <id> [--kind task|acquire]  取消任务；--kind acquire 仅用于
                                              历史 acquire 会话收尾
    neubox list / tasks / result / wait / check
                                              只读观察、等待与连通性检查

任务结束与日志:
    submit 返回成功表示进入队列，使用 wait 跟踪日志或 result 查询结果。
    多个任务 ID 或 --json 时，wait 在状态、结果或日志末尾变化时输出快照；
    全部 completed 且退出码为 0 时退出 0，任一失败退出 1，超时退出 124。
    宿主机任务以入口命令或脚本退出为结束点，随后清理任务沙盒及其容器。
    --script 在提交时保存原文；脚本由 Bash 执行，其他引用文件仍须存在于
    Worker 节点。脚本中的 neubox docker start 负责借卡；后续 docker exec
    只执行命令。容器创建时配置的主程序也会运行，必须能持续到 exec 结束。
    脚本退出后，本任务启动的容器会停止；带 --rm 的容器由 Docker 删除。
    单独使用 docker start 而不加 -a，或使用 docker run -d，会很快返回，
    不会延长任务寿命。需要等待原程序结束时使用 docker start -a。

submit 选项:
    --command "..."         以字符串指定命令；也可使用 -- CMD...
    --timeout DURATION      任务级执行时限（Go duration，例如 30m/90s）；
                            到点是硬截止：强制终止整个受控任务进程树及本任务
                            登记/启动的容器，未保存结果或检查点可能丢失。
                            请预留足够时间并主动保存检查点；排队等待不计入。
                            显式有限时限可让调度器在当前试探窗口与空闲设备
                            允许时让后续任务提前执行/回填，但不保证启动顺序、
                            不抢占已运行任务，也不会自动设置 --priority 1 或
                            绕过已有高优先级/设备约束。
                            关心优先级请显式使用 --priority；时限不是优先级。
                            --timeout 是总执行上限，不是 GPU 空闲阈值：持卡
                            任务持续空闲回收默认按所有已分配卡连续 900 秒低
                            利用率触发，由节点管理员配置；无论是否设置
                            --timeout 都不会豁免该策略。
                            省略只表示不设用户任务级时限，仍受节点管理员
                            NEU_BOX_COMMAND_TIMEOUT 上限和独立空闲回收约束。
    --workdir PATH          宿主机任务工作目录
    --env KEY[=VALUE]       显式传入环境变量，可重复
    --image IMAGE           旧的直接 Docker 目标入口；新任务建议使用
                            submit -- neubox docker run <Docker 参数...>
    --container-user USER   直接 Docker 目标内的执行用户
    --project               将当前目录挂载到容器的 /workspace
    --mount SRC:DST[:ro|rw] 挂载 Worker 节点上的路径；默认只读
    --output HOST[:DST]     挂载可写输出目录；默认 DST=/outputs

容器命令:
    neubox docker run <docker run 参数...>      参数原样传给 docker run
    neubox docker start <容器> [start 参数...]  启动已停止的受管容器
    neubox docker restart <容器>              重启运行中的受管容器
    neubox docker status <容器>               查看状态与当前授权

输出与环境:
    --json                  成功响应为 JSON；可位于子命令前或之后
    wait、submit --wait     单个任务持续输出日志；多任务或 --json 输出快照
    result --json           任务信息包含 log 字段
    NEU_BOX_URL             Worker 地址，默认 http://127.0.0.1:59075
    NEU_BOX_USER            沙盒与任务使用的用户名

本机节点维护:
    所有 neubox node 动作只管理当前机器，不读 NEU_BOX_URL，也不会到远程节点
    执行管理员操作；node status 的健康检查只连本机 worker.env 里的端口。
    需要 root 的动作请自己加 sudo（客户端不自动提权），缺少节点组件会直接报错。
    tasks/list 查看任务，check 是 Worker 连通性；node status 才看本机
    组件、服务与维护模式。
    setup/pause/resume/db/sandbox/test 由 neuboxd 随包发布的隐藏维护模式执行，
    它是独立短进程，不启动后台服务、不提供远程管理员接口；--config 可写在
    动作前或后，默认 /etc/neu-box/worker.env。
    日常升级用 neubox node update <package.rpm|deb>：暂停旧 Worker → 安装或同版本
    重装 → 用新程序 setup 并健康检查。本机尚未安装时用 dnf/apt install 装第一次。
    旧包名 neuboxd 的节点不能直接改名升级，node update 会在停服前拒绝并提示
    按部署手册做一次性人工迁移。
    目前只有 status 支持 --json；其他 node 动作会明确拒绝而不是输出伪 JSON。

完整示例: neubox help
"#;

const NODE_HELP: &str = r#"neubox node — 本机节点维护

只作用于运行命令的这台机器；不会根据 NEU_BOX_URL 去远程执行管理员操作。
需要 root 的动作按命令使用 sudo，客户端不会自动提权。

    neubox node status                  组件路径、服务状态、维护模式、健康检查
    neubox node setup [--timeout N]     配置 runtime 与 Docker、迁移数据库、启动 Worker
    neubox node pause [--timeout N]     排空任务、备份数据、清理设备后停服
    neubox node resume                  恢复仍在运行 Worker 的调度
    neubox node db <status|migrate|check|backup|restore> [--input FILE]
    neubox node sandbox <参数...>         native sandbox 管理命令
    neubox node test [pytest 参数...]    部署后实机验收套件
    neubox node update [--timeout N] [--skip-pause] <package.rpm|deb>
                                        暂停 → 安装或重装 → setup 并健康检查

全局选项（可写在动作前或后）:
    --config PATH                       本机 Worker 配置文件；优先级
                                        显式 --config > NEU_BOX_CONFIG > /etc 默认
    --json                              机器可读输出；目前仅 node status 支持

需要 root 的动作请自己加 sudo；客户端不会自动提权。node 命令不会访问
NEU_BOX_URL 指向的远端节点。

首次安装时 neubox 尚不存在，先用 dnf/apt install 安装 neubox 包（RPM 或 DEB），再用
neubox node setup 启动。日常升级用 neubox node update，不需要手改版本号。
"#;

impl<'a> App<'a> {
    pub(crate) fn print_help(&mut self) {
        let _ = self.out.write_all(HELP.as_bytes());
    }

    pub(crate) fn print_verbose_help(&mut self) {
        let _ = self.out.write_all(VERBOSE_HELP.as_bytes());
    }

    pub(crate) fn print_node_help(&mut self) {
        let _ = self.out.write_all(NODE_HELP.as_bytes());
    }
}

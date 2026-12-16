# NeuBox 节点验收

`neubox node test` 将参数交给随包安装的 `neu-box-deployment-tests`。
该程序由 `tools/acceptance` 编译，使用自己的用例筛选和 JUnit XML 输出。
旧的 pytest 插件及其参数不再适用。

## 离线检查

在仓库根目录执行。以下命令只检查程序和用例清单，不会提交任务或修改服务。

```bash
cargo build -p neubox-acceptance --locked --offline
target/debug/neu-box-deployment-tests --self-check
target/debug/neu-box-deployment-tests --collect-only -v
target/debug/neu-box-deployment-tests --collect-only -k 'host or scheduling'
```

已安装节点可运行 `sudo neubox node test --collect-only`。清单包含 73 个用例。
清单检查成功只说明程序可启动且用例能被发现。

| 分组 | 数量 | 检查范围 |
|---|---:|---|
| basic | 17 | API、版本、任务、日志、参数校验和资源限制 |
| host | 9 | 宿主机设备分配、排队、取消与释放 |
| isolation | 3 | 设备访问限制、保护池、状态采集 |
| multi | 9 | 多卡原子分配、并发、指定设备与外部占用 |
| scheduling | 5 | 队首阻塞、零卡任务、队列顺序和取消后的位置 |
| docker | 11 | runtime、容器归属登记、重启、隔离和回收 |
| submit | 13 | 客户端命令、脚本提交、容器操作和退出码 |
| maintenance | 6 | 暂停、重启恢复、排队任务保留、沙盒清理 |

## 实机验收

**完整运行会提交实际任务、占卡、执行容器操作，并可能停止和重新启动本机 Worker。**
请在专用测试机或维护窗口执行，事先备份数据、停止外部提交并确认节点空闲。
运行中仍可能有新任务到达，验收前的快照不能阻止其他客户端提交任务。

```bash
sudo neubox node test --help
sudo neubox node test --user "$USER" -k 'host or scheduling' -v
sudo neubox node test --user "$USER" --junit-xml /var/tmp/neubox-acceptance.xml
```

- 从普通账户调用 sudo 时可沿用调用者身份。从 root shell 调用时传入实际存在的非 root 用户名。
- 默认访问 `http://127.0.0.1:59075`。维护用例仅允许回环地址，并在暂停、停止等操作前比对
  `/maintenance` 计数和 `/tasks` 明细。发现其他任务、活动会话或无法确认归属时拒绝操作。
- 容器用例使用本机已有镜像，可用 `NEU_BOX_CONTAINER_IMAGE` 指定。缺少可选的 Docker 或镜像时
  相关用例可能跳过。已安装 Docker 但默认 runtime 不符、必需设备数量不足等情况会失败。
- `-k` 支持子串、括号及 `and`、`or`、`not`。`-q` 缩短输出，`-v` 显示详细信息。
  实机运行未选中任何用例或全部跳过时返回非零。请检查报告中的失败和跳过项。

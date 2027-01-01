# 分布式验证

## 任务如何运行

1. CLI 读取指定目录的当前内容，处理未提交和新增文件，生成带摘要的快照。提交后继续编辑只影响下一份快照。
2. 控制面把请求和任务状态持久化。相同的 `--key` 和输入返回同一个任务。相同键搭配不同内容会被拒绝。
3. Worker 主动拉取。只有原生沙箱可用且 OS、架构、工具链标签、CPU 和内存预算均匹配的节点能领取任务。节点本身还限制并发数。无匹配节点时任务保留在队列中，可查询 `orch nodes` 或取消。
4. Worker 确认租约，在独立临时目录解包和执行。它用心跳回传日志并接收取消信号。退出后只回传请求过的产物。
5. 断联 20 秒后 Worker 会请求停止本地执行。控制面超过 30 秒未收到续租时把任务标为 `unknown`，接受原执行尝试的迟到结果，避免自动重跑。确认上一次执行已经终止后才用新键重新提交。

## 工具链与隔离

Worker 在本机调用 MXC。Windows 使用 ProcessContainer，Linux 使用 Bubblewrap，macOS 使用 Seatbelt。使用 `orch nodes` 查看每个 Worker 的 `sandbox` 和 `reason`，使用 `orch runtimes` 查看控制面所在主机。缺少后端时不会回退到普通宿主进程。

在 Worker 上用 `ORCH_TOOLCHAIN_ROOTS` 明确允许只读工具目录。按操作系统的 PATH 分隔方式配置多个绝对目录。每个目录和其 bin 子目录加入沙箱 PATH。`--toolchain` 是调度标签，需与实际工具和依赖保持一致。Windows 任务使用可执行文件名或工作目录内的相对 .exe 路径。

沙箱默认禁止网络，使用全新的 HOME 和临时目录。准备离线依赖及编译器、链接器、SDK 后，再提交项目测试。资源请求用于调度和并发预算，不保证跨平台的内核级 CPU 或内存硬限制。不要向 Worker 授予生产管理凭据。

```sh
orch run --os linux --toolchain rust --cpu 2 --memory 4Gi --timeout 900 -- cargo test --offline
orch run --detach --artifact report.xml -- ./verify
orch logs JOB_ID
orch wait JOB_ID
orch artifacts JOB_ID --output ./results-JOB_ID
```

## 数据边界

使用同一信任域内的节点和用户。任务令牌可访问该控制面的任务和产物。快照、日志及产物会保存在控制面数据目录并通过 Raft 复制。节点间 Raft RPC 必须运行在受保护的隔离网络中。需要独立访问边界的团队应分开部署。

快照和产物各限制为 24 MiB、16,384 个普通文件。路径名总量限制为 2 MiB。当前按完整快照传输，单任务日志上限约 2 MiB。不要将数据目录、密钥和凭据放入待提交目录。内置过滤无法识别所有敏感信息。监控磁盘容量，长期高频提交会累积历史数据。

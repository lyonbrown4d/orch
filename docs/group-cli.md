# 任务组命令

用 `orch group` 一次提交多项独立检查。如果有足够的匹配节点和空闲资源，Worker 会并行执行这些检查。每个任务使用独立目录，不能依赖另一个任务在执行期间生成的文件。

## 提交计划

用 `orch pool` 查看可用资源，确认 Worker 已安装 Rust 工具链、rustfmt 和离线依赖。下面是仓库中的 `examples/agent-group.json`。

```json
{{#include ../examples/agent-group.json}}
```

在仓库根目录选择一种输入方式。

```sh
orch group run -f examples/agent-group.json --workspace . --timeout 30m
orch group run -f examples/agent-group.json --saved project --revision SNAPSHOT_ID --detach
```

第一条命令为整组捕获一次本地快照，只上传缺失内容。省略 `--workspace` 时使用当前目录。第二条命令读取本地计划，引用[已保存工作区](workspace-cli.md)的指定版本，无需再上传代码。两种输入方式互斥。

如果需要在断线后安全重试，首次提交时就指定 `--key KEY`，重试时保持键、任务和输入不变。默认每次调用会生成新键。

计划仅接受包含 1 到 64 项任务的 `tasks` 数组。CLI 读取的 UTF-8 JSON 文件不能超过 2 MiB。控制面补齐默认值后，任务定义总计不能超过 1 MiB。

| 任务字段 | 用途 |
| --- | --- |
| `name` | 组内唯一，长度为 1 到 128 个 ASCII 字符。首字符为字母或数字，其余还可使用点、下划线和连字符。 |
| `argv` | 可执行文件和每个参数分别写成字符串，Worker 直接执行命令。 |
| `os`、`arch`、`toolchains` | 可选的节点筛选条件。必须匹配所有指定的工具链标签。 |
| `cpu`、`memory_mb` | 申请的资源，默认为 1 核和 512 MiB。 |
| `timeout_secs` | 单项执行时限，默认 600 秒，范围为 1 到 86400 秒，不含排队时间。 |
| `artifacts` | 可选的产物相对路径列表，使用正斜杠。 |

## 跟踪和取消

加上 `--detach` 后命令打印组 ID 并退出。前台运行会将组 ID 写到标准错误并等待汇总结果。通过 `get` 找到各项任务的 ID 后，可以查看日志或将产物下载到新目录。

```sh
orch group list --limit 10
orch group list --after LAST_GROUP_ID --limit 10
orch group get GROUP_ID
orch group wait GROUP_ID --timeout 5m --json
orch logs JOB_ID
orch artifacts JOB_ID --output ./reports/JOB_ID
orch group cancel GROUP_ID
```

列表按创建时间从新到旧排列，每页默认 10 条，可选 1 到 20 条。取消请求只作用于未完成的任务，Worker 可能需要一段时间才能收到。前台 `run` 时按 Ctrl+C 会请求取消整组任务。在 `wait` 期间按 Ctrl+C 只停止等待。

两条命令的 `--timeout` 均包含排队时间，默认 30 分钟，范围为 1 秒到 24 小时，可写成 `90s` 或 `30m`。超过等待时限后，CLI 返回 124，远程任务继续运行。用 `orch group wait GROUP_ID` 可恢复等待。

## 在自动化脚本中使用

启用 `--json` 后，标准输出为一个组对象，`list` 返回组对象数组。顶层包含 `id`、`status`、`snapshot_id`、`created_ms` 和 `exit_code`，每个 `tasks[]` 项包含 `name` 和 `job`。排队或运行时 `exit_code` 为 null。本地提交还返回[上传指标](rust-cli.md#incremental-uploads)。

请核对 `snapshot_id` 与预期版本。若前台验证期间工作区发生变化，CLI 会在标准错误中提示。

`list`、`get`、`cancel` 和后台提交成功时返回 0。前台 `run` 和 `wait` 按[组状态](groups.md)返回汇总退出码。请结合状态区分任务失败、客户端等待超时、用户中断和客户端错误。

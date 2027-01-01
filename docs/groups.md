# 用一个快照并行验证多项任务

修改一段代码后，可以把编译检查和单元测试作为一组提交。控制面只保存一份输入快照，Worker 根据每项任务的系统、工具链和资源要求分别领取。所有成员在独立工作目录中运行，彼此看不到对方生成的文件。提交后继续改代码不会改变这次验证的输入。

## 从本地目录提交

先用 `orch nodes` 检查节点的沙箱和工具链。下面的示例在 orch 仓库根目录运行，需要带有 `rust` 标签、已准备好离线依赖的 Worker。将计划保存为 `verify.json`。

```json
{
  "tasks": [
    {
      "name": "check",
      "argv": ["cargo", "check", "--locked", "--offline", "-p", "orch-model"],
      "toolchains": ["rust"],
      "memory_mb": 1024
    },
    {
      "name": "unit",
      "argv": ["cargo", "test", "--locked", "--offline", "-p", "orch-workspace"],
      "toolchains": ["rust"],
      "cpu": 2,
      "memory_mb": 2048,
      "timeout_secs": 900
    }
  ]
}
```

```sh
orch group run -f verify.json --workspace . --key review-42-v1 --detach
```

`--detach` 返回组 ID。省略它会等待组结果。使用已保存的工作区时，用名称和完整修订号替代本地目录。修订号等于快照 ID。提交新组时，工作区当前修订号必须与指定值一致。

```sh
orch group run -f verify.json --saved review --revision SNAPSHOT_ID --key review-42-v2
```

任务名称区分大小写，组内唯一，长度为 1 到 128 个字符。首字符必须是英文字母或数字，其余字符还可以用 `_`、`.` 和 `-`。每组接收 1 到 64 项任务。CLI 接受最多 2 MiB 的 JSON 文件。控制面补齐默认值后，整个 `tasks` 数组的紧凑 JSON 不得超过 1 MiB。

每个成员都需要 `name` 和非空命令数组 `argv`。资源默认值为 1 个 CPU 核、512 MiB 内存和 600 秒执行时限。可选的 `os`、`arch`、`toolchains`、`artifacts` 与[单任务](compute.md)约束一致。控制面会先验证所有成员，再一次性将整组写入队列。某项配置无效时，其他成员也不会入队。没有匹配节点的成员会继续排队，其他成员仍可运行。

## 查看结果与取消

```sh
orch group list --limit 10
orch group list --after LAST_GROUP_ID --limit 10
orch group get GROUP_ID --json
orch group wait GROUP_ID --timeout 30m
orch logs JOB_ID
orch artifacts JOB_ID --output ./reports/JOB_ID
orch group cancel GROUP_ID
```

`get` 返回各项任务名称和作业 ID。用成员的作业 ID 查看日志或下载声明过的产物。列表按创建时间倒序返回，默认每页 10 组，最多 20 组。用上一页最后一个组 ID 作为下一页的 `--after`。

`group run` 和 `group wait` 默认最多等待 30 分钟。等待超时返回 124，远程任务继续运行。按 Ctrl+C 中断前台 `group run` 会请求取消任务组，中断 `group wait` 仅停止观察。两种中断都返回 130。

`group cancel` 逐项请求取消尚未结束的成员。已运行的任务需要等待 Worker 确认终止。请求中断时可以再次执行同一命令，已经完成的成员保留原结果。

## 组状态与退出码

所有任务都在排队时，组状态为 `pending`。只要仍有任务未结束且整组不再全部排队，组状态为 `running`。这两种状态的 `exit_code` 为 `null`。所有成员都有结果后，按下表从上到下确定组状态。

| 条件 | 组状态 | 退出码 |
| --- | --- | --- |
| 有成员失联且结果未知 | `unknown` | 125 |
| 有成员失败或执行超时 | `failed` | 取计划声明顺序中首个失败成员的非零退出码，执行超时为 124，缺失或为零时返回 1 |
| 有成员被取消 | `cancelled` | 130 |
| 全部成功 | `succeeded` | 0 |

成员完成的先后顺序不会改变失败码。失联成员仍占用预留资源，原 Worker 的迟到结果可以更新组状态。处理永久失联节点时，参阅[失联恢复](compute.md#失联恢复和历史记录)。

## API 与幂等性

`POST /api/v1/groups` 使用 Compute 凭据。请求包含 `key`、`tasks`，以及 `snapshot` 或 `workspace` 二者之一。`snapshot` 使用与增量提交相同的 Transfer 结构。引用的数据已从控制面缓存过期时，服务端返回 412，客户端可补齐缺少的内容并用原键重试。`workspace` 需要同时提供 `name` 和 `revision`。

`GET /api/v1/groups/{id}` 和 `POST /api/v1/groups/{id}/cancel` 返回同样的组对象，字段包括 `id`、`status`、`exit_code`、`snapshot_id`、`created_ms` 和按计划顺序排列的 `tasks`。每个成员包含 `name` 与完整的 `job`。`GET /api/v1/groups?limit=10&after=GROUP_ID` 返回组对象数组。

组幂等键不能为空，最长 160 个 UTF-8 字节。相同键、相同输入来源和修订、相同任务定义和顺序返回原组。显式填写相同的默认值不改变任务定义。已提交的组固定在当时的修订上，之后移动或删除工作区不影响组内任务。更换输入或重排任务时必须换新键，否则返回 409。

控制面在最后一个成员确认结束 30 天后清理整组记录、成员日志、产物及组幂等键。每个成员结束时释放自己的快照引用，其他成员仍可使用同一份输入。

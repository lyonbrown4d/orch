# 查看 Compute 资源池

当一次提交了多个验证任务，先用 `orch pool` 检查队列，再看单个 Worker 是否有足够的 CPU、内存和并发槽位。沿用提交任务时的 `ORCH_SERVER` 和 `ORCH_TOKEN`。此命令只读，不需要管理令牌。生产服务的调度容量另见[部署与运维](services.md)。

```sh
orch pool
orch pool --watch
orch pool --watch --interval 5
orch --json pool
orch --json pool --watch --interval 5
```

`--watch` 默认每 2 秒刷新，可用 `--interval` 指定 1 到 3600 秒。按 Ctrl+C 停止。与 `--json` 合用时，每行输出一个完整的 JSON 对象，便于收集时间序列。

## 判断还能接多少任务

表格中 CPU、RAM MiB、SLOTS 三列均按“空闲 / 已预留 / 配置总量”显示。例如下面这个 Worker 配置了 4 核、8192 MiB 和 2 个并发槽位。

```text
WORKER      STATE    SEEN      CPU      RAM MiB           SLOTS
build-a     ready    2s        2/2/4    6144/2048/8192    1/1/2
```

此时它还能接一个最多 2 核、6144 MiB 的任务。即便其他节点还有大量空闲资源，一个请求 3 核的任务也无法在该节点运行。任务必须同时满足**同一台机器**的预算、平台和工具链条件。用 `orch --json pool` 核对 `workers[].node.os`、`arch` 和 `toolchains`。

| 状态 | 调度含义 |
| --- | --- |
| `ready` | Worker 在线且沙箱已就绪，是否能接新任务还要看三项剩余预算 |
| `unavailable` | Worker 在线但没有可用沙箱，检查表格中的诊断信息或 `node.reason` |
| `offline` | 控制面已至少 30 秒没有记录到联系，旧任务可能仍在运行 |

`totals.total` 统计所有已登记节点的配置量，包含离线节点。`totals.reserved` 统计所有仍被占用的预算。`totals.free` 只累加 `ready` 节点各项未预留的额度。各项独立统计，例如没有并发槽位的节点仍可能显示剩余内存。空闲的离线节点会在超过 30 天后由后台清理。

## 区分主机负载和 Worker 预算

`HOST CPU` 是主机整体 CPU 使用率，`HOST MiB USED/TOTAL` 是主机内存已用量和总量，包含 Worker 以外的进程。调度器按配置与已承诺的预算接单，主机采样仅用于观察。若主机持续繁忙而账面仍有余量，可检查其他进程，或调整 Worker 的 `--cpu`、`--memory-mb` 和 `--concurrency`。

- `SEEN` 对应 `age_ms`，表示距控制面最近一次持久化的 Worker 登记或运行心跳过去了多久。写入会合并，时间可能落后数秒。
- `SAMPLE AGE` 对应 `load_age_ms`，从控制面首次收到本次采样时起算。CPU 使用率来自相邻两次采样之间的统计值。长轮询重试和运行心跳不会刷新采样时间。
- Worker 满载时可能停止领取任务，心跳仍正常，但负载读数会变旧。达到 30 秒的读数标为 `stale`。没有可用读数时表格显示 `-`，JSON 中 `load` 和 `load_age_ms` 均为 `null`。

## 排查等待时间增长

| 队列字段 | 含义 |
| --- | --- |
| `pending` | 等待符合条件的 Worker |
| `reserved` | 已领取，等待首次心跳授权执行 |
| `running` | 已授权执行，结果尚未提交 |
| `unknown` | 租约失效后仍未确认终止的任务，继续占用资源 |
| `oldest_wait_ms` | 最早排队任务距首次提交的毫秒数，队列为空时为 `null` |

若 `pending` 和 `oldest_wait_ms` 持续增长，先检查是否有可匹配的单机预算，再检查沙箱状态与平台标签。若 `unknown` 长时间不下降，先核对原 Worker 上的进程和结果回传状态，避免重复执行。升级前建议先排空旧 Worker。旧版账本没有状态细分时，该节点的已占用槽位暂记为 `unknown`，直到所有预留均已释放。

`GET /api/v1/pool` 返回 `time_ms`（控制面开始读取时的 Unix 毫秒时间）、`workers`、`totals` 和 `queue`。控制面按页读取登记账本和待处理索引，不扫描历史任务。读取过程中任务仍可流转，各页之间可能出现短暂偏差。以实际领取时的调度结果为准。

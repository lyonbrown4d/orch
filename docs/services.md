# 部署与运维

使用管理凭据连接测试集群。示例要求有一个启用 Docker 的服务节点，主机 8080 端口可用。执行机可用的运行时由[节点配置](rust-config.md)和[运行时依赖](drivers.md)共同决定。

## 部署前检查

```sh
orch health
orch get service-nodes
orch validate -f examples/quick-start.orch
orch parse -f examples/quick-start.orch
```

检查渲染后的镜像、端口、挂载和命令。为不同环境使用一致的 `--namespace` 参数。命名空间按名称做逻辑分组，授权仍覆盖整个控制面。

## 判断节点能否接收新服务

运行 `orch --json get service-nodes`，先确认节点的 `reachable` 为真，并在 `runtimes` 中找到所需运行时。CPU 以毫核计，1000 毫核等于 1 核。内存以字节计。两种资源分别计算，新增实例必须同时满足两项要求。

| CPU 字段 | 内存字段 | 含义 |
| --- | --- | --- |
| `cpu_millis` | `memory_bytes` | 节点总量 |
| `available_cpu_millis` | `available_memory_bytes` | 采样时的空闲量，随主机负载变化 |
| `compute_cpu_millis` | `compute_memory_bytes` | 同进程本地 Compute Worker 的固定预算 |
| `reserved_cpu_millis` | `reserved_memory_bytes` | 服务预留量，含尚未清理的旧实例 |
| `free_cpu_millis` | `free_memory_bytes` | 可供新实例申请的余量 |

调度器从节点总量中扣除 Compute 预算和服务预留量，再取剩余量与实测空闲量的较小值，最低为零。例如一台 8 核机器给 Compute 分配 4 核、给现有服务预留 1 核，即使采样时空闲 6 核，新服务也最多能申请 3 核。若采样时仅空闲 2 核，上限就降为 2 核。原地更新时，调度器按新规格核算预留量，只对增加的部分检查实测空闲量。

使用 `--local-worker` 时，即使 Compute 没有在跑任务，服务也不能借用它的预算。默认分给 Compute 一半的 CPU 核数（向下取整，至少 1 核）和一半的内存（最多 2048 MiB）。可通过 `--cpu` 和 `--memory-mb` 调整。单核节点启用本地 Worker 后，没有可供服务预留的 CPU。独立启动的 Worker 不参与这项静态划分。未声明的资源按零预留，实际用量仍会影响后续采样。运行时能否强制限制资源取决于[驱动](drivers.md)。

## 部署与观察

```sh
orch apply -f examples/quick-start.orch
orch wait-app quick-start --for running --timeout 2m
orch describe app quick-start
orch logs quick-start --workload web --tail 100
orch stack history quick-start
orch events
```

健康实例重复应用相同清单不会创建新版本。修改清单后重新部署，检查服务状态和流量。若新版本异常且存在历史版本，执行 `orch rollback quick-start`。回滚恢复服务配置，数据库结构和卷内数据需要应用自身的恢复流程。

## 维护与迁移

`start`、`stop`、`restart`、`migrate`、`rebalance` 和 `failover` 默认作用于应用。可重复传入 `--workload` 选择多个实例，例如 `orch restart shop --workload api --workload web`。控制面先校验整批并提交计划，再调用驱动。计划提交后，各实例可能在不同时间完成，可用 `orch describe app shop` 查看进度。`rollback` 和 `delete` 只接受整个应用。

- `orch migrate quick-start --to NODE` 指定目的节点。`orch rebalance quick-start` 重新评估可选节点，结果可能保持不变。跨节点移动前用 `orch get volumes` 检查卷绑定，带本地卷的实例不能直接迁到另一节点。
- `orch failover quick-start` 只转移失败的实例，可用 `--to NODE` 指定不同于原节点的目标。若显式选择中包含未失败的实例，整批请求会被拒绝。执行前先隔离失联节点，避免旧进程继续写入。无卷的无状态服务可能在旧进程确认停止前恢复，控制面会保留源节点上的资源预留并重试清理。

结束示例时执行 `orch delete quick-start`。删除容器时保留命名卷。

## 验证候选节点和资源预留

将下面的清单保存为 `placement.orch`，把候选名替换为测试集群的节点名。至少一个候选节点须允许 Docker 且有 500 毫核、256 MiB 余量。

```toml
name = "placement-demo"

[service.web]
image = "nginx:alpine"
resources = "500m/256Mi"
candidates = ["node-b", "node-a"]
```

省略 `candidates` 或传空列表时可使用所有合格节点。非空列表限定可选范围，节点名不能重复。若同时设置 `node`，它必须在列表中，调度器只会使用该节点。对没有固定节点的新实例，调度器先排除不可达、运行时不匹配、端口冲突或资源不足的节点，再依次比较放置后的最大资源预留比例、实例数量、空闲 CPU 比例和空闲内存量。各项相同才按列表顺序选择。重新应用时，仍符合候选范围的原节点通常会保留。

```sh
orch validate -f placement.orch
orch --json get service-nodes
orch apply -f placement.orch
orch wait-app placement-demo --for running --timeout 2m
orch describe app placement-demo
orch --json get service-nodes
```

在没有其他部署变动的测试集群中，首次部署后，所选节点的 `reserved_cpu_millis` 应增加 500，`reserved_memory_bytes` 应增加 268435456。实测空闲量可能同时变化。再选一个列表外的节点名执行下面的迁移，预期第一条命令失败，第二条显示原节点未变。最后删除测试应用。

```sh
orch migrate placement-demo --workload web --to node-c
orch describe app placement-demo
orch delete placement-demo
```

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

使用 `orch restart quick-start --workload web` 只重启指定实例。跨节点移动前用 `orch get volumes` 检查本地卷，并确认源端停止写入。无状态服务可用 `orch migrate quick-start --to NODE` 指定节点，或 `orch rebalance quick-start` 重新分配。失联节点仍可能运行旧进程，执行显式故障转移前需要约束副作用。

结束示例时执行 `orch delete quick-start`。删除容器时保留命名卷。

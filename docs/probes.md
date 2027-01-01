# 服务探针

一个实例可能已启动，但还在加载数据或等待依赖。通过 `health` 分别定义启动、流量接入和存活条件，避免把短暂的依赖故障当成进程故障。

以下 YAML 使用完整的工作负载结构。三个探针都可独立省略。

```yaml
name: shop
workloads:
  - name: web
    spec:
      image: nginx:alpine
    host: shop.example.test
    port: 80
    path: /
    health:
      startup:
        port: 80
        start_period_ms: 1000
        retries: 6
      readiness:
        port: 80
        path: /
        timeout_ms: 1500
      liveness:
        exec: ["nginx", "-t"]
        retries: 3
        interval_ms: 10000
```

## 探针如何影响服务

| 探针 | 何时执行 | 检查失败时 |
| --- | --- | --- |
| `startup` | 启动后执行，首次成功后停止 | 保持 `not_ready`，不运行其余探针。连续失败达到阈值后交给重启策略 |
| `readiness` | 启动检查通过后持续执行 | 未首次通过或连续失败达到阈值时撤出 DNS 与 Ingress。保留进程和重启预算，成功后自动恢复路由 |
| `liveness` | 启动检查通过后持续执行，包括未就绪期间 | 单次成功会清零连续失败次数。达到阈值才报告故障，恢复仍受重启策略、延迟和预算约束 |

未配置启动检查时，其他两种探针直接开始。未配置就绪检查时，启动完成且没有存活故障即可接收流量。进程已经退出时直接处理退出状态，探针阈值只用于仍在运行的进程。

## 配置检查

- 仅设置 `port` 执行 TCP 连接检查。设置 `port` 和 `path` 执行 HTTP GET，路径以 `/` 开头。检查实例地址上的服务端口。HTTP 200 到 399 视为成功，不跟随重定向。
- 设置 `exec` 执行参数数组，退出码 0 表示成功。不能同时设置 `path` 或 `port`。支持 process、Docker、Podman 和 containerd。使用快速、只读且自身有超时的命令，容器内的命令可能在本地 CLI 超时后继续运行。
- 同一个工作负载只能使用新 `health` 或旧的 `health_port`、`health_timeout_secs`、`spec.health_path`、`spec.health_exec`。旧字段仍沿用单一检查的恢复逻辑。

| 参数 | 默认值 | 含义 |
| --- | --- | --- |
| `interval_ms` | 1000 | 相邻检查的最小间隔，最多一天 |
| `timeout_ms` | 2000 | 单次检查的最长等待时间，最多 60000 毫秒 |
| `start_period_ms` | 0 | 首次检查前的等待时间，最多一天。就绪和存活探针从启动检查通过时算起 |
| `retries` | 启动及存活 30，就绪 1 | 触发状态变化的连续失败次数，最多 1000 |

参数为 0 或省略时采用默认值。Worker 在控制面巡检时采样，每轮每个阶段最多执行一次。实际频率受巡检周期和调度延迟影响，错过的时间段不会计为失败。探针计数保存在 Worker 内存中。实例重新启动、探针配置改变或 Worker 重启后会重新观察。

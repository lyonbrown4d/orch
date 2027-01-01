# 从 Go 版切换到 Rust 版

以 Git 提交 `c62c022` 为旧版基线。新版本保留服务调度，并增加独立的 Compute 队列。控制面 API、配置、清单、存储和 VPN 协议都有变化，不支持原地读取旧状态或混合版本组集群。

## 功能对应

| 原有功能 | Rust 版入口 | 切换时的检查 |
| --- | --- | --- |
| CLI、部署与 Stack | [命令参考](rust-cli.md) | 应用操作直接传应用名。用 `wait-app` 等待服务，用 `wait` 等待计算任务 |
| 解析、Compose、编辑器 | [清单](manifests.md)、`orch-lsp` | .orch 改用 TOML。环境变量按需显式传入。重新执行 parse 和 validate |
| 服务节点 | `--service-peer NAME=URL`、`orch get service-nodes` | 服务调度和计算 Worker 使用不同的身份、接口和能力模型 |
| 运行时 | [支持矩阵](drivers.md) | Docker、Podman 使用本机 CLI，containerd 使用 crictl。Firecracker 使用准备好的 VM 配置。按需安装运行时 |
| 生命周期 | `apply`、`stop`、`start`、`restart`、`rollback`、`delete` | 比较版本、依赖顺序、探针、服务日志、重试策略和事件 |
| 移动与故障恢复 | `migrate`、`failover`、`rebalance` | 确认原节点已停止写入。断连节点上的无状态进程在重新连接前可能仍在运行。禁止把本地卷视为共享存储 |
| 共识、发现 | [Raft](raft.md)、[Gossip](discovery.md) | 使用 OpenRaft 和 redb 重新引导。集群模式下由管理员在 Leader 上授权新节点，待日志追平后在线加入投票组。现有节点无需重启，变更期间需保持多数派 |
| 服务 DNS、主机 DNS、入口 | [网络配置](network.md)、`orch host-dns plan` | 验证服务名、证书、域名和上游 ACL，再单独配置系统解析器 |
| VPN | [WireGuard](rust-vpn.md) | 两端都需重配。准备操作系统组件和新密钥，核对路由后再切换 |
| 可观测性 | `orch diagnostics`、`orch events`、`/metrics`、`/swagger-ui/` | 对照新接口和指标名称更新运维脚本及告警 |

## 从首个 Rust 版本切换

本次对齐调整了存储和通信协议。以 `8b1d2b2` 为起点升级时，请重新引导集群并从源清单部署。不要混用新旧控制面或 Worker。

- 先停止提交，等待旧队列中所有任务结束，单独保存日志和产物。新队列使用逐任务记录和独立的预留、租约、历史索引，无法自动导入旧的 `compute/jobs/v1`。
- 核对带点应用名和命名空间。将原始应用名和 `--namespace` 分开传递。旧名称无法可靠还原命名空间。
- 记录各卷在原节点的物理名称。新服务默认隔离命名卷，在原节点继续使用已有数据时按[服务卷说明](volumes.md)显式声明旧卷，先用副本验证。
- 检查服务节点的预算与候选集。启用 `--local-worker` 会从服务预算中扣除预留。自定义 DNS 区域后需重新创建依赖容器，更新搜索域。

## 独立演练

1. 保存旧版本二进制、配置、部署清单及卷备份。保留旧集群的数据目录。旧版说明可用 `git show c62c022:docs/release-beta.md` 检索。
2. 使用单独的目录、端口、域名、凭据和测试卷搭建 Rust 集群。为每台机器设置唯一的节点名和 Raft ID。外部 API 使用 HTTPS，Raft RPC 使用受保护的专网。
3. 先运行 [构建与验证](verification.md) 的本地测试。再在目标平台独立验证实例接管、发布回滚、重启、投票变更、DNS 和入口。可在隔离的 Docker 环境中用 `scripts/rust-smoke.ps1 -Docker` 检查容器生命周期，需预先准备本地镜像。
4. 生产切换前先停写并确认旧调度器无法再次启动原实例，随后按存储系统的恢复流程挂载数据，再启用 Rust 部署。切换客户端和入口之前核对关键数据与健康探针。
5. 如需回退，先停止新实例并隔离新调度器，按业务数据的恢复点处理切换后的写入。使用保留的旧配置及数据恢复旧版本。不可直接把 Rust 数据目录交给旧版本。

版本切换与系统安装需要单独安排维护窗口。构建和本地测试不会执行生产切换。

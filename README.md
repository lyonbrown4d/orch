# orch

orch 用同一个 Rust 控制面调度两类工作负载。

- **Services** 负责长期运行的服务，保存期望状态、部署版本和节点分配，提供健康检查、重启、回滚、迁移、服务发现和 HTTP 入口。
- **Compute** 让开发者和 AI Agent 把当前工作目录交给匹配的 Worker 验证，取回日志、产物和退出码。提交端只需要 `orch`。执行端由 `orch-server` 直接调用 Microsoft MXC，不要求 Docker 或 Kubernetes。

两类任务共用主机时，`--local-worker` 会从服务预算中预留 Compute 容量。首次验证真实项目请先检查[工具链与离线依赖](docs/toolchains.md)，再按[多 Agent 验证基线](docs/benchmarks.md)测量并发收益。升级前请查看[队列、应用名和卷的迁移说明](docs/migration.md)。

仓库使用 Cargo workspace。四个入口是 `orch`、`orch-server`、`orch-lsp` 和 `orch-vpn`。发行与平台依赖见[安装指南](packaging/README.md)。Go 基线保存在提交 `c62c022`，新版本使用独立数据目录和新的清单、API 与共识存储格式。

## 使用手册

[目录](docs/SUMMARY.md) · [快速上手](docs/quick-start.md) · [多节点验证](docs/distributed.md) · [服务运维](docs/services.md)

安装 mdBook 0.5.4 后，在仓库根目录运行 `mdbook build`，打开 `target/book/index.html`。运行 `task docs` 可同时检查本地链接。应用程序运行时无需 mdBook。

## 多 Agent 并行验证

执行机可通过 [Worker 加入命令](docs/join.md)连接受信任的控制面。开发机设置 `ORCH_SERVER` 和计算凭据 `ORCH_TOKEN` 后，可以先查看可用资源，再把同一份代码发给多个检查任务。仓库内的[示例任务组](examples/agent-group.json)需要 Rust 工具链、rustfmt 和对应的离线依赖。

```sh
orch pool
orch group run -f examples/agent-group.json --workspace .
```

需要多次复用同一份输入时，先用 [orch workspace push](docs/workspace-cli.md) 保存版本，再用[任务组](docs/group-cli.md)指定名称与版本。也可以把 `orch mcp --workspace <项目绝对路径>` 配成 [MCP 标准输入输出服务](docs/mcp.md)，让 Agent 直接提交任务并读取结果。所有使用同一计算凭据的调用方都应属于同一信任域。

## 构建与验证

安装 Rust 和对应平台的本地编译工具。Windows 使用 MSVC。Linux 构建依赖见 [CI](.github/workflows/ci.yml)。

Rust 单文件上限为 **300 行**，超限按职责拆分。通用能力优先复用成熟第三方库。详见[工程规范与检查](docs/verification.md)。运行 `task lint` 可一次检查格式、行数和 Clippy。

```sh
cargo build --locked --workspace --bins
cargo test --locked --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets
```

将 `target/debug` 加入当前终端的 PATH 或使用完整路径。以下测试在临时目录和回环端口启动独立节点，需要 PowerShell 7.2+。第二条还需要本机能创建原生沙箱。

```powershell
pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -Cluster
pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -ComputeOnly -Native
```

## 在 Windows 上运行第一个任务

在系统支持 MXC 的开发机上，先给两个终端注入相同的随机 `ORCH_TOKEN`。在第一个终端中启动开发节点。数据目录应在待验证项目之外。

```powershell
orch-server --node dev --local-worker --concurrency 2 --data-dir "$env:LOCALAPPDATA\orch-dev"
```

第二个终端使用默认的 `http://127.0.0.1:17443`。以下示例只提交一份临时输入文件。

```powershell
orch ready --wait --timeout 30s
orch nodes
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString('N')))
Set-Content -LiteralPath (Join-Path $work.FullName 'input.txt') -Value 'orch'
orch run --workspace $work.FullName --os windows -- sort.exe input.txt
orch jobs --json
```

多机部署时，控制面单独启动，在每台执行机上设置专用 `ORCH_WORKER_TOKEN`，使用 `orch-server --worker-only --controller https://control.example.org --node build-a --toolchain rust`。同一令牌也要配置在控制面。提交机使用 `ORCH_SERVER` 指向控制面。远程访问要求配置 TLS 和独立管理凭据。详见[节点配置](docs/rust-config.md)和[执行环境](docs/compute.md)。

## 管理生产服务

默认关闭本地 Compute Worker。单独设置 `ORCH_ADMIN_TOKEN`，仅向可信操作员授予服务部署权限。下面的验证在本地完成。执行部署需要目标节点已启用对应的服务运行时。

```sh
orch validate -f examples/quick-start.orch
orch parse -f examples/placement.yaml --var NODE_A=local --var NODE_B=server-b
orch get service-nodes
orch apply -f examples/quick-start.orch
orch describe app quick-start
orch stack history quick-start
orch events
```

[快速示例](examples/quick-start.orch)使用 Docker，映射主机 8080 端口。其他运行时的依赖和能力见[运行时矩阵](crates/drivers/README.md)。移动服务前检查 `orch get volumes`。调度不会跨机器复制本地卷。

## 分布式快照存储（实验性）

可在 `orch-server` 进程内启用 [iroh 多副本存储](docs/storage.md)，将计算输入、命名工作区、任务产物和管理员推送的目录快照分散保存到受信节点。默认关闭。启用时，所有控制节点都要配置存储，Worker 也可提供磁盘空间。管理端用 `orch storage status` 查看副本，用 `orch volume list` 查看保留的快照版本。快照卷只支持显式推送和拉取，服务挂载、迁移限制保持不变。见[双节点配置](examples/storage.yaml)。

## 文档

| 场景 | 入口 |
| --- | --- |
| 命令行与清单 | [CLI](docs/rust-cli.md) · [清单、Compose 与变量](docs/manifests.md) · [有状态示例](examples/stateful.orch) |
| 控制平面 | [配置](docs/rust-config.md) · [共识与成员变更](crates/consensus/README.md) · [Gossip](crates/discovery/README.md) |
| 网络与运维 | [DNS 与 Ingress](docs/network.md) · [TLS 与 OpenAPI](docs/transport.md) · [VPN](docs/rust-vpn.md) · [指标和追踪](crates/observability/README.md) |
| 升级与验证 | [切换指南](docs/migration.md) · [发布](packaging/README.md) · [后续工作](ROADMAP.md) |

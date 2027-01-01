# 构建与验证

仓库使用 Rust stable 和 Cargo.lock。构建命令在仓库根目录运行。

## Rust 文件与依赖规范

每个 Rust 源文件经 `rustfmt` 格式化后最多 **300 行**。空行、注释、测试、平台专用实现和构建脚本都计入。最后一行没有换行符也计为一行。检查器扫描工作树中的 `.rs` 文件，包括尚未提交或注册为模块的新文件，跳过根目录下的构建产物、运行数据和 Git 元数据。

文件超限时，按职责拆成可单独理解和测试的模块。例如控制面配置分为参数声明、配置来源、校验和测试，入口负责组装。模块间优先使用私有或 `pub(super)` 接口。保留必要注释和测试，禁止靠压行、跳过格式化、分成编号文件或 `include!` 拼接来规避限制。

通用能力优先复用已有依赖、标准库和成熟第三方库。引入依赖前评估维护情况、许可、平台支持和传递依赖，只启用所需功能，更新锁文件。选择自行实现通用能力时，在变更说明里写明现有方案的具体缺口。调度策略、权限判断等项目规则应保留清晰的业务边界。

单独运行 `cargo test --locked -p orch-quality -- --nocapture` 或 `task lint:rust-size` 可检查行数。检查失败会列出所有超限路径与实际行数。完整的 `task lint`、工作区测试和 CI 都会执行检查。第三方库的选择由代码评审确认。

## 本地检查

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets
cargo test --locked --workspace
cargo build --locked --workspace --bins
```

PowerShell 7.2+ 集成测试使用独立目录和回环端口。第一条检查服务生命周期、DNS、Ingress、跨节点迁移、故障转移、选主和多数派。第二条运行两个本地 MXC Worker，验证快照和产物隔离。仅在原生后端可用时执行第二条。

```powershell
pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -Cluster
pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -ComputeOnly -Native
```

安装[基准测试依赖](benchmarks.md)与 OpenSSL 3 后，可在本机测试增量传输和跨机器客户端。下列集成测试只使用临时回环 HTTPS 控制面和临时 MXC Worker。Windows 仅在运行仓库内可信样例的临时 Worker 上启用 Win32k 兼容选项。

```sh
python -B -m unittest discover -s scripts -p test_benchmark.py
python -B scripts/verify-incremental.py --bin-dir target/debug
python -B scripts/verify-agent.py --bin-dir target/debug
```

测试依次验证全新上传、相同快照零内容上传、只传一个变化文件、绕过缓存完整提交。Node 每次写入自己的依赖副本，脚本检查原始种子不变，并从 Worker 日志确认后三次命中缓存且没有再次读取种子内容。随后用远程基准客户端通过临时 CA 连接这两个 Worker 所在的控制面，核对并发结果。独立机器的验证条件见[独立机器验收](remote-validation.md)。

`verify-agent.py` 另建一套临时 HTTPS 环境，检查工作区版本冲突、两个 Worker 并行验证、任务组取消和资源释放，再通过标准输入输出调用全部 13 个 MCP 工具。最后以指定的回环地址加入第三个 Worker，向它派发任务并核对产物，不发送局域网发现广播。使用 `--only cli`、`--only mcp` 或 `--only join` 可单独运行一组。

## 发布前验收

普通 CI 在 Linux、Windows 和 macOS 上检查临时服务和 Worker 协议。模拟 Worker 用同一会话轮询，验证首个心跳前任务处于 `reserved`，并覆盖日志重放、失败退出码与重启恢复。Linux 另跑三节点 Raft 测试，macOS 用 Seatbelt 跑两个真实 Worker。

手动触发 GitHub Actions 的 **Rust release gate**，或推送发布标签时，还会执行以下检查。任一失败均阻止创建发布草稿。

- Linux 主机使用 Bubblewrap 验证两个独立 Worker 的标签路由、快照和产物。随后执行 [多 Agent 验证基线](benchmarks.md)，按 1、2、4 路并发运行 Rust、Go 和 Node 样例。报告单独上传为 `orch-benchmark`，反映同机多进程环境。
- 在独立构建机上用 Docker 和 Podman 创建有状态服务。写入卷后重建容器，确认容器 ID 变化、节点未变、数据可读，再删除测试应用和卷。
- `scripts/smoke-dind.sh` 在 GitHub 托管的临时 Linux 主机上启动三个特权 DinD 容器。每个 Raft 节点只连自己的 Unix 套接字，内层引擎没有外网。检查三节点分布、集中迁移、重平衡、故障实例替换和健康实例保留，再验证本地卷拒绝跨节点迁移。不要在共享服务主机上运行该脚本。

标签构建用同一份版本号、Git 提交和 UTC 构建日期编译各平台程序。工作流解压六个平台归档，并在对应架构的临时 Linux 容器内安装、验证和卸载 DEB、RPM、APK。验收会核对四个可执行文件的版本和服务诊断信息。发布草稿只包含六个归档、六个系统包和 `SHA256SUMS`，渲染后的手册位于每个归档的 `book/` 目录内。

## 本地构建手册

安装 mdBook 0.5.4 和 Python 3 后，在仓库根目录执行以下命令。输出入口是 `target/book/index.html`。章节顺序在 `docs/SUMMARY.md` 中维护。示例、运行时与部署说明从仓库源文件引入。

```sh
mdbook build
python scripts/check-book.py target/book
```

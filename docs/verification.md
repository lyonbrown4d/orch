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

## 本地构建手册

安装 mdBook 0.5.4 和 Python 3 后，在仓库根目录执行以下命令。输出入口是 `target/book/index.html`。章节顺序在 `docs/SUMMARY.md` 中维护。示例、运行时与部署说明从仓库源文件引入。

```sh
mdbook build
python scripts/check-book.py target/book
```

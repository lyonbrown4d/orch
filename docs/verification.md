# 构建与验证

仓库使用 Rust stable 和 Cargo.lock。构建命令在仓库根目录运行。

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

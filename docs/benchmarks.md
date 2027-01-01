# 多 Agent 验证基线

这组测试模拟多个 Agent 在同一项目的不同工作目录修改同名源文件。每路由独立进程调用真实的 Rust、Go 或 Node 测试工具。分布式组启动独立的控制面和最多四个 MXC Worker，使用回环端口。它验证真实调度和隔离开销，不能据此推算多台物理机的加速比。

## 准备

Windows 测试会为运行仓库内样例的临时 Worker 单独启用[Win32k 兼容选项](toolchains.md)。仅在可信样例和独立测试环境下运行。不会更改系统配置或已部署的 Worker。

在源码仓库根目录执行。使用 Python 3.11 以上版本、Git 和 psutil 5.9 以上版本。建议把 psutil 安装在单独的 Python 虚拟环境。编译后端和沙箱依赖见[安装指南](installation.md)。测试命令默认使用 `target/debug` 中的程序。需要报告发布构建时，改用 `--bin-dir target/release` 并记录编译配置。

```sh
python -m pip install "psutil>=5.9"
cargo fetch --locked
cargo build --locked --workspace --bins
python scripts/benchmark.py --bin-dir target/debug --languages rust go node --concurrency 1 2 4 --rounds 2 --output target/benchmark.json
```

| 样例 | Worker 运行的命令 | 依赖与预期失败退出码 |
| --- | --- | --- |
| `examples/benchmarks/rust` | `cargo test --locked --offline --lib` | 使用已锁定的 itoa 1.0.19 格式化整数。需要 Rust、Cargo 和可用的本地链接器。断言失败返回 101 |
| `examples/benchmarks/go` | `go test -count=1 -v .` | Go 1.21 以上，使用标准库，断言失败返回 1 |
| `examples/benchmarks/node` | `node --test test.js` | Node 20 以上，使用内置测试运行器，断言失败返回 1 |

脚本按语言查找实际工具目录，分别取 Rust sysroot、GOROOT 和 Node 解释器所在目录。Rust 在计时前调用 `cargo vendor --locked --offline`，在临时样例中生成独立的依赖目录和配置，使用预先下载的 Cargo 缓存。缺少运行条件时脚本会报错退出，不会回退到宿主机执行分布式任务。

Windows 的 MSVC 目标需要安装 Visual Studio C++ 生成工具和 Windows SDK。脚本通过 vswhere 和注册表定位对应架构的 MSVC、UM、UCRT 库目录，将这三个目录、MSVC 链接器目录和 Rust sysroot 以只读方式提供给 Worker。样例使用 `link.exe`，关闭增量链接和调试信息。链接配置写入临时样例的 `.cargo/config.toml`。Worker 在任务私有 Cargo 目录中为编译器与链接器设置可写的临时目录。

使用 `python scripts/verify-compute.py --bin-dir target/debug` 单独验证任务取消。该检查在临时目录启动长期服务和两个 Node 任务，取消第一个任务，核对另一个任务正常结束及服务进程持续运行。最后复用第一个节点，验证缺少报告时仍能收到测试命令的退出码 42。

可先运行较短的单语言验收。

```sh
python scripts/benchmark.py --languages node --rounds 1 --output target/benchmark-node.json
```

## 验收方式

1. 每个 Agent 在独立临时 Git 目录暂存基线，再修改已跟踪的源文件，新增未跟踪的 `expected.txt`。不使用开发者的工作树和凭据。每路的输入值都不同。
2. 先启动本地对照组，再启动同机多进程资源池。每批用屏障同时释放 1、2 或 4 个客户端。分布式组按 `lane-N` 标签将各任务绑定到不同 Worker，记录实际分配节点及租约重叠数量。
3. 服务器确认提交后，脚本立即覆盖源文件和预期文件，再执行 `orch wait` 并下载 `observed.txt`。核对任务 ID、快照 ID、文件字节、节点、退出码和产物内容。提交后的编辑不应进入结果。
4. 每种语言和执行模式额外运行一轮 `mixed` 验收，并发数取所选最大值，至少为 2。各路测试通过 `overlap.txt` 标记额外等待 3 秒，最后一路故意触发断言失败。要求所有分布式租约在时间上有交集，每路产物来自各自的输入，失败路的 CLI 退出码与测试进程一致。性能对照只使用 `pass-*` 轮次，这些轮次没有额外等待。

## 读取报告

报告包含工具链版本和每批原始数据。只有全部断言通过才会写入 `status=passed`。失败报告标记为 `incomplete`，保留已完成的批次和错误。默认每条测试命令最多运行 180 秒，使用 `--timeout` 调整。

| 字段 | 单位与统计范围 |
| --- | --- |
| `wall_ms` | 从释放并发屏障到所有结果及产物校验完成的实际毫秒数，不含工作目录准备和启动集群 |
| `submit_host_rss_bytes` | 本地组采样编译及测试进程树，分布式组采样 CLI 进程树。仅计算这些进程对提交机的占用 |
| `rss_bytes_by_role` | 按 local、client、control、workers 区分的进程树 RSS 峰值。每 50 毫秒采样，短命进程可能漏采，空值表示没有有效样本，共享页可能重复计入。查看 `samples` 和 `access_denied` 评估覆盖情况 |
| `queue_p95_ms` | 分布式组每批从任务创建到 Worker 首次确认租约的毫秒数，按最近秩取 P95。1、2、4 个样本的 P95 都等于最大值 |
| `peak_active_leases` | 同时处于已确认到已完成区间内的最大租约数。短任务可能只达到 1，不能将并发提交数直接视为同时执行数 |
| `snapshot_bytes` | 控制面记录的快照原始文件总字节数，逐任务与工作目录直接统计值核对 |
| `submit_body_bytes` | 分布式组由 CLI 报告的提交请求体字节数，不含 HTTP 头、TLS、心跳和产物下载 |
| `results` | 每路的执行时间、输入值和退出码。分布式组另含任务、节点、快照、产物摘要及控制面时间戳 |

比较同语言、同并发、同轮次的 `wall_ms`。每次使用新工作区和独立构建目录，后续轮次会复用运行中的控制面和 Worker，操作系统页缓存也可能已预热。重复提交完整快照时，即使服务端存储去重也不能视作传输缓存命中。没有可验证的命中数据时，`cache_hits` 与 `cache_misses` 保持为空。

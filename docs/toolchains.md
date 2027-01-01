# 工具链探测与离线依赖

执行机可以没有 Docker 和 Kubernetes，但需要可用的 MXC 后端及项目所需的编译器、链接器、SDK 和离线依赖。提交机只需要 orch CLI。

## 先检查 Worker 上报的能力

1. 将 `ORCH_TOOLCHAIN_ROOTS` 设置为执行机上可信的工具目录列表。使用系统 PATH 分隔符，在 Windows 上用分号，在 Linux 和 macOS 上用冒号。每个目录及其 bin 子目录加入沙箱 PATH，目录本身只读。使用实际安装目录，避免只提供依赖用户 HOME 的 rustup 或版本管理器代理。不要提供整个用户目录或磁盘根目录。
2. 用 `--toolchain rust --toolchain go --toolchain node` 选择需要探测的工具链。未设置任何标签时探测全部三类。仅设置 `--toolchain lane-a` 之类自定义标签时只报告管理员声明的路由标签。它们不代表已验证的工具。
3. Worker 在临时目录内通过 MXC 读取测试文件，成功后在同样的隔离策略中运行版本命令。失败的工具不会上报，其他工具仍可用。如果基本读文件测试失败，节点的 `sandbox` 为 false，并通过 `reason` 给出原因。
4. 运行 `orch nodes` 查看结果。工具更新后需重新启动对应 Worker 以刷新探测结果。版本命令成功只说明工具可启动，还需用实际项目验证依赖、系统库和链接器。

| 调度标签 | 沙箱预检 | 版本标签示例 |
| --- | --- | --- |
| `rust` | `rustc --version` 和 `cargo --version` 均通过，取 rustc 版本 | `rust@1.98.0` |
| `rustc`、`cargo` | 分别探测 | `rustc@1.98.0`、`cargo@1.98.0` |
| `go` | `go version` | `go@1.25.2` |
| `node`、`nodejs` | `node --version` | `node@22.5.0`、`nodejs@22.5.0` |

客户端可以要求精确版本，例如 `orch run --toolchain go@1.25.2 -- go test ./...`。多个标签需同时满足。控制面没有匹配节点时任务会继续排队。

## 准备离线依赖

默认禁用网络，任务获得独立的 HOME、临时目录、Cargo HOME、Go 模块和构建缓存、npm 缓存。沙箱不继承宿主登录环境。Rust 可以随源码提交 cargo vendor 目录和对应项目配置。Go 可以使用 vendor 目录。Node 项目可用 npm 的离线安装模式，工作区捕获默认跳过 node_modules。

对于重复验证，Worker 管理员可以将 `ORCH_OFFLINE_CACHE` 设置为一个绝对路径，指向只读的依赖种子库。不要把这个目录放在工具目录、工作目录或临时 HOME 里。使用干净的准备环境，只复制必要的依赖数据，避免泄露私有包、令牌及个人配置。准备操作可以在独立受信任的构建机上完成。Worker 不负责联网下载依赖。

种子按工作区根目录中锁文件的原始字节计算 SHA-256，小写十六进制。换行符也参与计算。目录层次如下，`KEY` 对应各自的摘要。

| 根目录锁文件 | 种子库中的相对路径 | 每个任务内的副本 |
| --- | --- | --- |
| Cargo.lock | `rust/KEY/registry/index` 及 `rust/KEY/registry/cache` | `$CARGO_HOME/registry` 下的对应子目录 |
| go.sum | `go/KEY/cache/download` | `$GOMODCACHE/cache/download` |
| package-lock.json | `node/KEY/_cacache` | `$npm_config_cache/_cacache` |

例如，在 Linux 准备机上，先用项目对应的工具版本和全新的专用缓存完成依赖下载。下列示例假设当前目录包含 Cargo.lock，且 `SEEDS` 指向准备机的输出目录。

```sh
export CARGO_HOME="$(mktemp -d)"
cargo fetch --locked
key=$(sha256sum Cargo.lock | cut -d ' ' -f 1)
mkdir -p "$SEEDS/rust/$key/registry"
cp -R "$CARGO_HOME/registry/index" "$CARGO_HOME/registry/cache" "$SEEDS/rust/$key/registry/"
```

该布局适用于注册表依赖。Git 依赖应通过 vendor 一并准备。Go 可在专用 `GOMODCACHE` 中运行 `go mod download`，再复制 cache/download。Node 可设置专用 `npm_config_cache` 并运行 `npm ci --ignore-scripts`，再复制 _cacache。移交前将种子库设为 Worker 账户只读，避免运行期间改写。

Worker 只向任务的临时 HOME 复制匹配的目录。沙箱没有种子库的路径授权，任务结束时清除副本，不把改动写回宿主。单任务合计上限为 1 GiB 和 100,000 个文件系统条目。链接、特殊文件和已识别的凭据文件会被拒绝。锁文件或对应目录缺失时使用空缓存，依赖不全会由工具报告离线错误。锁文件摘要用于选择依赖，无法提供租户隔离。不同信任域应部署在不同 Worker 池。

### 重复提交与缓存观测

每次提交仍会遍历对应目录，重新检查文件类型、链接数和配额。Worker 按以下顺序为任务准备独立文件。

1. 对 1 字节到 4 MiB 的文件，Worker 先查进程内的不可变数据。路径、卷与文件标识、长度、修改时间和文件系统记录的变更时间均匹配才会复用。无法取得有效文件标识或变更时间时跳过内存缓存。
2. 未命中或跳过缓存且文件至少为 64 KiB 时，Worker 尝试文件系统写时复制。操作系统、卷及文件系统均可能影响结果。克隆成功后，任务可以独立写入自己的文件。
3. 其余文件采用普通复制。符合内存缓存条件的副本数据由 Worker 进程保留，按路径和数据大小计权，每项最低 1 KiB，目标总权重为 64 MiB，空闲 120 秒后过期。淘汰和并发复制可能使瞬时内存高于该值。重启 Worker 会清空内存缓存。

复制前后若检测到源文件变化，Worker 会停止本次准备。版本检查依赖文件系统元数据，无法防止受信任的管理员刻意伪造版本，也无法为整个目录提供事务快照。更新种子时先排空对应 Worker，准备好新的只读目录后再切换。对时间精度低或标识不稳定的存储，建议同时重启 Worker。

配置了 `ORCH_OFFLINE_CACHE` 且工作区包含支持的锁文件时，成功完成准备后，Worker 在标准错误的 INFO 日志中记录 `offline dependency preparation`。可设置 `ORCH_LOG_FORMAT=json` 和 `RUST_LOG=orch_executor::offline::reuse=info` 筛选该事件。用同一台 Worker 连续处理相同输入，比较下面的字段。

| 字段 | 含义 |
| --- | --- |
| `seed_dirs_found` / `seed_dirs_missing` | 按锁文件摘要找到或缺失的目录数。Cargo 的两个目录分别计数 |
| `cache_hits` / `cache_misses` | 实际从内存复用的文件数和查询未命中的文件数。跳过查询的文件不计入，未命中后仍可能成功克隆 |
| `cloned_files` / `copied_files` | 写时复制成功数和普通复制数。两者加上 `cache_hits` 是本次准备的文件总数 |
| `source_bytes_read` / `logical_bytes` | 普通复制的源文件字节数及所有任务副本的逻辑字节数。两者都不代表物理磁盘流量 |

重复提交不保证命中或提速。日志可验证采用的复制方式，耗时还取决于目录规模、文件系统和工具本身。工作区快照上传命中率与此处的依赖缓存命中率分别统计。

## Windows 工具链兼容性

MXC 默认禁止 Win32k 系统调用。部分命令行程序加载依赖库时需要这一子系统，失败时可能返回 `0xC0000142`。管理员可在专供可信项目使用的隔离 Windows Worker 进程上设置 `ORCH_WINDOWS_ALLOW_WIN32K=1` 后重启，确认工具链探测结果。这个设置允许 Windows 图形子系统调用，扩大了任务可访问的操作系统接口。不要在处理不受信任代码或带有敏感桌面会话的主机上启用它。默认不启用，任务不能修改此策略。剪贴板、输入注入和网络权限仍被禁用。

在 Windows MSVC 构建机上，Rust 项目还需要将链接器目录、C++ 库目录和 Windows SDK 库目录纳入只读工具链配置，并向编译器提供对应的库搜索路径。可参考仓库的 `scripts/bench/msvc.py`。每次执行都使用独立的 Cargo 配置为子进程指定可写临时目录。Go 使用独立的 `GOTMPDIR`。

## 提交验证

```sh
orch run --toolchain rust -- cargo test --locked --offline
orch run --toolchain go -- go test -count=1 ./...
orch run --toolchain node -- node --test test.js
```

Node 的探测不保证 npm 已安装。若需要在同一任务内安装依赖并执行测试，可在仓库中提供脚本，按顺序调用 `npm ci --offline` 与测试命令。Windows 任务入口需要是可执行文件，例如使用 `node verify.js` 启动验证脚本。

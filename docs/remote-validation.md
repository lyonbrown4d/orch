# 跨主机验收

用三台或五台临时 Linux 虚拟机验证独立机器上的并发执行、快照隔离和产物回收。控制机同时运行提交客户端和新建的 orch 控制面，另两台或四台机器各运行一个原生 MXC Worker。机器需要独立内核。控制机和各 Worker 的启动 ID 必须不同，共享宿主内核的容器无法通过这一检查。

这项验收只接受显式授权的临时机器。普通 CI、发布流程和本地构建均不会启动它。机器之间只需控制机到 Worker 私网 TCP 22 的连接，无需公网入口、Docker 或 Kubernetes。

## 网络和凭据

每次执行时，控制机生成临时 CA、带 `127.0.0.1` 地址的证书和独立的管理、提交、Worker 凭据。新控制面仅监听随机回环端口。脚本不读取已有的 orch 服务地址和令牌。它会检查新控制面的节点列表为空。

控制机以专用密钥连接每台机器的 `orch-bench` 账号，严格匹配预置的 Ed25519 主机公钥。每条 SSH 连接只请求一条反向转发，将 Worker 的 `127.0.0.1:27443` 送到控制机的回环 HTTPS 端口。Worker 会检查端口仅监听 IPv4 回环地址，绑定冲突、远端配置为通配监听或主机身份重复都会终止运行。

脚本通过 SSH 标准输入传输当前构建的 `orch-server`、CA 公钥证书和本次 Worker 凭据。远端先核对程序的 SHA-256，再用 `--worker-only`、独立工作目录、`--cpu 1 --memory-mb 2048 --concurrency 1` 启动。控制端私钥、管理员令牌、提交令牌不会发送给 Worker。Worker 到控制面的每次请求都通过 SSH 和验证证书的 HTTPS 传输。

## 准备一次性机器

用受信任的镜像和部署系统准备以下环境。网络策略只允许验收机之间必需的连接，禁止访问生产和共享服务。不要把生产凭据或个人密钥放入镜像。保留独立的销毁期限，以便在断电、强制取消和 SSH 中断时回收所有机器。

| 角色 | 条件 |
| --- | --- |
| 所有机器 | 同架构、兼容的 Linux 用户空间和运行库，Python 3.11 以上，非 root 用户，时钟同步。有足够空间的私有临时目录 |
| 控制机 | OpenSSH 客户端、OpenSSL 3、Git、psutil 5.9 以上、仓库锁定的 Rust 工具链和预取完整的 Cargo 缓存。运行所选语言的本地对照组需要对应的工具链 |
| Worker | OpenSSH 服务、`/usr/bin/python3`、可读的 `/proc/net/tcp` 和内核启动 ID、支持 Bubblewrap 与非特权用户命名空间的 MXC 环境。允许从 `/tmp` 下的专属目录执行本次传输的二进制文件。每台机器至少留出 1 核、2 GiB 任务预算和系统开销 |

为每个 Worker 准备无 sudo 权限的 `orch-bench` 用户，使用只允许控制机私网地址的临时 SSH 公钥。预置的 SSH 配置应允许该账号执行非交互式命令，禁止密码登录、代理转发、X11 和终端分配。以下配置用于创建新的验收镜像。

```text
Match User orch-bench
    AuthenticationMethods publickey
    AllowTcpForwarding remote
    GatewayPorts no
    PermitListen 127.0.0.1:27443
    AllowAgentForwarding no
    X11Forwarding no
    PermitTTY no
```

在每台 Worker 的 `/opt/orch-tools` 下安装所选语言的独立只读目录。Node 20 以上放在 `node/bin/node`，Go 1.21 以上放在 `go/bin/go` 并保留完整 GOROOT，Rust 放在 `rust/bin/cargo` 和 `rust/bin/rustc` 并保留 sysroot 和链接工具。目录要包含实际工具，避免依赖用户主目录内的版本管理器。每个选中的工具链目录都会加入沙箱的只读授权。启动时 Worker 先在 MXC 内探测工具，缺少能力时验收失败。

在控制机上通过受信任的部署渠道挂载只读目录 `/run/orch-validation`。目录和文件应归 root 或当前账号所有，不允许组和其他人写入，不使用软链接。密钥必须允许当前账号读取。

| 文件 | 内容 |
| --- | --- |
| `workers` | 每行一个不同的 RFC 1918 IPv4 地址，顺序决定 `lane-0`、`lane-1` 等调度标签。只接受两台或四台 |
| `known_hosts` | 每台机器一行，格式为 `IP ssh-ed25519 公钥内容`，恰好三列且公钥互不相同。通过独立可信渠道核对公钥，禁止自动信任首次连接 |
| `id_ed25519` | 一次性专用私钥，权限 `0600` 或 `0400`，仅本次环境使用。脚本禁用 SSH Agent 和交互认证 |

## 运行

在控制机仓库根目录执行。脚本会在传输前检查授权开关、主机清单和输出路径。输出必须是已存在目录中的新文件。

```sh
cargo build --locked --offline --release --target-dir target --bin orch --bin orch-server
python3 -B scripts/remote-validation.py --confirm-remote \
  --inventory /run/orch-validation --bin-dir target/release \
  --languages node --rounds 2 --output target/network-summary.json
```

- `--languages` 可选 `node`、`rust`、`go` 或任意组合。Rust 样例通过本地离线 vendor 携带锁定的依赖。
- `--rounds` 可选 1 或 2。两台 Worker 测试 1、2 路并发，四台增加 4 路。脚本调用 [多 Agent 验证基线](benchmarks.md) 的远程模式，自动传入临时端点和对应的 Worker ID。
- `--forward-port` 默认 27443，范围为 1024 到 65535，必须与各台验收机预置的 `PermitListen` 一致。端口被占用时不会停止已有进程。

也可以在 GitHub Actions 的 **Private multi-host Compute validation** 中手动选择默认分支、勾选授权并选择 `node` 或 `all`。先准备只供此工作流使用的临时自托管 runner，标签包括 `self-hosted`、`linux`、`x64` 和 `orch-ephemeral-validation`。在 GitHub 限制 runner 组仅允许默认分支的此工作流，配置 `orch-network-validation` 环境的分支限制和审核人。禁止把这组机器分配给拉取请求或未审核的工作流。未配置专用私网时请使用上面的独立部署方式。

## 判定与清理

成功时检查所有并发通道的快照、节点、退出码和产物，混合成败场景必须观察到同时执行的租约。另有冷提交、重复提交、单文件变更三轮，核对实际上传量和缓存复用。汇总 JSON 包含并发数、墙钟耗时、排队 P95、峰值租约、提交机进程内存和传输计数。网络和隧道开销包含在墙钟耗时中。内存指标仅覆盖提交机，不能代表远端总内存。工作流将汇总作为 `orch-network-summary` 保存 7 天。

脚本不上传原始任务记录、地址、密钥、SSH 输出或 Worker 日志。失败时按最后一个阶段排查清单权限、主机公钥、端口、可执行临时目录和原生工具链。终止时控制机关闭 SSH 标准输入，远端监督程序停止自己创建的 Worker 并清理目录。控制机总期限为 27 分 30 秒，Worker 在启动 30 分钟后独立结束。若发生强制中止，仍需由部署系统按预设期限销毁所有临时机器和密钥。

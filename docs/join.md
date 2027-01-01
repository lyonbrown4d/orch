# 让另一台机器加入计算池

在执行机上把同一发行包的 `orch` 和 `orch-server` 放在同一目录，并准备好 [MXC 和工具链](toolchains.md)。Worker 主动连接控制 API 拉取任务，无需监听入站 API 端口。这个操作不会让执行机加入 Raft 或接管生产服务。

## 已知控制面地址时直接加入

请管理员通过可信渠道提供控制面 HTTPS 地址和专用的 Worker 凭据。用密钥管理器为执行机注入环境变量 `ORCH_WORKER_TOKEN`，不要把凭据写进命令行。若使用私有 CA，将 `ORCH_CA_FILE` 指向可信的 PEM 根证书。执行机无需客户端或管理员令牌。

```sh
orch worker join --server https://pool.example.org:17443
```

也可以用 `ORCH_SERVER` 指定地址。直接加入不会使用组播，适合跨网段或通过 VPN 连接。只有显式指定的回环地址可用于本机 HTTP 调试，Worker 命令不接受 `--allow-http`。

## 在同一局域网发现控制面

广播默认关闭。管理员在控制面配置好 [TLS](transport.md)，为 `ORCH_TOKEN`、`ORCH_ADMIN_TOKEN` 和 `ORCH_WORKER_TOKEN` 注入三个不同的值，再显式启用 `--advertise`。以下示例假设已配置 `ORCH_TLS_CERT` 和 `ORCH_TLS_KEY`，且证书覆盖 `pool.example.org`。

```sh
orch-server --allow-remote --bind 0.0.0.0:17443 \
  --public-url https://pool.example.org:17443 --advertise
```

`--public-url` 必须是执行机可解析、可访问的 HTTPS 根地址，不能使用回环地址、嵌入凭据、路径、查询参数或片段。该参数本身不会开启 TLS。若由反向代理终止 TLS，可让控制面继续监听回环接口，公布代理的 HTTPS 地址。

执行机可先在没有令牌的情况下查找候选地址。

```sh
orch worker discover
orch worker discover --timeout 5 --json
```

发现使用 mDNS/DNS-SD 服务 `_orch-ctrl._tcp.local.`，默认等待 3 秒，可设置为 1 至 30 秒。局域网内的其他设备可看到广播的地址和端口。发现不会发送 HTTP 请求或令牌。JSON 结果为数组，每项包含 `origin`、`authority` 和 `port`。

**局域网公告可以伪造。** 请通过管理员或已核实的部署配置独立确认主机和端口，切勿根据扫描结果自动选取第一项。清除 `ORCH_SERVER` 后，使用已确认的主机和端口加入。

```sh
orch worker join --trust pool.example.org:17443 \
  --node build-a --toolchain node --label lane-a \
  --cpu 4 --memory-mb 4096 --concurrency 2
```

`--trust` 会重新发现并要求主机和端口完全匹配，即使是默认端口也要写出 `:443`。连接地址由操作者指定，Worker 仍会验证 TLS 证书。未找到匹配项时命令失败。若网络阻止 UDP 5353 组播，使用已确认的 `--server` 地址直接加入即可。

## 确认节点可调度

`join` 在前台运行同目录的 `orch-server --worker-only`，按 Ctrl+C 退出。命令不会安装系统服务。请在持有 `ORCH_TOKEN` 的提交机上检查节点。

```sh
orch --server https://pool.example.org:17443 nodes
```

- 默认节点名是主机名。多实例或重名时，为每个实例指定唯一的 `--node`。节点名限 1 至 128 个 ASCII 字母、数字、点、下划线或短横线，不能是单独的 `.` 或 `..`。
- 默认工作目录是用户主目录下的 `.orch/workers/<节点名>`。可用 `--data-dir` 指定源码目录之外的独立持久目录。重启时沿用原目录，避免遗留尚未回传的任务结果。
- 默认上报可用 CPU 核数、2048 MiB 内存和 1 个并发名额。按机器能分给验证任务的预算调整，三个值均须大于零。
- 检查节点的 `sandbox`、`reason` 和工具链。未指定标签时会探测 Rust、Go 和 Node.js。上例只探测 Node.js，同时声明用于路由的自定义标签 `lane-a`。`--label` 是 `--toolchain` 的别名。预检失败时请参考[工具链探测](toolchains.md)。

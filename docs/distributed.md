# 多节点验证

假设两位 Agent 分别在 `change-a` 和 `change-b` 修改同一个文件，两台 Linux 机器已准备好编译器、离线依赖和 MXC。每个任务会在独立目录里执行，修改同名文件也不会覆盖另一份输入。

## 连接控制面

控制面启用 HTTPS，设置互不相同的客户端、Worker 和管理令牌。按[节点配置](rust-config.md)设置监听地址、`--allow-remote` 和证书。为 Worker 注入相同的 `ORCH_WORKER_TOKEN`，为提交端设置 `ORCH_SERVER` 与 `ORCH_TOKEN`。私有 CA 使用 `ORCH_CA_FILE`。

在不同机器上分别运行以下命令。示例中 `rust` 表示两台机器都具备的能力，另外两个标签用于指定测试机器。按[执行环境](compute.md)配置 `ORCH_TOOLCHAIN_ROOTS`。

```sh
orch-server --worker-only --controller https://control.example.org --node build-a --toolchain rust --toolchain lane-a --cpu 4 --memory-mb 8192 --concurrency 2
orch-server --worker-only --controller https://control.example.org --node build-b --toolchain rust --toolchain lane-b --cpu 4 --memory-mb 8192 --concurrency 2
```

## 分发与核对

```sh
orch nodes
orch run --workspace ./change-a --os linux --toolchain rust --toolchain lane-a --detach -- cargo test --offline
orch run --workspace ./change-b --os linux --toolchain rust --toolchain lane-b --detach -- cargo test --offline
orch jobs --json
```

核对每条记录的 `node` 和 `snapshot_id`。用 `orch logs JOB_ID` 检查输出，`orch wait JOB_ID` 取得进程退出码。日常使用可省略第二个标签，让任一匹配的空闲节点领取任务。

若一直排队，依次核对 Worker 最近是否在线、沙箱能力、平台及标签是否匹配、每个节点的可用预算是否足够。一次命令只能在一台机器上执行。希望多机并行时，应提交多个独立的测试套件。

在已有的独立测试集群上运行[多 Agent 验证基线](benchmarks.md)时，每台 Worker 还需一个与自身节点 ID 同名的唯一标签。例如在上面的两台机器上分别追加 `--toolchain build-a` 和 `--toolchain build-b`。如果要在新建的隔离机器上自动启动控制面并检查主机身份，可使用[独立机器验收](remote-validation.md)。

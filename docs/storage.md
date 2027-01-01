# 分布式快照存储

当多个节点有闲置磁盘时，可以把计算输入、命名工作区、任务组快照和任务产物复制到这些节点。管理员也可以单独推送目录，按版本恢复。存储默认关闭，启用后直接在 `orch-server` 进程中运行，使用 Rust 的 iroh 1 和 iroh-blobs 0.105.0，无需独立存储服务。

**这项功能仍处于实验阶段。** iroh-blobs 上游尚未将该版本标为生产可用。保留独立备份，并在目标系统上验证断电后的恢复。副本无法挽回误删的版本。

| 操作 | 使用场景 |
| --- | --- |
| `orch volume push`、`pull` | 管理员保存或恢复一个已停止写入的目录。每次推送生成一个不可变版本 |
| [orch workspace](workspace-cli.md) | 计算用户保存当前工作区、按摘要提交任务 |
| [orch get volumes](volumes.md) | 检查运行时本地卷或绑定挂载的归属和停止状态 |

快照卷没有实时挂载、文件锁或多节点并发写入能力。服务不会自动把快照卷映射成 Docker、Podman 或宿主机卷。本地卷的迁移和故障转移限制仍然生效。

## 在回环地址验证两份副本

若只需自动检查，可运行 `task smoke:storage`。脚本使用临时目录和独立的回环端口，检查权限、历史版本恢复及节点离线时的写入保护。

以下两个进程分别充当控制节点和 Worker。两者在同一主机，只适合检验配置和复制流程。跨机部署时，把副本放在独立机器上。

1. 在控制节点注入彼此不同的 `ORCH_TOKEN`、`ORCH_ADMIN_TOKEN` 和 `ORCH_WORKER_TOKEN`。Worker 只需要其中的 `ORCH_WORKER_TOKEN`。另外给两个进程注入同一个独立生成的高熵 `ORCH_STORAGE_SECRET`，至少 32 个不含空白的可见 ASCII 字符。不要把密钥写进仓库。
2. 以[示例文件](examples.md#storageyaml)为控制节点配置。给 Worker 复制一份，保存为 `storage-worker.yaml`，把顶层 `node` 改成 `build-a`，顶层 `bind` 改成 `127.0.0.1:17502`。两份配置的 `peers` 和 `replicas` 保持一致。
3. 在仓库根目录分别启动两个进程。示例使用不同的数据目录，实际部署时请将数据目录放在提交工作区以外。

```sh
orch-server --node control --data-dir .orch-control --storage examples/storage.yaml
```

```sh
orch-server --worker-only --controller http://127.0.0.1:17443 --node build-a --data-dir .orch-build-a --storage storage-worker.yaml
```

在设置了 `ORCH_ADMIN_TOKEN` 的终端运行 `orch storage status`。确认两个节点均为 `online: true` 且 `replicas` 为 2 后再推送。只想验证单节点时，从控制节点配置的 `peers` 中移除 `build-a`，把 `replicas` 改成 1，省略 Worker 进程。单副本无法在磁盘损坏时自行修复。

## 配置存储节点

在[服务端配置](rust-config.md)里指定 `storage` 文件路径，或使用 `--storage PATH`、`ORCH_STORAGE`。存储文件支持 YAML、JSON 和 TOML。相对路径均从进程工作目录解析。

| 字段 | 设置 |
| --- | --- |
| `node` | 必填。与本机 `orch-server --node` 一致 |
| `bind` | 必填。专用 UDP 监听地址，使用具体的单播 IP 和非零端口 |
| `peers` | 必填。节点名到 UDP 地址的静态映射。地址不可重复，本机条目必须等于 `bind` |
| `replicas` | 必填。每个对象的目标副本数，至少 1，至多为节点总数，含本机 |
| `capacity` | 必填。本机逻辑配额，单位为字节，必须为正数。示例为 1 GiB |
| `dir` | 默认 `<data_dir>/storage`。每个进程必须独占其持久化目录 |
| `secret` | 省略时读取 `ORCH_STORAGE_SECRET`。推荐由服务管理器注入环境变量 |
| `interval_secs` | 后台检查间隔，默认 30 秒，至少 5 秒 |
| `gc_grace_secs` | 回收等待时间，默认 3600 秒，至少 30 秒 |

在所有可能当选 Leader 的控制节点上启用存储。参与存储的 Worker 可用 `--worker-only`，其余 Worker 维持原配置。为同一集群的所有存储节点配置相同的成员表、密钥和目标副本数。Gossip、Worker 注册和 Raft 成员变更均不会更新存储成员表。

仅在相互信任的主机之间开放这些 UDP 端口。使用非回环地址时，在各进程上加 `--allow-remote`，并按[传输说明](transport.md)配置控制 API 的 HTTPS。存储节点通过静态地址直连，关闭公共中继和公共地址发现。端点身份由共享密钥和节点名派生。持有该密钥的机器能以任一存储成员的身份访问整个存储池。不要向普通计算用户或不受信任的 Worker 分发密钥。

## 保存和恢复目录

以下示例假设 `demo` 从未创建，两个源目录各包含一份已经导出的数据。先让应用完成一致性导出，检查文件中没有私钥或凭据。不要直接对写入中的数据库目录做快照。

```sh
orch volume push demo --source ./export-a --expected-version 0
orch volume push demo --source ./export-b --expected-version 1 --retain 5
orch volume list
orch volume pull demo --version 1 --output ./restored-v1
orch volume pull demo --output ./restored-latest
```

- 名称在集群内共享，区分大小写，长度 1 至 128，以 ASCII 字母或数字开头，后续还可使用点、下划线和连字符。服务命名空间不参与匹配。
- 创建时显式传 0。更新时使用上次返回的 `version`。假设以上操作全部成功，列表中可见 `{"name":"demo","version":2,"versions":[1,2]}`。并发更新冲突或请求超时后，先重新列出版本并核对内容。
- 每次推送保留最近 1 至 64 版，含新版本，默认 5 版。减少保留数会在提交时移除多余版本。拉取默认选最新版本，目标目录必须尚不存在。
- 推送沿用工作区的路径筛选和 Git 忽略规则。如果非空目录的全部内容都被过滤，CLI 会拒绝发布空版本。只保存普通文件及其可执行标志，空目录不会保留。每份快照最多 16,384 个文件，原始文件总量最多 24 MiB，路径总长最多 2 MiB。相同内容在计算上限时按每个路径分别计入。

确认不再需要示例的任何版本后，可以运行 `orch volume delete demo --expected-version 2`。删除会一次移除该名称的全部版本。再次创建仍传 0，新版本号从删除前的最高值继续递增。

## 副本、修复和回收

控制面将文件内容和清单作为独立对象，按 BLAKE3 摘要去重。按对象摘要和节点名计算稳定的副本优先顺序。首份写入成功后，其他节点从已有副本拉取。控制节点无需存放所有文件，本机配额耗尽时仍可选用其他有空间的节点。达到目标副本数后，控制面才通过 Raft 的条件写入发布引用。空间不足或节点离线导致确认数不够时，写入失败。读取时优先校验本地副本，失败后尝试其他节点，恢复时再次校验快照摘要。已有的内联快照仍可读取，启用存储不会自动把历史数据迁出 Raft。

Leader 定期核验各节点的数据、补齐副本并回收无引用或多余的副本。可以随时查看状态，或手动触发一次检查。

```sh
orch storage status
orch storage reconcile
orch storage status
```

| 字段 | 如何判断 |
| --- | --- |
| `peers` | 各节点的在线状态、通过校验的对象数和逻辑字节数。节点离线时的零值不能证明磁盘为空 |
| `tracked` | 控制面引用的不同对象数，含文件和清单 |
| `degraded` | 有效副本数低于目标的对象数。修复后仍大于零时，检查网络、节点身份、剩余配额和磁盘空间 |
| `repaired`、`removed` | 本次检查补齐或移除的副本数。再次查询状态可核对最新的节点清单 |

只要仍有一份可读副本，就能在具备容量的在线节点上尝试修复。所有副本均不可用时，先恢复失联节点或独立备份。回收需经过宽限期和后续检查，磁盘空间不会在删除版本后立刻释放。逻辑配额只计算已标记对象，数据库、临时文件和等待清理的数据还会额外占用空间。

备份时保留同一恢复点的控制面状态、存储目录和受保护的配置。只恢复 Raft 无法重建缺失的内容。仍有外部引用时，关闭存储会使相应快照不可读。底层使用 `CrashConsistency::PowerLoss` 和 `sync_db()`，但上游在 Windows 打开存储时会跳过整个文件系统的刷新。不能据此承诺所有平台在突然断电后都能恢复。

## HTTP 接口

下表以 `/api/v1/storage` 为前缀。所有操作均使用管理员凭据。成功返回 HTTP 200。完整结构见 [OpenAPI](transport.md)。

| 操作 | 返回值 |
| --- | --- |
| `GET /api/v1/storage`（完整路径） | 副本状态报告 |
| `POST /reconcile`，无需请求体 | 本轮检查和修复报告 |
| `GET /volumes` | 卷名、当前版本及保留版本的列表 |
| `POST /volumes/{name}`，JSON 含 `expected_version`、完整的 `snapshot` 和可选 `retain` | 新的卷版本信息 |
| `GET /volumes/{name}?version=N`，可省略版本 | `version` 和完整的 `snapshot` |
| `DELETE /volumes/{name}?expected_version=N` | 删除前的卷版本信息 |

卷或指定版本不存在时读取返回 404，版本冲突返回 409，存储未启用或不可用时返回 503。

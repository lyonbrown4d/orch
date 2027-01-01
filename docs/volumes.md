# 服务卷与停止状态

本页介绍 `orch get volumes` 列出的服务挂载。管理员通过 `orch volume push` 保存的[快照卷](storage.md)独立于服务挂载。同名快照不会成为运行时卷，也不会放宽迁移、故障转移或再平衡时的本地卷保护。

Docker 和 Podman 支持命名卷与宿主机绝对路径。Containerd 只支持宿主机绝对路径。使用本地卷时，建议把工作负载固定在保存数据的节点上。

```toml
name = "orders"

[service.cache]
image = "redis:7-alpine"
kind = "stateful"
node = "storage-a"
volumes = { data = "/data", common = "/etc/shared" }
external_volumes = ["common"]
read_only = ["common"]
```

服务端按命名空间、应用名和逻辑卷名为 `data` 生成稳定的物理名。同一应用的工作负载可以在同一节点和运行时共享这个卷。其他应用也可以声明自己的 `data`。重复部署保留原映射。

- `external_volumes` 指定直接传给运行时的命名卷。示例将物理卷 `common` 只读挂载。该选项保留名称，卷是否存在要在目标节点确认。管理卷使用的 `orch-v1-` 前缀保留给服务端。
- Compose 导入时，普通命名卷以 `项目名_卷名` 为逻辑名，显式指定的 `name` 或外部卷使用其物理名。
- 宿主机绑定路径按原值传给执行节点。路径不填入 `external_volumes`。只读标志始终引用清单中的源键。

## 如何确认源节点已停写

`orch get volumes` 中的 `source` 是物理卷名或宿主路径。核对 `node`、`runtime`、`target` 和 `read_only`。停止期间即使新清单已移除挂载，旧绑定也会一直保留到源节点确认停止。

| 状态 | 含义 |
| --- | --- |
| `pending`、`bound` | 等待实例就绪，或实例已经就绪 |
| `stopping` | 尚未收到停止确认 |
| `failed` | 实例异常或停止失败。停止错误见 `error`，源端可能仍在写入 |
| `completed` | 任务已经完成 |
| `released` | 实例停止，控制器已解除挂载记录中的占用 |

确认源端停止写入后再迁移数据。服务调度不会复制卷内容，删除应用会清除控制面的绑定记录并保留节点上的命名卷。重建应用前核对数据所在节点。

从旧版升级时，先记录旧物理名并备份数据。旧版直接使用逻辑名的卷不会自动改名。需要继续挂载旧数据时，可在原节点用 `external_volumes` 显式指定原物理名，或在停写后迁移到新的应用卷。

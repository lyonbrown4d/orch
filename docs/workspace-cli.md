# 工作区命令

`orch workspace` 让多个 Agent 在同一份代码上运行不同检查。先推送本地目录，把返回的 `name` 和 `revision` 交给各个任务。提交任务时只需要这两个值和命令，调用方可以没有这份代码的本地副本。

所有命令使用 Compute 凭据。持有同一控制面 Compute 令牌的客户端可以读取和更新这些工作区。上传前请检查目录中的敏感文件。有关存储和共享范围，见[命名工作区](workspaces.md)。

## 首次推送并执行

下面的 PowerShell 示例会创建工作区，记录版本，再向带有 Rust 工具链标签的节点提交验证。

```powershell
$head = orch workspace push review-42 --workspace . --json | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw "推送失败" }
orch workspace run review-42 --revision $head.revision --toolchain rust --cpu 2 --memory 4Gi -- cargo test --offline
```

省略 `--workspace` 时捕获当前目录。首次推送要求名称尚未使用。名称区分大小写，长度为 1 至 128 个 ASCII 字符，首字符为字母或数字，其余可包含字母、数字、点、下划线和连字符。版本 ID 为 64 个小写十六进制字符。

`push` 返回名称、版本 ID、文件数、原始字节数和更新时间。还会返回与[增量上传](rust-cli.md#incremental-uploads)相同的四个传输指标。如果控制面在查询和上传之间淘汰了缓存内容，CLI 会使用同一份快照和同一个基准版本重试一次，重试时包含全部文件内容。

## 查看、检出和更新

以下命令中的 `ID` 请替换为工作区的完整当前版本 ID。

```sh
orch workspace list --limit 50
orch workspace list --limit 50 --after review-42
orch workspace get review-42
orch workspace checkout review-42 --revision ID --output ./review-copy
orch workspace push review-42 --base ID --workspace ./review-copy
```

- `list` 按名称升序返回元数据数组。每页默认 100 条，可选范围为 1 至 500。将上一页最后一个名称传给 `--after` 即可继续读取。
- `checkout` 先核对版本 ID 并验证整个快照，再创建新的输出目录。已存在的目录即使为空也会被拒绝。若写入期间出现 I/O 错误，请检查并丢弃本次产生的不完整目录。
- `push --base ID` 只在远端仍为该版本时更新。若他人已更新，控制面返回 HTTP 409。用 `get` 查看当前版本，检出并合并需要保留的内容后，再以该版本为基准推送。

## 远程运行和清理

```sh
orch workspace run review-42 --revision ID --detach --json --toolchain go --artifact coverage.out -- go test -coverprofile=coverage.out ./...
orch wait JOB_ID
orch artifacts JOB_ID --output ./reports/JOB_ID
orch workspace delete review-42 --revision ID
```

`run` 与普通任务共享 `--os`、`--arch`、`--toolchain`、`--cpu`、`--memory`、`--timeout`、`--artifact`、`--key` 和 `--detach`。它直接引用指定版本，无需再次上传。将程序及其参数放在 `--` 之后。默认等待任务结束并返回远程退出码，Ctrl+C 请求取消。指定 `--detach` 时只打印任务 ID，搭配 `--json` 会返回完整任务记录，`snapshot_id` 与所请求的版本一致。

每个工作区只保留一个当前版本。提交、检出或删除时如果版本发生变化，CLI 会报告冲突。删除名称不会改变已入队任务的输入。删除成功后会输出被删除的版本信息。

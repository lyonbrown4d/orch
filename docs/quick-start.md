# 运行第一个任务

本例只在本机回环地址开放 API。先按[安装说明](installation.md)把 `orch` 和 `orch-server` 放入 PATH。打开两个终端，通过凭据管理工具为它们设置相同的随机 `ORCH_TOKEN`。工作区之外的独立目录用于保存控制面数据。

## 启动开发节点

在第一个终端启动控制面和本地 Worker。

```sh
orch-server --node dev --local-worker --data-dir ./orch-dev-state --concurrency 2
```

在第二个终端等待节点就绪，查看执行能力。

```sh
orch ready --wait --timeout 30s
orch nodes
```

如果 `sandbox` 为 false，按 `reason` 排查后端或改用[远程 Worker](distributed.md)。控制面就绪只代表可以处理请求。

## 提交一份临时文件

Windows PowerShell

```powershell
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString('N')))
Set-Content -LiteralPath (Join-Path $work.FullName 'input.txt') -Value 'orch'
orch run --workspace $work.FullName --os windows -- sort.exe input.txt
$LASTEXITCODE
```

Linux 或 macOS

```sh
work=$(mktemp -d)
printf 'orch\n' > "$work/input.txt"
orch run --workspace "$work" -- /bin/cat input.txt
echo "$?"
```

看到 `orch` 和退出码 0 后，用 `orch jobs --json` 查看任务 ID、快照摘要和实际执行节点。回到第一个终端按 Ctrl+C 结束本次开发节点。

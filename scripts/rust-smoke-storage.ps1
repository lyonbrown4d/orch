#requires -Version 7.2
<#
.SYNOPSIS
  Exercise replicated snapshot volumes on two disposable loopback nodes.
.EXAMPLE
  pwsh -NoProfile -File scripts/rust-smoke-storage.ps1 -BinDir target/debug
.NOTES
  The worker runs its normal capability preflight. No compute jobs are submitted.
#>
[CmdletBinding()]
param(
    [string]$BinDir = (Join-Path $PSScriptRoot '../target/debug'),
    [ValidateRange(10,600)] [int]$TimeoutSeconds = 75
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$suffix = if ($IsWindows) { '.exe' } else { '' }
$cli = (Resolve-Path -LiteralPath (Join-Path $BinDir "orch$suffix")).Path
$server = (Resolve-Path -LiteralPath (Join-Path $BinDir "orch-server$suffix")).Path
$tempParent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$runName = "orch-storage-smoke-$([guid]::NewGuid().ToString('N'))"
$root = Join-Path $tempParent $runName
$tokens = @{
    ORCH_TOKEN = [guid]::NewGuid().ToString('N')
    ORCH_ADMIN_TOKEN = [guid]::NewGuid().ToString('N')
    ORCH_WORKER_TOKEN = [guid]::NewGuid().ToString('N')
    ORCH_STORAGE_SECRET = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
}

function Assert-OrchCondition([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function Start-OrchProcess([string]$Binary, [string[]]$Arguments, [hashtable]$Credentials) {
    $info = [Diagnostics.ProcessStartInfo]::new($Binary)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = $root
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    foreach ($key in @($info.Environment.Keys)) {
        if ($key -match '^(ORCH_|OTEL_|IROH_|HTTP_PROXY$|HTTPS_PROXY$|ALL_PROXY$|NO_PROXY$)') {
            [void]$info.Environment.Remove($key)
        }
    }
    foreach ($key in $Credentials.Keys) { $info.Environment[$key] = $Credentials[$key] }
    foreach ($key in 'TEMP','TMP','TMPDIR') { $info.Environment[$key] = $root }
    $info.Environment['NO_PROXY'] = '127.0.0.1,localhost'
    $proc = [Diagnostics.Process]::Start($info)
    return @{
        Process = $proc
        Out = $proc.StandardOutput.ReadToEndAsync()
        Err = $proc.StandardError.ReadToEndAsync()
    }
}

function Stop-OrchProcess($Child) {
    if ($null -eq $Child) { return }
    try {
        if (-not $Child.Process.HasExited) {
            $Child.Process.Kill($true)
            if (-not $Child.Process.WaitForExit(10000)) { throw 'Temporary process did not exit' }
        }
    } finally { $Child.Process.Dispose() }
}

function Invoke-OrchCli([string[]]$Arguments, [int]$HttpError = 0, [string]$NonAdminToken) {
    $credentials = @{ ORCH_TOKEN = $tokens.ORCH_TOKEN; ORCH_ADMIN_TOKEN = $tokens.ORCH_ADMIN_TOKEN }
    if ($NonAdminToken) { $credentials = @{ ORCH_TOKEN = $NonAdminToken } }
    $child = Start-OrchProcess $cli (@('--server',$endpoint,'--json') + $Arguments) $credentials
    try {
        if (-not $child.Process.WaitForExit($TimeoutSeconds * 1000)) { throw "Timeout running orch $Arguments" }
        $exitCode = $child.Process.ExitCode
        if ($HttpError -and $exitCode -eq 125) {
            $failure = ConvertFrom-Json -InputObject $child.Err.Result
            Assert-OrchCondition ($failure.error -match "^$HttpError\b") "Expected HTTP $HttpError from orch $Arguments. $($failure.error)"
            return
        }
        if ($HttpError -or $exitCode -ne 0) {
            throw "Unexpected exit $exitCode from orch $Arguments. $($child.Err.Result) $($child.Out.Result)"
        }
        return ConvertFrom-Json -InputObject $child.Out.Result -NoEnumerate
    } finally { Stop-OrchProcess $child }
}

function Wait-OrchNode($Child, [string]$Label, [scriptblock]$Check) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $last = ''
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        if ($Child.Process.HasExited) { throw "$Label exited. $($Child.Err.Result) $($Child.Out.Result)" }
        try {
            if (& $Check) { return }
        } catch { $last = $_.Exception.Message }
        Start-Sleep -Milliseconds 200
    }
    throw "Timed out waiting for $Label. $last"
}

function Test-OrchRestore([int]$Version, [byte[]]$Bytes, [switch]$Latest) {
    $dest = Join-Path $root "restore-$Version"
    $pull = @('volume','pull','demo','--output',$dest)
    if (-not $Latest) { $pull += @('--version',"$Version") }
    $result = Invoke-OrchCli $pull
    Assert-OrchCondition ($result.version -eq $Version -and $result.bytes -eq $Bytes.Length) "Wrong restored version or size for v$Version"
    $actual = [IO.File]::ReadAllBytes((Join-Path $dest 'sample.bin'))
    Assert-OrchCondition ([Linq.Enumerable]::SequenceEqual($Bytes,$actual)) "Restored bytes differ for v$Version"
}

function Test-OrchVolumes {
    foreach ($token in $tokens.ORCH_TOKEN,$tokens.ORCH_WORKER_TOKEN) {
        Invoke-OrchCli @('storage','status') -HttpError 401 -NonAdminToken $token
        Invoke-OrchCli @('volume','list') -HttpError 401 -NonAdminToken $token
    }
    $initial = Invoke-OrchCli @('storage','status')
    Assert-OrchCondition ($initial.node -ceq 'control' -and $initial.replicas -eq 2 -and
        $initial.tracked -eq 0 -and $initial.peers.Count -eq 2 -and $initial.peers.online -notcontains $false) 'Expected two online peers'
    Write-Host 'PASS storage membership and admin authorization'

    $source = Join-Path $root 'source'
    [void][IO.Directory]::CreateDirectory($source)
    $file = Join-Path $source 'sample.bin'
    [byte[]]$first = 0..255
    [byte[]]$second = 255..0
    $push = @('volume','push','demo','--source',$source,'--expected-version')
    [IO.File]::WriteAllBytes($file,$first)
    $created = Invoke-OrchCli ($push + '0')
    Assert-OrchCondition ($created.version -eq 1) 'Expected initial version 1'
    [IO.File]::WriteAllBytes($file,$second)
    Invoke-OrchCli ($push + '0') -HttpError 409
    $updated = Invoke-OrchCli ($push + '1')
    Assert-OrchCondition ($updated.version -eq 2 -and ($updated.versions -join ',') -eq '1,2') 'Missing retained version'
    Invoke-OrchCli @('volume','delete','demo','--expected-version','1') -HttpError 409
    Test-OrchRestore 1 $first

    # Each version contributes one distinct payload and one manifest.
    $report = Invoke-OrchCli @('storage','reconcile')
    Assert-OrchCondition ($report.tracked -eq 4 -and $report.degraded -eq 0 -and $report.repaired -eq 0 -and
        $report.peers.Count -eq 2) 'Expected four fully replicated objects before repair'
    foreach ($peer in $report.peers) {
        Assert-OrchCondition ($peer.online -and $peer.blobs -eq 4 -and $peer.bytes -gt 512) "Incomplete inventory on $($peer.node)"
    }
    Write-Host 'PASS version conflicts, historical restore and both replica inventories'
}

function Test-OrchDegraded {
    $status = Invoke-OrchCli @('storage','status')
    $online = @($status.peers | Where-Object online)
    Assert-OrchCondition ($status.peers.Count -eq 2 -and $online.Count -eq 1 -and $online[0].node -ceq 'control' -and
        $status.tracked -eq 4 -and $status.degraded -eq 4) 'Missing degraded objects after worker shutdown'

    $source = Join-Path $root 'source'
    [IO.File]::WriteAllText((Join-Path $source 'sample.bin'),'unpublished')
    Invoke-OrchCli @('volume','push','demo','--source',$source,'--expected-version','2') -HttpError 503
    $list = Invoke-OrchCli @('volume','list')
    Assert-OrchCondition ($list.Count -eq 1 -and $list[0].name -ceq 'demo' -and $list[0].version -eq 2 -and
        ($list[0].versions -join ',') -eq '1,2') 'Failed publication changed the volume'
    Test-OrchRestore 2 (255..0) -Latest
    $deleted = Invoke-OrchCli @('volume','delete','demo','--expected-version','2')
    Assert-OrchCondition ($deleted.version -eq 2 -and (Invoke-OrchCli @('volume','list')).Count -eq 0) 'Volume was not deleted'
    Invoke-OrchCli @('volume','pull','demo','--version','1','--output',(Join-Path $root 'missing')) -HttpError 404
    Write-Host 'PASS degradation, refusal to publish, latest restore and deletion'
}

$controller = $worker = $null
$http = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
$udp = @{}
[void](New-Item -ItemType Directory -Path $root)
try {
    $http.Start()
    $endpoint = "http://$($http.LocalEndpoint)"
    $peers = @{}
    foreach ($node in 'control','worker') {
        $udp[$node] = [Net.Sockets.UdpClient]::new([Net.IPEndPoint]::new([Net.IPAddress]::Loopback,0))
        $peers[$node] = $udp[$node].Client.LocalEndPoint.ToString()
    }
    foreach ($node in $peers.Keys) {
        @{node=$node; bind=$peers[$node]; peers=$peers; replicas=2; capacity=1MB; interval_secs=3600} |
            ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $root "$node.json") -Encoding utf8NoBOM
    }
    $options = @('--node','control','--data-dir',(Join-Path $root 'control'),'--storage','control.json','--bind',$http.LocalEndpoint.ToString())
    $http.Stop()
    $udp.control.Dispose()
    $controller = Start-OrchProcess $server $options $tokens
    Wait-OrchNode $controller 'controller' { (Invoke-OrchCli @('volume','list')).Count -eq 0 }

    $workerTokens = @{ORCH_WORKER_TOKEN=$tokens.ORCH_WORKER_TOKEN; ORCH_STORAGE_SECRET=$tokens.ORCH_STORAGE_SECRET}
    $options = @('--worker-only','--controller',$endpoint,'--node','worker','--data-dir',(Join-Path $root 'worker'),
        '--storage','worker.json','--toolchain','storage-smoke')
    $udp.worker.Dispose()
    $worker = Start-OrchProcess $server $options $workerTokens
    Wait-OrchNode $worker 'worker registration' {
        $nodes = Invoke-OrchCli @('nodes')
        $nodes.Count -eq 1 -and $nodes[0].id -ceq 'worker'
    }
    Test-OrchVolumes
    Stop-OrchProcess $worker
    $worker = $null
    Test-OrchDegraded
} finally {
    $http.Stop()
    foreach ($socket in $udp.Values) { $socket.Dispose() }
    try { Stop-OrchProcess $worker } finally { Stop-OrchProcess $controller }
    $item = Get-Item -LiteralPath $root -Force
    $expected = [IO.Path]::GetFullPath((Join-Path $tempParent $runName))
    if ($item.LinkType -or $item.FullName -cne $expected -or $item.Name -cne $runName) {
        throw 'Refusing to remove an unexpected directory'
    }
    Remove-Item -LiteralPath $item.FullName -Force -Recurse
}

#requires -Version 7.2
<#
.SYNOPSIS
  Integration checks against disposable, loopback-only orch servers.
.EXAMPLE
  pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -Cluster
.EXAMPLE
  pwsh -NoProfile -File scripts/rust-smoke.ps1 -BinDir target/debug -ComputeOnly -Native
.NOTES
  Default: CLI, authentication, process services, DNS, ingress and the job protocol.
  -ComputeOnly skips service deployments, DNS and ingress.
  -Cluster adds three Raft voters, workload placement and leader failover.
  -Native requires MXC. -Docker and -Podman require local engines with the
  specified image present. -DindRoot is supplied by smoke-dind.sh on CI.
#>
[CmdletBinding()]
param(
    [string]$BinDir = (Join-Path $PSScriptRoot '../target/debug'),
    [switch]$ComputeOnly,
    [switch]$Cluster,
    [switch]$Native,
    [switch]$Docker,
    [switch]$Podman,
    [string]$DindRoot,
    [string]$Image = 'alpine:3.21',
    [ValidateRange(10,600)] [int]$TimeoutSeconds = 75
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($ComputeOnly -and ($Cluster -or $Docker -or $Podman)) { throw '-ComputeOnly requires compute checks only' }
if ($DindRoot -and (-not $Cluster -or -not $IsLinux -or $env:GITHUB_ACTIONS -ne 'true')) {
    throw 'DinD checks require the isolated Linux CI cluster'
}
if ($Docker -or $Podman -or $DindRoot) {
    . (Join-Path $PSScriptRoot 'rust-smoke-containers.ps1')
}
$suffix = if ($IsWindows) { '.exe' } else { '' }
$cli = (Resolve-Path -LiteralPath (Join-Path $BinDir "orch$suffix")).Path
$server = (Resolve-Path -LiteralPath (Join-Path $BinDir "orch-server$suffix")).Path
$pwshPath = (Join-Path $PSHOME "pwsh$suffix")
$tempParent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$runId = [guid]::NewGuid().ToString('N')
$root = Join-Path $tempParent "orch-smoke-$runId"
$children = [Collections.Generic.List[object]]::new()
$ports = [Collections.Generic.HashSet[int]]::new()
$tokens = @{
    ORCH_TOKEN = [guid]::NewGuid().ToString('N')
    ORCH_ADMIN_TOKEN = [guid]::NewGuid().ToString('N')
    ORCH_WORKER_TOKEN = [guid]::NewGuid().ToString('N')
}

function Assert-OrchCondition([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}

function Get-OrchPort([switch]$Dns) {
    for ($attempt = 0; $attempt -lt 16; $attempt++) {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        try {
            $listener.Start()
            $port = $listener.LocalEndpoint.Port
            if ($Dns) {
                try { [Net.Sockets.UdpClient]::new($listener.LocalEndpoint).Dispose() }
                catch [Net.Sockets.SocketException] { continue }
            }
            if ($ports.Add($port)) { return $port }
        } finally { $listener.Stop() }
    }
    throw 'No free loopback port for the test listener'
}

function New-OrchProcess([string]$Binary, [string[]]$Arguments, [string]$Engine) {
    $info = [Diagnostics.ProcessStartInfo]::new($Binary)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = $root
    foreach ($arg in $Arguments) { $info.ArgumentList.Add($arg) }
    # Do not inherit user settings, cluster credentials or outbound telemetry.
    foreach ($name in @($info.Environment.Keys)) {
        if ($name -match '^(ORCH_|OTEL_|HTTP_PROXY$|HTTPS_PROXY$|ALL_PROXY$)') {
            [void]$info.Environment.Remove($name)
        }
    }
    foreach ($name in $tokens.Keys) { $info.Environment[$name] = $tokens[$name] }
    if ($Engine) {
        foreach ($key in 'DOCKER_CONTEXT','DOCKER_TLS_VERIFY','DOCKER_CERT_PATH') {
            [void]$info.Environment.Remove($key)
        }
        $info.Environment['DOCKER_HOST'] = $Engine
    }
    $info.Environment['NO_PROXY'] = '127.0.0.1,localhost'
    $proc = [Diagnostics.Process]::Start($info)
    return @{
        Process = $proc
        Out = $proc.StandardOutput.ReadToEndAsync()
        Err = $proc.StandardError.ReadToEndAsync()
    }
}

function Start-OrchNode([string]$Name, [string[]]$Arguments, [string]$Engine) {
    $data = Join-Path $root $Name
    $child = New-OrchProcess $server (@('--node', $Name, '--data-dir', $data) + $Arguments) $Engine
    $children.Add($child)
    return $child
}

function Stop-OrchNode($Child) {
    if (-not $Child.Process.HasExited) {
        $Child.Process.Kill($true)
        if (-not $Child.Process.WaitForExit(10000)) { throw 'Temporary server did not exit' }
    }
}

function Invoke-OrchCli([string[]]$Arguments, [int]$ExitCode = 0) {
    $child = New-OrchProcess $cli (@('--server', $endpoint, '--json') + $Arguments)
    try {
        if (-not $child.Process.WaitForExit($TimeoutSeconds * 1000)) {
            Stop-OrchNode $child
            throw "Timeout running orch $($Arguments[0])"
        }
        if ($child.Process.ExitCode -ne $ExitCode) {
            throw "orch $($Arguments[0]) exited $($child.Process.ExitCode): $($child.Err.Result) $($child.Out.Result)"
        }
        if ($ExitCode -eq 125 -and -not $child.Out.Result) {
            return ConvertFrom-Json -InputObject $child.Err.Result -NoEnumerate
        }
        return ConvertFrom-Json -InputObject $child.Out.Result -NoEnumerate
    } finally { $child.Process.Dispose() }
}

function Invoke-OrchWorker([string]$Operation, $Body) {
    $json = ConvertTo-Json -InputObject $Body -Depth 30 -Compress
    $response = Invoke-WebRequest -Uri "$endpoint/api/v1/worker/$Operation" -Method Post -Body $json -NoProxy `
        -ContentType 'application/json' -TimeoutSec 15 -Headers @{ Authorization = "Bearer $($tokens.ORCH_WORKER_TOKEN)" }
    # An empty poll returns JSON null. Treat only that literal as "no lease".
    if ($response.Content.Trim() -ceq 'null') { return $null }
    return ConvertFrom-Json -InputObject $response.Content -NoEnumerate
}

function Wait-OrchState([scriptblock]$Check, [string]$Label, $Child = $null) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $last = ''
    while ($clock.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
        if ($Child -and $Child.Process.HasExited) { throw "Server exited waiting for $Label. $($Child.Err.Result)" }
        try {
            if (& $Check) { return }
        } catch { $last = $_.Exception.Message }
        Start-Sleep -Milliseconds 250
    }
    throw "Timed out waiting for $Label. $last"
}

function Wait-OrchReady($Child) {
    Wait-OrchState {
        (Invoke-WebRequest "$endpoint/api/ready" -NoProxy -TimeoutSec 2).StatusCode -eq 200
    } "readiness of $endpoint" $Child
}

function Test-OrchJobs {
    $source = Join-Path $root 'project'
    [void][IO.Directory]::CreateDirectory($source)
    $file = Join-Path $source 'sample.txt'
    [IO.File]::WriteAllText($file, 'first snapshot')
    $submit = @('run','--workspace',$source,'--memory','256','--artifact','sample.txt','--detach','--key','first','--','sample')
    $job = Invoke-OrchCli $submit
    $dup = Invoke-OrchCli $submit
    Assert-OrchCondition ($job.status -eq 'queued' -and $dup.id -eq $job.id) 'Submission was not idempotent'
    [IO.File]::WriteAllText($file, 'second snapshot')
    $other = Invoke-OrchCli @('run','--workspace',$source,'--detach','--','sample')
    Assert-OrchCondition ($job.snapshot_id -ne $other.snapshot_id) 'A change did not create a new snapshot'
    # Fake only the execution side; this exercises actual HTTP, CAS, workspace and CLI code.
    $node = @{ id='synthetic'; os='linux'; arch='amd64'; cpu=1; memory_mb=512; sandbox=$false; toolchains=@()
        session=[guid]::NewGuid().ToString() }
    Assert-OrchCondition ($null -eq (Invoke-OrchWorker poll $node)) 'An incapable node got a lease'
    $node.sandbox = $true
    $lease = Invoke-OrchWorker poll $node
    Assert-OrchCondition ($lease.id -eq $job.id -and $lease.submit.snapshot.id -eq $job.snapshot_id) 'Lease mismatch'
    $reserved = Invoke-OrchCli @('get','job',$job.id)
    Assert-OrchCondition ($reserved.status -eq 'reserved') 'Lease was not reserved before worker authorization'
    Assert-OrchCondition ($null -eq (Invoke-OrchWorker poll $node)) 'CPU was overcommitted'
    $batch = @{ id=$lease.id; attempt=$lease.attempt; offset=0; logs=@('smoke-line') }
    foreach ($repeat in 1..2) {
        $ack = Invoke-OrchWorker heartbeat $batch
        Assert-OrchCondition ($ack.offset -eq 1 -and -not $ack.cancel) 'Log replay was not idempotent'
    }
    $done = @{ id=$lease.id; attempt=$lease.attempt; exit_code=0; timed_out=$false; artifacts=$lease.submit.snapshot }
    $null = Invoke-OrchWorker finish $done
    $result = Invoke-OrchCli @('wait',$job.id)
    Assert-OrchCondition ($result.status -eq 'succeeded' -and $result.exit_code -eq 0) 'Terminal status mismatch'
    $logs = Invoke-OrchCli @('logs',$job.id)
    Assert-OrchCondition ($logs.Count -eq 1 -and $logs[0] -eq 'smoke-line') 'Incorrect log replay'
    $outDir = Join-Path $root 'report'
    $null = Invoke-OrchCli @('artifacts',$job.id,'--output',$outDir)
    Assert-OrchCondition ([IO.File]::ReadAllText((Join-Path $outDir 'sample.txt')) -eq 'first snapshot') 'Wrong artifact contents'
    $cancelled = Invoke-OrchCli @('cancel',$other.id)
    Assert-OrchCondition ($cancelled.status -eq 'cancelled') 'Queued cancellation failed'
    $failed = Invoke-OrchCli @('run','--workspace',$source,'--detach','--','fail')
    $lease = Invoke-OrchWorker poll $node
    Assert-OrchCondition ($lease.id -eq $failed.id) 'Reservation not released'
    $ack = Invoke-OrchWorker heartbeat @{id=$lease.id;attempt=$lease.attempt;offset=0;logs=@()}
    Assert-OrchCondition (-not $ack.cancel) 'Failure fixture was not authorized'
    $null = Invoke-OrchWorker finish @{id=$lease.id;attempt=$lease.attempt;exit_code=19;timed_out=$false}
    $failedResult = Invoke-OrchCli @('wait',$failed.id) 19
    Assert-OrchCondition ($failedResult.status -eq 'failed') 'Non-zero worker exit masked'
    $recent = Invoke-OrchCli @('jobs','--limit','1')
    $previous = Invoke-OrchCli @('get','jobs','--limit','1','--after',$recent[0].id)
    Assert-OrchCondition ($recent.Count -eq 1 -and $previous.Count -eq 1 -and $recent[0].id -ne $previous[0].id) 'Job cursor repeated or skipped a page'
    Assert-OrchCondition ($job.submit_body_bytes -gt $job.snapshot_bytes -and $job.snapshot_bytes -eq 14) 'Incorrect snapshot size'
    Write-Host 'PASS compute submission, lease, reservation, cancellation, logs, artifacts, exit code'
    return $job.id
}

function Test-OrchDns([int]$Port, [string]$AppName) {
    # Query the generated service name directly, leaving the OS resolver alone.
    $fqdn = "web.$AppName.orch"
    [byte[]]$question = @(0x7e,0x19,1,0,0,1,0,0,0,0,0,0)
    foreach ($label in $fqdn.Split('.')) {
        $question += @($label.Length) + [Text.Encoding]::ASCII.GetBytes($label)
    }
    $question += @(0,0,1,0,1)
    $udp = [Net.Sockets.UdpClient]::new()
    try {
        $udp.Client.ReceiveTimeout = 2000
        $udp.Connect([Net.IPAddress]::Loopback,$Port)
        [void]$udp.Send($question,$question.Length)
        $sender = [Net.IPEndPoint]::new([Net.IPAddress]::Any,0)
        $reply = $udp.Receive([ref]$sender)
        Assert-OrchCondition ($reply.Length -gt $question.Length -and $reply[0] -eq 0x7e -and
            $reply[1] -eq 0x19 -and $reply[7] -eq 1 -and ($reply[-4..-1] -join '.') -eq '127.0.0.1') `
            "DNS A record mismatch for $fqdn. Received bytes: $([BitConverter]::ToString($reply))"
    } finally { $udp.Dispose() }
}

function Test-OrchService([int]$DnsPort,[int]$IngressPort) {
    $appName = "example-$runId"
    $port = Get-OrchPort
    $manifest = Join-Path $root 'service.json'
    $fixture = Join-Path $root 'http.ps1'
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'rust-smoke-http.ps1') -Destination $fixture
    $command = @($pwshPath, '-NoLogo','-NonInteractive','-NoProfile','-File',$fixture,"$port",'revision-one')
    $app = @{name=$appName; workloads=@(@{
        name='web'; spec=@{runtime='process';command=$command;cwd=$root;health_path='/live'}
        host='smoke.test';port=$port;path='/app';health_port=$port;health_timeout_secs=20
    })}
    $probe = {
        (Invoke-WebRequest "http://127.0.0.1:$IngressPort/app/check" -Headers @{Host='smoke.test'} -NoProxy -TimeoutSec 3).Content -eq $expected
    }
    try {
        $app | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
        $parsed = Invoke-OrchCli @('parse','-f',$manifest)
        Assert-OrchCondition ($parsed.name -eq $appName) 'Invalid parsed service name'
        $view = Invoke-OrchCli @('apply','-f',$manifest)
        Assert-OrchCondition ($view.state -eq 'running') "Cannot deploy process: $($view.errors)"
        $same = Invoke-OrchCli @('apply','-f',$manifest)
        Assert-OrchCondition ($view.revision -eq $same.revision) 'Identical apply created a new revision'
        $expected = 'revision-one'
        Wait-OrchState $probe 'first ingress route'
        Test-OrchDns $DnsPort $appName
        $log = Invoke-OrchCli @('logs',$appName,'--workload','web')
        Assert-OrchCondition ($log.logs -match 'revision-one') 'Missing workload stdout'
        $command[-1] = 'revision-two'
        $app | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
        $next = Invoke-OrchCli @('apply','-f',$manifest)
        Assert-OrchCondition ($next.revision -gt $view.revision) 'Service change did not create a revision'
        $expected = 'revision-two'
        Wait-OrchState $probe 'new ingress route'
        $null = Invoke-OrchCli @('stack','rollback',$appName)
        $expected = 'revision-one'
        Wait-OrchState $probe 'rolled back route'
        $stopped = Invoke-OrchCli @('stop',$appName)
        Assert-OrchCondition ($stopped.state -eq 'stopped') 'Stop not persisted'
        foreach ($verb in 'start','restart','status') {
            $response = Invoke-OrchCli @('stack',$verb,$appName)
            Assert-OrchCondition ($response.state -eq 'running') "Unexpected stack $verb response"
        }
        Wait-OrchState $probe 'service restart'
        $scoped = Invoke-OrchCli @('stop',$appName,'--workload','web')
        Assert-OrchCondition ($scoped.workloads[0].state -eq 'stopped') 'Scoped stop did not persist'
        $scoped = Invoke-OrchCli @('start',$appName,'--workload','web')
        Assert-OrchCondition ($scoped.workloads[0].healthy) 'Scoped start did not restore health'
        Wait-OrchState $probe 'scoped restart'
    } finally {
        $deleted = Invoke-OrchCli @('delete',$appName)
        Assert-OrchCondition ($deleted.state -eq 'deleted') 'Service cleanup failed'
    }
    Write-Host 'PASS process lifecycle, DNS, ingress, logs, rollout and rollback'
}

function Test-OrchNativeWorker {
    $work = Join-Path $root 'native'
    [void][IO.Directory]::CreateDirectory($work)
    [IO.File]::WriteAllText((Join-Path $work 'input.txt'), 'native-smoke')
    $child = Start-OrchNode 'worker' @('--worker-only','--controller',$endpoint,'--toolchain','lane-a')
    $peer = Start-OrchNode 'peer' @('--worker-only','--controller',$endpoint,'--toolchain','lane-b')
    $command = if ($IsWindows) { @('sort.exe','input.txt') } else { @('/bin/cat','input.txt') }
    $capability = 'worker not registered'
    try {
        Wait-OrchState {
            'worker' -in (Invoke-OrchCli @('nodes')).id
        } 'worker registration' $child
        $worker = (Invoke-OrchCli @('nodes')) | Where-Object { $_.id -eq 'worker' }
        $capability = ConvertTo-Json -InputObject $worker -Compress
        Assert-OrchCondition $worker.sandbox 'Worker does not support MXC'
        Wait-OrchState { 'peer' -in (Invoke-OrchCli @('nodes')).id } 'second worker registration' $peer
        $peerInfo = (Invoke-OrchCli @('nodes')) | Where-Object { $_.id -eq 'peer' }
        Assert-OrchCondition $peerInfo.sandbox 'Second worker does not support MXC'
        $job = Invoke-OrchCli (@('run','--workspace',$work,'--timeout','20','--detach','--toolchain','lane-a','--artifact','input.txt','--') + $command)
        [IO.File]::WriteAllText((Join-Path $work 'input.txt'), 'isolated-peer')
        $second = Invoke-OrchCli (@('run','--workspace',$work,'--timeout','20','--detach','--toolchain','lane-b','--') + $command)
        Wait-OrchState {
            (Invoke-OrchCli @('get','job',$job.id)).status -notin 'queued','reserved','running'
        } 'MXC execution' $child
        $lines = Invoke-OrchCli @('logs',$job.id)
        $capability += " Logs: $($lines -join ' ')"
        $result = Invoke-OrchCli @('wait',$job.id)
        Assert-OrchCondition ($result.status -eq 'succeeded' -and ($lines -join '') -match 'native-smoke') 'MXC result mismatch'
        $other = Invoke-OrchCli @('wait',$second.id)
        $otherLines = Invoke-OrchCli @('logs',$second.id)
        Assert-OrchCondition ($result.node -eq 'worker' -and $other.node -eq 'peer' -and
            $result.snapshot_id -ne $other.snapshot_id -and ($otherLines -join '') -match 'isolated-peer') 'Worker routing or snapshot isolation failed'
        $dest = Join-Path $root 'native-artifacts'
        $null = Invoke-OrchCli @('artifacts',$job.id,'--output',$dest)
        Assert-OrchCondition ([IO.File]::ReadAllText((Join-Path $dest 'input.txt')) -eq 'native-smoke') 'Snapshot changed after submission'
    } catch {
        throw "Native run failed. Capability: $capability. $($_.Exception.Message)"
    }
    Write-Host 'PASS two real MXC workers, toolchain placement, snapshot isolation and artifact recovery'
}

function Get-OrchInstances($View, [hashtable]$Workloads, [int]$ExpectedNodes) {
    Assert-OrchCondition ($View.state -eq 'running' -and $View.workloads.Count -eq $Workloads.Count) `
        "Incomplete deployment: $($View.errors)"
    $used = @($View.workloads.node | Sort-Object -Unique)
    Assert-OrchCondition ($used.Count -eq $ExpectedNodes) "Unexpected placement across nodes: $used"
    $instances = @{}
    foreach ($row in $View.workloads) {
        $id = $row.name
        Assert-OrchCondition ($row.healthy -and $row.node -in 'node-1','node-2','node-3') "Invalid worker for $id"
        $port = $Workloads[$id].health_port
        $active = (Invoke-WebRequest "http://127.0.0.1:$port/check" -NoProxy -TimeoutSec 3).Content
        $log = Invoke-OrchCli @('logs',$View.name,'--workload',$id)
        # The live marker must be in the logs returned by the assigned worker.
        # A stale process or logs from a previous placement cannot satisfy both.
        Assert-OrchCondition ($active -match "^remote-$id-[0-9a-f]{32}$" -and $log.logs.Contains($active)) `
            "Live HTTP response does not match $id logs on $($row.node)"
        $instances[$id] = $active
    }
    return $instances
}

function Test-OrchPlacement([string]$Destination) {
    $capacity = Invoke-OrchCli @('get','service-nodes')
    $reachable = @($capacity | Where-Object { $_.reachable -and $_.cpu_millis -gt 0 -and $_.memory_bytes -gt 0 })
    Assert-OrchCondition (($reachable.node | Sort-Object) -join ',' -eq 'node-1,node-2,node-3') 'Missing service worker capacity'
    $name = "migrate-$runId"
    $manifest = Join-Path $root 'migration.json'
    $workloads = @{}
    foreach ($id in 'web','api','backend') {
        $port = Get-OrchPort
        $command = @($pwshPath,'-NoProfile','-NonInteractive','-File',(Join-Path $root 'http.ps1'),
            "$port","remote-$id",(Join-Path $root "exit-$id"))
        # Make automatic restarts wait long enough to observe explicit failover.
        $workloads[$id] = @{name=$id;health_port=$port;health_timeout_secs=20;restart_delay_secs=600
            spec=@{runtime='process';command=$command;cwd=$root}}
    }
    @{name=$name;workloads=@($workloads.Values)} |
        ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $manifest -Encoding utf8NoBOM
    try {
        $view = Invoke-OrchCli @('apply','-f',$manifest)
        $original = Get-OrchInstances $view $workloads 3
        $moved = Invoke-OrchCli @('migrate',$name,'--to',$Destination)
        $concentrated = Get-OrchInstances $moved $workloads 1
        Assert-OrchCondition ($moved.workloads[0].node -eq $Destination) 'Wrong migration destination'
        foreach ($row in $view.workloads) {
            if ($row.node -ne $Destination) {
                Assert-OrchCondition ($original[$row.name] -ne $concentrated[$row.name]) 'Migrated process did not move'
            }
        }
        $spread = Invoke-OrchCli @('rebalance',$name)
        $before = Get-OrchInstances $spread $workloads 3

        # Exit precisely one test fixture. Keep the worker and the Raft quorum
        # online so the controller can retire this instance before replacing it.
        $victim = ($spread.workloads | Where-Object { $_.node -ne $Destination } | Select-Object -First 1).name
        $signal = Join-Path $root "exit-$victim"
        [IO.File]::WriteAllText($signal,'exit')
        Wait-OrchState {
            # The CLI deliberately signals a degraded service with exit 1.
            $current = Invoke-OrchCli @('status',$name) 1
            $failed = @($current.workloads | Where-Object { -not $_.healthy })
            $current.state -eq 'degraded' -and $failed.Count -eq 1 -and $failed[0].name -eq $victim
        } "controller to observe failure of $victim"
        Remove-Item -LiteralPath $signal
        $restored = Invoke-OrchCli @('failover',$name,'--to',$Destination)
        $after = Get-OrchInstances $restored $workloads 2
        foreach ($row in $restored.workloads) {
            $id = $row.name
            if ($id -eq $victim) {
                Assert-OrchCondition ($row.node -eq $Destination -and $after[$id] -ne $before[$id]) 'Failed workload not replaced on target'
            } else {
                Assert-OrchCondition ($after[$id] -eq $before[$id]) "Healthy instance $id was replaced during failover"
            }
        }
    } finally {
        $deleted = Invoke-OrchCli @('delete',$name)
        Assert-OrchCondition ($deleted.state -eq 'deleted') 'Remote service not deleted'
    }
    Write-Host 'PASS three-worker dispatch, migration, rebalance, selective workload failover and cleanup'
}

function Test-OrchCluster {
    $addresses = @{}
    $peers = @{}
    $nodes = @{}
    $secret = [guid]::NewGuid().ToString('N')
    foreach ($index in 1..3) {
        $addresses[$index] = "127.0.0.1:$(Get-OrchPort)"
        $peers["$index"] = "127.0.0.1:$(Get-OrchPort)"
    }
    foreach ($index in 3,2,1) {
        $path = Join-Path $root "raft-$index.json"
        $cfg = @{id=$index;dir=(Join-Path $root "kv-$index");token=$secret;bootstrap=($index -eq 1);peers=$peers}
        $cfg | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $path -Encoding utf8NoBOM
        $options = @('--bind',$addresses[$index],'--raft',$path)
        foreach ($other in 1..3) {
            $options += @('--raft-controller',"$other=http://$($addresses[$other])")
            if ($other -ne $index) {
                $options += @('--service-peer',"node-$other=http://$($addresses[$other])")
            }
        }
        $engine = if ($DindRoot) { Get-OrchDindSocket "node-$index" }
        $nodes[$index] = Start-OrchNode "node-$index" $options $engine
    }
    foreach ($index in 1..3) {
        $endpoint = "http://$($addresses[$index])"
        Wait-OrchReady $nodes[$index]
    }
    $state = Invoke-OrchCli @('raft','status')
    $leader = [int]$state.leader
    Assert-OrchCondition ($leader -in (1..3) -and $state.members.Count -eq 3) 'Invalid initial cluster'
    $followers = @(1..3 | Where-Object { $_ -ne $leader })
    $endpoint = "http://$($addresses[$followers[0]])"
    $source = Join-Path $root 'project'
    $job = Invoke-OrchCli @('run','--workspace',$source,'--detach','--','sample')
    Assert-OrchCondition ($job.status -eq 'queued') 'Follower could not route submission'
    Test-OrchPlacement "node-$($followers[1])"
    if ($DindRoot) {
        Test-OrchDindPlacement "node-$($followers[1])"
        Test-OrchPersistentService docker -Distributed
    }
    Stop-OrchNode $nodes[$leader]
    foreach ($index in $followers) {
        $endpoint = "http://$($addresses[$index])"
        Wait-OrchState {
            $ready = Invoke-RestMethod "$endpoint/api/ready" -TimeoutSec 2 -NoProxy
            [int]$ready.leader -in $followers
        } 'election after leader loss' $nodes[$index]
        $stored = Invoke-OrchCli @('get','job',$job.id)
        Assert-OrchCondition ($stored.snapshot_id -eq $job.snapshot_id) 'Lost committed job during failover'
    }
    $cancelled = Invoke-OrchCli @('cancel',$job.id)
    Assert-OrchCondition ($cancelled.status -eq 'cancelled') 'New leader cannot commit writes'
    Write-Host 'PASS three-node forwarding and leader failover'
    $newLeader = [int](Invoke-OrchCli @('raft','status')).leader
    $other = $followers | Where-Object { $_ -ne $newLeader } | Select-Object -First 1
    Stop-OrchNode $nodes[$other]
    $endpoint = "http://$($addresses[$newLeader])"
    Wait-OrchState {
        (Invoke-WebRequest "$endpoint/api/ready" -SkipHttpErrorCheck -TimeoutSec 5 -NoProxy).StatusCode -eq 503
    } 'readiness to fail without quorum' $nodes[$newLeader]
    Write-Host 'PASS loss of quorum prevents readiness'
}

[void](New-Item -ItemType Directory -Path $root)
try {
    $httpPort = Get-OrchPort
    $endpoint = "http://127.0.0.1:$httpPort"
    $options = @('--bind',"127.0.0.1:$httpPort")
    if (-not $ComputeOnly) {
        $dnsPort = Get-OrchPort -Dns
        $ingressPort = Get-OrchPort
        $options += @('--dns',"127.0.0.1:$dnsPort",'--ingress',"127.0.0.1:$ingressPort")
    }
    $single = Start-OrchNode 'single' $options
    Wait-OrchReady $single
    $null = Invoke-OrchCli @('diagnostics')
    $unauth = Invoke-WebRequest "$endpoint/api/v1/jobs" -NoProxy -TimeoutSec 3 -SkipHttpErrorCheck
    $denied = Invoke-WebRequest "$endpoint/api/v1/apps" -Headers @{Authorization="Bearer $($tokens.ORCH_TOKEN)"} -NoProxy -TimeoutSec 3 -SkipHttpErrorCheck
    Assert-OrchCondition ($unauth.StatusCode -eq 401 -and $denied.StatusCode -in 401,403) 'Role boundary missing'
    $client = @{Authorization="Bearer $($tokens.ORCH_TOKEN)"}
    $bootstrap = Invoke-WebRequest "$endpoint/api/v1/orch-vpn/bootstrap" -Headers $client -NoProxy -TimeoutSec 3 -SkipHttpErrorCheck
    $maintenance = Invoke-WebRequest "$endpoint/api/v1/maintenance/jobs/sample/confirm-stopped" -Method Post -Headers $client -NoProxy -TimeoutSec 3 -SkipHttpErrorCheck
    Assert-OrchCondition ($bootstrap.StatusCode -eq 401 -and $maintenance.StatusCode -eq 401) 'Client allowed administrative actions'
    $workerHeader = @{Authorization="Bearer $($tokens.ORCH_WORKER_TOKEN)"}
    foreach ($route in 'jobs/missing', 'jobs/delta', 'worker/poll-delta', 'groups', 'groups/example/cancel', 'workspaces/example/run') {
        $wrongRole = if ($route.StartsWith('worker/')) { $client } else { $workerHeader }
        $attempt = Invoke-WebRequest "$endpoint/api/v1/$route" -Method Post -Body '{}' -ContentType 'application/json' -Headers $wrongRole -NoProxy -TimeoutSec 5 -SkipHttpErrorCheck
        Assert-OrchCondition ($attempt.StatusCode -eq 401) "Unexpected credential accepted by $route"
    }
    foreach ($route in 'groups', 'pool', 'workspaces', 'workspaces/example/snapshot') {
        $attempt = Invoke-WebRequest "$endpoint/api/v1/$route" -Headers $workerHeader -NoProxy -TimeoutSec 5 -SkipHttpErrorCheck
        Assert-OrchCondition ($attempt.StatusCode -eq 401) "Worker credential accepted by $route"
    }
    Write-Host 'PASS readiness and role checks for Compute, worker and administration APIs'
    $jobId = Test-OrchJobs
    $saved = Invoke-OrchCli @('workspace','push','restart','--workspace',(Join-Path $root 'project'))
    if (-not $ComputeOnly) { Test-OrchService $dnsPort $ingressPort }
    Stop-OrchNode $single
    $restarted = Start-OrchNode 'single' $options
    Wait-OrchReady $restarted
    $persisted = Invoke-OrchCli @('get','job',$jobId)
    Assert-OrchCondition ($persisted.status -eq 'succeeded') 'Job not persisted across restart'
    $restored = Join-Path $root 'restored'
    $null = Invoke-OrchCli @('workspace','checkout','restart','--revision',$saved.revision,'--output',$restored)
    $originalText = [IO.File]::ReadAllText((Join-Path $root 'project/sample.txt'))
    Assert-OrchCondition ([IO.File]::ReadAllText((Join-Path $restored 'sample.txt')) -ceq $originalText) 'Workspace content lost across restart'
    Write-Host 'PASS job and saved workspace recovery'
    if ($Docker) { Test-OrchPersistentService docker }
    if ($Podman) { Test-OrchPersistentService podman }
    if ($Cluster) { Test-OrchCluster }
    if ($Native) { Test-OrchNativeWorker }
} finally {
    foreach ($child in $children) {
        Stop-OrchNode $child
        $child.Process.Dispose()
    }
    $item = Get-Item -LiteralPath $root -Force
    $expected = [IO.Path]::GetFullPath((Join-Path $tempParent "orch-smoke-$runId"))
    if ($item.LinkType -or $item.FullName -cne $expected -or $item.Name -cne "orch-smoke-$runId") {
        throw 'Refusing to remove an unexpected directory'
    }
    Remove-Item -LiteralPath $item.FullName -Force -Recurse
}

# Dot-sourced by rust-smoke.ps1 only for explicit container tests.
function Get-OrchDindSocket([string]$Node) {
    if ($Node -notin 'node-1','node-2','node-3') { throw "Unknown engine $Node" }
    $socket = Join-Path $DindRoot "$Node/docker.sock"
    if (-not [IO.Path]::IsPathFullyQualified($socket)) { throw 'Expected an absolute Unix socket path' }
    return "unix://$socket"
}

function Invoke-OrchEngine([string]$Runtime, [string[]]$Arguments, [string]$Node) {
    if ($Node) {
        $Arguments = @('--host',(Get-OrchDindSocket $Node)) + $Arguments
    }
    $out = & $Runtime @Arguments
    if ($LASTEXITCODE) { throw "$Runtime $($Arguments -join ' ') failed on $Node" }
    return $out
}

function Assert-OrchLocalEngine([string]$Runtime) {
    if ($Runtime -eq 'docker') {
        if ($env:DOCKER_HOST -and $env:DOCKER_HOST -notmatch '^(unix|npipe)://') { throw 'Use a local Docker socket' }
        $address = Invoke-OrchEngine docker @('context','inspect','--format','{{.Endpoints.docker.Host}}')
        if ($address -notmatch '^(unix|npipe)://') { throw 'Use a local Docker context' }
    } elseif (-not $IsLinux -or $env:CONTAINER_HOST -or $env:CONTAINER_CONNECTION) {
        throw 'Run Podman checks on a local Linux engine'
    }
    $null = Invoke-OrchEngine $Runtime @('image','inspect',$Image)
}

function New-OrchSleepSpec([string]$Runtime) {
    # Exit promptly on TERM even when the shell is PID 1.
    return @{runtime=$Runtime; image=$Image; command=@('sh','-c','trap "exit 0" TERM; while :; do sleep 1; done')}
}

function Test-OrchPersistentService([ValidateSet('docker','podman')][string]$Runtime, [switch]$Distributed) {
    if (-not $Distributed) { Assert-OrchLocalEngine $Runtime }
    $name = "store-$Runtime-$runId"
    $file = Join-Path $root "$name.json"
    $spec = New-OrchSleepSpec $Runtime
    $spec.volumes = @{$name='/data'}
    $workload = @{name='db'; kind='stateful'; external_volumes=@($name); spec=$spec}
    @{name=$name;workloads=@($workload)} | ConvertTo-Json -Depth 10 |
        Set-Content -LiteralPath $file -Encoding utf8NoBOM
    $node = ''
    $deployed = $false
    try {
        $view = Invoke-OrchCli @('apply','-f',$file)
        $deployed = $true
        Assert-OrchCondition ($view.state -eq 'running') "$Runtime deploy failed: $($view.errors)"
        if ($Distributed) { $node = $view.workloads[0].node }
        $binding = @((Invoke-OrchCli @('get','volumes')) | Where-Object { $_.app -eq $name })
        Assert-OrchCondition ($binding.Count -eq 1 -and $binding[0].source -eq $name -and
            $binding[0].state -eq 'bound' -and $binding[0].node -eq $view.workloads[0].node) 'Volume is not bound to its worker'
        $query = @('ps','--no-trunc','--filter',"name=$name-db",'--format','{{.ID}}')
        $original = Invoke-OrchEngine $Runtime $query $node
        Assert-OrchCondition ($original -match '^[a-f0-9]{64}$') 'Missing database container'
        $null = Invoke-OrchEngine $Runtime @('exec',$original,'sh','-ec',"echo $runId > /data/value") $node
        $restarted = Invoke-OrchCli @('restart',$name)
        Assert-OrchCondition ($restarted.state -eq 'running' -and
            $restarted.workloads[0].node -eq $view.workloads[0].node) 'Database restart moved off the original node'
        $next = Invoke-OrchEngine $Runtime $query $node
        Assert-OrchCondition ($next -and $next -ne $original) 'Database container was not replaced'
        if ($Distributed) {
            $to = if ($node -eq 'node-1') { 'node-2' } else { 'node-1' }
            $denied = Invoke-OrchCli @('migrate',$name,'--to',$to) 125
            Assert-OrchCondition ($denied.error -match 'local volumes') 'Wrong reason for refusing migration'
            $remote = Invoke-OrchEngine docker $query $to
            Assert-OrchCondition (-not $remote) 'Unexpected second writer on migration target'
        }
        $value = Invoke-OrchEngine $Runtime @('exec',$next,'cat','/data/value') $node
        Assert-OrchCondition ($value -ceq $runId) 'Persisted value changed after restart'
    } finally {
        if ($deployed) {
            $deleted = Invoke-OrchCli @('delete',$name)
            Assert-OrchCondition ($deleted.state -eq 'deleted') "$Runtime cleanup failed"
            if (-not $Distributed) {
                $null = Invoke-OrchEngine $Runtime @('volume','rm',$name)
            }
        }
    }
    Write-Host "PASS $Runtime stateful restart, volume placement and data retention"
}

function Get-OrchDindInstances($View, [int]$ExpectedNodes) {
    Assert-OrchCondition ($View.state -eq 'running' -and $View.workloads.Count -eq 3) "Incomplete Docker deployment: $($View.errors)"
    $used = @($View.workloads.node | Sort-Object -Unique)
    Assert-OrchCondition ($used.Count -eq $ExpectedNodes) "Wrong placement: $used"
    $instances = @{}
    foreach ($node in 'node-1','node-2','node-3') {
        $query = @('ps','-a','--no-trunc','--filter',"name=$($View.name)-",'--format','{{.Names}} {{.ID}} {{.State}}')
        $rows = @(Invoke-OrchEngine docker $query $node | Where-Object { $_ })
        $assigned = @($View.workloads | Where-Object { $_.node -eq $node })
        Assert-OrchCondition ($rows.Count -eq $assigned.Count) "Stale or missing containers on $node"
        foreach ($work in $assigned) {
            $pattern = "-$($View.name)-$($work.name) ([0-9a-f]{64}) running$"
            $matchesOnNode = @($rows | Where-Object { $_ -match $pattern })
            Assert-OrchCondition ($work.healthy -and $matchesOnNode.Count -eq 1) "Unexpected instance of $($work.name) on $node"
            $instances[$work.name] = $matchesOnNode[0].Split(' ')[1]
        }
    }
    return $instances
}

function Test-OrchDindPlacement([string]$Destination) {
    $name = "dind-$runId"
    $file = Join-Path $root "$name.json"
    $workloads = foreach ($id in 'web','api','backend') {
        @{name=$id; restart_delay_secs=600; spec=(New-OrchSleepSpec docker)}
    }
    @{name=$name; workloads=$workloads} | ConvertTo-Json -Depth 10 |
        Set-Content -LiteralPath $file -Encoding utf8NoBOM
    try {
        $view = Invoke-OrchCli @('apply','-f',$file)
        $null = Get-OrchDindInstances $view 3
        $moved = Invoke-OrchCli @('migrate',$name,'--to',$Destination)
        $null = Get-OrchDindInstances $moved 1
        Assert-OrchCondition ($moved.workloads[0].node -eq $Destination) 'Migration missed the requested Docker engine'
        $spread = Invoke-OrchCli @('rebalance',$name)
        $before = Get-OrchDindInstances $spread 3
        $victim = $spread.workloads | Where-Object { $_.node -ne $Destination } | Select-Object -First 1
        $null = Invoke-OrchEngine docker @('kill',$before[$victim.name]) $victim.node
        Wait-OrchState {
            $current = Invoke-OrchCli @('status',$name) 1
            $failed = @($current.workloads | Where-Object { -not $_.healthy })
            $current.state -eq 'degraded' -and $failed.Count -eq 1 -and $failed[0].name -eq $victim.name
        } 'failure of the selected Docker workload'
        $restored = Invoke-OrchCli @('failover',$name,'--to',$Destination)
        $after = Get-OrchDindInstances $restored 2
        foreach ($row in $restored.workloads) {
            if ($row.name -eq $victim.name) {
                Assert-OrchCondition ($row.node -eq $Destination -and $after[$row.name] -ne $before[$row.name]) 'Workload did not fail over'
            } else {
                Assert-OrchCondition ($after[$row.name] -eq $before[$row.name]) 'A healthy container was replaced'
            }
        }
    } finally {
        $deleted = Invoke-OrchCli @('delete',$name)
        Assert-OrchCondition ($deleted.state -eq 'deleted') 'DinD cleanup failed'
    }
    Write-Host 'PASS Docker migration, rebalance and selective failover across three engines'
}

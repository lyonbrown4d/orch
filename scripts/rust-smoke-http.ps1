# Test fixture launched only as a process managed by the disposable orch instance.
param([int]$Port, [string]$Marker, [string]$ExitSignal)
$ErrorActionPreference = 'Stop'
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, $Port)
$listener.Start()
try {
    # Each cluster process has a unique response. Its log must match the live
    # response even when several prior generations ran on this same worker.
    if ($ExitSignal) { $Marker = "$Marker-$([guid]::NewGuid().ToString('N'))" }
    [Console]::WriteLine($Marker)
    $deadline = [datetime]::UtcNow.AddMinutes(3)
    while ([datetime]::UtcNow -lt $deadline) {
        if ($ExitSignal -and [IO.File]::Exists($ExitSignal)) { break }
        if (-not $listener.Pending()) { Start-Sleep -Milliseconds 15; continue }
        $client = $listener.AcceptTcpClient()
        try {
            $stream = $client.GetStream()
            $stream.ReadTimeout = 3000
            $reader = [IO.StreamReader]::new($stream)
            # A TCP health probe opens and closes without sending an HTTP request.
            if (-not $reader.ReadLine()) { continue }
            while ($reader.ReadLine()) {}
            $header = "HTTP/1.1 200 OK`r`nContent-Type: text/plain`r`nConnection: close`r`nContent-Length: $($Marker.Length)`r`n`r`n"
            $bytes = [Text.Encoding]::ASCII.GetBytes($header + $Marker)
            $stream.Write($bytes,0,$bytes.Length)
        } catch [IO.IOException] {
            # An expired probe can close before the body is written.
        } finally { $client.Dispose() }
    }
} finally { $listener.Stop() }

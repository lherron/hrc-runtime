# Run with pwsh.exe. The keeper's command always names the junction, never
# the release that was selected when the task was registered.
param(
    [Parameter(Mandatory)]
    [ValidateSet('stage','register','schema-state','log-mark','boot-check','status','readback','fleet')]
    [string]$Action,
    [string]$Namespace = "$env:USERPROFILE\praesidium",
    [ValidatePattern('^[a-zA-Z0-9_-]+$')][string]$Name = 'hrc',
    [string]$RuntimeDir,
    [string]$Archive, [string]$Digest, [string]$Commit, [string]$Node = 'alphawin',
    [string]$Previous, [long]$Mark = 0, [switch]$Initial
)
$ErrorActionPreference = 'Stop'
$Namespace = [IO.Path]::GetFullPath($Namespace)
$var = "$Namespace\var"
$owner = "$var\hrc-owner"
$releases = "$owner\hrc-runtime-releases"
$current = "$owner\hrc-runtime-current"
$exe = "$current\bin\rusthrc.exe"
$keeper = "$current\bin\hrc-keeper.exe"
$log = "$var\logs\hrc-runtime\rusthrc-owner.log"
$config = "$var\config\hrc\owner.env"
$env:HRC_RUNTIME_DIR = $RuntimeDir ? $RuntimeDir : "$var\run\hrc"
$env:HRC_STATE_DIR = "$var\state\hrc"
$db = "$env:HRC_STATE_DIR\state.sqlite"
$cli = "$Namespace\bin\hrc.cmd"
$shim = '@"%~dp0..\var\hrc-owner\hrc-runtime-current\bin\rusthrc.exe" %*'

function Get-Schema($binary) {
    $reading = & $binary store state $db | ConvertFrom-Json
    if (!$reading.state) { throw 'No store state' }
    $reading.state
}

function Protect-Store($binary) {
    if ($Initial -and !(Test-Path $db)) { return }
    $state = Get-Schema $binary
    if ($state -eq 'current') { return }
    if ($state -ne 'pending') { throw "Refusing store state $state" }
    $dir = "$env:HRC_STATE_DIR\backups"
    New-Item -ItemType Directory -Force $dir | Out-Null
    $size = (Get-Item $db).Length
    if (Test-Path "$db-wal") { $size += (Get-Item "$db-wal").Length }
    if ((Get-Item $dir).PSDrive.Free -lt ($size + 2GB)) { throw 'Insufficient backup space' }
    $stamp = [datetime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
    & $binary store backup $db "$dir\pre-activate-$stamp-$PID.sqlite"
    if ($LASTEXITCODE) { throw 'Pre-migration backup failed' }
}

function Remove-OldReleases {
    # Check every executable including keepers of other services. An open
    # Windows image denies write access even when its process path was a junction.
    $old = Get-ChildItem $releases -Directory |
        Where-Object { !$_.LinkType -and $_.Name -match '^release-[0-9]{8}T[0-9]{6}Z-[a-f0-9]{12}-[A-Za-z0-9]+$' } |
        Sort-Object Name -Descending | Select-Object -Skip 5
    foreach ($item in $old) {
        if ((Get-Item $current).Target -eq $item.FullName) { continue }
        try {
            foreach ($file in Get-ChildItem "$item\bin" -Filter *.exe) {
                [IO.File]::Open($file.FullName,'Open','Write','None').Dispose()
            }
            Remove-Item -LiteralPath $item.FullName -Recurse -Force
            Write-Host "Pruned $item"
        } catch { Write-Warning "Keeping busy release $item" }
    }
}

# Peers reach HRC on TCP 18490 over the tailnet. Without this rule, a boot that
# opens the port while Tailscale still reads as a Public network makes Windows
# prompt, and the answer can leave Block rules on the release path. Block beats
# Allow, so those prompt-made rules go too. No other firewall rule is touched.
function Set-PeerRule {
    try {
        if (!(Get-NetFirewallRule -Name 'praesidium-hrc-peer' -ErrorAction SilentlyContinue)) {
            New-NetFirewallRule -Name 'praesidium-hrc-peer' -DisplayName 'Praesidium HRC peer port (Tailscale)' `
                -Description 'Inbound TCP 18490 from the tailnet. Kept by the hrc-runtime alphawin deploy.' `
                -Direction Inbound -Action Allow -Profile Any -Protocol TCP -LocalPort 18490 `
                -InterfaceAlias 'Tailscale' | Out-Null
            Write-Host 'Added firewall rule praesidium-hrc-peer'
        }
        foreach ($filter in Get-NetFirewallApplicationFilter -All) {
            if ($filter.Program -notlike "$releases\*\bin\rusthrc.exe" -and $filter.Program -ne $exe) { continue }
            $rule = Get-NetFirewallRule -Name $filter.InstanceID
            if ($rule.DisplayName -ne 'rusthrc.exe' -or $rule.Direction -ne 'Inbound') { continue }
            $rule | Remove-NetFirewallRule
            Write-Host "Removed prompt-made firewall rule: $($rule.Action) $($rule.Profile) $($filter.Program)"
        }
    } catch { Write-Warning "Peer firewall rule not maintained; other nodes may not reach this HRC: $_" }
}

function Install-Release {
    if ($Commit -cnotmatch '^[a-f0-9]{40}$' -or (Get-FileHash $Archive).Hash -ne $Digest) {
        throw 'Missing commit or archive checksum mismatch'
    }
    if ($Initial) {
        if (Test-Path $current) { throw 'Already installed' }
    } else {
        $selected = Get-Content "$current\praesidium-release.json" -Raw | ConvertFrom-Json
        if (!$Previous -or $selected.hrcBuild.sourceCommit -ne $Previous -or
            (Get-Item $current).LinkType -ne 'Junction') { throw 'Selection changed' }
    }
    if ((Test-Path $cli) -and (Get-Content $cli -Raw).Trim() -cne $shim) { throw "Foreign CLI at $cli" }
    $temp = "$releases\$([guid]::NewGuid()).partial"
    New-Item -ItemType Directory $temp | Out-Null
    tar.exe -xzf $Archive -C $temp
    if ($LASTEXITCODE) { throw 'Release extraction failed' }
    $manifest = Get-Content "$temp\praesidium-release.json" -Raw | ConvertFrom-Json
    $id = $manifest.releaseId
    if ($id -cnotmatch '^release-[0-9]{8}T[0-9]{6}Z-[a-f0-9]{12}-[A-Za-z0-9]+$' -or
        $manifest.hrcBuild.sourceCommit -ne $Commit) { throw 'Manifest identity mismatch' }
    $binary = "$temp\bin\rusthrc.exe"
    $info = & $binary --build-info | ConvertFrom-Json
    if ($LASTEXITCODE -or $info.owner -ne 'rusthrc' -or $info.sourceCommit -ne $Commit) {
        throw 'Executable identity mismatch'
    }
    Protect-Store $binary
    [IO.Directory]::Move($temp,"$releases\$id")
    New-Item -ItemType Junction -Path "$current.$PID" -Target "$releases\$id" | Out-Null
    if (!$Initial) { [IO.Directory]::Move($current,"$current.old.$PID") }
    try { [IO.Directory]::Move("$current.$PID",$current) }
    catch {
        if (!$Initial) { [IO.Directory]::Move("$current.old.$PID",$current) }
        throw
    }
    if (!$Initial) { [IO.Directory]::Delete("$current.old.$PID") }
    if ((Get-Item $current).Target -ne "$releases\$id") { throw 'Junction verification failed' }
    if (!(Test-Path $cli)) {
        New-Item -ItemType Directory -Force "$Namespace\bin" | Out-Null
        Set-Content -LiteralPath $cli -Encoding ascii -Value $shim
    }
    if ($Initial -and $Namespace -eq "$env:USERPROFILE\praesidium") {
        $userPath = [Environment]::GetEnvironmentVariable('Path','User')
        if (($userPath -split ';') -notcontains "$Namespace\bin") {
            [Environment]::SetEnvironmentVariable('Path',"$Namespace\bin;$userPath",'User')
        }
    }
    Write-Host "Selected $id sourceCommit=$Commit"
    Remove-OldReleases
}

function Get-Owner {
    for ($attempt=1; $attempt -le 5; $attempt++) {
        $status = & $exe server status --json | ConvertFrom-Json
        if (!$LASTEXITCODE -and $status.status -eq 'healthy') { break }
        if ($attempt -lt 5) { Start-Sleep -Seconds 3 }
    }
    if ($LASTEXITCODE -or $status.status -ne 'healthy' -or $status.node.nodeId -ne $Node -or
        $status.release.mode -ne 'atomic' -or !$status.pid) { throw "Expected healthy atomic HRC on $Node" }
    $service = & $keeper status --name $Name --root $var | ConvertFrom-Json
    if ($LASTEXITCODE -or $service.doorOnly -ne $true -or $service.stopped -ne $false -or
        $service.servicePid -ne $status.pid -or $service.stderr -ne $log -or
        (Get-Process -Id $status.pid).StartTime.ToFileTimeUtc().ToString() -ne $service.serviceCreated) {
        throw 'Keeper does not own this daemon'
    }
    $selected = Get-Content "$current\praesidium-release.json" -Raw | ConvertFrom-Json
    [ordered]@{status=$status; keeper=$service; installed=$selected.hrcBuild.sourceCommit}
}

function Read-Boot($path = $log) {
    $file = [IO.File]::Open($path,'Open','Read','ReadWrite,Delete')
    try {
        if ($path -ne $log) {
            $file = [IO.Compression.GZipStream]::new($file,'Decompress')
        } elseif ($file.Length -ge $Mark) { $file.Position = $Mark }
        $reader = [IO.StreamReader]::new($file)
        while ($null -ne ($line = $reader.ReadLine())) {
            if ($line -match 'store\.migration_failed|broker\.warmup\.complete') {
                $line | ConvertFrom-Json -DateKind String -ErrorAction SilentlyContinue
            }
        }
    } finally { $file.Dispose() }
}

switch ($Action) {
    stage {
        New-Item -ItemType Directory -Force $releases | Out-Null
        $lock = [IO.File]::Open("$owner\stage.lock",'OpenOrCreate','Write','None')
        try { Install-Release } finally { $lock.Dispose() }
        if ($Namespace -eq "$env:USERPROFILE\praesidium") { Set-PeerRule }
    }
    register {
        if (!(Test-Path $config -PathType Leaf)) { throw "Configure $config before registration" }
        & "$current\keeper\register.ps1" -Name $Name -Keeper $keeper -WorkingDirectory $Namespace `
            -KeeperOptions "--door-only --root `"$var`" --env-file `"$config`" --grace-seconds 45 --stdout `"$log`" --stderr `"$log`"" `
            -ServiceCommand "`"$exe`" server serve --shutdown-on-stdin-close"
    }
    schema-state { Get-Schema $exe }
    log-mark { (Get-Item $log).Length }
    boot-check {
        $failed = Read-Boot | Where-Object event -eq store.migration_failed
        if ($failed) { throw "store.migration_failed $($failed.data | ConvertTo-Json -Compress)" }
        if ((Get-Schema $exe) -ne 'current') { throw 'Store not current' }
        'boot-check: store current'
    }
    status { Get-Owner | ConvertTo-Json -Compress -Depth 32 }
    readback {
        for ($i=0; $i -lt 40; $i++) {
            $snapshot = Get-Owner
            $release = $snapshot.status.release
            if (!$Commit -or $release.hrcBuild.sourceCommit -ne $Commit -or
                $release.runningEqualsInstalled -ne $true -or $snapshot.installed -ne $Commit) {
                throw "Expected running and installed $Commit"
            }
            $start = [datetimeoffset]$release.processStartedAt
            $thisBoot = {
                $_.event -eq 'broker.warmup.complete' -and [datetimeoffset]$_.ts -ge $start
            }
            $warm = Read-Boot | Where-Object $thisBoot | Select-Object -Last 1
            if (!$warm) {
                foreach ($archiveLog in Get-ChildItem "$log.*.gz" | Sort-Object LastWriteTime -Descending) {
                    $warm = Read-Boot $archiveLog.FullName | Where-Object $thisBoot | Select-Object -Last 1
                    if ($warm) { break }
                }
            }
            if ($warm) {
                $data = $warm.data
                if ($data.pid -ne $snapshot.status.pid -or $null -eq $data.total -or $null -eq $data.attached -or $data.attached -ne $data.total) {
                    throw "Incomplete warmup $($data | ConvertTo-Json -Compress)"
                }
                "$Node $Commit running==installed keeper=$($snapshot.keeper.keeperPid) pid=$($snapshot.status.pid) attached=$($data.attached)/$($data.total)"
                return
            }
            Start-Sleep -Seconds 3
        }
        throw "No broker.warmup.complete for this boot in $log"
    }
    fleet {
        & $exe server status --json | ConvertFrom-Json | ConvertTo-Json -Compress -Depth 32
        $command = Get-Command hrc -ErrorAction SilentlyContinue
        if (!$command) { 'missing' }
        elseif ($command.Source -eq $cli -and (Get-Content $cli -Raw).Trim() -ceq $shim) { 'rusthrc' }
        else { 'foreign' }
        $kernel = "$Namespace\bin\praesidium-kernel.exe"
        if (!(Test-Path $kernel)) { 'absent'; return }
        $reading = & $kernel status --json 2>$null
        if ($LASTEXITCODE -eq 3) { 'down'; return }
        if ($LASTEXITCODE) { "probe-error:$LASTEXITCODE"; return }
        $reading = $reading | ConvertFrom-Json
        $running = $reading.running.sourceCommit ?? $reading.sourceCommit
        if ($reading.serving -eq $false) { 'down' }
        elseif ($reading.supervisor.state -eq 'UNSUPERVISED') { 'UNSUPERVISED' }
        elseif (!$running) { 'unknown' }
        else { "$($running.Substring(0,8)) $($reading.runningEqualsInstalled ? 'running==installed' : 'STALE PROCESS')" }
    }
}

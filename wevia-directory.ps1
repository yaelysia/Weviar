$directoryPath = Join-Path $state 'directory.json'
$devicePath = Join-Path $state 'device.json'
$sharedDirectory = @{}
$deviceSettings = @{name='';endpoint=''}
$nextDirectoryProbe = [DateTimeOffset]::MinValue

function Get-ValidDeviceName($value) {
    if ($value -isnot [string] -or $value.Trim().Length -gt 80 -or $value -match '[\x00-\x1f\x7f]') {
        throw '设备名称最多 80 个字符，且不能包含控制字符。'
    }
    $value.Trim()
}

function Merge-WeviaDirectory($incoming, [string]$owner = '') {
    if (@($incoming).Count -gt 512) { throw '共享目录无效。' }
    $changed = $false
    foreach ($row in @($incoming)) {
        $id = [string]$row.id
        if ($id -cnotmatch '^[a-f0-9]{64}$' -or $id -ceq $owner -or
            $row.platform -cnotin 'windows','linux','darwin' -or
            ($row.revision -isnot [int] -and $row.revision -isnot [long]) -or
            $row.revision -lt 0 -or $row.revision -gt 9007199254740991 -or @($row.capabilities).Count -gt 48) { continue }
        try { $label = Get-ValidDeviceName $row.name } catch { continue }
        if (@($row.capabilities | Where-Object { $_ -isnot [string] -or $_ -cnotmatch '^[a-z][a-z0-9.:-]{0,63}$' }).Count) { continue }
        if (!$label) { $label = $id.Substring(0,12) }
        $previous = $sharedDirectory[$id]
        if (($previous -and $row.revision -gt $previous.revision) -or (!$previous -and $sharedDirectory.Count -lt 512)) {
            $sharedDirectory[$id] = @{id=$id;name=$label;platform=[string]$row.platform
                capabilities=@($row.capabilities | Sort-Object -Unique);revision=[long]$row.revision}
            $changed = $true
        }
    }
    $changed
}

function Write-WeviaDirectory {
    Write-AtomicText $directoryPath (ConvertTo-Json -InputObject @($sharedDirectory.Values | Sort-Object { $_.id }) -Depth 5 -Compress)
}

function Read-WeviaDirectory {
    if (Test-Path -LiteralPath $devicePath) {
        $stored = [IO.File]::ReadAllText($devicePath,$utf8) | ConvertFrom-Json
        $deviceSettings.name = [string]$stored.name
        $deviceSettings.endpoint = [string]$stored.endpoint
    }
    if (Test-Path -LiteralPath $directoryPath) {
        $stored = [IO.File]::ReadAllText($directoryPath,$utf8) | ConvertFrom-Json
        $null = Merge-WeviaDirectory $stored
    }
    $known = @(foreach ($entry in $peers.Values | Select-Object -First 512) {
        if ($entry.result.node) {
            @{id=$entry.endpoint;name=$entry.result.node.name;platform=$entry.result.node.platform
                capabilities=@($entry.result.node.capabilities);revision=0}
        }
    })
    $null = Merge-WeviaDirectory $known $deviceSettings.endpoint
}

function Get-DirectorySelf($local) {
    if ($local.endpoint) { [string]$local.endpoint } else { [string]$deviceSettings.endpoint }
}

function Get-WeviaDirectory($local = $null, $incoming = $null) {
    if (!$local) { $local = Get-LocalNode }
    $id = Get-DirectorySelf $local
    $changed = $false
    if ($id -cmatch '^[a-f0-9]{64}$') {
        if ($deviceSettings.endpoint -cne $id) {
            $deviceSettings.endpoint = $id
            Write-AtomicText $devicePath (ConvertTo-Json -InputObject $deviceSettings -Compress)
        }
        $previous = $sharedDirectory[$id]
        $offers = @($local.capabilities | Sort-Object -Unique)
        if (!$previous -or $previous.name -cne $local.name -or
            $previous.platform -cne $local.platform -or ($previous.capabilities -join ',') -cne ($offers -join ',')) {
            if (!$previous -and $sharedDirectory.Count -ge 512) {
                $oldest = $sharedDirectory.Values | Sort-Object { $_.revision }, { $_.id } | Select-Object -First 1
                $sharedDirectory.Remove($oldest.id)
            }
            $older = if ($previous) { [long]$previous.revision } else { 0 }
            $sharedDirectory[$id] = @{id=$id;name=$local.name;platform=$local.platform;capabilities=$offers
                revision=[Math]::Max([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(), [long]($older + 1))}
            $changed = $true
        }
    }
    if ($null -ne $incoming -and (Merge-WeviaDirectory $incoming (Get-DirectorySelf $local))) { $changed = $true }
    if ($changed) { Write-WeviaDirectory }
    $sharedDirectory.Values | Sort-Object { $_.id }
}

function Get-WeviaDevices {
    $local = Get-LocalNode
    $rows = @(Get-WeviaDirectory $local)
    if (!(Get-DirectorySelf $local)) {
        @{id='local';name=$local.name;platform=$local.platform;capabilities=@($local.capabilities)}
    }
    $rows
}

function Start-DirectoryProbe {
    $now = [DateTimeOffset]::UtcNow
    if ($now -lt $script:nextDirectoryProbe) { return }
    $script:nextDirectoryProbe = $now.AddSeconds(20)
    foreach ($entry in @($peers.Values | Sort-Object { $_.last_checked })) {
        if (!$entry.last_checked -or [DateTimeOffset]::Parse($entry.last_checked) -lt $now.AddSeconds(-20)) {
            Start-Check $entry
        }
    }
}

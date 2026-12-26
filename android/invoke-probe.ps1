param(
    [Parameter(Mandatory=$true)][string]$AdbPath,
    [Parameter(Mandatory=$true)][ValidatePattern('^[A-Za-z0-9][A-Za-z0-9_.:-]{0,255}$')][string]$Serial,
    [Parameter(Mandatory=$true)][ValidatePattern('^[A-Za-z0-9_-]{1,64}$')][string]$RequestId,
    [string]$RequestPath,
    [ValidatePattern('^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$')][string]$PackageName = 'org.weviar.android',
    [string]$OutputDirectory = (Join-Path $PSScriptRoot 'build\probe-results'),
    [ValidateRange(1,120)][int]$TimeoutSeconds = 20,
    [switch]$ReadResultOnly
)
$ErrorActionPreference = 'Continue'
if (-not (Test-Path -LiteralPath $AdbPath -PathType Leaf)) {
    throw 'AdbPath does not point to an existing file.'
}
if (-not $ReadResultOnly -and -not $RequestPath) { throw 'RequestPath is required for a new request.' }
$ready = $false
for ($attempt=0; $attempt -lt 12; $attempt++) {
    $state = ((& $AdbPath -s $Serial get-state 2>$null) -join '').Trim()
    if ($LASTEXITCODE -eq 0 -and $state -eq 'device') { $ready=$true; break }
    Start-Sleep -Milliseconds 250
}
if (-not $ready) { throw 'Selected Android device is unavailable; no request was sent.' }
if (-not $ReadResultOnly) {
    $bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $RequestPath).Path)
    if ($bytes.Length -gt 65536) { throw 'Request exceeds 65536 bytes.' }
    $encoded = [Convert]::ToBase64String($bytes)
    $broadcast = & $AdbPath -s $Serial shell am broadcast `
        -n "$PackageName/org.weviar.android.ProbeReceiver" `
        -a 'org.weviar.android.PROBE' --es request_id $RequestId --es request_b64 $encoded 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'Broadcast result is uncertain. Read this request ID; do not replay it.' }
}
$deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
$firstRead = $true
$finalRead = $false
while ($true) {
    # Windows PowerShell may decode adb's UTF-8 through the console code page.
    $resultBase64 = (& $AdbPath -s $Serial shell run-as $PackageName base64 "files/probe-results/$RequestId.json" 2>$null) -join ''
    if ($LASTEXITCODE -eq 0 -and $resultBase64) {
        try {
            $raw = [Text.UTF8Encoding]::new($false, $true).GetString([Convert]::FromBase64String($resultBase64))
            $null = $raw | ConvertFrom-Json -ErrorAction Stop
        } catch { throw "Invalid probe result encoding or JSON: $($_.Exception.Message)" }
        [IO.Directory]::CreateDirectory($OutputDirectory) | Out-Null
        [IO.File]::WriteAllText((Join-Path $OutputDirectory "$RequestId.json"), $raw, [Text.UTF8Encoding]::new($false))
        $raw
        exit 0
    }
    if ($finalRead) { break }
    $expired = [DateTime]::UtcNow -ge $deadline
    if ($ReadResultOnly -and ($firstRead -or $expired)) {
        # A separate status action cannot dispatch, replay or finalize the request.
        $firstRead = $false
        $status = (& $AdbPath -s $Serial shell am broadcast `
            -n "$PackageName/org.weviar.android.ProbeReceiver" `
            -a 'org.weviar.android.PROBE_STATUS' --es request_id $RequestId 2>&1) -join ' '
        if ($LASTEXITCODE -eq 0 -and $status -match 'result=1([123])\b') {
            if ($Matches[1] -eq '3') { $finalRead = $true; continue }
            if ($Matches[1] -eq '2' -or $expired) {
                $phase = if ($Matches[1] -eq '1') { 'running' } else { 'unknown' }
                @{ok=$false; request_id=$RequestId; state=$phase; message='Registered without a confirmed result. No action was replayed.'} | ConvertTo-Json -Compress
                exit 0
            }
        }
    }
    if ($expired) { break }
    Start-Sleep -Milliseconds 250
}
throw 'No result observed. Use -ReadResultOnly with the same ID; do not submit a replacement action.'

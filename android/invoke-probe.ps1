param(
    [Parameter(Mandatory=$true)][string]$AdbPath,
    [Parameter(Mandatory=$true)][ValidatePattern('^emulator-[0-9]+$')][string]$Serial,
    [Parameter(Mandatory=$true)][ValidatePattern('^[A-Za-z0-9_-]{1,64}$')][string]$RequestId,
    [string]$RequestPath,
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
if (-not $ready) { throw 'Selected emulator is unavailable; no request was sent.' }
if (-not $ReadResultOnly) {
    $bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $RequestPath).Path)
    if ($bytes.Length -gt 65536) { throw 'Request exceeds 65536 bytes.' }
    $encoded = [Convert]::ToBase64String($bytes)
    $broadcast = & $AdbPath -s $Serial shell am broadcast `
        -n 'org.weviar.android.a1/org.weviar.android.A1ProbeReceiver' `
        -a 'org.weviar.android.A1_PROBE' --es request_id $RequestId --es request_b64 $encoded 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'Broadcast result is uncertain. Read this request ID; do not replay it.' }
}
$deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
do {
    $raw = (& $AdbPath -s $Serial shell run-as org.weviar.android.a1 cat "files/a1-results/$RequestId.json" 2>$null) -join [Environment]::NewLine
    if ($LASTEXITCODE -eq 0 -and $raw) {
        $null = $raw | ConvertFrom-Json -ErrorAction Stop
        [IO.Directory]::CreateDirectory($OutputDirectory) | Out-Null
        [IO.File]::WriteAllText((Join-Path $OutputDirectory "$RequestId.json"), $raw, [Text.UTF8Encoding]::new($false))
        $raw
        exit 0
    }
    Start-Sleep -Milliseconds 250
} while ([DateTime]::UtcNow -lt $deadline)
throw 'No result observed. Use -ReadResultOnly with the same ID; do not submit a replacement action.'

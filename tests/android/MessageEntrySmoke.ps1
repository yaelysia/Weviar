# Run on an unlocked device with a disposable debug package. No production package or user file is touched.
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9_.:-]+$')][string]$Serial,
    [Parameter(Mandatory)][ValidatePattern('^org\.weviar\.android\.[A-Za-z][A-Za-z0-9_]*$')][string]$PackageName,
    [string]$AdbPath = 'adb'
)
$ErrorActionPreference = 'Stop'
function Invoke-FixtureAdb {
    $lines = & $AdbPath -s $Serial @args
    if ($LASTEXITCODE) { throw 'ADB request failed on selected device.' }
    return $lines
}
function Assert-FixtureFocus {
    $focus = Invoke-FixtureAdb shell dumpsys window | Select-String 'mCurrentFocus='
    if ("$focus" -notmatch ([regex]::Escape($PackageName) + '/')) {
        throw 'Test package lost focus or failed to launch. Input stopped.'
    }
}
function Read-FixtureControls {
    Start-Sleep -Milliseconds 750
    Assert-FixtureFocus
    $file = '/data/local/tmp/weviar-ui-' + [guid]::NewGuid().ToString('N') + '.xml'
    try {
        $null = Invoke-FixtureAdb shell uiautomator dump $file
        $encoded = (Invoke-FixtureAdb shell base64 $file) -join ''
        [xml]$doc = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($encoded))
        $doc.SelectNodes('//node') | Where-Object { $_.package -eq $PackageName }
    } finally {
        $null = Invoke-FixtureAdb shell rm -f $file
    }
}
function Select-FixtureControl($node) {
    if (!$node -or $node.bounds -notmatch '^\[(\d+),(\d+)\]\[(\d+),(\d+)\]$') { throw 'Expected control missing.' }
    $x = ([int]$Matches[1] + [int]$Matches[3]) -shr 1
    $y = ([int]$Matches[2] + [int]$Matches[4]) -shr 1
    Assert-FixtureFocus
    $null = Invoke-FixtureAdb shell input tap $x $y
}
$null = Invoke-FixtureAdb shell run-as $PackageName id
$null = Invoke-FixtureAdb shell am start -W -S --user 0 -n "$PackageName/org.weviar.android.ExchangeActivity" -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT weviar-smoke
$controls = Read-FixtureControls
if ('weviar-smoke' -notin $controls.text) { throw 'Cold share preview missing.' }
Select-FixtureControl ($controls | Where-Object text -eq '取消分享' | Select-Object -First 1)
$controls = Read-FixtureControls
if ('weviar-smoke' -in $controls.text) { throw 'Cancelled share created a message.' }
Select-FixtureControl ($controls | Where-Object { $_.'content-desc' -eq '设置' -and $_.clickable -eq 'true' } | Select-Object -First 1)
$controls = Read-FixtureControls
if ('连接诊断' -notin $controls.text) { throw 'Expected settings instead of the share page.' }
$null = Invoke-FixtureAdb shell am start -W --user 0 -n "$PackageName/org.weviar.android.ExchangeActivity" -a android.intent.action.SEND -t text/plain --es android.intent.extra.TEXT weviar-second-share
$controls = Read-FixtureControls
if ('weviar-second-share' -notin $controls.text) { throw 'A second share was routed to the wrong tab.' }
Select-FixtureControl ($controls | Where-Object text -eq '取消分享' | Select-Object -First 1)
$controls = Read-FixtureControls
Select-FixtureControl ($controls | Where-Object { $_.'content-desc' -eq '设备' -and $_.clickable -eq 'true' } | Select-Object -First 1)
$controls = Read-FixtureControls
Select-FixtureControl ($controls | Where-Object { $_.'content-desc' -like '消息*' -and $_.clickable -eq 'true' } | Select-Object -First 1)
$controls = Read-FixtureControls
if ('待发送' -notin $controls.text -or '发送内容' -notin $controls.text) { throw 'Tab did not open the message page.' }
Write-Output 'PASS: cold preview, cancellation, repeat share after tab switch, message tab'

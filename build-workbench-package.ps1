param(
    [string]$Destination,
    [string[]]$Platform,
    [switch]$BuildNative,
    [switch]$WithRclone
)
$ErrorActionPreference = 'Stop'
$arguments = @('-B',(Join-Path $PSScriptRoot 'tools/build-node-release.py'))
if ($BuildNative) { $arguments += '--build-native' }
if ($WithRclone) { $arguments += '--with-rclone' }
if ($Destination) { $arguments += @('--destination',$Destination) }
foreach ($target in $Platform) { $arguments += @('--platform',$target) }
& python @arguments
exit $LASTEXITCODE

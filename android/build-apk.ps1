param(
    [Parameter(Mandatory=$true)][string]$SdkPath,
    [Parameter(Mandatory=$true)][string]$JavaHome,
    [Parameter(Mandatory=$true)][string]$GradlePath,
    [string]$NativeArtifacts = (Join-Path $PSScriptRoot 'app\build\generated\weviarCore'),
    [string]$GradleUserHome,
    [string]$JnaAar,
    [ValidatePattern('^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$')][string]$ApplicationId,
    [ValidateSet('x86_64','arm64-v8a')][string]$Abi = 'x86_64',
    [ValidateSet('Debug','Release')][string]$BuildType = 'Debug',
    [string]$SigningProperties,
    [switch]$Offline
)
$ErrorActionPreference = 'Continue'
if (-not (Test-Path -LiteralPath $GradlePath -PathType Leaf)) {
    throw 'GradlePath does not point to an existing file.'
}
if ($BuildType -eq 'Release') {
    if (-not $SigningProperties) { $SigningProperties = $env:WEVIAR_ANDROID_SIGNING_PROPERTIES }
    if (-not $SigningProperties -or -not (Test-Path -LiteralPath $SigningProperties -PathType Leaf)) {
        throw 'Release requires an existing private SigningProperties file.'
    }
}
if ($SigningProperties) { $SigningProperties = (Resolve-Path -LiteralPath $SigningProperties).ProviderPath }
$previous = @{}
foreach ($key in @('JAVA_HOME', 'ANDROID_HOME', 'ANDROID_SDK_ROOT', 'GRADLE_USER_HOME')) {
    $previous[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
}
try {
    $env:JAVA_HOME = $JavaHome
    $env:ANDROID_HOME = $SdkPath
    $env:ANDROID_SDK_ROOT = $SdkPath
    if ($GradleUserHome) { $env:GRADLE_USER_HOME = $GradleUserHome }
    $arguments = @('--project-dir', $PSScriptRoot, '--no-daemon', '--max-workers=1', '--console=plain',
        "-PweviarNativeDir=$(Join-Path $NativeArtifacts 'jniLibs')",
        "-PweviarBindingsDir=$(Join-Path $NativeArtifacts 'kotlin')",
        "-PweviarAndroidAbi=$Abi", ":app:assemble$BuildType")
    if ($Offline) { $arguments += '--offline' }
    if ($JnaAar) { $arguments += "-PweviarJnaAar=$JnaAar" }
    if ($ApplicationId) { $arguments += "-PweviarApplicationId=$ApplicationId" }
    if ($SigningProperties) { $arguments += "-PweviarSigningProperties=$SigningProperties" }
    $global:LASTEXITCODE = $null
    & $GradlePath @arguments
    $gradleExitCode = $global:LASTEXITCODE
    if ($null -eq $gradleExitCode -or $gradleExitCode -ne 0) {
        throw "Gradle did not complete successfully (exit code: $gradleExitCode)."
    }
} finally {
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key, $previous[$key], 'Process')
    }
}

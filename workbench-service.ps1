param(
    [ValidateSet('Install','Start','Stop','Run')][string]$Action = 'Start',
    [string]$Distribution = 'Ubuntu-22.04',
    [string]$LinuxUser
)
$ErrorActionPreference = 'Stop'
$taskScript = $PSCommandPath
$taskRoot = $PSScriptRoot
if ($Action -ne 'Stop' -and (Test-Path -LiteralPath (Join-Path $taskRoot '.state\weviar-cc-migrated.json'))) {
    Write-Output 'Claude sessions are now managed by Weviar.'
    return
}
$taskPidFile = Join-Path $taskRoot '.state\service.pid'
$taskSettings = Join-Path $taskRoot '.state\service.json'
if ($Action -eq 'Stop' -and (Test-Path -LiteralPath $taskSettings)) {
    $savedSettings = Get-Content -LiteralPath $taskSettings -Raw | ConvertFrom-Json
    if (-not $PSBoundParameters.ContainsKey('Distribution')) { $Distribution = [string]$savedSettings.distribution }
    if (-not $PSBoundParameters.ContainsKey('LinuxUser')) { $LinuxUser = [string]$savedSettings.linux_user }
}
$arguments = '-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "{0}" -Action Run -Distribution "{1}"' -f $taskScript,$Distribution
$wslArguments = @('--distribution', $Distribution)
if ($LinuxUser) {
    $arguments += ' -LinuxUser "{0}"' -f $LinuxUser
    $wslArguments += '--user', $LinuxUser
}
$executable = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
switch ($Action) {
    'Install' {
        $shortcutPath = Join-Path ([Environment]::GetFolderPath('Startup')) 'Claude Workbench.lnk'
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($shortcutPath)
        $shortcut.TargetPath = $executable
        $shortcut.Arguments = $arguments
        $shortcut.WorkingDirectory = $taskRoot
        $shortcut.WindowStyle = 7
        $shortcut.Save()
        & $taskScript -Action Start -Distribution $Distribution -LinuxUser $LinuxUser
        Write-Output 'Claude Workbench login startup installed.'
    }
    'Start' {
        if (Test-Path -LiteralPath $taskPidFile) {
            $taskPid = [int](Get-Content -LiteralPath $taskPidFile -Raw)
            $existing = Get-CimInstance Win32_Process -Filter "ProcessId=$taskPid"
            if ($existing.CommandLine -like "*$taskScript*" -and $existing.CommandLine -like '*-Action Run*') { return }
        }
        # WMI creates the supervisor outside the caller's Codex process/job tree.
        $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=('"{0}" {1}' -f $executable,$arguments);CurrentDirectory=$taskRoot}
        if ($created.ReturnValue -ne 0) { throw "Independent launcher failed: $($created.ReturnValue)" }
        Write-Output "Claude Workbench supervisor PID: $($created.ProcessId)"
    }
    'Stop' {
        if (Test-Path -LiteralPath $taskPidFile) {
            $taskPid = [int](Get-Content -LiteralPath $taskPidFile -Raw)
            $existing = Get-CimInstance Win32_Process -Filter "ProcessId=$taskPid"
            if ($existing.CommandLine -like "*$taskScript*" -and $existing.CommandLine -like '*-Action Run*') { Stop-Process -Id $taskPid }
            Remove-Item -LiteralPath $taskPidFile -ErrorAction SilentlyContinue
        }
        # Stop the WSL backend as well. Its finally block closes the native
        # Windows proxy's private stdin, which tears down every browser stream.
        # This helper does not call this supervisor again or terminate tmux.
        & (Join-Path $env:WINDIR 'System32\wsl.exe') @wslArguments --cd $taskRoot --exec /usr/bin/python3 -B dashboard.py stop-backend
        if ($LASTEXITCODE -ne 0) { throw "WSL backend stop failed: $LASTEXITCODE" }
    }
    'Run' {
        $taskMutex = New-Object Threading.Mutex($false,'Local\ClaudeWorkbenchSupervisor')
        if (-not $taskMutex.WaitOne(0)) { $taskMutex.Dispose(); return }
        Set-Location -LiteralPath $taskRoot
        New-Item -ItemType Directory -Path (Join-Path $taskRoot '.state') -Force | Out-Null
        @{distribution=$Distribution;linux_user=$LinuxUser} | ConvertTo-Json -Compress | Set-Content -LiteralPath $taskSettings -Encoding UTF8
        Set-Content -LiteralPath $taskPidFile -Value $PID
        try {
            # The WSL service owns the TLS backend and native Windows account
            # proxy (18765). Keep interop attached and restart them together.
            while ($true) {
                & (Join-Path $env:WINDIR 'System32\wsl.exe') @wslArguments --cd $taskRoot --exec /usr/bin/python3 -B dashboard.py serve
                Start-Sleep -Seconds 5
            }
        } finally { $taskMutex.ReleaseMutex();$taskMutex.Dispose() }
    }
}

param(
    [ValidateSet('Install','Start','Stop','Run')][string]$Action = 'Start',
    [string]$Distribution = 'Ubuntu-22.04',
    [string]$LinuxUser
)
$ErrorActionPreference = 'Stop'
$taskScript = $PSCommandPath
$taskRoot = $PSScriptRoot
$taskPidFile = Join-Path $taskRoot '.state\service.pid'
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
    }
    'Run' {
        $taskMutex = New-Object Threading.Mutex($false,'Local\ClaudeWorkbenchSupervisor')
        if (-not $taskMutex.WaitOne(0)) { $taskMutex.Dispose(); return }
        Set-Location -LiteralPath $taskRoot
        Set-Content -LiteralPath $taskPidFile -Value $PID
        try {
            # Keep WSL attached for Windows SSH interop; restart a crashed server.
            while ($true) {
                & (Join-Path $env:WINDIR 'System32\wsl.exe') @wslArguments --cd $taskRoot --exec /usr/bin/python3 -B dashboard.py serve
                Start-Sleep -Seconds 5
            }
        } finally { $taskMutex.ReleaseMutex();$taskMutex.Dispose() }
    }
}

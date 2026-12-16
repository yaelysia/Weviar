$ErrorActionPreference = 'Stop'
$start = [Diagnostics.ProcessStartInfo]::new()
$start.FileName = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\bin\workbench.exe'
$start.Arguments = 'terminal-rpc'
$start.UseShellExecute = $false
$child = [Diagnostics.Process]::Start($start)
$child.WaitForExit()
exit $child.ExitCode

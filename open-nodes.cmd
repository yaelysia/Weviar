@echo off
%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoLogo -NoProfile -NonInteractive -File "%~dp0workbench-node.ps1" -Action Start %*
if errorlevel 1 (
  pause
  exit /b 1
)
start "" http://127.0.0.1:18769/

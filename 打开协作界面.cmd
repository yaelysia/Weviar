@echo off
if exist "%~dp0.state\weviar-cc-migrated.json" (
  call "%~dp0open-nodes.cmd"
  exit /b
)
wsl.exe --cd "%~dp0." --exec /usr/bin/python3 -B dashboard.py start
if errorlevel 1 (
  pause
  exit /b 1
)
call "%~dp0open-nodes.cmd" -Workbench

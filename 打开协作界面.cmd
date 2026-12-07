@echo off
wsl.exe --cd "%~dp0." --exec /usr/bin/python3 -B dashboard.py start
if errorlevel 1 (
  pause
  exit /b 1
)
call "%~dp0open-nodes.cmd" -Workbench

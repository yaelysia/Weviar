@echo off
wsl.exe --cd "%~dp0." --exec /usr/bin/python3 -B dashboard.py stop
pause

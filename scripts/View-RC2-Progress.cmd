@echo off
setlocal
chcp 65001 >nul
python -X utf8 -B -S "%~dp0rc2_watch_status.py"
pause
endlocal

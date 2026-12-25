@echo off
setlocal
chcp 65001 >nul
python -X utf8 -B -u "%~dp0scripts\rc2_retest.py" blind
pause
endlocal

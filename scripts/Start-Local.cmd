@echo off
setlocal
chcp 65001 >nul
python -X utf8 -S -B -u "%~dp0local\rc2_trial.py"
if errorlevel 1 pause
endlocal

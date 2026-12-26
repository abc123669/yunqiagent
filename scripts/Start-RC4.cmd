@echo off
setlocal
chcp 65001 >nul
if not defined LOCALAPPDATA exit /b 1
set "YQ_TRIAL_ROOT=%LOCALAPPDATA%\YunqiAgent-Homecoming-IV\trial-crosscheck"
python -X utf8 -S -B -u "%~dp0local\rc2_trial.py"
if errorlevel 1 pause
endlocal

@echo off
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0ishtar.ps1" %*
set "ishtar_exit=%ERRORLEVEL%"
endlocal & exit /b %ishtar_exit%

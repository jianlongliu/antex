@echo off
setlocal
where pwsh >nul 2>nul
if %errorlevel%==0 (
    pwsh -NoProfile -ExecutionPolicy Bypass -File "%~dp0antex-rune.ps1" %*
) else (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0antex-rune.ps1" %*
)
exit /b %errorlevel%

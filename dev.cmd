@echo off
rem ===========================================================================
rem  TCP Forwarder development launcher.
rem  Double-click          : interactive launcher (choose watch/check/test/once).
rem  dev.cmd -Mode once    : single run, then exit.
rem  dev.cmd -Mode watch   : hot reload with cargo watch (default).
rem  Ctrl+C ends the watcher and stops the spawned program.
rem  All arguments are forwarded to dev.ps1.
rem ===========================================================================
setlocal
cd /d "%~dp0"

set "PS_EXE="
where pwsh.exe >nul 2>nul && set "PS_EXE=pwsh.exe"
if not defined PS_EXE (
    where powershell.exe >nul 2>nul && set "PS_EXE=powershell.exe"
)
if not defined PS_EXE (
    echo [ERROR] PowerShell 5.1 or later was not found.
    if "%~1"=="" pause
    exit /b 2
)

"%PS_EXE%" -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0dev.ps1" %*
set "EXIT_CODE=%ERRORLEVEL%"

if not "%EXIT_CODE%"=="0" (
    echo.
    echo [ERROR] 开发启动脚本退出，退出码 %EXIT_CODE%。
    rem 双击运行时保留窗口，便于查看错误。
    if "%~1"=="" pause
)

exit /b %EXIT_CODE%

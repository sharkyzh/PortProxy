@echo off
rem ===========================================================================
rem  TCP Forwarder packaging entry point.
rem  Double-click        : interactive packaging wizard.
rem  package.cmd -Default: one-click recommended (prod) packaging.
rem  All arguments are forwarded to package.ps1.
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

set "PORT_PROXY_PACKAGE_CHILD=1"
"%PS_EXE%" -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0package.ps1" %*
set "EXIT_CODE=%ERRORLEVEL%"
set "PORT_PROXY_PACKAGE_CHILD="

if not "%EXIT_CODE%"=="0" (
    echo.
    echo [ERROR] Packaging failed with exit code %EXIT_CODE%.
    echo         Read the messages above or check the packaging log.
)

rem Keep the window open when launched by double-click (no arguments).
if "%~1"=="" pause

exit /b %EXIT_CODE%

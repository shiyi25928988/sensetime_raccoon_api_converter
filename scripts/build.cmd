@echo off
rem ============================================================
rem  Build script for the SenseTime Raccoon proxy (Rust).
rem  Double-click to run: it checks the toolchain, builds release,
rem  deploys to bin\, packages a zip and (optionally) restarts.
rem
rem  Usage (args are passed through to build.ps1):
rem    -CheckOnly    only run the environment check
rem    -Restart      stop the old instance and start the new one
rem    -SkipPackage  do not create the zip
rem    -IncludeData  include data\ (account credentials) in the zip
rem ============================================================
setlocal
chcp 65001 >nul
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" %*
set RC=%ERRORLEVEL%
echo.
if not "%RC%"=="0" echo [build.cmd] exit code %RC%
rem pause only when double-clicked (script name appears in the command line)
echo %cmdcmdline% | find /i "%~nx0" >nul && pause
exit /b %RC%

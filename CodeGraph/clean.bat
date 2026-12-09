@echo off
setlocal
cd /d "%~dp0"

if "%LOCALAPPDATA%"=="" (
    set "CARGO_TARGET_DIR=%TEMP%\CodeGraph\cargo-target"
) else (
    set "CARGO_TARGET_DIR=%LOCALAPPDATA%\CodeGraph\cargo-target"
)

echo Cleaning CodeGraph build artifacts...
if exist "CodeGraph-Demo.exe" del /q "CodeGraph-Demo.exe"
if exist "%CARGO_TARGET_DIR%" rmdir /s /q "%CARGO_TARGET_DIR%"
rem Remove legacy per-demo output from versions before the Cargo workspace.
if exist "demo\target" rmdir /s /q "demo\target"
echo Cleanup complete.
exit /b 0

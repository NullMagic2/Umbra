@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>&1
if errorlevel 1 (
    echo Error: Cargo was not found in PATH.
    echo Install Rust with rustup and try again.
    exit /b 1
)

rem wxDragon builds C++ code through CMake. Keep Cargo's target directory
rem outside the source tree so long Windows project paths do not push
rem CMake/Ninja object paths past MSVC's path-length limit.
if "%LOCALAPPDATA%"=="" (
    set "CARGO_TARGET_DIR=%TEMP%\CodeGraph\cargo-target"
) else (
    set "CARGO_TARGET_DIR=%LOCALAPPDATA%\CodeGraph\cargo-target"
)
if not exist "%CARGO_TARGET_DIR%" mkdir "%CARGO_TARGET_DIR%" >nul 2>&1

set "GUI_BINARY=%CARGO_TARGET_DIR%\release\codegraph_demo.exe"

echo [1/3] Removing stale GUI executable...
if exist "CodeGraph-Demo.exe" del /q "CodeGraph-Demo.exe"

echo [2/3] Building CodeGraph library and wxDragon interface...
echo       Cargo target: %CARGO_TARGET_DIR%
cargo build --release --workspace
if errorlevel 1 goto :failed

echo [3/3] Publishing wxDragon demo executable...
if not exist "%GUI_BINARY%" (
    echo Error: wxDragon demo executable was not produced.
    goto :failed
)

copy /y "%GUI_BINARY%" "CodeGraph-Demo.exe" >nul
if errorlevel 1 goto :failed

echo.
echo Build complete: CodeGraph-Demo.exe
echo The executable above is the Rust + wxDragon interface.
exit /b 0

:failed
echo.
echo Build failed.
exit /b 1

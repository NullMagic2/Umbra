@echo off
setlocal
cd /d "%~dp0"

if not exist "CodeGraph-Demo.exe" (
    echo Error: CodeGraph-Demo.exe was not found.
    echo Build the project first with build.bat.
    exit /b 1
)

if /i "%~1" NEQ "/FORCE" (
    echo.
    echo WARNING: This will permanently remove the CodeGraph source tree,
    echo build scripts, tests, documentation, and Cargo files from this folder.
    echo Only CodeGraph-Demo.exe will remain.
    echo.
    choice /c YN /n /m "Continue? [Y/N] "
    if errorlevel 2 exit /b 0
)

set "ROOT=%CD%"
set "TEMP_DIR=%TEMP%\CodeGraphStrip_%RANDOM%%RANDOM%"
mkdir "%TEMP_DIR%" >nul 2>&1
if errorlevel 1 (
    echo Error: Could not create temporary directory.
    exit /b 1
)

copy /y "CodeGraph-Demo.exe" "%TEMP_DIR%\CodeGraph-Demo.exe" >nul
if errorlevel 1 (
    echo Error: Could not preserve the executable.
    rmdir /s /q "%TEMP_DIR%"
    exit /b 1
)

rem The helper runs after this script exits, allowing it to remove the source tree
rem including this script itself.
>"%TEMP_DIR%\cleanup.cmd" echo @echo off
>>"%TEMP_DIR%\cleanup.cmd" echo timeout /t 1 /nobreak ^>nul
>>"%TEMP_DIR%\cleanup.cmd" echo rmdir /s /q "%ROOT%"
>>"%TEMP_DIR%\cleanup.cmd" echo mkdir "%ROOT%"
>>"%TEMP_DIR%\cleanup.cmd" echo move /y "%TEMP_DIR%\CodeGraph-Demo.exe" "%ROOT%\CodeGraph-Demo.exe" ^>nul
>>"%TEMP_DIR%\cleanup.cmd" echo rmdir /s /q "%TEMP_DIR%"

start "" /b cmd /c "%TEMP_DIR%\cleanup.cmd"
exit /b 0

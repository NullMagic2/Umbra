@echo off
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul
if errorlevel 1 (
    echo ERROR: Cargo was not found. Install the stable Rust MSVC toolchain from https://rustup.rs/.
    exit /b 1
)

echo [1/4] Running tests...
cargo test
if errorlevel 1 exit /b %errorlevel%

echo [2/4] Building release executable...
cargo build --release
if errorlevel 1 exit /b %errorlevel%

echo [3/4] Copying editable syntax/theme files...
if exist "target\release\syntax_highlight_modules" rmdir /s /q "target\release\syntax_highlight_modules"
xcopy /e /i /y "syntax_highlight_modules" "target\release\syntax_highlight_modules" >nul
if errorlevel 1 exit /b %errorlevel%

echo [4/4] Copying Windows resources...
if exist "target\release\resources" rmdir /s /q "target\release\resources"
xcopy /e /i /y "resources" "target\release\resources" >nul
if errorlevel 1 exit /b %errorlevel%
if exist "resources\windows\umbra-code-editor.exe.manifest" copy /y "resources\windows\umbra-code-editor.exe.manifest" "target\release\umbra-code-editor.exe.manifest" >nul

echo.
echo Built: target\release\umbra-code-editor.exe
echo Themes: target\release\syntax_highlight_modules\
echo Resources: target\release\resources\
endlocal

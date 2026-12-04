@echo off
setlocal

REM Duong dan thu muc QEMU cua du an
set QEMU_DIR=D:\Data\AI Code\my_rust_os\qemu

REM Build + Run QEMU cho Easy OS
REM Dung: qemu\build_and_run.bat [release] [-Gui] [-Debug]

if "%1"=="release" (
    echo [BUILD] Dang build ban release...
    cargo build --release
    if errorlevel 1 (
        echo [LOI] Build that bai!
        pause
        exit /b 1
    )
    powershell -ExecutionPolicy Bypass -File "%QEMU_DIR%\run.ps1" -Release %*
) else (
    echo [BUILD] Dang build ban debug...
    cargo build
    if errorlevel 1 (
        echo [LOI] Build that bai!
        pause
        exit /b 1
    )
    powershell -ExecutionPolicy Bypass -File "%QEMU_DIR%\run.ps1" %*
)

endlocal
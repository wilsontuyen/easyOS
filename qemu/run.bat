@echo off
setlocal

REM Duong dan thu muc QEMU cua du an
set QEMU_DIR=D:\Data\AI Code\my_rust_os\qemu

REM Forward tat ca tham so sang PowerShell (vi du: -Gui, -Debug, -Release)
powershell -ExecutionPolicy Bypass -File "%QEMU_DIR%\run.ps1" %*

endlocal
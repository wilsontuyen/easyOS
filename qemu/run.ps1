param(
    [switch]$Release,
    [switch]$Gui,
    [switch]$Debug
)

$ErrorActionPreference = "Continue"

# Tao thuong muc Logs neu chua co
$logDir = Join-Path (Get-Location) "Logs"
if (-not (Test-Path $logDir)) {
    New-Item -ItemType Directory -Path $logDir -Force | Out-Null
}

# Tao timestamp duy cho ten file log (bo milliseconds de tranh trung)
$tsFile = Get-Date -Format "yyyy-MM-dd_HH-mm-ss-fff"
$tsDisplay = Get-Date -Format "yyyy-MM-dd HH:mm:ss"

$kernelLog = Join-Path $logDir "kernel_$tsFile.log"
$qemuLog = Join-Path $logDir "qemu_$tsFile.log"

$qemuDir = "D:\Data\AI Code\my_rust_os\qemu"
$qemuExe = Join-Path $qemuDir "qemu-system-x86_64.exe"

if ($Release) {
    $profile = "release"
    Write-Host "[$tsDisplay] [QEMU] Chay ban release..." -ForegroundColor Cyan
} else {
    $profile = "debug"
    Write-Host "[$tsDisplay] [QEMU] Chay ban debug..." -ForegroundColor Cyan
}

# Tim file bios.img
$imgPath = Get-ChildItem -Recurse -Filter bios.img -Path "target\$profile\build" | Select-Object -First 1 -ExpandProperty FullName

if (-not $imgPath) {
    Write-Host "[$tsDisplay] [LOI] Khong tim thay file anh dia bios.img!" -ForegroundColor Red
    Write-Host "[$tsDisplay] Vui long chay 'cargo build' hoac 'qemu\build_and_run.bat' truoc." -ForegroundColor Yellow
    exit 1
}

Write-Host "[$tsDisplay] [TIM THAY] File anh dia: $imgPath" -ForegroundColor Green

# Kiem tra file QEMU
if (-not (Test-Path $qemuExe)) {
    Write-Host "[$tsDisplay] [CANH BAO] Khong tim thay QEMU tai: $qemuExe" -ForegroundColor Yellow
    Write-Host "[$tsDisplay] Vui long copy qemu-system-x86_64.exe vao thu muc: $qemuDir" -ForegroundColor Yellow
    Write-Host "[$tsDisplay] Tai QEMU tai: https://qemu.weilnetz.de/w64/" -ForegroundColor Yellow
    exit 1
}

Write-Host "[$tsDisplay] [QEMU] Dang khoi dong Easy OS..." -ForegroundColor Cyan
Write-Host "[$tsDisplay] [MEO] Nhan Ctrl+C de thoat QEMU." -ForegroundColor Gray
Write-Host "[$tsDisplay] [MEO] Log kernel luu vao: $kernelLog" -ForegroundColor Gray
Write-Host "[$tsDisplay] [MEO] Log QEMU luu vao: $qemuLog" -ForegroundColor Gray
Write-Host ""

# Xay dung lenh QEMU
# KHONG dung -D (QEMU khong co quyen ghi file log vao thu muc Logs)
# Chi dung -d de biet loai log, nhung khong ghi vao file
$qemuDebugOpts = "guest_errors"

if ($Debug) {
    Write-Host "[$tsDisplay] [DEBUG] Bat che do debug (int,cpu_reset,guest_errors)" -ForegroundColor Yellow
    $qemuDebugOpts = "int,cpu_reset,guest_errors"
}

# Xay dung lenh QEMU
#
# Mac dinh dung may pc/IDE de giu cau hinh thu nghiem truyen thong.
# Kernel cung ho tro SATA/AHCI; chay tests/disk_installer_smoke.py --sata
# de kiem tra cai dat va boot lai, hoac tests/ahci_probe_smoke.py cho Q35.
$args = @(
    "-machine", "pc",
    "-drive", "format=raw,file=$imgPath",
    "-serial", "stdio",
    "-m", "512M",
    "-vga", "std",
    "-d", $qemuDebugOpts,
    "-no-reboot"
)

if ($Gui) {
    $displayModes = @("sdl", "gtk")
    $displayUsed = $false

    foreach ($mode in $displayModes) {
        Write-Host "[$tsDisplay] [MEO] Thu hien thi GUI: $mode ..." -ForegroundColor Gray
        $testArgs = $args + @("-display", $mode)
        # Redirect stdout (kernel log) vao file, stderr (QEMU log) vao file qemu
        & $qemuExe @testArgs > "$kernelLog" 2> "$qemuLog"
        $exitCode = $LASTEXITCODE
        if ($exitCode -eq 0) {
            $displayUsed = $true
            break
        } else {
            Write-Host "[$tsDisplay] [MEO] Hien thi $mode that bai (ma loi $exitCode), thu tiep..." -ForegroundColor Gray
        }
    }

    if (-not $displayUsed) {
        Write-Host "[$tsDisplay] [CANH BAO] Tat ca che do GUI that bai." -ForegroundColor Yellow
        Write-Host "[$tsDisplay] [MEO] Chay khong GUI de xem log kernel..." -ForegroundColor Gray
        & $qemuExe @($args + @("-display", "none")) > "$kernelLog" 2> "$qemuLog"
    }
} else {
    $args += @("-display", "none")
    & $qemuExe @args > "$kernelLog" 2> "$qemuLog"
}

$exitCode = $LASTEXITCODE

# Xu ly log kernel: them timestamp [YYYY-MM-DD HH:MM:SS] vao dau moi dong
if (Test-Path $kernelLog) {
    $now = Get-Date -Format "yyyy-MM-dd HH:mm:ss"
    $content = Get-Content $kernelLog
    $timestampedContent = $content | ForEach-Object {
        if ($_.Trim() -ne "") {
            "[$now] $_"
        } else {
            $_
        }
    }
    $timestampedContent | Set-Content $kernelLog

    # Hien thi log kernel len terminal
    Write-Host ""
    Write-Host "[$tsDisplay] [KERNEL LOG] Noi dung log kernel:" -ForegroundColor Cyan
    Get-Content $kernelLog | Select-Object -Last 50
}

if ($exitCode -ne 0) {
    Write-Host ""
    Write-Host "[$tsDisplay] [CANH BAO] QEMU thoat voi ma loi $exitCode." -ForegroundColor Yellow
    Write-Host "[$tsDisplay] [MEO] Neu cua so QEMU bat tat sau 1 giay, kernel co the da panic (loi het bo nho, triple fault...)." -ForegroundColor Yellow
    Write-Host "[$tsDisplay] [MEO] Xem log chi tiet tai:" -ForegroundColor Gray
    Write-Host "[$tsDisplay]   $kernelLog" -ForegroundColor Gray
    Write-Host "[$tsDisplay]   $qemuLog" -ForegroundColor Gray
} else {
    Write-Host ""
    Write-Host "[$tsDisplay] [OK] QEMU ket thuc binh thuong." -ForegroundColor Green
    Write-Host "[$tsDisplay] [OK] Log da luu tai:" -ForegroundColor Green
    Write-Host "[$tsDisplay]   $kernelLog" -ForegroundColor Green
    Write-Host "[$tsDisplay]   $qemuLog" -ForegroundColor Green
}

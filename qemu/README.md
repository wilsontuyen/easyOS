# QEMU cho Easy OS

## Tải QEMU cho Windows

Tải bản cài đặt QEMU cho Windows tại:
- https://qemu.weilnetz.de/w64/ (phiên bản ổn định)
- Hoặc https://www.qemu.org/download/#windows

Sau khi cài đặt, đảm bảo `qemu-system-x86_64.exe` có sẵn trong PATH, hoặc chỉnh đường dẫn trong `run.bat` / `run.ps1`.

## Cách chạy

### Dùng file batch (cmd.exe)
```cmd
qemu\run.bat
```

### Dùng PowerShell
```powershell
.\qemu\run.ps1
```

### Cài đặt qua Chocolatey (nếu có)
```powershell
choco install qemu
```

## Cấu trúc thư mục
```
my_rust_os/
├── qemu/
│   ├── run.bat
│   ├── run.ps1
│   └── README.md
├── kernel/
├── target/
│   └── x86_64-unknown-none/
│       └── debug/
│           └── bios.img
└── Cargo.toml
```

## Các tùy chọn chạy

| Lệnh | Ý nghĩa |
|------|---------|
| `qemu\run.bat` | Chạy BIOS image với serial output ra terminal |
| `qemu\run.bat nogui` | Chạy không cửa sổ QEMU, chỉ serial |
| `qemu\run.bat release` | Chạy bản release (cần `cargo build --release` trước) |

## Lưu ý
- Trước khi chạy, hãy build kernel: `cargo build`
- File ảnh đĩa sẽ ở `target/x86_64-unknown-none/debug/bios.img`
- Nhấn `Ctrl+A, X` hoặc `Ctrl+C` trong terminal để thoát QEMU
# Thư mục Logs - Easy OS

Chứa các file log từ kernel và QEMU khi chạy thử nghiệm.

## Cấu trúc
```
Logs/
├── kernel_2026-12-04_21-30-00.log   # Log từ kernel (qua serial/stdout)
├── qemu_2026-12-04_21-30-00.log     # Log từ QEMU (lỗi, debug, stderr)
└── README.md
```

## Định dạng log
Mỗi dòng log có timestamp dạng `[YYYY-MM-DD HH:MM:SS]` phía trước.

## Cách sử dụng
Chạy QEMU qua script:
```powershell
qemu\run.bat
```
Hoặc:
```powershell
qemu\run.ps1 -Gui -Debug
```

Log sẽ được tự động lưu vào thư mục `Logs/` với tên file kèm timestamp.
Kernel log được ghi từ output serial của QEMU.
QEMU log (stderr/debug) được ghi riêng vào file riêng biệt.
# QUY TẮC KIẾN TRÚC HỆ ĐIỀU HÀNH (MY_RUST_OS - PE LOADER EDITION)

## 1. Môi trường & Cấu trúc Workspace
- Host: **Windows 11 (PowerShell)**.
- Kiến trúc đích: `x86_64-unknown-none` (Rust Nightly, `#![no_std]`, `#![no_main]`).
- Cấu trúc Cargo Workspace:
  - Thư mục gốc (`/`): Chứa `build.rs` (tạo `bios.img` và `uefi.img`) và `src/main.rs` (chạy QEMU).
  - Thư mục `kernel/`: Chứa nhân hệ điều hành.

## 2. Định hướng Kiến trúc Kỹ thuật (BẮT BUỘC)
- **Binary Loader (PE Format):**
  - Nhân hệ điều hành phải có khả năng đọc, phân tích và nạp trực tiếp file định dạng **PE (Portable Executable - `.exe` của Windows 64-bit)**.
  - Phải bóc tách được DOS Header, PE Signature, COFF Header, Optional Header 64-bit và các Section Headers (`.text`, `.data`).
- **Quản lý Bộ nhớ & Thực thi:**
  - Cấp phát vùng nhớ ảo, ánh xạ các section từ file `.exe` vào đúng địa chỉ.
  - Chuẩn bị cơ chế chuyển quyền thực thi xuống **Ring 3** trỏ vào EntryPoint của file `.exe`.

## 3. Quy tắc viết Code trong `kernel/`
- Tuyệt đối không dùng thư viện chuẩn `std`. Mọi cấu trúc dữ liệu phân tích PE phải tự viết hoặc dùng các crate `no_std` phù hợp.
- Xử lý lỗi an toàn, in thông tin chi tiết qua cổng Serial COM1 (`0x3F8`) nếu file `.exe` không hợp lệ hoặc lỗi định dạng Header.

## 4. Lệnh kiểm tra
- Chạy `cargo build` tại thư mục gốc để kiểm tra lỗi biên dịch.
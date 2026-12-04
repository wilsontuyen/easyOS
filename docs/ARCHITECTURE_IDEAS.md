# TÀI LIỆU Ý TƯỞNG KIẾN TRÚC: WINDOWS EXECUTION ENVIRONMENT (WEE) & CÁC HỆ THỐNG CON TRÊN EASY OS

*Ngày ghi nhận: 21/10/2026*  
*Người khởi xướng: Wilson Tuyen*  
*Ghi chú: Đây là tài liệu lưu trữ toàn bộ nội dung phiên trao đổi ý tưởng kiến trúc (Brainstorming).*

---

## 1. TỔNG QUAN TẦM NHÌN
Easy OS là một hệ điều hành độc lập viết bằng Rust (`x86_64-unknown-none`, `#![no_std]`). Một trong những rào cản lớn nhất của các hệ điều hành độc lập là **hệ sinh thái Driver phần cứng** và **kho ứng dụng người dùng**.

Ý tưởng cốt lõi: Thay vì viết lại hàng triệu dòng driver và ứng dụng từ đầu, Easy OS xây dựng một **Windows Execution Environment (WEE)** đóng vai trò làm cầu nối nhị phân trực tiếp (Binary Bridge) ở cả 2 cấp độ:
- **Tầng Driver (Kernel-mode / Ring 0):** Định dạng **`.BID` (Binary Interface Driver)**.
- **Tầng Ứng dụng (User-mode / Ring 3):** Định dạng **`.BIE` (Binary Interface Executable)**.

---

## 2. VÒNG ĐỜI HỆ THỐNG: HAI GIAI ĐOẠN

```
+─────────────────────────────────────────────────────────────────────────+
| GIAI ĐOẠN 1: KHI CÀI ĐẶT OS (INSTALLER TIME)                            |
|                                                                         |
|  [Quét PCI/Hardware ID] ──> [Tải Driver .sys/.inf] ──> [WEE Packager]   |
|                                                               │         |
|                                                               ▼         |
|                                                  Tạo các file .BID      |
|                                                  Lưu /system/drivers/   |
+─────────────────────────────────────────────────────────────────────────+
                                    │
                                    ▼ (Khởi động vào Easy OS hoàn chỉnh)
+─────────────────────────────────────────────────────────────────────────+
| GIAI ĐOẠN 2: KHI SỬ DỤNG ỨNG DỤNG (POST-INSTALL / RUNTIME)              |
|                                                                         |
|  [File Windows .exe] ──> [WEE Monitoring Sandbox] ──> [Tạo .BIE]        |
|                                                             │           |
|                                                             ▼           |
|                                                Chạy trực tiếp trên CPU  |
+─────────────────────────────────────────────────────────────────────────+
```

---

## 3. ĐỊNH DẠNG `.BID` (BINARY INTERFACE DRIVER) - RING 0

### 3.1. Mục tiêu
- Sử dụng driver phần cứng có sẵn của các hãng viết cho Windows (định dạng PE `.sys`) mà không cần mã nguồn gốc.
- Thử nghiệm ưu tiên hàng đầu: **Card mạng (Ethernet / Wi-Fi - NDIS Miniport Driver)**.

### 3.2. Cấu trúc file `.BID`
- **Header:** Magic bytes nhận diện (`EBID`), kiến trúc đích `x86_64`.
- **Hardware Metadata:** Chuỗi Hardware ID (`PCI\VEN_xxxx&DEV_xxxx`), cổng I/O, dải địa chỉ MMIO, thanh ghi IRQ trích xuất từ file `.inf`.
- **Relocation & Import Map:** Ánh xạ các hàm cần gọi từ nhân NT (`ntoskrnl.exe`, `hal.dll`, `ndis.sys`).
- **Binary Payload:** Toàn bộ mã máy nhị phân gốc của file `.sys`.

### 3.3. Cơ chế tìm nạp Driver khi cài đặt
- **Nguồn tải chính:** Internet qua **Microsoft Update Catalog** (`catalog.update.microsoft.com`). Bộ cài gửi chuỗi Hardware ID để tải file `.cab` sạch (chỉ chứa `.inf` + `.sys`).
- **Giải quyết nghịch lý Con gà & Quả trứng (Chưa có mạng sao tải driver mạng):**
  - Sử dụng driver mạng gốc cơ bản (VirtIO-net / Intel e1000 / Realtek 8168) có sẵn trong bộ cài, hoặc:
  - Công cụ tạo USB cài đặt tải sẵn driver card mạng trước trên máy chủ/Windows, sau đó Easy OS dùng mạng để tải nốt các driver còn lại.

---

## 4. ĐỊNH DẠNG `.BIE` (BINARY INTERFACE EXECUTABLE) & MULTI-SESSION SANDBOX - RING 3

### 4.1. Ứng dụng nhỏ vs Ứng dụng doanh nghiệp phức tạp
- **Ứng dụng đơn giản (Notepad, Calculator):** WEE bóc tách PE, nạp và ánh xạ API tĩnh, đóng gói thành `.BIE` tức thì trong 1 giây.
- **Ứng dụng doanh nghiệp đồ sộ (Ví dụ: MISA 2026):**
  - Sử dụng .NET Framework, COM/ActiveX, nạp DLL động theo phân hệ (`LoadLibrary`), kết nối Database, chữ ký số USB Token.
  - Không thể đóng gói tĩnh ngay từ đầu vì chưa biết ứng dụng sẽ nạp những gì lúc vận hành.

### 4.2. Cơ chế WEE Multi-Session Monitoring Sandbox (Hộp cát học động)
1. **Chế độ Sandbox:** Chạy ứng dụng trong môi trường cách ly có hệ thống file ảo (CoW - Copy-on-Write) và Virtual Registry.
2. **Bộ giám sát hành vi (Application Monitor & Binary Trace):**
   - Theo dõi từng phân hệ: Phiên 1 (Đăng nhập, Bán hàng), Phiên 2 (Kho, Hóa đơn), Phiên 3 (Báo cáo thuế).
   - Tích lũy các DLL, các khóa Registry, các socket kết nối mạng được sinh ra.
3. **Thước đo độ chín muồi (Profile Maturity Meter):** Đánh giá % hoàn thiện hồ sơ thực thi trước khi người dùng bấm chốt xuất gói `.BIE`.
4. **Tự thích ứng (Adaptive Fallback):** Khi đã thành `.BIE`, nếu sau này người dùng bấm vào một tính năng hiếm chưa từng học, WEE sẽ bắt ngoại lệ và đề xuất mở lại chế độ Sandbox để học tiếp mà không bị crash văng ứng dụng.

---

## 5. BÀI TOÁN CƠ SỞ DỮ LIỆU: MICROSOFT SQL SERVER

- **Thực tế doanh nghiệp:** Dữ liệu kế toán luôn tập trung trên một máy chủ (Server), các máy trạm kế toán chỉ đóng vai trò Client kết nối qua mạng LAN (cổng TCP `1433` - giao thức TDS).
- **Giai đoạn 1:** MISA chạy trên Easy OS Client kết nối mạng về máy chủ SQL Server có sẵn của công ty (dễ nhất, chuẩn doanh nghiệp).
- **Giai đoạn 2 (Dài hạn - Easy OS Server Edition):**
  - Đóng gói chính `sqlservr.exe` thành **`sqlserver.BIE`** chạy trên Easy OS bản Server (Headless, không GUI).
  - Ưu thế vượt trội: Không tốn chi phí bản quyền Windows Server, hệ điều hành chỉ chiếm <50MB RAM (so với 4-8GB của Windows Server), 99% phần cứng dồn cho truy vấn database, tốc độ khởi động tức thì, miễn nhiễm Ransomware Windows.

---

## 6. MỞ RỘNG TẦM NHÌN: HỆ ĐIỀU HÀNH ĐA NHÂN CÁCH (UNIVERSAL OS)
Không chỉ dừng lại ở Windows (WEE), nhân Rust của Easy OS có thể đóng vai trò "Trọng tài phổ quát" để gắn thêm các phân hệ:
1. **WEE (Windows Execution Environment):** Chạy PE / Win32 API (`.BID`, `.BIE`).
2. **LEE (Linux Execution Environment):** Chạy mã ELF thông qua việc bắt trực tiếp lệnh `SYSCALL` (tương tự WSL 1 / FreeBSD Linuxulator).
3. **MEE (Mac Execution Environment):** Chạy mã Mach-O thông qua việc mô phỏng nhân Darwin/XNU (tương tự dự án Darling).

---

## 7. KIẾN TRÚC BẢO MẬT ĐA TẦNG (MULTI-LAYER SECURITY)

```
+───────────────────────────────────────────────────────────+
| [TẦNG 4] BẢO MẬT DỮ LIỆU: TPM 2.0 & Mã hóa ổ đĩa (AES-XTS)|
+───────────────────────────────────────────────────────────+
| [TẦNG 3] BẢO MẬT ỨNG DỤNG: .BIE Sandbox (Chống Ransomware)|
+───────────────────────────────────────────────────────────+
| [TẦNG 2] BẢO MẬT DRIVER: Chữ ký số WHQL + IOMMU Hardware  |
+───────────────────────────────────────────────────────────+
| [TẦNG 1] BẢO MẬT NHÂN: Nhân Rust chống lỗi bộ nhớ (70%)   |
+───────────────────────────────────────────────────────────+
```

1. **Lá chắn tự nhiên từ Rust (Ring 0):**
   - Loại bỏ hoàn toàn 70% các lỗ hổng kinh điển của C/C++ (Buffer Overflow, Use-After-Free, Null Pointer Dereference).
2. **Bảo mật Driver `.BID` (Chống Rootkit):**
   - Xác thực chữ ký số WHQL từ file `.cat` trước khi đóng gói.
   - Cấu hình IOMMU (Intel VT-d / AMD-Vi) ngăn driver độc hại đọc trộm RAM bằng DMA.
3. **Bảo mật Ứng dụng `.BIE` (Miễn nhiễm Ransomware):**
   - Cơ chế Zero-Trust / Capability-Based Security: Ứng dụng Windows bị nhốt trong Virtual Jail, không thấy file thật của hệ điều hành.
   - Ransomware có lọt vào cũng chỉ tự mã hóa cái Sandbox ảo của nó, bảo vệ 100% dữ liệu kế toán và file hệ thống.
4. **Toàn vẹn nhị phân (Tamper-Proof):**
   - Khóa file `.BID` và `.BIE` bằng mã băm SHA-256 và chữ ký Ed25519. Phát hiện ngay nếu bị chèn mã độc/keylogger.
5. **Mã hóa phần cứng:**
   - Kết nối TPM 2.0 mã hóa dữ liệu toàn ổ đĩa bằng AES 256-bit.

---

## 8. KẾT LUẬN & ĐỊNH HƯỚNG BƯỚC ĐI TIẾP THEO
- **Tầm nhìn vĩ mô:** Easy OS có lộ trình dài hạn rất mạnh mẽ, mạch lạc và an toàn tuyệt đối.
- **Hành động ngắn hạn (Tránh Scope Creep):** Quay về mặt đất, tập trung vào các mốc nhỏ nhất:
  1. Chạy hoàn thiện file PE console cơ bản qua `pe_loader.rs`.
  2. Kết nối một ứng dụng Windows cơ bản với màn hình đồ họa `Canvas` hiện tại.
  3. Thử nghiệm trích xuất thông tin một driver card mạng `.sys` đơn giản.

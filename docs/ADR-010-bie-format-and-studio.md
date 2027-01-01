# ADR-010: Định dạng ứng dụng gốc `.BIE` (Binary Interface Executable) và Công cụ mô phỏng/chuyển đổi đa nền tảng (`bie-studio`)

* **Trạng thái:** `PLANNED` (Đề xuất kiến trúc — chờ phê duyệt trước khi triển khai)

* **Ngày lập:** 2027-01-01

* **Liên quan:** `AI_RULES.md` (§2, §3.3, §3.4, §3.5, §5, §6), `docs/ADR-009-pe-execution-and-win32-compatibility.md`, `ARCHITECTURE_IDEAS.md`

## 1. Bối cảnh và Động lực

Qua quá trình triển khai và kiểm chứng `ADR-009` (Giai đoạn 1–4A), Easy OS đã hoàn thiện hạ tầng thực thi ứng dụng Ring 3 (`RUNTIME-VERIFIED` trên QEMU và phần cứng thật):

* Cô lập không gian địa chỉ `PML4[0]`, bảo vệ trang `W^X` (`NX`), `0 frame leak` và thu giữ ngoại lệ Ring 3 (`#PF`, `#GP`, `#UD`) không làm sập GUI.

* Thực thi mã máy `x86_64` và `x86` 32-bit ở chế độ phần cứng IA-32e Compatibility Mode (`CS=0x2B`, `int 0x80`).

* Bộ đệm staging 64 MiB ánh xạ trang `4 KiB` rời rạc (0 cấp phát Kernel Heap) và tầng đọc USB-MSD/xHCI ổn định với tệp lớn.

Tuy nhiên, khi thử nạp ứng dụng Windows thực tế (`mirc.exe`), kiến trúc giả lập Win32 trực tiếp trong nhân bộc lộ rõ giới hạn:

* Ứng dụng GUI thực tế import hàng trăm hàm trải rộng qua nhiều DLL (`KERNEL32`, `USER32`, `GDI32`, `ADVAPI32`, `SHELL32`, `COMCTL32`, `WS2_32`...).

* Nếu tiếp tục cài đặt trực tiếp các tầng tương thích Windows, Linux và macOS vào nhân Easy OS, kích thước nhân và bề mặt lỗi sẽ phình to nhanh chóng, đi ngược mục tiêu giữ nhân Easy OS gọn nhẹ, độc lập.

## 2. Quyết định kiến trúc

Chuyển từ mô hình **"nhân Easy OS tự chạy trực tiếp tệp thực thi của HĐH khác"** sang mô hình **2 tầng tách biệt**:

1. **Tầng 1 — Ứng dụng công cụ đa nền tảng bên ngoài (`bie-studio`):**

   * Viết bằng **Rust**, biên dịch và chạy độc lập trên **Windows, Linux và macOS**.

   * Tiếp nhận ứng dụng nguồn (`PE32/PE32+` của Windows, `ELF` của Linux, `Mach-O` của macOS), thực hiện phân tích tĩnh kết hợp mô phỏng/bắt mã động đa phiên (Binary & API Trace), ánh xạ lời gọi hệ thống về **Easy OS Native ABI** và đóng gói thành tệp **`.BIE` (Binary Interface Executable)**.

2. **Tầng 2 — Nhân Easy OS (`.BIE` Loader & Native ABI):**

   * Đóng băng `kernel/src/win32/` ở trạng thái hiện tại.

   * Nhân Easy OS chỉ cài đặt một **`.BIE` Loader** tối giản (xác thực header, mã băm SHA-256 / chữ ký Ed25519, ánh xạ section `R/W/X`, vá bảng Import vào dịch vụ gốc của Easy OS) và cung cấp bộ **Easy OS Native ABI** thống nhất theo mô hình **Zero-Trust / Capability-Based Security**.

*(Lưu ý: Định dạng driver `.BID` — Binary Interface Driver ở Ring 0 được tách riêng sang một ADR tương lai khi hệ sinh thái `.BIE` đã ổn định.)*

## 3. So sánh phương án & Ràng buộc kỹ thuật

| Tiêu chí | Phương án A: Nhồi Win32/Linux/macOS vào nhân | Phương án B (Được chọn): `bie-studio` ngoài → xuất `.BIE` |
| ----- | ----- | ----- |
| **Kích thước & độ ổn định nhân** | Phình to nhanh, dễ sinh lỗi Ring 0 | Nhân gọn sạch, chỉ duy trì 1 Loader & 1 Native ABI |
| **Hỗ trợ đa nguồn (Win/Linux/macOS)** | Phải nhân bản 3 tầng tương thích trong nhân | Dùng chung 1 định dạng `.BIE` và 1 ABI trong nhân; độ phức tạp chuyển đổi nằm ở công cụ ngoài |
| **Gỡ lỗi & mô phỏng** | Khó debug trong môi trường `#![no_std]` | Tận dụng đầy đủ công cụ phân tích, emulator và debugger trên host (Windows/Linux/macOS) |
| **Chi phí ban đầu** | Nhanh với app cực nhỏ, bế tắc với app GUI | Cần chuẩn hóa đặc tả `.BIE` v1 và Easy OS Native ABI ngay từ đầu |

### Các ràng buộc kỹ thuật bắt buộc (theo `AI_RULES.md` §3.3 & §5)

* **Kết hợp trích xuất tĩnh + mô phỏng động:** Không chỉ cắt các khối lệnh chạy qua trong một phiên trace (sẽ làm thiếu mã ở các nhánh chưa được bấm tới). `bie-studio` giữ trọn vẹn thân mã/dữ liệu tĩnh (hoặc ảnh RAM sau khi tự giải nén với tệp bị pack), còn bộ mô phỏng/trace dùng để phát hiện chính xác danh sách API thực gọi, thứ tự khởi tạo, tài nguyên và sinh cấu hình chuyển đổi ABI.

* **Kiến trúc CPU ưu tiên:** Phiên bản v1 tập trung vào mã máy `x86` (32-bit) và `x86_64` (64-bit) để nhân Easy OS chạy trực tiếp ở tốc độ phần cứng. Ứng dụng macOS Apple Silicon (`ARM64`) cần tầng dịch mã lệnh (`ARM64` → `x86_64` hoặc IR) nên được tách sang giai đoạn sau.

* **Lộ trình độ phức tạp theo HĐH:** Ưu tiên ứng dụng dòng lệnh (CLI) trước ứng dụng GUI; `ELF x86_64` (đặc biệt bản liên kết tĩnh `musl`) và `PE32` đơn giản đi trước, `Mach-O x86_64` đi sau.

* **Toàn vẹn & Cách ly:** Mọi gói `.BIE` phải kiểm tra toàn vẹn bằng **SHA-256** (và hỗ trợ chữ ký **Ed25519**); khi chạy trên Easy OS chỉ được phép truy cập tài nguyên (VFS/Mạng/UI) theo quyền hạn khai báo (Capability-Based).

## 4. Đặc tả định dạng tệp `.BIE` v1 (`PLANNED`)

Mọi trường số lưu theo chuẩn **Little-Endian**.

### 4.1. Bố cục tệp `.BIE`

| Thành phần | Mô tả |
| ----- | ----- |
| **`BieHeader` (160 byte)** | `magic = *b"BIE\0"`, `version = 1`, `arch` (`1 = x86_32`, `2 = x86_64`), `flags`, `cap_mask` (quyền hạn Zero-Trust: VFS/UI/Net), `entry_vaddr`, `preferred_base`, `image_size`, `section_count`, `import_count`, `reloc_count`, `payload_sha256: [u8; 32]`, `signature_ed25519: [u8; 64]` (tùy chọn, toàn 0 nếu chưa ký) |
| **Bảng Section (`BieSection[section_count]`)** | Mỗi mục gồm `vaddr`, `vsize`, `file_offset`, `file_size`, `perms` (`READ = 1`, `WRITE = 2`, `EXEC = 4`). Loader bắt buộc từ chối mọi section đồng thời có `WRITE \| EXEC` (ép `W^X`) |
| **Bảng Import (`BieImport[import_count]`)** | Mỗi mục gồm `service_id: u16`, `fn_id: u16`, `patch_vaddr: u64`, `call_conv: u8` (`cdecl` / `stdcall` / `sysv64` / `win64`) để Loader điền trực tiếp địa chỉ thunk dịch vụ Easy OS |
| **Bảng Relocation (`BieReloc[reloc_count]`)** | Danh sách offset cần vá khi không nạp được ở `preferred_base` |
| **Dữ liệu Section & Metadata** | Nội dung nhị phân của các section và metadata tùy chọn (tên ứng dụng, phiên bản, nguồn chuyển đổi, hồ sơ năng lực) |

### 4.2. Nhóm dịch vụ Easy OS Native ABI (`PLANNED`)

| `service_id` | Nhóm dịch vụ | Chức năng cốt lõi nối vào nhân Easy OS |
| ----- | ----- | ----- |
| `0x0001` | `easy.sys` | Thoát tiến trình (`exit`), nhường CPU (`yield`), thời gian (`ticks`, `rtc`), thông tin tiến trình |
| `0x0002` | `easy.mem` | Cấp phát/giải phóng trang ảo (`alloc_pages`, `free_pages`, `protect_pages` tuân thủ `W^X`) |
| `0x0003` | `easy.vfs` | Mở, đọc, ghi, seek, liệt kê thư mục nối thẳng `crate::vfs::Vfs` (kiểm soát theo `cap_mask` / sandbox thư mục) |
| `0x0004` | `easy.ui` | Hộp thoại, cửa sổ, vòng lặp sự kiện phím/chuột, vẽ cơ bản nối `WindowManager` & `crate::ui` |
| `0x0005` | `easy.net` | Socket TCP/UDP và phân giải DNS nối thẳng `crate::network` (kiểm soát theo `cap_mask`) |

## 5. Kiến trúc 4 lớp của ứng dụng `bie-studio` (`PLANNED`)

`bie-studio` đặt tại một crate/workspace độc lập (hoặc thư mục `tools/bie-studio/`), xây dựng bằng Rust để chạy trên **Windows, Linux và macOS**:

1. **Lớp 1 — Frontend Parser (Đa nền tảng 100%):** Đọc `PE32/PE32+`, `ELF64`, `Mach-O x86_64`; trích xuất section, relocation, import/syscall và tạo báo cáo tương thích.

2. **Lớp 2 — Multi-Session Monitoring Sandbox & Tracer (Hộp cát học động):**

   * *Chế độ Emulator thuần (đa nền tảng):* Mô phỏng CPU an toàn (không cần chạy trên HĐH gốc của app) để trace luồng khởi tạo và giải nén payload.

   * *Chế độ Native Tracer plugin (tùy chọn theo host):* Tận dụng API hook / debugger trên Windows, `ptrace` trên Linux khi cần quan sát ứng dụng phức tạp.

   * *Học động đa phiên (Multi-Session Profiling):* Cho phép tích lũy hồ sơ thực thi qua nhiều phiên sử dụng (các DLL nạp động qua `LoadLibrary`, khóa cấu hình, tài nguyên, kết nối mạng) kèm **Thước đo độ hoàn thiện hồ sơ (Profile Maturity Meter)**.

   * *Tự thích ứng (Adaptive Fallback):* Nếu gói `.BIE` khi chạy gặp tính năng hiếm chưa từng học hoặc thiếu ánh xạ API, Loader thu giữ sạch không crash và đề xuất đưa lại vào Sandbox để học bổ sung.

3. **Lớp 3 — ABI Re-targeter:** Ánh xạ lời gọi API/syscall của HĐH nguồn sang bảng `BieImport` của Easy OS Native ABI; báo rõ danh sách hàm chưa có bản đồ ánh xạ.

4. **Lớp 4 — `.BIE` Packer & Validator:** Đóng gói section theo chuẩn `W^X`, tính mã băm **SHA-256** (và ký **Ed25519** nếu cấu hình), kiểm tra không vượt biên địa chỉ User và xuất tệp `.BIE`.

## 6. Lộ trình triển khai & Tiêu chí nghiệm thu

| Chặng | Phạm vi triển khai | Tiêu chí nghiệm thu (`RUNTIME-VERIFIED`) |
| ----- | ----- | ----- |
| **10A** | Định nghĩa chuẩn `.BIE` v1 dùng chung (`bie_format` `#![cfg_attr(not(test), no_std)]`, kèm SHA-256); viết `.BIE` Loader trong nhân Easy OS (tổng quát hóa `Win32Staging` 64 MiB thành `AppStaging`, mở tệp `.BIE` từ Easy Explorer) | `RUNTIME-VERIFIED`: Chạy thành công tệp `.BIE` mẫu (`x86_32` và `x86_64`) trên QEMU (`tests/process_isolation_smoke.py --label bie-10a`, PASS 13–17); xác nhận SHA-256, `0 frame leak`, `W^X`, `gui_stack_intact()`, thu giữ lỗi Ring 3 (`#PF`/`#GP`/`#UD`), từ chối `.BIE` sai SHA-256, section chồng lấn trang ảo, entry không nằm trong section EXEC, `import_count` ≥ 1 và vi phạm W^X |
| **10B** | Dựng `bie-studio` CLI bằng Rust (biên dịch được cho Windows/Linux/macOS) hỗ trợ frontend `PE32` và `ELF64` tĩnh + chế độ mô phỏng trace API cơ bản | Đóng gói `win32_demo.exe` (Windows) và 1 chương trình `ELF64` (Linux) thành 2 tệp `.BIE` rồi chạy thành công cả hai trên Easy OS |
| **10C** | Chuẩn hóa 4 nhóm dịch vụ Easy OS Native ABI (`easy.mem`, `easy.vfs`, `easy.ui`, `easy.net`) với cơ chế `cap_mask` trong nhân và bảng ánh xạ tương ứng trong `bie-studio` | Ứng dụng `.BIE` đọc/ghi được tệp qua `Vfs`, mở được cửa sổ/hộp thoại tương tác và tạo được kết nối mạng TCP |
| **10D** | Bổ sung frontend `Mach-O` (`x86_64`), cơ chế Multi-Session Sandbox / Adaptive Fallback và giao diện đồ họa cho `bie-studio` | Chuyển đổi và chạy kiểm chứng được ít nhất 1 ứng dụng thực tế từ Windows/Linux sang `.BIE` trên phần cứng thật |

## 7. Trạng thái hiện tại (2027-01-01)

| Thành phần | Trạng thái | Ghi chú |
| ----- | ----- | ----- |
| Cô lập `PML4[0]`, `W^X`, Ring 3 Fault Recovery, IA-32e Compat Mode | `RUNTIME-VERIFIED` | Kế thừa từ ADR-009 (`tests/process_isolation_smoke.py` + máy thật) |
| Staging 64 MiB không cần RAM liên tục & USB-MSD/xHCI | `RUNTIME-VERIFIED` | Đã kiểm chứng đọc tệp lớn trên phần cứng thật |
| Tầng `kernel/src/win32/` (ADR-009 1–4A) | `RUNTIME-VERIFIED` (Đóng băng) | Giữ lại để kiểm thử hồi quy, không mở rộng thêm |
| Crate `bie_format` & `.BIE` Loader trong nhân Easy OS (Chặng 10A) | `RUNTIME-VERIFIED` | Đã triển khai và kiểm chứng trên QEMU (PASS 13 & PASS 14); `bie-studio` CLI chưa có (sang Chặng 10B) |
| Ứng dụng đa nền tảng `bie-studio` (Chặng 10B–10D) | `PLANNED` | Chưa bắt đầu mã nguồn |
| Định dạng driver `.BID` — Ring 0 | `PLANNED` | Tách sang ADR-011 sau khi hoàn tất `.BIE` |
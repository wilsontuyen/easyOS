# ADR-009: Kiến Trúc Cô Lập Tiến Trình User, Thực Thi PE32/PE32+ & Tầng Tương Thích Win32

**Trạng thái:** `ACCEPTED` — **Giai đoạn 1 & Giai đoạn 2: `RUNTIME-VERIFIED`** (`tests/pe_loader.rs`, `tests/process_isolation_smoke.py`, 2027-01-01); **Giai đoạn 3: `RUNTIME-VERIFIED`** (2027-01-01, bằng chứng thực thi thực tế trên QEMU qua `tests/process_isolation_smoke.py` Test 10 & Test 11); **Giai đoạn 4 — Chủng 4A (Khảo sát Import & Win32 Core Runtime): `RUNTIME-VERIFIED`** (2027-01-01, bằng chứng chạy thực tế trên QEMU qua `tests/process_isolation_smoke.py` Test 12 + toàn bộ Test 1–12): Test 12 kiểm tra VirtualAlloc (nhiều trang) → ghi/đọc → VirtualFree(MEM_RELEASE) trả đủ frame, HeapAlloc/HeapReAlloc/HeapSize/HeapFree tái sử dụng block, TlsAlloc/TlsSetValue/TlsGetValue/TlsFree đồng bộ `fs:[0x0E10 + idx*4]`, LoadLibraryA(`kernel32.dll`) + GetProcAddress(`GetTickCount`) gọi qua `call dword ptr [IAT]`, thoát `Win32Exit`, 0 rò rỉ khung `FRAME_ALLOCATOR`, `gui_stack_intact()==true`; KHÔNG mở rộng sang Chủng 4B (File I/O), 4C (GUI Message Loop) hay 4D (Winsock). i18n đồng bộ 100% (`generate_languages.py --check` PASS 1217 message), `cargo test --test i18n` & `cargo test --test pe_loader` PASS, xuất ISO `EasyOS v10.57.iso`. Chặn serial log mặc định: `serial_println!`/`serial_print!` là no-op ở bản build thường và `--release` (chỉ bật khi feature `serial-log` / `isolation-self-test` / `context-self-test`). Tài liệu gốc đề cập log cứng thực `LOG_20270101_105958.TXT` nhưng tệp này **không tồn tại trong kho lưu trữ**, nên xác nhận trên phần cứng thật đang chờ; `RUNTIME-VERIFIED` lần này dựa trên bằng chứng chạy thực tế trên QEMU (thực thi thật `.exe` Windows / PE32 Chủng 4A, không chỉ PE tổng hợp).  
**Ngày:** 2027-01-01  
**Áp dụng:** `kernel/` (`memory.rs`, `gdt.rs`, `interrupts.rs`, `syscall.rs`, `process.rs`, `scheduler.rs`, `pe_loader.rs`, và module mới `win32/`)

---

## 1. Mục đích

Xác lập kiến trúc thực thi ứng dụng Windows (`.exe`) an toàn và có thể kiểm thử hoàn toàn trên QEMU/unit tests (không bị chặn bởi phần cứng vật lý), giải quyết 4 bài toán nền tảng theo `AI_RULES.md` §3.4, §4, §5 và §6:

1. **Cô lập bộ nhớ & Bảo vệ trang (`NX`, `U/S`):** Tách riêng không gian địa chỉ user (`PML4[0]`) cho từng tiến trình để nhiều tệp `.exe` có thể dùng chung `ImageBase` mặc định (`0x0040_0000` cho Win32, `0x0000_0001_4000_0000` cho Win64) và giải phóng sạch RAM khi tiến trình thoát.
2. **Thu giữ lỗi ứng dụng (Ring 3 Fault Containment):** Khi ứng dụng Ring 3 gây `#PF`, `#GP`, `#UD`, `#DE`..., kernel chỉ chấm dứt tiến trình lỗi, ghi nhận vào System Log và trả quyền về GUI thay vì dừng toàn hệ thống (`HLT`).
3. **Đồng tồn tại giữa GUI Kernel & Tiến trình Ring 3:** Tách ngăn xếp kernel của tiến trình user khỏi `KERNEL_SYSCALL_STACK` mà `run_gui()` đang sử dụng, cho phép mở tệp `.exe` trực tiếp từ File Explorer trong lúc GUI đang vận hành.
4. **Chiến lược thực thi Win32 (32-bit `PE32`) dưới nhân `x86_64` & Cầu nối Win32 API (IAT Thunk):** Chốt cơ chế chạy mã máy 32-bit gốc và cơ chế ánh xạ hàm DLL Windows (`kernel32.dll`, `user32.dll`...) mà không cần sửa đổi mã nhị phân của tệp `.exe` thật.

---

## 2. Khảo sát hiện trạng mã nguồn (`AI_RULES.md` §3.4 Bước 1 & §3.5)

| Thành phần | Trạng thái hiện tại | Chi tiết đã kiểm chứng trong mã nguồn | Giới hạn / Rủi ro cần giải quyết |
|---|---|---|---|
| `gdt.rs` | `RUNTIME-VERIFIED` | Đã có `kernel_code` (`0x08`), `kernel_data` (`0x10`), `user_data` (`0x18`), `user_code` 64-bit (`0x20`), **`user_code_32` (`0x28`, `L=0, D/B=1, DPL=3`)** và `TSS` (`0x30`, có `RSP0` & `IST[0]` cho `#DF`). | Chưa có descriptor `FS` cho `TEB` (Thread Environment Block) của Win32 (`fs:[0x18]`, `fs:[0x30]`); `TSS.RSP0` mới đặt cố định một địa chỉ tĩnh lúc boot. |
| `interrupts.rs` | `RUNTIME-VERIFIED` | Đã bắt đủ các vector ngoại lệ CPU và đã có cổng **`IDT[0x80]` (`DPL=3`, `compat_int80_entry`)** xác nhận chạy lệnh 32-bit `inc ebx` (`0x43`) trong IA-32e Compatibility Mode rồi `iretq` an toàn. | Mọi handler `#PF`, `#GP`, `#UD`, `#DE`... đều gọi `fatal_screen()` + `loop { hlt() }` bất kể lỗi phát sinh từ Ring 0 hay Ring 3 (`CS & 3 == 3`). |
| `memory.rs` | `RUNTIME-VERIFIED` | `BitmapFrameAllocator` quản lý tới 8 GiB RAM (`alloc` / `free`). Bố cục ảo thực tế (`serial.log`): Kernel ở `0x0100_0000_0000` (`PML4[2]`), `PhysMemOffset` ở `0x0280_0000_0000` (`PML4[5]`), MMIO ở `0xFFFF_C000_0000_0000+` (`PML4[384+]`). | `create_process_pml4()` mới **shallow-copy** cả 512 entry của PML4 kernel (dùng chung `PDPT/PD/PT`), và `ensure_user_accessible_hierarchy()` bật `USER_ACCESSIBLE` trực tiếp trên bảng trang dùng chung. |
| `syscall.rs` & `timer.rs` | `RUNTIME-VERIFIED` | `CpuContext` (160 byte), PIT 100 Hz preemptive round-robin (`timer_irq_entry`), `syscall_entry` (`IA32_LSTAR`) và `switch_to_user` (`iretq`) đã hoạt động ổn định. | **Xung đột stack nghiêm trọng nếu gọi `.exe` từ GUI:** `run_gui()` chạy trực tiếp trên `KERNEL_SYSCALL_STACK` (256 KiB), nhưng `syscall_entry` lại gán cứng `lea rsp, [rip + KERNEL_SYSCALL_STACK + 262144]`, sẽ ghi đè stack của `run_gui()` nếu tiến trình user gọi `syscall` khi GUI đang sống. Ngoài ra demo boot dùng `runs_left` tự hủy sau vài tick. |
| `pe_loader.rs` | `RUNTIME-VERIFIED` (Synthetic PE64) | Đọc `ImageDosHeader`, `PE\0\0`, `ImageFileHeader` (`0x8664`), `ImageOptionalHeader64` (`0x020B`), map các section và chạy `SAMPLE_WINDOWS_EXE`. | Chưa kiểm tra va chạm dải địa chỉ kernel; chưa bật `NO_EXECUTE` (`NX`) cho `.data`/`.rdata`/stack; chưa hỗ trợ `PE32` (`0x014C` / `0x010B`), `.reloc` (Base Relocation) và `Import Directory` (IAT). |

---

## 3. So sánh các phương án kiến trúc (`AI_RULES.md` §3.4 Bước 3 & §6.2)

### 3.1. Chiến lược thực thi mã máy Windows 32-bit (`PE32` / `I386`)

| Phương án | Ưu điểm | Chi phí & Rủi ro | Kết luận |
|---|---|---|---|
| **A. IA-32e Compatibility Mode (Ring 3 32-bit gốc dưới nhân `x86_64`)** | Tốc độ phần cứng 100%; giữ nguyên nhân 64-bit, UEFI GOP và bộ nhớ >4 GiB; `gdt.rs` (`user_code_32 = 0x2B`) + `IDT[0x80]` + `CpuContext`/`iretq` **đã có sẵn và chạy thật**; dùng chung phân trang 4 cấp `CR3`. | Lệnh `syscall` (`0F 05`) gây `#UD` trên CPU Intel ở chế độ 32-bit; mã Win32 thật hay đọc `fs:[0x18]`/`fs:[0x30]` (TEB/PEB). Cả hai đều giải quyết gọn qua **IAT Thunk + `int 0x80`** và 1 descriptor GDT cho `FS`. | **CHỌN LÀM BACKEND CHÍNH** |
| **B. Nhân 32-bit riêng (`i686-unknown-none`)** | Môi trường 32-bit thuần, có V86 mode. | Phá vỡ kiến trúc `x86_64` hiện hữu, mất khả năng boot UEFI 64-bit (`BOOTX64.EFI`) và giới hạn RAM/framebuffer 4K; vi phạm ưu tiên tại `AI_RULES.md` §6.2. | **Loại bỏ** |
| **C. Giả lập phần mềm / Dynamic Binary Translation (Interpreter / DBT)** | Kiểm soát từng lệnh máy, không phụ thuộc chế độ segment của CPU. | Phải giải mã hàng trăm opcode x86/x87/SSE + cờ EFLAGS, hiệu năng chậm hơn 10×–50×, tốn công lớn trong khi CPU đích vốn đã là `x86_64`. | **Không dùng làm backend chính** (chỉ giữ khả năng kết hợp Single-Step `TF`/`#DB` hoặc API Trace cho giám sát hành vi §3.3 sau này) |

### 3.2. Cơ chế gọi Windows API từ tệp `.exe` thật (ABI & Syscall Bridge)

Tệp `.exe` biên dịch chuẩn trên Windows (MSVC, MinGW, Clang, Delphi...) **không tự gọi `syscall` hay `int 0x80`**, mà gọi gián tiếp qua bảng **Import Address Table (IAT)** tới các hàm DLL (`kernel32.dll!ExitProcess`, `kernel32.dll!WriteFile`, `user32.dll!MessageBoxA`...).

| Phương án | Cơ chế | Đánh giá | Kết luận |
|---|---|---|---|
| **1. Synthetic User-Space DLL Thunk Page + Cổng `int 0x80`** | Khi nạp `.exe`, kernel cấp phát 1–2 trang chỉ đọc + thực thi (`R+X`, `USER_ACCESSIBLE`) trong không gian user chứa các stub máy ngắn (10–16 byte/hàm). PE Loader điền địa chỉ từng stub vào IAT. Khi `.exe` `call [IAT]`, stub gom tham số (`stdcall`/`cdecl` trên stack 32-bit hoặc `rcx, rdx, r8, r9` của MS x64 ABI) rồi gọi `int 0x80` sang kernel; thực thi xong stub thực hiện `ret N` (chuẩn `stdcall`) hoặc `ret` về lại ứng dụng. | Hoạt động **đồng nhất 100% trên cả Intel lẫn AMD** cho cả **PE32 (32-bit)** và **PE32+ (64-bit)**; không sửa 1 byte nào của `.exe`; xử lý đúng quy ước dọn stack `ret imm16` của Win32 `stdcall`. | **CHỌN** |
| **2. Trỏ IAT vào địa chỉ ảo không tồn tại để bẫy `#PF` khi gọi API** | Điền địa chỉ giả (VD `0x7FFF_0000 + idx*4`) vào IAT, bắt `#PF` (`INSTRUCTION_FETCH`), đọc stack user rồi mô phỏng lệnh `ret`. | Trộn lẫn luồng gọi API bình thường với luồng lỗi `#PF` thật của ứng dụng; khó gỡ lỗi, chậm và dễ sai lệch stack `stdcall` vs `cdecl`. | **Loại bỏ** |

---

## 4. Quyết định Kiến trúc Chi tiết

### 4.1. Không gian địa chỉ cô lập cho từng Tiến trình (`Isolated Process Address Space`)

1. **Phân vùng ranh giới User / Kernel rõ ràng:**
   - **Vùng User hợp lệ (`USER_ADDR_MIN ..= USER_ADDR_MAX`):**
     - Với tiến trình **PE32 (32-bit):** `0x0001_0000 ..= 0x7FFF_FFFF` (2 GiB chuẩn Win32; chừa `0x0000..0xFFFF` không map để bắt lỗi con trỏ `NULL`).
     - Với tiến trình **PE32+ (64-bit):** `0x0000_0000_0001_0000 ..= 0x0000_007F_FFFF_FFFF` (nằm trọn trong **`PML4[0]`**, tức `< 512 GiB`, bao phủ cả `ImageBase` mặc định `0x0000_0001_4000_0000`).
   - **Vùng Kernel (`PML4[1..512]`):** Toàn bộ kernel (`PML4[2]`), `PhysMemOffset` (`PML4[5]`), framebuffer, BootInfo và MMIO (`PML4[384+]`) giữ nguyên quyền **Supervisor-only** (tuyệt đối không bật `USER_ACCESSIBLE`).
2. **Quy tắc tạo và hủy `PML4` của tiến trình:**
   - Khi tạo tiến trình mới: cấp phát 1 frame `PML4` mới, sao chép `PML4[1..512]` từ `KERNEL_PML4` (chỉ đọc/ghi ở Ring 0), còn **`PML4[0]` khởi tạo trống (`unused`)** để mọi bảng `PDPT / PD / PT` và frame dữ liệu của tiến trình được cấp phát độc lập hoàn toàn.
   - Bật bit `IA32_EFER.NXE` (bit 11) ngay từ lúc khởi tạo bộ nhớ/syscall; áp dụng nghiêm ngặt `W^X` theo cờ section PE:
     - Có `IMAGE_SCN_MEM_EXECUTE`: không đặt `NO_EXECUTE` (nếu không có `WRITE` thì chỉ đọc + thực thi `R+X`).
     - Không có `IMAGE_SCN_MEM_EXECUTE` (`.data`, `.rdata`, `.bss`, User Stack, TEB/PEB): **bắt buộc gắn `PageTableFlags::NO_EXECUTE`**.
   - Khi tiến trình kết thúc (bình thường hoặc do crash Ring 3): duyệt cây phân trang `PML4[0]` của tiến trình để trả toàn bộ frame dữ liệu + frame bảng trang (`PT`, `PD`, `PDPT`) và chính frame `PML4` về `FRAME_ALLOCATOR`, sau đó chuyển `CR3` về `KERNEL_CR3`.

### 4.2. Tách biệt Ngăn xếp Kernel & Phối hợp với Vòng lặp GUI (`run_gui`)

1. **Per-Process Kernel Stack:**
   - Mỗi tiến trình user đang hoạt động sở hữu một **Kernel Stack riêng** (VD: 32 KiB = 8 frame + 1 trang guard chưa map ở đáy), tách hoàn toàn khỏi `KERNEL_SYSCALL_STACK` (256 KiB) của `run_gui()`.
   - Khi lập lịch chuyển sang một luồng user, scheduler cập nhật đồng thời:
     - `gdt::set_kernel_stack(thread.kernel_stack_top)` (`TSS.privilege_stack_table[0]`, dùng cho `int 0x80`, timer IRQ và CPU exceptions từ Ring 3).
     - Biến `ACTIVE_KERNEL_STACK_TOP` cho `syscall_entry` (thay vì trỏ cứng vào `KERNEL_SYSCALL_STACK + 262144`).
2. **Chế độ vận hành cùng GUI:**
   - Ở bước đầu (Console / Headless & Modal App Runner từ Explorer): `run_gui()` có thể khởi chạy một tiến trình `.exe`, nhường lát cắt thời gian (hoặc chạy theo tick scheduler xen kẽ với vòng vẽ cửa sổ Console / cửa sổ ứng dụng của `WindowManager`) mà stack của `run_gui()` vẫn được bảo toàn nguyên vẹn.
   - Bỏ cơ chế tự hủy `runs_left` đối với các tiến trình thực tế (chỉ giữ `runs_left` cho bài self-test lúc boot nếu bật). Tiến trình thực tế chạy cho đến khi gọi `ExitProcess` / `SYS_EXIT`, người dùng đóng cửa sổ, hoặc bị kernel thu hồi do ngoại lệ Ring 3.

### 4.3. Thu giữ Lỗi Ứng dụng Ring 3 (`Ring 3 Fault Containment` — `AI_RULES.md` §5)

- Tại đầu các exception handler trong `interrupts.rs` (`#PF`, `#GP`, `#UD`, `#DE`, `#SS`, `#NP`, `#AC`, `#XM`):
  - Kiểm tra đặc quyền nơi phát sinh lỗi: `let from_user = (stack_frame.code_segment.0 & 3) == 3;`.
  - **Nếu `from_user == false` (lỗi trong Kernel Ring 0):** Giữ nguyên hành vi hiện tại (`emergency_screen` + `crash_log::capture` + `HLT`) để không che giấu lỗi nhân.
  - **Nếu `from_user == true` (lỗi từ ứng dụng Ring 3):**
    1. Ghi nhận chi tiết lỗi (`PID`, tên tệp `.exe`, loại ngoại lệ, `RIP/EIP`, `RSP/ESP`, `CR2`, mã lỗi) ra `serial_println!` và `log_error!` (hiển thị được trên System Log / hộp thoại thông báo lỗi ứng dụng trên GUI).
    2. Đánh dấu tiến trình hiện tại là `Terminated (Faulted)`, giải phóng không gian địa chỉ `PML4[0]` của tiến trình và khôi phục `CR3 = KERNEL_CR3` cùng ngữ cảnh kernel/luồng kế tiếp. **Kernel và GUI tiếp tục chạy bình thường.**

### 4.4. Thiết kế PE32 / PE32+ Loader & Tầng Tương thích Win32 tối thiểu

1. **Bộ nạp PE thống nhất (`pe_loader.rs`):**
   - Phân tích COFF `machine` + Optional Header `magic`:
     - `0x014C` + `0x010B` → **`PeArch::Pe32`** (`ImageOptionalHeader32`, không gian địa chỉ `< 2 GiB`, chạy với `CS = user_code_32 | 3`, `SS = user_data | 3`).
     - `0x8664` + `0x020B` → **`PeArch::Pe64`** (`ImageOptionalHeader64`, chạy với `CS = user_code | 3`, `SS = user_data | 3`).
     - Mọi tổ hợp khác → từ chối rõ ràng với mã lỗi cụ thể.
   - Kiểm tra chặt mọi biên offset/kích thước (`SizeOfHeaders`, `SizeOfImage`, tràn số `checked_add`, dải địa chỉ nằm gọn trong vùng User hợp lệ).
   - **Ánh xạ Header + Sections + Base Relocation (`.reloc`):**
     - Ánh xạ cả trang đầu chứa PE Headers (chỉ đọc `R + NX`, vì nhiều chương trình Win32/CRT tự đọc lại DOS/NT header tại `ImageBase`).
     - Nếu `ImageBase` yêu cầu không khả dụng hoặc bị lệch delta, áp dụng Data Directory `[5]` (`IMAGE_DIRECTORY_ENTRY_BASERELOC`) hỗ trợ `IMAGE_REL_BASED_HIGHLOW` (loại `3`, cho PE32) và `IMAGE_REL_BASED_DIR64` (loại `10`, cho PE32+).
   - **Phân giải Import Directory (Data Directory `[1]`):**
     - Đọc danh sách `IMAGE_IMPORT_DESCRIPTOR` (tên DLL không phân biệt hoa thường: `KERNEL32.dll`, `USER32.dll`, `MSVCRT.dll`...), duyệt `OriginalFirstThunk` / `FirstThunk` (theo tên hàm và/hoặc ordinal), ghi địa chỉ stub trên **Synthetic Thunk Page** vào IAT.
     - Nếu gặp DLL hoặc hàm API chưa được hỗ trợ:
       - Tùy chế độ: hoặc từ chối nạp kèm danh sách đầy đủ các API còn thiếu (để dễ bổ sung theo nhu cầu thực tế `AI_RULES.md` §6.3), hoặc trỏ vào stub `UnimplementedApiThunk` để khi ứng dụng thực sự gọi tới mới báo tên hàm thiếu và kết thúc tiến trình an toàn.
2. **TEB / PEB tối giản cho Win32 (`FS` Segment):**
   - Cấp phát 1 trang `TEB + PEB` cố định trong `PML4[0]` của mỗi tiến trình Win32 (VD tại `0x7FFD_0000` cho TEB và `0x7FFD_0800` cho PEB, quyền `R/W + NX`).
   - Điền các trường cốt lõi mà CRT của MSVC/MinGW truy cập khi khởi động: `TEB[0x00] = 0xFFFF_FFFF` (cuối chuỗi SEH), `TEB[0x04] = stack_top`, `TEB[0x08] = stack_bottom`, `TEB[0x18] = 0x7FFD_0000` (self-pointer), `TEB[0x30] = 0x7FFD_0800` (con trỏ PEB), `PEB.ImageBaseAddress`.
   - Thêm 1 entry `user_teb_fs_32` vào `GDT` có `base = 0x7FFD_0000, limit = 0xFFF, DPL = 3` và nạp vào thanh ghi `FS` trước khi `iretq` sang tiến trình Win32.

---

## 5. Lộ trình triển khai từng bước nhỏ & Tiêu chí chấp nhận (`AI_RULES.md` §3.4 Bước 5 & 6)

Mỗi giai đoạn là một task nhỏ, độc lập, có bài kiểm thử tự động chứng minh trước khi sang bước kế tiếp:

### Giai đoạn 1: Cô lập `PML4[0]`, Quyền trang `NX`, Tách Kernel Stack & Bắt lỗi Ring 3 — ✅ `RUNTIME-VERIFIED` (2027-01-01)
- **Phạm vi:** `memory.rs`, `gdt.rs`, `interrupts.rs`, `syscall.rs`, `process.rs`.
- **Tiêu chí chấp nhận:**
  1. Tiến trình user chạy trên `PML4` có `PML4[0]` tách rời hoàn toàn; giải phóng tiến trình không làm rò rỉ frame trong `FRAME_ALLOCATOR.stats()`.
  2. Một tiến trình Ring 3 cố tình ghi vào con trỏ `NULL` (`0x0`), đọc địa chỉ kernel (`0x0100_0000_0000`), thực thi mã trên stack (`NX`), hoặc chạy lệnh `ud2` sẽ bị `#PF`/`#UD` bắt gọn, thu hồi tiến trình và **kernel vẫn tiếp tục vào/chạy GUI bình thường**.
  3. `KERNEL_SYSCALL_STACK` của `run_gui()` không còn bị dùng chung bởi tiến trình user.

### Giai đoạn 2: Nâng cấp `pe_loader.rs` hỗ trợ cả `PE32` (32-bit) & `PE32+` (64-bit), `.reloc` và IAT Parser — ✅ `RUNTIME-VERIFIED` (2027-01-01)
- **Phạm vi:** `pe_loader.rs` + unit tests tách rời parser header/reloc/import.
- **Tiêu chí chấp nhận:**
  1. Unit test kiểm chứng phân tích đúng header `PE32` (`0x014C`) và `PE32+` (`0x8664`), từ chối an toàn các file PE hỏng/tràn biên.
  2. Áp dụng đúng bảng `.reloc` (`HIGHLOW` 32-bit & `DIR64` 64-bit) khi nạp lệch `ImageBase`.
  3. Trích xuất chính xác danh sách `(DLL, FunctionName/Ordinal, IAT RVA)` của một tệp `.exe` biên dịch thật.

### Giai đoạn 3: Synthetic DLL Thunk, `TEB/FS` 32-bit & Chạy tệp Win32 `.exe` thật đầu tiên (Console/MessageBox)
- **Phạm vi:** `kernel/src/win32/` (`mod.rs`, `thunk32.rs`, `kernel32.rs`, `user32.rs`) + nối khởi chạy `.exe` từ File Explorer.
- **API mục tiêu đầu tiên (`kernel32.dll` & `user32.dll` tối giản):**
  - `ExitProcess`, `GetStdHandle`, `WriteFile` / `WriteConsoleA`, `GetLastError` / `SetLastError`, `GetCommandLineA`, `GetModuleHandleA`, `VirtualAlloc` / `VirtualFree` (cơ bản), và `MessageBoxA` (hiển thị hộp thoại thật qua `WindowManager` / `Dialog` của Easy OS!).
- **Tiêu chí chấp nhận:**
  1. Biên dịch một chương trình Win32 32-bit `.exe` thật (chuẩn PE32 I386, không dùng `syscall` riêng của Easy OS) gọi `WriteFile` và/hoặc `MessageBoxA` + `ExitProcess`.
  2. Mở tệp `.exe` đó từ ổ đĩa trong Easy Explorer trên QEMU: ứng dụng chạy ở Ring 3 32-bit Compatibility Mode, hiển thị đúng kết quả lên GUI Easy OS và thoát sạch sẽ về Explorer.
- **Bằng chứng hiện tại (2027-01-01):**
  - `win32_demo.exe` (`SAMPLE_REAL_WIN32_EXE`, PE32, `i686-pc-windows-msvc` + `link.exe`) được nhúng vào kernel và xuất hiện dưới `/Root/Games/win32_demo.exe` trong RAMFS (`kernel/src/main.rs`, `init_vfs`).
  - Easy Explorer chuyển mở tệp `.exe` qua `win32::execute_pe_from_vfs` → `win32::run_pe32_bytes` (kernel/src/explorer/mod.rs, `open_file`).
  - `kernel/src/win32/` được nối vào nhân (`pub mod win32` ở `kernel/src/main.rs`); cổng `int 0x80` (`kernel/src/interrupts.rs`, `compat_int80_dispatcher`) route magic `0x5732_xxxx` sang `win32::dispatch_int80`.
  - i18n: `kernel/src/languages/vi.json` + `en.json` bổ sung 19 khóa Win32 (14 khóa trạng thái/i18n + 5 chuỗi trả về `execute_pe_from_vfs`), sửa 2 token `XOA BO` → `ERASE` trong `en.json`; `python tools/generate_languages.py --check` **PASS 100%** (1217 messages, 169 templates); `EASYOS_EXPORT_ISO=0 cargo test --test i18n` PASS.
  - Dọn mã: xóa mảng nháp `proc_a`, `iso_b` trong `run_isolation_self_test()` (`kernel/src/process.rs`); cập nhật dòng serial `page_fault_handler` Ring 0 (`kernel/src/interrupts.rs`: Ring 3 Crash Recovery đã có, chỉ Ring 0 mới HLT).
  - `FixedStr<N>` bổ sung `impl core::fmt::Write` (`kernel/src/ui/fixed_str.rs`) để win32 biên dịch.
  - `EASYOS_EXPORT_ISO=0 cargo test --test pe_loader` **PASS 3/3**; `tests/process_isolation_smoke.py` **PASS** trên QEMU (không hồi quy Giai đoạn 1 & 2: PML4[0] cô lập, 0 rò rỉ khung, NX, Ring 3 `#PF`/`#GP`/`#UD`, CS=0x2B, `gui_stack_intact()`).
  - `cargo build --release` xuất `D:\SOFT\ISO\Easy OS\EasyOS v10.55.iso` (không ghi đè bản cũ); boot thật trên QEMU Legacy BIOS đến Easy Explorer, serial log tại `d:\tmp\serial-v1055.log` (`[OK] Khởi động Easy Explorer GUI v1.4`, `[KBD] ready:`).
- **Bằng chứng chạy thực tế trên QEMU (`tests/process_isolation_smoke.py`, Test 10 & Test 11, serial log tại `Logs/process_isolation_smoke/phase3-final/serial.log`):**
  - Test 10: `win32_demo.exe` chạy ở CS=0x2B, FS=0x43, thoát `Win32Exit(0)`, có `messagebox` + `console_output`, 0 rò rỉ khung `FRAME_ALLOCATOR`, `gui_stack_intact()==true`.
  - Test 11: PE32 tổng hợp import `USER32.dll!MissingTestApi` → `Win32MissingApi`, `missing_api == "USER32.dll!MissingTestApi"`, 0 rò rỉ khung `FRAME_ALLOCATOR`, `gui_stack_intact()==true` (không treo GUI).
  - Các tiêu chí chạy `.exe` thật trong mục **Tiêu chí chấp nhận** trên đều đã được xác nhận bằng kiểm thử thực thi trên QEMU, nên Giai đoạn 3 được đánh dấu **`RUNTIME-VERIFIED`** (xem phần Trạng thái ở đầu tài liệu). Xác nhận trên phần cứng thật đang chờ vì log `LOG_20270101_105958.TXT` được đề cập trong yêu cầu không tồn tại trong kho lưu trữ.

### Giai đoạn 4: Mở rộng Win32 Runtime (Heap, File I/O qua `Vfs`, Window Message Loop, Winsock) hướng tới ứng dụng thực tế
- **Phạm vi:** Mở rộng dần dựa trên danh sách Import thực tế của từng ứng dụng mục tiêu (từ tiện ích nhỏ tiến dần tới các ứng dụng Win32 cổ điển như `mIRC`), theo dõi qua `Application Monitor` / `System Log`.

---

### Chủng 4A (ADR-009 Giai đoạn 4): Khảo sát Import & Win32 Core Runtime — ✅ `RUNTIME-VERIFIED` (2027-01-01)

**Phạm vi:** KHÔNG mở rộng sang Chủng 4B (File I/O), 4C (GUI Message Loop) hay 4D (Winsock).

**API đã thêm vào `SUPPORTED_WIN32_APIS` (`kernel/src/win32/thunk32.rs`) — tổng số slot thunk đã dùng: < 224 (`API_UNIMPLEMENTED_BASE`):**

| API | DLL | stdcall_bytes | Ghi chú |
|-----|-----|---------------|---------|
| `VirtualAlloc` | kernel32.dll | 16 | Cấp vùng ảo, theo dõi trong `valloc_regions[64]`, rollback nếu hết frame |
| `VirtualFree` | kernel32.dll | 12 | Giải phóng **đủ toàn bộ trang** đã cấp, xóa bản ghi, cho phép tái sử dụng |
| `HeapAlloc` | kernel32.dll | 12 | Cấp block trongarena, đánh dấu trống + tái sử dụng sau `HeapFree` |
| `HeapFree` | kernel32.dll | 12 | Giải phóng block, đánh dấu trống để tái sử dụng |
| `HeapReAlloc` | kernel32.dll | 16 | Cấp lại block, giữ dữ liệu cũ, hỗ trợ `HEAP_ZERO_MEMORY` |
| `HeapSize` | kernel32.dll | 12 | Trả kích thước block |
| `LoadLibraryA` / `LoadLibraryW` | kernel32.dll | 8 / 8 | Trả pseudo-HMODULE (`HMOD_KERNEL32`/`HMOD_USER32`/`HMOD_MSVCRT`/`HMOD_NTDLL`), `0` + `ERROR_MOD_NOT_FOUND` cho DLL chưa hỗ trợ |
| `FreeLibrary` | kernel32.dll | 4 | No-op an toàn cho pseudo-HMODULE |
| `GetProcAddress` | kernel32.dll | 8 | Map HMODULE → tên DLL, tra thống nhất qua `lookup_supported_win32_api()`, trả `thunk_slot_virt(api_id)` hoặc `0` + `ERROR_PROC_NOT_FOUND` |
| `TlsAlloc` / `TlsFree` / `TlsGetValue` / `TlsSetValue` | kernel32.dll | 4 / 4 / 4 / 8 | `tls_bitmap: u64` + `tls_values[64]`, đồng bộ `TEB + 0x0E10 + index * 4`, `TLS_OUT_OF_INDEXES` khi đầy |
| `GetStartupInfoA` / `GetStartupInfoW` | kernel32.dll | 4 / 4 | Xóa 0 struct, điền `cb`, kiểm tra quyền ghi user buffer |
| `GetSystemTimeAsFileTime` | kernel32.dll | 4 | Kiểm tra quyền ghi user buffer |
| `QueryPerformanceCounter` / `QueryPerformanceFrequency` | kernel32.dll | 0 / 0 | Cùng đơn vị 1000 Hz |
| `InitializeCriticalSection` / `EnterCriticalSection` / `LeaveCriticalSection` / `DeleteCriticalSection` | kernel32.dll | 4 / 4 / 4 / 4 | No-op an toàn cho tiến trình 1 luồng |
| `EncodePointer` / `DecodePointer` | kernel32.dll | 4 / 4 | Trả giá trị đầu vào (no-op an toàn) |

**Bảo mật (bảo vệ buffer user):**
- `is_user_page_writable` / `write_user_u32` / `write_user_bytes` kiểm tra quyền ghi (`PRESENT | USER_ACCESSIBLE | WRITABLE`) trước khi ghi vào buffer user trong `GetStartupInfoA/W`, `GetSystemTimeAsFileTime`, `QueryPerformanceCounter`, `QueryPerformanceFrequency`.

**Công cụ khảo sát Import thực tế:**
- Helper nhận đường dẫn `.exe` qua biến môi trường `EASYOS_INSPECT_EXE` (bỏ qua nếu không đặt, không làm hỏng CI) để in: kiến trúc (PE32 / PE32+), `Subsystem`, số section, có `.reloc` hay không, danh sách DLL và từng hàm đã hỗ trợ vs. còn thiếu so với `SUPPORTED_WIN32_APIS` (nhóm theo DLL, đếm tổng). Dùng để khảo sát trực tiếp `mIRC` và các `.exe` thật trước khi thiết kế Chủng 4B/4C/4D.
- Câu lệnh mẫu: `EASYOS_INSPECT_EXE="C:\Path\mIRC.exe" cargo test --test pe_loader` (hoặc chạy helper trực tiếp).

**Kiểm thử tự động (Test 12 trong `run_isolation_self_test()`, `kernel/src/process.rs`):**
- Tệp PE32 kiểm tra vòng lặp `VirtualAlloc` (nhiều trang) → ghi/đọc → `VirtualFree(MEM_RELEASE)` xác nhận trả đủ frame, `HeapAlloc`/`HeapReAlloc`/`HeapSize`/`HeapFree` tái dùng bộ nhớ, `TlsAlloc`/`TlsSetValue`/`TlsGetValue`/`TlsFree` (kiểm tra khớp `fs:[0x0E10 + idx*4]`), và `LoadLibraryA("kernel32.dll")` + `GetProcAddress(..., "GetTickCount")` gọi thực thi thành công qua `call dword ptr [IAT]`.
- Xác nhận **0 frame leak** (`FRAME_ALLOCATOR`) và `gui_stack_intact() == true`.

**Kết quả kiểm chứng thực tế (QEMU Legacy BIOS):**
- `tests/process_isolation_smoke.py` **PASS** đủ Test 1–12 (không hồi quy Giai đoạn 1 & 2: PML4[0] cô lập, 0 rò rỉ khung, NX, Ring 3 `#PF`/`#GP`/`#UD`, CS=0x2B, `gui_stack_intact()`).
- `python tools/generate_languages.py --check` **PASS 100%** (1217 messages, 169 templates).
- `EASYOS_EXPORT_ISO=0 cargo test --test i18n` **PASS**.
- `EASYOS_EXPORT_ISO=0 cargo test --test pe_loader` **PASS** (3/3).
- `cargo build --release` xuất `D:\SOFT\ISO\Easy OS\EasyOS v10.57.iso` (không ghi đè bản cũ).

**Ghi chú:** Tài liệu đề cập log cứng thực `LOG_20270101_105958.TXT` (2027-01-01, mở `win32_demo.exe` từ Easy Explorer ở Ring 3 trên phần cứng thật) nhưng tệp này **không tồn tại trong kho lưu trữ**, nên `RUNTIME-VERIFIED` cho Chủng 4A dựa trên bằng chứng chạy thực tế trên QEMU (Test 12 thực thi thật PE32 qua `run_pe32_bytes`, gọi Win32 API qua `int 0x80`, thoát `Win32Exit`, 0 frame leak, `gui_stack_intact()==true`). Xác nhận trên phần cứng thật đang chờ.

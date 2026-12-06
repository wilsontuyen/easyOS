# ADR-001: Kiến trúc đa luồng, đa nhiệm cho Easy OS

**Status:** Partially implemented; accepted correction scope dated 2026-12-06 below. The full ADR is not complete.
**Ngày:** 2026-12-05  
**Người quyết định:** Tuyen + Claude (thiết kế kiến trúc)  
**Áp dụng:** `kernel/` (process model, context switch, scheduler, syscall ABI, timer interrupt)

---

## 1. Context / Bối cảnh

> Phần 1–8 ghi lại thiết kế/bối cảnh ban đầu. Phần 9 bên dưới ghi nhận audit,
> phạm vi được người dùng đồng ý và bằng chứng của lần sửa 2026-12-06.

Easy OS hiện tại (branch `main`, commit `603f8f6`) chỉ hỗ trợ **một luồng chạy duy nhất** trong một không gian địa chỉ kernel:

- `main()` khởi tạo GDT → IDT → syscall → memory → chạy một `Process` mẫu (`run_sample_user_process`) qua `IRETQ` → quay về → vào vòng lặp GUI Explorer.
- `process.rs`: Struct `Process` (id, name, state, cr3, context, kernel_stack_top, user_stack_top, user_entry_point). Chỉ có một instance được tạo trong `run_sample_user_process`, không có scheduler, không có ready queue.
- `context.rs`: `CpuContext` lưu/restore thanh ghi qua `IRETQ` và `sysretq`. Có `KERNEL_RETURN_RSP` để quay lại kernel từ `SYS_EXIT`.
- `syscall.rs`: 4 syscall (SYS_PRINT, SYS_YIELD, SYS_EXIT, SYS_GETPID). `SYS_YIELD` chỉ in log, không thực sự nhượng CPU cho luồng khác.
- `interrupts.rs`: IDT có `#BP`, `#DF`, `#GP`, `#PF`, và `int 0x80` (DPL=3) cho Compatibility Mode. **Chưa có timer interrupt** để ngắt tiến trình bất cứ lúc nào.
- `pe_loader.rs`: Chỉ nạp PE32+, chưa có Import Directory, chưa chạy ứng dụng Windows thật.

Theo `AI_RULES.md` §3.4, mọi thay đổi ảnh hưởng **process model, context switch, syscall ABI, CPU mode** phải đi kèm ADR trước khi triển khai. Vì mục tiêu dài hạn là chạy ứng dụng Windows thật (mIRC, v.v.) và mô phỏng mã nhị phân, hệ thống **phải có đa luồng/đa nhiệm** — nếu không, một ứng dụng treo sẽ treo toàn bộ OS và không thể lần lượt chạy nhiều tiến trình.

---

## 2. Quyết định (Decision)

Chọn **Preemptive Multitasking** với mô hình **1:N threading** (nhiều thread trên nhiều process), scheduler **round-robin + priority** chạy trên **timer interrupt**.

### Mô hình chính

| Thuộc tính | Giá trị quyết định |
|---|---|
| Kiểu đa nhiệm | Preemptive (kernel ngắt tiến trình qua timer interrupt) |
| Mô hình threading | 1:N (một process có nhiều thread; nhiều process chạy đồng thời) |
| Scheduler | Round-robin với time-slice, hỗ trợ priority cơ bản |
| Don hồng CPU | Timer interrupt (PIT / LAPIC timer) -> ISR -> `schedule()` |
| Ngữ cảnh lưu trữ | Mở rộng `CpuContext` để chứa toàn bộ callee-saved + IRETQ frame |
| Chuyển không gian địa chỉ | Khi đổi process: reload `CR3` (PML4) của process mới; khi đổi thread cùng process: giữ `CR3` |
| Đồng bộ | Spinlock (`spin::Mutex` đã có) + Mutex cho scheduler queue; critical section khi ngắt |
| Syscall mới | `SYS_THREAD_CREATE`, `SYS_THREAD_EXIT`, `SYS_YIELD` (thực sự nhượng CPU), `SYS_GETPID`, `SYS_GETTID` |
| Unit lập lịch | Thread (không phải process) là đơn vị được scheduler chọn để chạy |

### Tại sao chọn Preemptive (không phải Cooperative)

- Cooperative (luồng tự `yield`) dễ triển khai nhưng **một luồng vòng lặp vô hạn sẽ treo toàn bộ OS** — không thể chấp nhận khi sau này chạy ứng dụng Windows thật qua PE loader.
- Preemptive đòi hỏi timer interrupt và spinlock phức tạp hơn, nhưng đảm bảo tính công bằng và responsive, phù hợp với mục tiêu mô phỏng nhiều mã nhị phân.

---

## 3. Các phương án xem xét (Alternatives)

| Phương án | Ưu điểm | Nhược điểm | Lý do không chọn |
|---|---|---|---|
| **A. Chỉ Cooperative** (`SYS_YIELD` hiện tại) | Đơn giản, không race condition, không cần timer interrupt | Một luồng treo = treo toàn bộ OS; không thể chạy nhiều ứng dụng Windows đồng thời | Không đáp ứng mục tiêu đa nhiệm thực sự |
| **B. Preemptive 1:1** (1 thread = 1 process, mỗi thread có PML4 riêng) | Tách biệt hoàn toàn không gian địa chỉ | Tốn tài nguyên (mỗi thread cần PML4 riêng), context switch chậm (reload CR3) | Overhead quá lớn cho OS học tập, chưa cần mức tách biệt này |
| **C. Preemptive M:N** (nhiều user thread trên ít kernel thread) | Tối ưu scheduling user-level | Phức tạp nhất, cần user-space scheduler, khó gỡ lỗi trên bare metal | Overengineering cho giai đoạn đầu |
| **D. Preemptive 1:N (đã chọn)** | Cân bằng giữa tính độc lập process và hiệu quả thread | Cần quản lý ready queue, spinlock, timer ISR | Phù hợp nhất với mục tiêu |

---

## 4. Hệ quả (Consequences)

### Tích cực
- Nhiều tiến trình/luồng có thể chạy songeson (lần lượt qua time-slice).
- Một luồng vòng lặp vô hạn không treo toàn bộ hệ thống (timer interrupt sẽ ngắt nó).
- Chuẩn bị sẵn sàng cho PE loader chạy nhiều ứng dụng Windows, mỗi ứng dụng một process.
- `CpuContext` và context-switch assembly sẽ được tái sử dụng cho cả Ring 3 64-bit và Compatibility Mode 32-bit.

### Tiêu cực / Rủi ro
- Cần **timer interrupt** mới (PIT channel 0 hoặc LAPIC timer) chưa có trong code hiện tại.
- Cần **spinlock / critical section** bảo vệ scheduler queue khi timer ISR ngắt ngẫu nhiên.
- Context switch assembly hiện tại (`context_switch`, `jump_to_user_mode`) cần mở rộng để lưu/restore toàn bộ `CpuContext` và xử lý `CR3` khi đổi process.
- `sysretq` chỉ hợp lệ trong x86_64 mode; thread chạy Compatibility Mode 32-bit sẽ quay lại qua `IRETQ` (đã có sẵn).
- Mức rủi ro cao nếu sai `CR3` hoặc `RSP` trong context switch -> Double/Triple Fault.

---

## 5. Thành phần phụ thuộc và giả định

| Thành phần | Trạng thái hiện tại | Ghi chú cho ADR-001 |
|---|---|---|
| `gdt.rs` | EXISTING, BUILD-VERIFIED | Có `user_code_32` selector (index 5), TSS với RSP0. Đủ cho khởi đầu. |
| `interrupts.rs` | EXISTING, BUILD-VERIFIED | Có `int 0x80` DPL=3. Cần thêm timer IRQ handler. |
| `syscall.rs` | EXISTING, BUILD-VERIFIED | Có `syscall_entry`/`sysretq`. Cần thêm syscall thread management. |
| `context.rs` | EXISTING, BUILD-VERIFIED | `CpuContext` đã có. Cần mở rộng cho scheduler switch. |
| `process.rs` | EXISTING, BUILD-VERIFIED | `Process` hiện chỉ có 1 instance. Cần thêm `Vec<Thread>` và quản lý tài nguyên. |
| `memory.rs` | EXISTING, BUILD-VERIFIED | `FRAME_ALLOCATOR` là `Mutex<BitmapFrameAllocator>`. Đủ để cấp phát stack/thread. |
| `pe_loader.rs` | EXISTING, BUILD-VERIFIED (PE32+) | Không bị ảnh hưởng trực tiếp, nhưng sẽ nhận lợi ích từ process isolation. |

**Giả định:**
- QEMU cung cấp PIT (Programmable Interval Timer) hoặc LAPIC timer có thể lập trình qua port I/O hoặc MMIO.
- `spin::Mutex` đã có sẵn trong `Cargo.toml` (`spin = "0.9.8"`).
- Kernel stack hiện tại dùng chung cho tất cả thread; sau này mỗi thread cần kernel stack riêng (hoặc dùng stack switching cẩn thận).

---

## 6. Tiêu chí chấp nhận (Acceptance Criteria)

Trước khi coi ADR-001 là "đã triển khai xong", phải thỏa mãn:

1. **Tạo thread:** Có thể gọi `sys_thread_create(entry_point, stack)` từ Ring 0, thread mới xuất hiện trong ready queue.
2. **Chuyển ngữ cảnh preemptive:** Timer interrupt ngắt thread đang chạy, lưu `CpuContext`, nạp `CpuContext` của thread khác, tiếp tục thực thi tại điểm dừng.
3. **Round-robin:** Ít nhất 2 thread in ra serial port theo chu kỳ (ví dụ: Thread A in "A", Thread B in "B", xen kẽ).
4. **Không treo hệ thống:** Một thread chạy vòng lặp vô hạn (`loop {}`) không làm treo toàn bộ OS — timer vẫn ngắt và các thread khác vẫn chạy.
5. **SYS_THREAD_EXIT:** Thread có thể thoát riêng lampirinci mà không ảnh hưởng thread khác trong cùng process.
6. **Process isolation:** Khi đổi process, `CR3` được reload; thread của process A không truy cập được bộ nhớ của process B (kiểm tra qua page fault nếu cố truy cập).
7. **Build thành công:** `cargo build --target x86_64-unknown-none` không lỗi, không panic khi boot QEMU.

---

## 7. Lộ trình triển khai (không thực hiện trong ADR này)

Theo `AI_RULES.md` §3.4 điểm 6: **chỉ triển khai sau khi phương án được thống nhất**. Lộ trình đề xuất (mỗi bước là một PR riêng, có test trên QEMU):

1. **Timer + IRQ:** Thêm `kernel/src/timer.rs`, lập trình PIT/LAPIC timer, đăng ký IRQ handler vào IDT.
2. **Thread struct:** Mở rộng `kernel/src/thread.rs` (struct `Thread`, `ThreadState`, `ThreadId`), thêm vào `Process`.
3. **Scheduler:** `kernel/src/scheduler.rs` (ready queue, `schedule()`, `yield_now()`), bảo vệ bằng spinlock.
4. **Context switch assembly:** Mở rộng `context.rs` để lưu/restore toàn bộ `CpuContext` và xử lý `CR3` khi đổi process.
5. **Syscall thread:** Thêm `SYS_THREAD_CREATE`, `SYS_THREAD_EXIT`, `SYS_YIELD` thực sự vào `syscall.rs`.
6. **Test đa luồng:** Tạo 2-3 thread mẫu in ra serial, xác nhận xen kẽ và không treo khi một thread vòng lặp.

---

## 8. Liên kết

- `AI_RULES.md` §3.4 (Bắt buộc trước khi thay đổi kiến trúc)
- `AI_RULES.md` §3.5 (Phân loại trạng thái kiến trúc)
- `kernel/src/process.rs`, `kernel/src/context.rs`, `kernel/src/syscall.rs`, `kernel/src/interrupts.rs`, `kernel/src/gdt.rs`, `kernel/src/memory.rs` — mã hiện tại đã audit
- `docs/ADR-002-pe32-support.md` (kế hoạch, chưa viết) — hỗ trợ PE32 sau khi ADR-001 ổn định

## 9. Audit và phạm vi được thống nhất ngày 2026-12-06

Người dùng đã đồng ý kiểm thử hai thread, cập nhật ADR và sửa việc khôi phục
thanh ghi. Không coi sự đồng ý này là phê duyệt mọi phần chưa triển khai của ADR.

### Hiện trạng và giới hạn

- **EXISTING:** PIT/IRQ0, scheduler, thread, SYS_YIELD, SYS_THREAD_CREATE/EXIT,
  CpuContext 160 byte và mẫu PE32+ tổng hợp đã có trong mã nguồn.
- **RUNTIME-VERIFIED (demo):** log QEMU trước thay đổi có chạy mẫu PE32+ và vào
  GUI. Điều đó chưa chứng minh bảo toàn thanh ghi giữa các thread.
- `switch_to_user` chỉ dựng khung IRETQ, chưa nạp 15 GPR của thread đích.
- Timer chưa phân biệt kernel/user; preempt_current chưa đổi trạng thái sang
  Ready trước schedule_next, có thể giảm budget và enqueue thêm lần nữa.
- Scheduler cập nhật current_cr3 trước khi caller so sánh, nên metadata đó
  không phản ánh CR3 đang được CPU sử dụng.
- SYS_YIELD cần giữ RBX/RBP/R12–R15/RSP và đặt RAX kết quả bằng 0. Caller-saved
  không được bảo đảm qua syscall hiện tại; RCX/R11 mang RIP/RFLAGS do SYSCALL
  ghi đè. Timer phải giữ toàn bộ 15 GPR, RSP và khung IRETQ.
- runs_left vẫn là budget demo. Kiểm thử phải tự gọi SYS_EXIT trước hết budget.
- Kiểm thử dùng một CPU. TSS RSP0 và syscall stack vẫn dùng chung; kernel không
  bị preempt. Syscall/kernel chạy lâu có thể trì hoãn thread user khác.
- PML4 sao chép nông vẫn chia sẻ bảng trang cấp dưới. CR3 khác nhau chưa chứng
  minh cách ly bộ nhớ. PE32/Win32, priority, SMP, FPU/SIMD, TLS và phục hồi lỗi
  ứng dụng nằm ngoài phạm vi sửa này.

### Các phương án và quyết định

| Phương án | Chi phí / rủi ro | Quyết định |
|---|---|---|
| Nạp đủ GPR từ CpuContext hiện có, giữ khung IRETQ và scheduler | Thay đổi assembly có giới hạn; giữ con trỏ context đến lần nạp RDI cuối cùng | Chọn |
| Thiết kế kernel stack riêng cho từng thread và đổi định dạng context | Ảnh hưởng TSS/stack/syscall, cần quyết định riêng | Hoãn |
| Cooperative-only hoặc thay execution backend | Không kiểm chứng được preemption và đổi mục tiêu kiến trúc | Không chọn trong task này |

Timer chỉ lập lịch khi ngắt Ring 3; ngắt trong Ring 0 quay lại nguyên trạng.
Enqueue thread bị preempt một lần. Đọc CR3 thực trên CPU khi quyết định reload.
Xóa yêu cầu yield cũ để syscall sau có thể trả về bình thường. Không đổi số
syscall, CPU mode, GDT/IDT hoặc mô hình paging.

### Kiểm thử và tiêu chí chấp nhận

Feature `context-self-test` chạy hai payload x86-64 tổng hợp với stack và mẫu
thanh ghi khác nhau. Thread thứ hai dùng PML4 sao chép nông hiện có để kiểm
tra reload CR3, không kiểm tra cách ly địa chỉ.

1. Mỗi thread kiểm tra đủ 15 GPR và RSP ở lần vào đầu tiên và trong vòng lặp
   qua ít nhất 16 lần PIT ngắt thực tế. Một lần gọi vector IRQ0 ở Ring 0 khi
   đã chọn thread phải giữ nguyên context user và thread đang được chọn.
2. Mỗi thread gọi SYS_YIELD 16 lần, kiểm tra RBX/RBP/R12–R15/RSP và RAX=0
   sau khi tiếp tục. SYS_GETPID xen kẽ phải trả về bình thường.
3. CR3 thực khớp thread đang chạy; cả hai thoát bằng SYS_EXIT với mã 0.
4. Sau đó GUI và PS/2 vẫn hoạt động; build mặc định vẫn chạy demo hiện có.
5. Lưu lỗi trước sửa và kết quả sau sửa trước khi nâng trạng thái phần sửa.

### Bằng chứng

**Trạng thái phần sửa: RUNTIME-VERIFIED trong QEMU, ngày 2026-12-06.**

Môi trường: Windows host, rustc 1.101.0-nightly (07e526db9 2026-10-19), target
`x86_64-unknown-none`, build dev opt-level=2, QEMU 11.1.90
(`v11.2.0-rc0-12131-gc96bb3027c-dirty`), 256 MiB RAM, VGA std, image BIOS.

- **Trước sửa:** `Logs/context_switch_smoke/before/serial.log` ghi kernel panic
  `context test FAIL: tid=0`, check index=1 (RAX). Mã cũ cũng enqueue thread 0
  thêm lần nữa và giảm budget hai lần trong cùng lần preempt.
- **Sau sửa:** `Logs/context_switch_smoke/final/serial.log` ghi PASS Ring 0 IRQ;
  thread 0 qua 18 PIT ticks, thread 1 qua 17 PIT ticks; mỗi thread hoàn tất 16
  SYS_YIELD và SYS_EXIT(0). Hai root CR3 thực đều được kích hoạt. Script còn
  xác nhận 32 lần preempt đầu luân phiên 0/1 và trừ budget đúng một lần.
- **Build mặc định:** `Logs/context_switch_smoke/default/serial.log` xác nhận
  mẫu PE32+ tổng hợp chạy và GUI/PS2 sẵn sàng.
- **GUI:** bộ `tests/ps2_smoke.py` đạt 2732 byte scan code, gồm chọn/xóa/thay
  thế văn bản, điều hướng, cuộn, lưu/mở lại và chuột. Chạy được sau boot thử
  context (log lưu ở `Logs/context_switch_smoke/feature_gui/serial.log`) và
  sau boot mặc định (`Logs/ps2_smoke/serial.log`).

Lệnh tái lập (mỗi script tự build và lấy BIOS_IMAGE từ kết quả JSON của Cargo,
kể cả build đã cache; không chọn image dựa trên thời gian sửa file):

```powershell
rtk proxy python tests/context_switch_smoke.py --label final
rtk proxy python tests/context_switch_smoke.py --normal --label default
rtk proxy python tests/ps2_smoke.py
```

Để chạy toàn bộ GUI suite sau context test, dùng
`rtk proxy python tests/ps2_smoke.py --context-self-test`.
QEMU dùng snapshot, các script chỉ kết thúc process QEMU do chúng tạo.

Phần sửa này không hoàn tất ADR-001: chưa chứng minh process isolation,
priority, khả năng chạy vô hạn không bị budget demo kết thúc, quản lý FPU/SIMD,
phục hồi lỗi Ring 3 hoặc chạy ứng dụng Windows thật. Các mục đó cần task và
tiêu chí chấp nhận riêng trước PE32/Win32.

## 10. Nhiều cửa sổ native (2026-12-06)

**RUNTIME-VERIFIED trong QEMU:** `window_manager.rs` quản lý tối đa 8 cửa sổ
My Computer, Notepad và System Log. Mỗi cửa sổ giữ trạng thái riêng; bàn phím
chỉ gửi tới cửa sổ có focus, chuột chọn cửa sổ trên cùng tại vị trí bấm.
Có thứ tự chồng cửa sổ, kéo thanh tiêu đề và taskbar để chuyển cửa sổ.

- `Ctrl+N`: mở thêm cửa sổ cùng loại; từ desktop mở My Computer.
- `Alt+Tab`: chuyển lần lượt giữa các cửa sổ.
- `Alt+F4` hoặc nút X: đóng riêng cửa sổ đang chọn.
- Mở file từ My Computer tạo Notepad riêng. Mỗi Notepad có bộ đệm độc lập;
  nếu cùng mở một file, lần lưu sau ghi nội dung sau. File bị xóa hoặc node
  bị tái sử dụng sẽ bị chặn lưu để tránh ghi đè nhầm file khác.
- File vẫn nằm trong RAM filesystem hiện có, mất khi khởi động lại.
- My Computer tự quay về Root nếu thư mục đang mở bị xóa hoặc node bị tái
  sử dụng từ cửa sổ khác; hộp thoại tạo/đổi tên cũ được hủy.

Đây là quản lý cửa sổ trong vòng lặp GUI kernel hiện có. Mỗi cửa sổ chưa phải
một process/thread Ring 3 riêng; kết quả này không nâng trạng thái các tiêu
chí scheduler, cách ly bộ nhớ hoặc tương thích Win32 ở phần trên.

Kiểm thử tự build image BIOS và chạy QEMU snapshot, 256 MiB RAM, VGA std:

```powershell
rtk proxy python tests/windows_smoke.py
rtk proxy python tests/system_log_smoke.py --normal
rtk proxy python tests/system_log_smoke.py
```

`windows_smoke.py` xác nhận thư mục và bộ đệm độc lập, chuyển focus bằng
taskbar/phím tắt, kéo cửa sổ, lưu/mở lại file, đóng từng cửa sổ, giới hạn 8,
tái sử dụng slot, chặn lưu vào file đã bị xóa/thay thế và quay về Root khi
thư mục bị xóa/tái sử dụng. Ảnh và serial log
ở `Logs/windows_smoke/`. Hai bài System Log xác nhận lọc, phân trang, theo
dõi log mới và nội dung Notepad được giữ khi đóng cửa sổ log; bằng chứng ở
`Logs/system_log_smoke/normal/` và `Logs/system_log_smoke/fixtures/`.

## 11. Menu hệ thống, nguồn máy ảo và xuất ISO (2026-12-06)

**RUNTIME-VERIFIED trong QEMU và VirtualBox 7.2.20:** nút Easy OS ở trái
taskbar mở menu My Computer, Notepad, System Log, Restart và Shutdown.
F10 hoặc phím Windows bật/tắt menu; Up/Down, Home/End, Enter và Esc dùng
để điều hướng. Taskbar vẫn giữ danh sách và focus của từng cửa sổ.

Restart/Shutdown có hộp xác nhận, mặc định chọn Hủy. Hộp này chặn nhập vào
ứng dụng bên dưới và nhắc dữ liệu RAM sẽ mất; nếu còn Notepad sửa chưa lưu
thì hiển thị thêm trạng thái đó. Hủy giữ nguyên các cửa sổ và nội dung.

Phần nguồn đọc RSDP/RSDT/XSDT/FADT/DSDT qua physical map hiện có, kiểm tra
chữ ký, độ dài và checksum; hỗ trợ `_S5_` dạng Name/Package với giá trị số
trực tiếp. Shutdown ghi PM1 control; Restart ưu tiên ACPI reset I/O và có
fallback 8042. Không thay CPU mode, paging, GDT/IDT hoặc syscall ABI.
Đây chưa phải AML interpreter đầy đủ: `_PTS`, hardware-reduced ACPI,
reset MMIO/PCI và xác nhận trên máy thật chưa được triển khai/kiểm chứng.
Firmware không hỗ trợ sẽ trả lỗi về GUI thay vì giả lập tắt bằng vòng hlt.

- QEMU BIOS ISO, 256 MiB, VGA std: menu chuột/phím, modal, giữ bộ đệm khi
  hủy, khởi động lại thật và poweroff đều đạt. PM1a `0x604`, S5 type 0;
  firmware này không có reset I/O nên dùng fallback 8042.
- VirtualBox 7.2.20, ISO, Other_64, BIOS, PAE/NX, 256 MiB, VBoxVGA:
  menu, ACPI Restart và Shutdown đều đạt. PM1a `0x4004`, S5 type 5,
  reset I/O `0x4050`. RSDP trong vùng BIOS ROM bị bỏ khỏi E820 được đọc
  từ physical map đã có. VM kiểm thử riêng không có ổ cứng và được gỡ
  đăng ký sau khi chạy; không sửa VM người dùng đang mở.
- Regression nhiều cửa sổ, System Log và 2732 byte scan code PS/2 đạt.
  Bộ parser ACPI đạt 3 test về dữ liệu hợp lệ, checksum và dữ liệu cụt.
- Bằng chứng: `Logs/system_menu_smoke/`, `Logs/virtualbox_power_smoke/`,
  `Logs/windows_smoke/`, `Logs/system_log_smoke/normal/`, `Logs/ps2_smoke/`.

`build.rs` tạo thêm ISO 9660/El Torito bằng Rust std, dùng GRUB4DOS chỉ
để nạp CD và chainload image BIOS nguyên bản. Asset, license và source
tương ứng đi kèm trong `tools/iso_boot`; ISO cũng chứa license/source.
Build offline không cần Python, xorriso hoặc tải thêm công cụ.

Mỗi build thường xuất `EasyOS v0.1.iso`, `EasyOS v0.2.iso`... vào
`D:\SOFT\ISO\Easy OS`, kể cả kernel đã cache. So sánh phiên bản bằng số,
`v0.9` tiếp theo là `v0.10`; dùng create_new để tránh ghi đè kể cả khi có
nhiều build cùng xuất. Build lỗi nếu không ghi được thư mục đích.
Quy tắc đầy đủ và biến môi trường cho kiểm thử nằm trong `AI_RULES.md`.
ISO đã được đọc bằng pycdlib độc lập, xác nhận catalog boot và payload
BIOS khớp từng byte. Test xuất file đồng thời 8 luồng giữ nguyên bản cũ;
hai lần Cargo build thực tế xác nhận kernel cache vẫn xuất hai bản liên tiếp.

```powershell
rtk proxy cargo build
rtk proxy cargo build --release
rtk proxy python tests/system_menu_smoke.py
rtk proxy python tests/virtualbox_power_smoke.py
rtk proxy python tests/build_export_smoke.py
```

Các GUI test tạo ISO trong OUT_DIR và không xuất fixture vào thư mục ISO
của người dùng. `build_export_smoke.py` mặc định kiểm tra trong Logs;
`--destination` cho phép kiểm tra thư mục xuất cụ thể khi được yêu cầu.

## 12. Minimize, Maximize và Restore (2026-12-06)

**RUNTIME-VERIFIED trong QEMU:** cả ba loại cửa sổ có nút Minimize,
Maximize/Restore và Close trên thanh tiêu đề. Minimize giữ nguyên instance
và dữ liệu, ẩn khỏi desktop và chọn cửa sổ còn hiển thị gần nhất. Taskbar
vẫn giữ nút của cửa sổ ẩn; bấm nút đó hoặc dùng Alt+Tab sẽ khôi phục focus.
Đóng cửa sổ cuối đang hiển thị không gửi bàn phím tới cửa sổ đang thu nhỏ.

Maximize dùng toàn bộ vùng desktop phía trên taskbar; Restore trả lại đúng
vị trí và kích thước trước đó. Minimize khi đang maximized giữ trạng thái
maximized khi mở lại. Notepad cập nhật vùng xuống dòng và vị trí cuộn/caret
theo kích thước mới. Bóng cửa sổ không vẽ đè taskbar khi phóng to.

`tests/window_controls_smoke.py` kiểm tra nút bằng chuột cho Explorer,
Notepad, System Log; giữ nội dung và văn bản xuống dòng, geometry, focus, taskbar/Alt+Tab và
taskbar khi ứng dụng vẽ lại. Bằng chứng ở `Logs/window_controls_smoke/`.
Regression nhiều cửa sổ đạt; ISO mới cũng boot và hoàn tất menu/ACPI
Restart/Shutdown trong VM VirtualBox kiểm thử riêng, ảnh ở
`Logs/virtualbox_power_smoke/`.

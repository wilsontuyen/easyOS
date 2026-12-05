# ADR-001: Kiến trúc đa luồng, đa nhiệm cho Easy OS

**Status:** Proposed (chưa triển khai code kernel)  
**Ngày:** 2026-12-05  
**Người quyết định:** Tuyen + Claude (thiết kế kiến trúc)  
**Áp dụng:** `kernel/` (process model, context switch, scheduler, syscall ABI, timer interrupt)

---

## 1. Context / Bối cảnh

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

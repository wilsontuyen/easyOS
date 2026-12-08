# Lộ Trình Driver Màn Hình / Card Đồ Họa Cho Easy OS (`Display` Roadmap)

Tài liệu này ghi lại hiện trạng hỗ trợ card đồ họa (GPU/framebuffer) của Easy OS và lộ trình mở rộng sau này, đối chiếu trực tiếp với kiến trúc `#![no_std]`, GUI double-buffer tĩnh và pipeline `GuiCanvas → present_rect → flush_rect` đang có trong kernel. Trạng thái phân loại theo AI_RULES.md §3.5 (`EXISTING` / `BUILD-VERIFIED` / `RUNTIME-VERIFIED` / `PLANNED`).

---

## 1. Trả Lời Nhanh

- **Mặc định khi dev/test:** QEMU `-machine pc -vga std` (xem `qemu/run.ps1`) → card **Standard VGA (Bochs DISPI)**, PCI `1234:1111`. Bootloader VBE chọn sẵn chế độ **1280×720 @ 24bpp Bgr** (theo log `Logs/kernel_*.log` gần nhất), sau đó kernel có thể đổi sang DISPI 32bpp.
- **Card đã hỗ trợ:** 4 họ card ảo + 1 nhánh máy thật: VMware SVGA II, QEMU virtio-gpu, QEMU Standard VGA, VirtualBox (cả VBoxVGA lẫn VMSVGA), và VBE/GOP máy thật (chế độ xem trước "viewport", không đổi mode thật).
- **Đường ống chọn card** (trong `display::init`, thứ tự ưu tiên): **VMware SVGA II → Bochs DISPI (QEMU/VBox) → VBE/GOP máy thật**.

---

## 2. Trạng Thái Hiện Tại (Đã Triển Khai)

Trung tâm là `kernel/src/display.rs` (khoảng 810 dòng) kết hợp `kernel/src/canvas.rs` (double-buffer vẽ GUI) và `kernel/src/framebuffer.rs` (text console khởi động).

| Họ card | PCI ID | Đường đi trong kernel | Trạng thái |
|---|---|---|---|
| **VMware SVGA II** | `15AD:0405` | Driver thuần: thanh ghi I/O (`BAR0`), LFB 32bpp trong `BAR1`, command FIFO trong `BAR2` (map MMIO riêng), negotiate ID `0x9000002/1/0`, đẩy dirty-rect bằng `SVGA_CMD_UPDATE` | `RUNTIME-VERIFIED` |
| **QEMU virtio-gpu** | `1AF4:1050` | `kernel/src/virtio_gpu.rs` — virtio 1.0 modern (cap common+notify trên BAR 64-bit), backing scatter-gather tĩnh, `TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH` per dirty-rect, đổi mode = tạo resource mới + `SET_SCANOUT` | `RUNTIME-VERIFIED` (`tests/virtio_gpu_smoke.py`) |
| **QEMU Standard VGA** | `1234:1111` | Cổng Bochs DISPI `0x1CE/0x1CF`, kiểm tra version `0xB0C0–0xB0C5`, mở rộng mapping LFB theo thanh ghi VIDEO_MEMORY_64K | `RUNTIME-VERIFIED` (QEMU `-vga std`) |
| **VirtualBox VBoxVGA** | `80EE:BEEF` | DISPI + riêng biệt: thanh ghi `0xA` là số monitor (không phải VRAM); đọc VRAM qua interface CFG `VBE_DISPI_CFG_ID_VRAM_SIZE`, version `0xBE00–0xBE03` | `RUNTIME-VERIFIED` (`tests/virtualbox_display_smoke.py`) |
| **Máy thật (Intel/AMD/NVIDIA)** | — | Fallback: LFB VBE do bootloader cấp; **không đổi mode thật** — chỉ cho phép viewport con nằm gọn trong mode boot (24bpp/32bpp, hỗ trợ stride đệm phần cứng) | `BUILD-VERIFIED` (chưa có bằng chứng runtime trên máy thật trong `Logs/`) |

### 2.1. Đường ống hiển thị hiện tại

1. **Boot:** bootloader 0.11.7 (BIOS-only) tự chọn một VBE mode và trả `BootInfo.framebuffer`. `BOOTLOADER_CONFIG` (`kernel/src/main.rs`) không cấu hình resolution — dùng mặc định của bootloader.
2. **`display::init()`** chạy rất sớm trong `kernel_main`, **trước khi page table của process được clone**: quét PCI theo vendor:device cố định, xác nhận LFB do bootloader map trỏ đúng vào BAR của card, mở rộng mapping trong VGA BAR, map FIFO VMware vào `0xffff_c000_0300_0000`, rồi chuyển VMware SVGA II sang LFB 32bpp native.
3. **GUI:** `GuiCanvas` vẽ vào `BACK_BUFFER` (`static [u8; 2560×1440×4]` ≈ 26,5 MB trong `.bss` — cap `MAX_BUFFER_SIZE`), `present_rect()` copy vùng lỗi sang VRAM, `flush_rect()` đẩy `SVGA_CMD_UPDATE` nếu đang trên VMware (no-op trên card khác — ghi LFB là hiển thị ngay).
4. **Đổi mode:** `display::set_mode()` — ghi thanh ghi DISPI hoặc thanh ghi SVGA, **validate + rollback** nếu card từ chối (mẫu an toàn đã có sẵn), sau đó `GuiCanvas` cập nhật `info` (width/height/stride/bpp/format).
5. **Lưu mode:** độ phân giải người dùng chọn được ghi vào 2 sector dự phòng kiểu luân phiên trên volume FAT32 Easy OS (magic `EASYCFG1`, CRC32, chọn slot theo sequence lớn hơn) — `load_saved_mode()` khôi phục lúc GUI khởi động; `flush_pending_mode()` ghi nợ khi thoát (được gọi từ `drive_manager.rs:413` và `installer_gui.rs:824`).

### 2.2. Giới hạn đã biết của hiện trạng

1. **Không quét PCI theo class 0x03:** `display::init` tìm card bằng `pci::find(vendor, device)` cứng; card ảo ngoài danh sách sẽ rơi nhánh máy thật một cách âm thầm (chỉ có log serial `[DISPLAY] native VBE/GOP ...`).
2. **Không tăng tốc 2D:** mọi fill/copy của window manager đều là CPU ghi `BACK_BUFFER` + memcpy sang VRAM. VMware chỉ tận dụng `SVGA_CMD_UPDATE` (thông báo dirty-rect, không phải blit).
3. **Máy thật không đổi mode thật:** VBE chỉ gọi được từ real mode; kernel 64-bit không gọi lại BIOS được → chỉ "viewport" ≤ mode boot. GOP (UEFI) thì bootloader 0.11 chưa hỗ trợ UEFI.
4. **Không EDID / vblank / vsync:** không biết mode ưu tiên của monitor; trên máy thật có thể tearing khi present.
5. **Cap buffer 2560×1440×4:** 4K 32bpp (≈ 33 MB) vượt `MAX_BUFFER_SIZE` — cần quyết định riêng nếu muốn 4K.
6. **Preset cứng:** `DISPLAY_PRESETS` (`window_manager.rs:25`) có 7 mức, lớn nhất 1920×1080; còn `decode_config`/`save_mode` cho phép tới 1920×1200. Capability tối đa của card (VD `SVGA_REG_MAX_WIDTH`) đã được đọc nhưng chưa dùng để sinh preset động.

---

## 3. Thứ Tự Ưu Tiên Triển Khai (`PLANNED`)

Sắp theo tỷ lệ (giá trị thực tế) / (chi phí code & rủi ro), dựa trên nền đã có:

### P1 — QEMU virtio-gpu (`1AF4:1050` modern) — ✅ HOÀN TẤT (`RUNTIME-VERIFIED`)

Đã triển khai trong `kernel/src/virtio_gpu.rs` + `tests/virtio_gpu_smoke.py` (bỏ nhánh legacy `1AF4:0050` — QEMU mặc định chỉ ra modern). Những điều đã học được, cần nhớ khi đụng virtio sau này:

1. **Bắt buộc ghi lại `queue_size`** sau khi đọc (dù spec hiện đại coi là của device): QEMU chỉ commit ring trong lệnh `queue_enable` bằng đúng số driver đã ghi — không ghi là ring không bao giờ hoạt động.
2. **Descriptor cuối của chuỗi không được mang cờ `NEXT`** — ngược lại QEMU theo `next=0` quay về desc 0, báo lỗi vòng lặp và set `NEEDS_RESET` (broken) mà không có used element.
3. **Mã response theo spec thật:** `OK_NODATA = 0x1100`, `OK_DISPLAY_INFO = 0x1101` (dễ nhớ nhầm ngược).
4. **Response `GET_DISPLAY_INFO` của QEMU 11 không có trường `num_scanouts`** như spec — `pmode[]` nằm ngay sau header 24 byte; đếm scanout qua cờ `enabled`.
5. **`.bss` của kernel KHÔNG liên tục vật lý** (bootloader cấp từng trang khi map bss) — backing buffer phải mô tả bằng scatter-gather trong `ATTACH_BACKING` (gộp các trang vật lý liền kề thành run, hiện ~8 run / 3600 trang).
6. **Đọc `used.idx` trong vòng polling phải volatile** — nếu không compiler cache giá trị vào thanh ghi, vòng chờ không bao giờ thấy DMA cập nhật.
7. Doorbell notify của QEMU: ghi **u16 = số queue** tại `cap_offset + queue_notify_off * notify_off_multiplier` (multiplier = 4 với mem-notify); giá trị ghi bị bỏ qua, quyết định bởi địa chỉ.
8. Boot vẫn cần `-vga std` (bootloader VBE); QEMU sẽ hiện 2 cửa sổ output — std VGA (chữ boot) và virtio-gpu (GUI).

### P2 — VirtualBox VMSVGA — ✅ HOÀN TẤT (`RUNTIME-VERIFIED`)

Kết quả thực tế đảo ngược giả định ban đầu của tài liệu này:

1. **VMSVGA KHÔNG có PCI ID riêng `80EE:CAFE`** — đó là thiết bị *Guest Service* của VBox (shared folders/HGCM, class `0x0880`). **VMSVGA mạo danh đúng `15AD:0405` (VMware SVGA II)** nên driver `init_vmware` sẵn có tự động bao phủ, không cần viết driver mới.
2. Driver đã verify trên VBox 7.2.20: negotiate `id=0x90000002`, `caps=0x8df682e2`, VRAM 35 MiB, I/O base `0xd010` (VBox gán khác VMware Workstation), FIFO hoạt động, dirty-rect update OK.
3. `virtualbox_display_smoke.py` giờ nhận `--controller {vboxvga,vmsvga}`; **cả hai controller pass đủ 7 preset 640×480 → 1920×1080** (screendump VBox đúng kích thước từng mode).
4. Bài học: thông tin từ nguồn thứ hai về PCI ID của card ảo cần kiểm chứng bằng probe PCI config thật trong VM trước khi viết code.

Trạng thái card VirtualBox sau P2: VBoxVGA (DISPI) `RUNTIME-VERIFIED`, VMSVGA (VMware-compat) `RUNTIME-VERIFIED`.

### P3 — Tăng tốc present path — ✅ HOÀN TẤT (điều chỉnh phạm vi theo phân tích §3.4)

**Kết luận sau khi đối chiếu mã render thật:** premise ban đầu (offload `SVGA_CMD_RECT_FILL`/`RECT_COPY`) **không áp dụng được** cho pipeline này, vì:

1. **`RECT_FILL` cần màu đồng nhất cho cả vùng**, nhưng nền desktop là **gradient** (fill từng dòng khác màu) — 1080 lệnh fill thua CPU fill; còn window/taskbar fill nằm giữa back_buf, fill thẳng vào VRAM sẽ phá mô hình double-buffer (back_buf lệch VRAM → present sau đó vẽ đè nội dung cũ).
2. **`RECT_COPY` chỉ copy trong nội bộ framebuffer** (nguồn phải nằm ở VRAM), trong khi nội dung mới luôn nằm ở `back_buf` (RAM thường) — không có lệnh nào của SVGA II 2D copy từ RAM guest vào VRAM (đó là virtio `TRANSFER_TO_HOST_2D`, đã dùng ở P1).
3. Drag cửa sổ **không** gây full repaint như nghi ngờ — `render_scene` đã trả đúng dirty rect của cửa sổ; full repaint chỉ khi mở menu/dialog/đổi mode.

**Đã triển khai thay thế (đo được bằng `_rdtsc`, A/B trên QEMU std VGA 1280×720):**

1. `canvas.present_rect` — **fast path copy cả khối** khi rect phủ trọn dòng và `stride == width` (đúng cho mọi preset hiện có): toàn khối `copy_from_slice` thay vì lặp 720/1080 dòng kèm tính toán byte mỗi dòng. **20.07M → 18.44M cycles / 10 lần present (~8%)**; phần còn lại là memcpy thuần.
2. `main.rs` — **bỏ present trùng lặp**: khi scene present full màn hình, các present con trỏ cũ/mới (nằm trong scene rect) bị bỏ qua — giảm 2 copy + 2 flush mỗi frame full.

Con đường tăng tốc thực sự tiếp theo (nếu cần) là giảm **tần suất** full-scene present (per-window dirty list trong window_manager), không phải lệnh card.

### P4 — Preset động + giới hạn card

- Đọc `SVGA_REG_MAX_WIDTH/HEIGHT` (VMware), `VBE_DISPI_VIRT_*` (DISPI) để sinh danh sách độ phân giải hợp lệ thay vì `DISPLAY_PRESETS` cứng; mở `decode_config` cho tới 2560×1440 khi buffer cho phép.

### P5 — Máy thật (dài hạn, cần ADR riêng)

- **Ngắn hạn:** giữ mô hình viewport (an toàn, đã chạy); bổ sung test smoke tự động cho nhánh máy thật để nâng trạng thái khỏi `BUILD-VERIFIED`.
- **Dài hạn:** UEFI + GOP cho phép chọn mode lúc boot (bootloader 0.11 chỉ BIOS — cần đổi bootloader, ảnh hưởng kiến trúc → lập ADR theo §3.4 trước khi làm). KMS kiểu Linux (set mode 64-bit trực tiếp lên Intel/AMD) không khả thi trong phạm vi hiện tại.

---

## 4. Ràng Buộc Kỹ Thuật Khi Viết Driver Màn Hình Mới

1. **Không cấp phát động:** buffer DMA/queue đặt trong `static` căn lề `#[repr(C, align(4096))]`; vật lý phải liên tục (contiguous).
2. **Khung MMIO ảo riêng:** cấp phát theo bảng hiện có — `ahci` = `0xffff_c000_0000_0000`, `xhci` = `+0x0100_0000`, `realtek` = `+0x0200_0000`, `vmware_svga` = `+0x0300_0000`, `virtio_gpu` = `+0x0400_0000` → **ô trống kế tiếp: `0xffff_c000_0500_0000`**; `intel` (mạng) đã dùng `0xffff_c002_0000_0000`.
3. **Init đúng thời điểm:** mọi mapping page table phải làm trong `display::init` (trước khi page table process được clone) — driver mới không được map MMIO lúc GUI đã chạy.
4. **Polling, không khóa GUI:** không bật PCI interrupt ở giai đoạn đầu; vòng FIFO/queue phải có giới hạn spin + thoát an toàn (mẫu `flush_rect` hiện tại: 100 000 spin rồi bỏ lượt).
5. **Validate + rollback khi đổi mode:** đọc lại thanh ghi sau khi ghi; nếu card từ chối → khôi phục mode cũ và trả `Err` (mẫu `set_mode_vmware`).
6. **BAR đúng chuẩn:** kiểm tra `bar & 1 == 0` (memory BAR) và loại 32/64-bit; không BAR-probe lại địa chỉ.
7. **Present theo dirty-rect:** mọi flush đi qua `display::flush_rect`; driver mới không tự ghi ngoài vùng đã map (`canvas.active_len`).

---

## 5. Tiêu Chí Chấp Nhận Theo Từng Giai Đoạn

| Giai đoạn | Tiêu chí chấp nhận |
|---|---|
| **P1 virtio-gpu** | ✅ Đạt: `tests/virtio_gpu_smoke.py` PASS — boot `-vga std -device virtio-gpu-pci` → log `[DISPLAY] adapter=virtio-gpu`, desktop render qua control queue (screendump console virtio), đổi 800×600 thành công qua UI |
| **P2 VMSVGA** | ✅ Đạt: `virtualbox_display_smoke.py` pass 7/7 preset trên **cả** VBoxVGA lẫn VMSVGA (`--controller`); dirty-rect update hoạt động (screendump VBox sau mỗi mode đúng nội dung desktop) |
| **P3 2D accel** | ✅ Đạt (phạm vi điều chỉnh): A/B `_rdtsc` present_rect 20.07M → 18.44M cycles/10 lần (720p); skip present con trỏ khi full-scene; mọi smoke test hiển thị vẫn PASS |
| **P4 preset động** | Danh sách preset trong hộp thoại cài đặt phản ánh đúng giới hạn của card; lưu/khôi phục mode vẫn CRC-ok |
| **P5 máy thật** | Có log runtime từ máy thật thật; hoặc ADR UEFI/GOP được duyệt trước khi đụng bootloader |

---

## 6. Tài Liệu / Mã Liên Quan

- `kernel/src/display.rs` — toàn bộ logic detect/init/set-mode/flush; `canvas_vram()` chọn backing virtio hoặc LFB bootloader.
- `kernel/src/virtio_gpu.rs` — driver virtio-gpu (P1).
- `kernel/src/canvas.rs` — `GuiCanvas`, `MAX_BUFFER_SIZE`, `BACK_BUFFER`, `present_rect`/`present_full`.
- `kernel/src/framebuffer.rs` — text console trước GUI.
- `kernel/src/window_manager.rs:25` — `DISPLAY_PRESETS`, hộp thoại "Cài đặt màn hình".
- `kernel/src/main.rs` — `display::init()` gọi trong `kernel_main`; `run_gui()` dựng `GuiCanvas` và khôi phục mode đã lưu.
- `qemu/run.ps1` — cấu hình QEMU test (`-machine pc`, `-vga std`).
- `tests/virtio_gpu_smoke.py`, `tests/display_properties_smoke.py`, `tests/virtualbox_display_smoke.py` — smoke test hiển thị.
- `tools/probe_virtio_status.py` — soi trạng thái queue virtio-gpu qua QMP khi debug.
- `docs/NETWORK_DRIVERS_ROADMAP.md` — quy ước MMIO window và mẫu roadmap này.

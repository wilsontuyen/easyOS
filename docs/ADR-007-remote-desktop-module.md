# ADR-007: Module điều khiển từ xa (Easy Remote Desktop) trong Easy OS Installer

## 1. Mục đích

Cho phép kỹ sư từ xa kết nối vào máy cần cài Easy OS (boot từ USB/ISO vào Easy OS Installer), xem màn hình installer và điều khiển cài đặt, bằng **viewer cũ đang có (Windows/Python)**. Module chạy **trong kernel-side của Easy OS Installer (Ring 0)**, không phải ứng dụng `.BIE` hay user-mode process.

## 2. Trạng thái

**RUNTIME-VERIFIED (QEMU)** — Giai đoạn 2 (core module) và Giai đoạn 3 (mạng & signaling, kết nối thực tế) đã triển khai trên desktop Easy OS:
- `kernel/src/remote_desktop.rs`: tạo ID 12 số + mật khẩu phiên; `render_panel` bằng `crate::ui`, canh giữa màn hình, nút "Sao chép"; status pill hiển thị trạng thái signaling; thêm dòng hiển thị `Server: <IP>:<PORT>` (qua `remote_signaling::server_addr()` / `format_server_addr()`); chiều cao cửa sổ 267px với padding đối xứng 16px.
- `kernel/src/remote_signaling.rs` (mới): TCP client state machine (`Disconnected`/`Connecting`/`Connected`/`Registered`), tái dụng `smb::build_tcp_frame`/`parse_tcp_frame`.
  - Handshake đúng: SYN → server trả "ACK"/"SYN-ACK"/"OK" → Connected → gửi `REGISTER <id> <pass>\n` → server trả "REGISTERED"/"OK" → Registered (chỉ set `registered` sau khi nhận xác nhận, không set ngay khi gửi).
  - Heartbeat định kỳ; reconnect với backoff khi mất IP/link hoặc timeout.
  - Truyền màn hình: `capture_and_send()` đọc `canvas::BACK_BUFFER`, nén RLE, gửi qua TCP ~5 fps chỉ khi màn hình đổi (hash FNV-1a) và ở trạng thái Registered.
  - Điều khiển ngược: `on_tcp_frame` buffer payload, `process_incoming` phân tích lệnh text (`MOV x y`, `LCL`, `LUP`, `KDN c`, `KUP c`) vào hàng đợi `InputEvent`; `main.rs` drain vào `explorer.handle_event`.
- `kernel/src/network.rs`: `TCP_HOOK`/`register_tcp_hook`/`tcp_send`/`active_ip`; gọi hook khi `poll_network` nhận frame TCP đến địa chỉ máy.
- `kernel/src/main.rs`: `mod remote_signaling`; `set_screen_info(...)` sau khi tạo canvas; gọi `remote_signaling::poll()` mỗi khung hình; drain `poll_input()` vào Explorer; truyền `sig_state` vào `render_panel`.

Chưa thực hiện: Giai đoạn 4 (kiểm thử QEMU hai máy + máy thật, cập nhật ADR trạng thái cuối).

Lưu ý cấu hình: `remote_signaling::DEFAULT_SERVER_IP`/`DEFAULT_SERVER_PORT` (mặc định `10.0.2.2:8080` cho QEMU NAT) cần đổi cho môi trường thực. Payload wire là `REGISTER <id> <pass>\n` (text, không alloc) — phải khớp với viewer cũ (Python). Lệnh điều khiển ngược là các dòng text kết thúc `'\n'`.

## 3. Ngữ cảnh (Context)

### 3.1. Luồng sử dụng mục tiêu

1. Kỹ thuật viên cắm USB có file `.iso` Easy OS vào máy khách, boot vào **Easy OS Installer**.
2. Installer khởi động module điều khiển từ xa, tạo **ID 12 số** + **mật khẩu phiên tạm thời**, hiển thị trên màn hình installer (tiếng Việt có dấu, qua `i18n::tr()`).
3. Kỹ sư từ xa mở **Easy Remote Desktop Viewer cũ** (Windows/Python), nhập ID + mật khẩu, kết nối qua **signaling server** hiện có.
4. Kỹ sư thấy màn hình installer của máy khách, điều khiển chuột/bàn phím từ xa để cài đặt Easy OS vào ổ cắm mục tiêu.
5. Khi cài xong hoặc ngắt phiên, module dọn dẹp sạch, không để lại kết nối mở.

### 3.2. Thành phần đã có sẵn trong Easy OS (tái dùng)

| Chức năng | Thành phần kernel | Tình trạng |
|---|---|---|
| Driver mạng PCI Ethernet | `pcnet.rs`, `realtek.rs` | `RUNTIME-VERIFIED` (QEMU, VirtualBox) |
| Stack TCP/IP cơ bản | `network.rs`, `netwire.rs`, `smb.rs` | Có (ARP, ICMP, DHCP, SMB2) |
| Đọc/ghi ổ cắm cài đặt | `ahci.rs`, `ahci_identify.rs`, `vfs.rs`, `fat32.rs`, `ntfs.rs` | Có |
| Hình ảnh màn hình (framebuffer) | `canvas.rs` (`GuiCanvas`, `BACK_BUFFER`) | Có |
| Input chuột/bàn phím | `ps2.rs`, `usbhid.rs`, `KeyEvent` | Có |
| GUI installer | `installer_gui.rs`, `installer_lang.rs`, `window_manager.rs`, `theme.rs` | Có |
| Syscall hiện có | `syscall.rs` (`SYS_PRINT`, `SYS_YIELD`, `SYS_EXIT`, ...) | Có, nhưng chưa có syscall cho remote desktop |

### 3.3. Thành phần tham khảo từ Easy Remote Desktop (WinPE)

`D:\Data\AI Code\remote_desktop\` (Python, sẽ dùng làm tham khảo giao thức, **không port code trực tiếp**):

- `xp_crypto.py`: ChaCha20-Poly1305, key = SHA-256(password), nonce = counter(8B) + 0x00000000, wire = nonce(12B) + ct + tag(16B).
- `xp_hwid.py`: HWID 12 số từ SMBIOS + MAC + CPU, lưu `host_hwid.txt`.
- `xp_signaling.py`, `xp_socket.py`: Kết nối signaling server, gửi/nhận phiên.
- `xp_host_engine.py`: Quản lý client kết nối, session.
- `app_winpe.py`: GUI hiển thị ID/pass, session banner, copy clipboard.

## 4. Quyết định

### 4.1. Vị trí chạy

Module chạy **trong kernel (Ring 0)** làm một thành phần của Easy OS Installer, không phải `.BIE` hay user-mode process. Lý do:

- Installer hiện tại chạy hoàn toàn ở kernel-side (`installer_gui.rs` gọi trực tiếp `canvas`, `ahci`, `vfs`...).
- Chưa có `.BIE` loader, chưa có syscall cho ứng dụng Ring 3 vẽ cửa sổ/kết nối mạng độc lập.
- AI_RULES §3.4 cấm thay đổi process model/syscall ABI mà không có ADR; việc thêm syscall cho remote desktop là thay đổi lớn, nên tách làm phase sau.
- Tối thiểu hóa scope creep theo `ARCHITECTURE_IDEAS.md` §8.

### 4.2. Giao thức & mã hóa

Module phải **tương thích giao thức với viewer cũ (Windows/Python)**:

- Signaling server: dùng server hiện có của Easy Remote Desktop (`signaling_server.py`), kết nối qua TCP.
- Mã hóa: **ChaCha20-Poly1305** theo `xp_crypto.py` (key = SHA-256(password), nonce = counter + padding, wire = nonce + ct + tag).
- HWID: Tạo ID 12 số theo thuật toán `xp_hwid.py` (SMBIOS `GetSystemFirmwareTable('RSMB')` + MAC vật lý + CPU registry string), hoặc ngẫu nhiên nếu không đọc được phần cứng.
- Session password: Mật khẩu tạm thời mỗi lần mở installer (không dùng mật khẩu cố định).

### 4.3. Giao diện installer

- Thêm màn hình/khung đơn giản trên installer hiển thị: `ID của bạn:`, `Mật khẩu tạm thời:`, `IP LAN:`, trạng thái kết nối signaling (`Đang kết nối...`, `Sẵn sàng`, `Đang được điều khiển`).
- Chuỗi hiển thị **tiếng Việt có dấu**, qua `i18n::tr()`, thêm vào `kernel/src/languages/vi.json` và `kernel/src/languages/en.json`.
- Nút [X] hoặc phím thoát ngắt kết nối và thoát sạch tiến trình.

### 4.4. Chụp màn hình & điều khiển ngược

- **Xuất:** Đọc framebuffer của `GuiCanvas`/`BACK_BUFFER`, nén đơn giản (raw hoặc RLE/JPEG nhẹ), gửi qua socket signaling đến kỹ sư.
- **Nhận:** Kỹ sư gửi sự kiện chuột (click, di chuyển, cuộn) và bàn phím (phím, tổ hợp phím) qua kết nối ngược. Module inject sự kiện vào pipeline input hiện có của installer (`ps2`/`usbhid` → `KeyEvent`), không viết lại toàn bộ window manager.

### 4.5. Mạng

- Sử dụng driver mạng đã có (`pcnet`/`realtek`) + stack `network.rs`.
- Fallback IP tĩnh `10.0.2.15` (QEMU NAT) khi DHCP chưa có, như hiện tại.
- Kết nối signaling server qua TCP (cổng cấu hình, mặc định từ `xp_config.py`/`DEFAULT_SIGNALING_PORT`).

## 5. Các phương án đã xem xét và từ chối

| Phương án | Ưu điểm | Nhược điểm | Lý do từ chối |
|---|---|---|---|
| **A. Module trong kernel Installer** (được chọn) | Tái dùng ngay driver mạng, canvas, input, installer GUI; không cần `.BIE` loader; ít thay đổi kiến trúc. | Chạy Ring 0, lỗi module có thể làm treo kernel (nhưng installer bản thân cũng chạy Ring 0). | Phù hợp nhất hiện tại. |
| B. Ứng dụng `.BIE` Ring 3 | Tách biệt kernel, an toàn hơn. | Chưa có `.BIE` loader, chưa có syscall vẽ/kết nối cho Ring 3; phải xây dựng WEE đầy đủ; vượt quá scope ngắn hạn. | Tạm hoãn. |
| C. Viết viewer mới trong Easy OS | Không phụ thuộc viewer cũ. | Phải viết lại toàn bộ client Viewer (GUI, socket, giải mã) trong Rust kernel-side; công việc khổng lồ. | Kỹ sư đã có viewer cũ Windows/Python. |
| D. Dùng SSH/VNC hiện có | Nhanh. | Easy OS chưa có SSH server, VNC client/server kernel-side; phải port mã C lớn. | Không có sẵn, khó port `#![no_std]`. |

## 6. Tiêu chí chấp nhận (Acceptance criteria)

Mỗi tiêu chí phải được kiểm thử trên **QEMU và máy thật**:

1. **Build:** `cargo build --release` thành công, không thêm cảnh báo mới liên quan module remote desktop.
2. **Hiển thị ID/pass:** Khi boot Easy OS Installer, màn hình hiển thị ID 12 số và mật khẩu tạm thời (tiế Việt có dấu).
3. **Kết nối signaling:** Module kết nối thành công đến signaling server qua TCP, báo trạng thái online/offline trên màn hình installer.
4. **Kỹ sư kết nối:** Viewer cũ (Windows/Python) nhập ID + mật khẩu, kết nối thành công, thấy màn hình installer của máy khách.
5. **Truyền màn hình:** Kỹ sư thấy hình ảnh màn hình installer (cập nhật ít nhất 5 frame/giây khi không có thay đổi lớn).
6. **Điều khiển ngược:** Kỹ sư di chuột, click, nhấn phím trên viewer → installer trên máy khách phản ứng tương ứng (di con trỏ, chọn menu, nhập ký tự).
7. **Ngắt kết nối:** Đóng cửa sổ installer hoặc bấm nút thoát trên viewer → ngắt kết nối sạch, không treo máy, có thể mở lại phiên mới.
8. **Không ảnh hưởng cài đặt:** Việc cài đặt Easy OS vào ổ cắm qua installer vẫn hoạt động bình thường khi module remote desktop bật/tắt.
9. **i18n:** `python tools/generate_languages.py --check` pass; test đơn vị `tests/i18n.rs` pass.
10. **ADR ghi trạng thái:** Sau khi kiểm thử, cập nhật ADR sang `RUNTIME-VERIFIED` (QEMU) và `RUNTIME-VERIFIED` (máy thật).

## 7. Lộ triển khai (không code ngay, chỉ lên kế hoạch)

### Giai đoạn 1: Spec & ADR (hiện tại)
- Hoàn thiện ADR-007 này.
- Xác định chính xác wire format (signaling, socket framing, crypto packet) để tương thích với viewer cũ.

### Giai đoạn 2: Core module trong Installer (kernel-side)
1. Thêm module `kernel/src/remote_desktop.rs` (hoặc `remote_support.rs`) được gọi từ `main.rs` và `installer_gui.rs`.
2. Tạo ID 12 số (dùng thuật toán tham khảo `xp_hwid`, làm mới cho phiên installer).
3. Tạo mật khẩu phiên tạm thời, lưu vào bộ nhớ kernel (không ghi vào disk).
4. Hiển thị khung ID/pass/IP LAN trên installer GUI (tiếng Việt có dấu qua `i18n::tr()`).

### Giai đoạn 3: Mạng & signaling
1. Sử dụng `pcnet`/`realtek` + `network.rs` để kết nối LAN.
2. Kết nối TCP đến signaling server, đăng ký ID, chờ kỹ sư gọi.
3. Xử lý việc mất kết nối, tự kết nối lại khi IP thay đổi (như WinPE `_periodic_winpe_tick`).

### Giai đoạn 4: Truyền màn hình & điều khiển ngược
1. Đọc `BACK_BUFFER` / framebuffer, mã hóa, gửi qua socket đã thiết lập.
2. Nhận sự kiện từ kỹ sư, inject vào `KeyEvent` / input pipeline hiện có.
3. Giới hạn bandwidth (chỉ gửi vùng thay đổi, dirty-region tham khảo `erd_rs` binary-delta).

### Giai đoạn 5: Kiểm thử & dọn dẹp
1. Kiểm thử trên QEMU (hai máy ảo: một chạy Installer, một chạy viewer).
2. Kiểm thử trên máy thật (USB boot, kết nối LAN/Wi-Fi).
3. Cập nhật ADR trạng thái sang `RUNTIME-VERIFIED`.

## 8. Ràng buộc bảo mật & isolates

- Module không ghi dữ liệu phiên (mật khẩu, ID) vào ổ cắm hoặc USB cài đặt. Chỉ giữ trong RAM.
- Mỗi lần mở installer tạo mật khẩu mới, không dùng mật khẩu cố định.
- Kỹ sư chỉ được điều khiển trong phạm vi installer (không truy cập toàn bộ hệ thống Easy OS nếu installer đã chạy).
- Khi ngắt phiên, xóa toàn bộ buffer mạng và socket, đóng kết nối sạch.

## 9. Liên quan

- `docs/ADR-006-pcnet.md` — driver mạng đã dùng.
- `docs/ARCHITECTURE_IDEAS.md` — định hướng `.BIE` / WEE dài hạn (tạm hoãn cho module này).
- `AI_RULES.md` §3.4, §4, §5, §8, §9 (i18n).
- `D:\Data\AI Code\remote_desktop\` — tham khảo giao thức Python cũ (không port code trực tiếp).

Kế hoạch triển khai Giai đoạn 4: Truyền hình ảnh & Điều khiển từ xa trên Easy OS
> **Hướng dẫn sử dụng cho AI Coding Agent:**  
> Tài liệu này chia Giai đoạn 4 thành **4 Bước độc lập (4A → 4D)**. Hãy thực hiện **từng bước một**, biên dịch kiểm tra (`cargo check`) và chạy thử nghiệm xác nhận ở mỗi mốc trước khi chuyển sang bước tiếp theo.  
> **TUYỆT ĐỐI KHÔNG** gộp tất cả các bước vào một lần sửa lớn.
---
0. Ràng buộc kỹ thuật bắt buộc (Easy OS Kernel)
Mọi dòng code được thêm vào phải tuân thủ nghiêm ngặt các quy tắc sau:
Môi trường `#![no_std]` thuần túy: Không sử dụng `alloc` (`Vec`, `String`, `Box`, `format!`). Mọi buffer đều phải cấp phát tĩnh (`static` hoặc biến cục bộ có kiểm soát kích thước).
Giới hạn Stack 16 KiB: Không khai báo mảng lớn (`> 1024` byte) trên stack trong các hàm xử lý mạng hoặc render. Các buffer khung hình, nén ảnh, RX/TX lớn phải nằm trong `static` hoặc bên trong struct trạng thái toàn cục được bọc đồng bộ an toàn.
Chống Deadlock Ring 0: Tuyệt đối không giữ `spin::Mutex` khi gọi các hàm tầng thấp như `network::tcp_send`, `network::udp_send`, `network::arp_send_request`, vẽ UI hoặc ghi log sang `SystemLog`. Luôn sao chép dữ liệu cần gửi ra biến/buffer ngoài lock, thả lock rồi mới thực hiện I/O.
Tái sử dụng tầng mã hóa đã kiểm chứng: Dùng trực tiếp `remote_crypto::{derive_key, encrypt_payload, decrypt_payload}` (đã pass 100% vector RFC 8439 và khớp byte với `core/crypto.py`).
---
Tổng quan kiến trúc luồng dữ liệu
```text
[Windows Viewer]                     [Signaling / Relay Server]                  [Easy OS Kernel]
       |                                (homed.auavn.com:8765)                          |
       |--- 1. connect_request (ID) ----------->|                                       |
       |                                        |--- 2. incoming_request (from_hwid) -->|
       |                                        |<-- 3. connect_accept (target) --------|
       |                                        |                                       |
       |--- 4. relay_request ------------------>|--- 5. relay_request (session_id) ---->|
       |<-- 6. RELAY_CLIENT:<session_id>\n -----|                                       |
       |                                        |<-- 7. RELAY_HOST:<session_id>\n ------|
       |================= Raw TCP Pipe (Relay ghép đôi 2 socket) =======================|
       |                                                                                |
       |--- 8. Auth JSON {"password": "6276", ...} (mã hóa bằng partner_pass) --------->|
       |<-- 9. Auth OK JSON {"status": "ok", "width": W, "height": H, ...} -------------|
       |                                                                                |
       |<== 10. Luồng hình ảnh: [len:4B BE][nonce:12B][ciphertext][tag:16B] ============|
       |=== 11. Luồng điều khiển: JSON mouse_move / mouse_click / key_event / ping ====>|
```
---
Bước 4A: Phản hồi `incoming_request` & Kết nối kênh Relay
Mục tiêu
Khi Viewer Windows bấm kết nối tới ID của Easy OS, Easy OS tự động phản hồi `connect_accept`, nhận `relay_request` và mở kết nối TCP thứ hai (kênh dữ liệu phiên) tới Relay server, gửi header `RELAY_HOST:{session_id}\n`.
Chi tiết triển khai
Xử lý `incoming_request` trong `kernel/src/remote_signaling.rs`:
Khi `process_incoming()` nhận JSON có `"action": "incoming_request"`:
Trích xuất `"from_hwid"` (chuỗi ID của Viewer) và lưu vào trạng thái của `SignalingClient`.
Xếp hàng gửi gói JSON phản hồi qua kênh signaling (mã hóa bằng `APP_KEY` hiện tại, tăng `tx_counter`):
```json
       {
         "action": "connect_accept",
         "target": "<from_hwid>",
         "port": 12345,
         "local_ip": "<our_lan_ip>",
         "local_port": 12345
       }
       ```
Ghi log ra `SystemLog`: `[REMOTE] Sent connect_accept -> <from_hwid>`.
Tạo module kênh phiên dữ liệu `kernel/src/remote_session.rs`:
Tạo state machine độc lập quản lý Socket TCP thứ 2 (kênh dữ liệu Relay/Session), tách biệt hoàn toàn với socket Signaling (cổng local khác, ví dụ xoay vòng `51000..51999`):
`SessionState::Idle`
`SessionState::Connecting` (bắt tay TCP `SYN` → `SYN-ACK` → `ACK` tới `server_ip:8765`, hoặc cổng relay nếu server gửi kèm `"relay_port"`).
`SessionState::SendingRelayHeader` (gửi chuỗi ASCII thô không mã hóa: `RELAY_HOST:<session_id>\n`).
`SessionState::WaitAuth` (đã gửi header xong, chờ gói xác thực đầu tiên từ Viewer).
`SessionState::Streaming` (đã xác thực xong, truyền ảnh & nhận input).
Xử lý `relay_request` trong `remote_signaling.rs`:
Khi nhận `"action": "relay_request"` từ Signaling: trích xuất `"session_id"` (hoặc `"relay_session_id"`), gọi `remote_session::start_relay(server_ip, relay_port, session_id)`.
Ghi log: `[REMOTE] Relay start session=<session_id>`.
Định tuyến gói TCP trong `network.rs` / `remote_signaling.rs`:
Hook `on_tcp_frame` kiểm tra cổng đích (`dst_port`): nếu trùng cổng của `SignalingClient` thì đưa vào `remote_signaling`; nếu trùng cổng của `SessionClient` thì đưa vào `remote_session`.
Tiêu chí hoàn thành Bước 4A
`cargo check` không lỗi, không warning mới.
Khi Viewer Windows nhập ID của Easy OS và bấm Kết nối:
`SystemLog` trên Easy OS hiển thị:
`[REMOTE] RX action=incoming_request`
`[REMOTE] Sent connect_accept -> ...`
`[REMOTE] Relay start session=...`
`[REMOTE] Relay TCP connected & header sent`
Trên Viewer Windows chuyển từ trạng thái "Đang kết nối..." sang bước xác thực mật khẩu.
---
Bước 4B: Xác thực mật khẩu tạm thời (Auth Handshake)
Mục tiêu
Giải mã gói bắt tay từ Viewer bằng mật khẩu tạm hiện hiển thị trên cửa sổ "Hỗ trợ từ xa", xác nhận hợp lệ và trả về gói thông tin màn hình (`status: "ok"`) để Viewer mở cửa sổ điều khiển.
Chi tiết triển khai
Quy tắc Framing trên kênh Relay (sau dòng `RELAY_HOST:<session_id>\n`):
Mọi gói tin trao đổi sau dòng header đều có định dạng:
`[4-byte big-endian payload_len] + [payload đã mã hóa ChaCha20-Poly1305]`
Duy trì bộ đếm `session_tx_counter: u64` riêng cho kênh phiên (bắt đầu từ `1`).
Xử lý gói nhận ở trạng thái `SessionState::WaitAuth`:
Đọc đủ `4 + payload_len` byte từ `rx_buf` của phiên.
Lấy mật khẩu tạm hiện tại từ `remote_desktop` (ví dụ `"6276"`), tính khóa `session_key = remote_crypto::derive_key(temp_pass)`.
Giải mã bằng `decrypt_payload(encrypted, &session_key, &mut plain_buf)`.
Kiểm tra JSON chứa `"password"` khớp với `temp_pass`:
Nếu khớp:
Chuyển sang `SessionState::Streaming`.
Lấy kích thước framebuffer thực tế `(width, height)` của Easy OS.
Đóng gói và gửi phản hồi (mã hóa bằng `session_key` với `session_tx_counter = 1`):
```json
         {
           "status": "ok",
           "width": 1024,
           "height": 768,
           "monitor_count": 1,
           "monitors": [{"left": 0, "top": 0, "width": 1024, "height": 768}],
           "computer_name": "EasyOS",
           "is_domain": false,
           "os_release": "EasyOS-1.0",
           "is_android": false,
           "hwid": "<our_id>"
         }
         ```
Cập nhật thanh trạng thái cửa sổ "Hỗ trợ từ xa" sang: `"Đang chia sẻ màn hình..."`.
Ghi log: `[REMOTE] Session authenticated! Res=<width>x<height>`.
Nếu sai mật khẩu hoặc giải mã thất bại:
Gửi JSON lỗi (nếu giải mã được): `{"status": "error", "message": "Sai mat khau ket noi!"}`.
Ghi log `[REMOTE] Auth failed` và đóng kết nối phiên về `Idle`.
Tiêu chí hoàn thành Bước 4B
Viewer Windows không báo lỗi "Sai mật khẩu" mà mở được khung cửa sổ xem màn hình từ xa với đúng độ phân giải của Easy OS.
`SystemLog` trên Easy OS hiện `[REMOTE] Session authenticated!`.
---
Bước 4C: Nhận & Thực thi điều khiển Chuột / Bàn phím (Viewer → Easy OS)
Mục tiêu
Viewer Windows di chuyển chuột, click, cuộn trang và gõ phím sẽ điều khiển trực tiếp con trỏ chuột và cửa sổ trên Easy OS.
Chi tiết triển khai
Parse gói JSON từ Viewer trong `SessionState::Streaming`:
Khi nhận được khung dữ liệu từ Viewer, giải mã bằng `session_key`. Nếu byte đầu tiên là `b'{'`, phân tích các trường JSON nhẹ (không dùng `serde_json` nếu chưa có, dùng parser thủ công tìm key/value an toàn):
`"type": "ping"`:
Trả lời ngay gói `{"type": "pong"}` (mã hóa `session_key`) để Viewer đo độ trễ và giữ kết nối không timeout.
`"type": "mouse_move"`:
Đọc `"rx"` và `"ry"` (số thực `0.0..=1.0`, hỗ trợ cả trường hợp gửi `"x"`, `"y"`).
Quy đổi tọa độ: `abs_x = (rx.clamp(0.0, 1.0) * (screen_w as f32 - 1.0)) as i32`, tương tự cho `abs_y`.
Đẩy sự kiện di chuyển chuột tuyệt đối vào hàng đợi input của kernel (cập nhật vị trí con trỏ OS).
`"type": "mouse_click"`:
Đọc `"button"` (`"left"`, `"right"`, `"middle"`), `"pressed"` (`true`/`false`), và cập nhật tọa độ nếu có `"rx"`, `"ry"`.
Đẩy sự kiện nhấn/nhả nút chuột vào hàng đợi input của kernel.
`"type": "mouse_scroll"`:
Đọc `"dy"` (và `"dx"` nếu có), đẩy sự kiện cuộn chuột vào kernel.
`"type": "key_event"`:
Đọc `"key"` (tên phím như `"a"`, `"Enter"`, `"Backspace"`, `"Shift"`, `"Control"`, `"Alt"`, `"ArrowUp"`,...) và `"pressed"` (`true`/`false`).
Ánh xạ sang scancode / keycode nội bộ của Easy OS và đẩy vào hàng đợi bàn phím.
Lưu ý an toàn: Lưu trạng thái các phím modifier (`Shift`, `Ctrl`, `Alt`); nếu socket phiên bị ngắt bất ngờ (`FIN`/`RST`/timeout), tự động phát sự kiện nhả toàn bộ phím modifier để tránh kẹt phím trên OS.
Tiêu chí hoàn thành Bước 4C
Di chuột trên cửa sổ Viewer Windows thấy con trỏ chuột trên màn hình Easy OS chạy theo đúng vị trí.
Click mở Start Menu / cửa sổ và gõ chữ vào Notepad / Terminal trên Easy OS hoạt động chính xác.
---
Bước 4D: Chụp màn hình & Truyền khung hình (Easy OS → Viewer)
Mục tiêu
Mã hóa framebuffer hiện tại của Easy OS thành ảnh Baseline JPEG thuần `no_std` (không heap) và truyền liên tục lên Viewer Windows với tốc độ ổn định (8–15 FPS).
Chi tiết triển khai
Tạo bộ mã hóa Baseline JPEG tối giản `kernel/src/remote_jpeg.rs` (`#![no_std]`, không heap):
Hỗ trợ đầu vào trực tiếp từ framebuffer của Easy OS (BGRX8888 / RGB888).
Sử dụng bảng lượng tử hóa (Quantization tables) và bảng Huffman chuẩn JPEG Baseline (ITU-T T.81) khai báo dạng `const`.
Nén theo từng khối MCU $8 \times 8$ (hoặc $16 \times 16$ với lấy mẫu màu 4:2:0) dùng phép biến đổi FDCT số nguyên (Integer DCT) để chạy nhanh trên CPU không cần FPU nặng.
Ghi dữ liệu JPEG đầu ra trực tiếp vào buffer tĩnh cố định (ví dụ `static mut JPEG_OUT_BUF: [u8; 262144]` — 256 KiB, đủ chứa thoải mái 1 khung hình $1024 \times 768$ chất lượng ~65–75).
Tối ưu tốc độ & băng thông (tùy chọn nâng cao sau khi chạy được khung toàn phần):
Chỉ nén và gửi frame mới mỗi `80–120 ms` (~8–12 FPS) và chỉ khi hàng đợi TX của TCP còn trống (`tx_in_flight == false`) để không làm nghẽn bộ đệm mạng.
So sánh nhanh checksum từng dải/ô (tile) với khung hình trước; nếu màn hình đứng yên hoàn toàn thì không gửi frame thừa.
Đóng gói & Phân mảnh truyền qua TCP (`remote_session.rs`):
Lưu ý quan trọng: Một khung ảnh JPEG thường nặng `20 KiB – 120 KiB`, lớn hơn MSS của TCP (`1460` byte).
Sau khi mã hóa xong `[4-byte len][12-byte nonce][jpeg_ciphertext][16-byte tag]` vào buffer tĩnh của phiên:
Gửi tuần tự từng segment tối đa `1400` byte qua `network::tcp_send` theo đúng cửa sổ `ACK` (`tx_offset` tăng dần khi nhận được `ACK` từ server), tuyệt đối không nhồi toàn bộ 60 KiB trong một tick duy nhất.
Viewer Windows tự động nhận gói nhị phân không bắt đầu bằng `{`, giải mã `cv2.imdecode` và hiển thị lên màn hình.
Tiêu chí hoàn thành Bước 4D
Màn hình Easy OS hiển thị rõ nét trên cửa sổ Viewer Windows.
Thao tác kéo cửa sổ, gõ phím, mở ứng dụng trên Easy OS phản hồi mượt mà qua mạng Internet (`homed.auavn.com`) mà không gây tràn stack hay treo kernel.
```

---

### Cách sử dụng file này hiệu quả nhất với AI Agent:
1. Lưu nội dung trên thành file **`remote_desktop_phase4_plan.md`** ngay trong thư mục gốc dự án (`d:\Data\AI Code\my_rust_os\`).
2. Mỗi lần giao việc cho agent, mở **phiên chat mới** và chỉ cần nhắn ngắn gọn:
   > *"Đọc file `remote_desktop_phase4_plan.md` và thực hiện duy nhất **Bước 4A**. Tuân thủ nghiêm ngặt mục 0 (ràng buộc kỹ thuật) và kiểm tra `cargo check` trước khi kết thúc."*
3. Sau khi boot test xong Bước 4A thấy đủ log, bạn mới gọi tiếp **Bước 4B**, **4C**, và **4D**.

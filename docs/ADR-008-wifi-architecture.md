# ADR-008: Kiến Trúc Hệ Thống Wi-Fi PCIe (Fuzzy Hardware Family) Cho Laptop Trên Easy OS

## 1. Mục đích

Xây dựng hệ thống mạng không dây (Wi-Fi / IEEE 802.11) cho các dòng máy laptop chạy Easy OS (`#![no_std]`, không dùng `alloc`), cho phép:
1. Tự động nhận diện "mờ" (*fuzzy*) card Wi-Fi PCIe (`Class = 0x02, Subclass = 0x80` hoặc Network Controller Wi-Fi) theo `Vendor ID` kết hợp đọc trực tiếp **thanh ghi định danh silicon (`HW_REV` / `SYS_CFG`)** trên MMIO BAR0 thay vì phụ thuộc bảng mã PCI `Device ID` / `Subsystem ID` cứng của từng hãng OEM.
2. Nạp tệp vi mã (`.ucode` / `.bin`) từ hệ thống tệp `Vfs` (ổ FAT32 / ISO / RAMFS) vào vùng đệm DMA liên tục vật lý mà không phá vỡ thứ tự khởi động hiện tại của kernel.
3. Giữ nguyên hoàn toàn giao diện `trait NetDevice` (khung Ethernet II `802.3`) để tái sử dụng nguyên vẹn tầng ARP, ICMP, DHCP, DNS, SMB2 và Easy Remote Desktop trong `kernel/src/network.rs`.

## 2. Trạng thái

- **Giai đoạn 1 (Khung `crate::net::wifi`, nhận diện PCI Wi-Fi, cầu nối `802.11 <-> 802.3`, bộ nạp firmware `Vfs`):** `BUILD-VERIFIED` + `UNIT-TESTED`.
- **Giai đoạn 2 (802.11 MLME & Bảo mật WPA2-PSK thuần `no_std`):**
  - `kernel/src/net/wifi/mlme.rs`: Phân tích `Beacon`/`Probe Response` (2.4 GHz DS IE 3 + 5 GHz HT IE 61 + RSN WPA2/WPA3 mixed), dựng `ProbeReq`, `Auth Open`, `AssocReq` kèm RSN IE, `Deauth` và quét nhảy kênh tự động — `UNIT-TESTED`.
  - `kernel/src/net/wifi/wpa2.rs`: `SHA-1`, `HMAC-SHA1`, `PBKDF2-SHA1` (4096 vòng khớp vector chuẩn IEEE 802.11i Annex H.4), `PRF-384 PTK`, `AES-128`, `RFC 3394 AES Key Unwrap` (giải bọc `GTK`), `AES-CCMP` mã hóa/giải mã khung 802.11 Data và máy trạng thái `EAPOL 4-Way Handshake` toàn trình — `UNIT-TESTED`.
- **Giai đoạn 3 (Giao diện chọn SSID & nhập mật khẩu Wi-Fi):**
  - `kernel/src/wifi_dialog.rs` & `kernel/src/network_settings.rs`: Danh sách mạng Wi-Fi 2.4/5 GHz cập nhật trực tiếp theo thời gian thực (4 cột sóng RSSI, băng tần, kênh, nhãn bảo mật), hộp nhập mật khẩu WPA2 có nút Hiện/Ẩn `[Tab]` và song ngữ Việt – Anh đầy đủ (`857` chuỗi pass `--check`) — `BUILD-VERIFIED`.
- **Giai đoạn 4a (Driver phần cứng Intel Fuzzy Gen 1 FH — **Intel Dual Band Wireless-AC 8265** `8086:24FD`):**
  - `kernel/src/net/wifi/iwl_tlv.rs` & `kernel/src/net/wifi/iwlwifi.rs`: Đã đối chiếu 1:1 theo đặc tả phần cứng dòng 8000 / AC 8265 (`if_iwmreg.h` / `if_iwm.c`):
    - Kênh DMA nạp vi mã `FH_SRVC_CHNL (9)`: `SRAM_ADDR = 0x19C8`, `TX_CONFIG = 0x1E20`, `TX_BUF_STS = 0x1E28` (`0x0010_1003`), nhả `RELEASE_CPU_RESET (0x300C)` + bitmask lũy tiến `FH_UCODE_LOAD_STATUS (0x1AF0)` — **đã xác nhận nạp `UCODE_ALIVE (0xCAFE)` thành công trên laptop AC 8265 thật (`v6.19`)**.
    - Hoàn thiện tầng RX/TX & UMAC Scan trên phần cứng thực (`v6.20`):
      - Bộ đọc đa gói căn chỉnh 64-byte (`FH_RSCSR_FRAME_ALIGN = 0x40`) bên trong từng RBD 4 KiB với đúng cặp mã `IWM_REPLY_RX_PHY_CMD (0xC0)` (trích xuất kênh phần cứng + RSSI 3 ăng-ten) và `IWM_REPLY_RX_MPDU_CMD (0xC1)` (kiểm tra `uint32_t rx_pkt_status` `CRC_OK | OVERRUN_OK` ở cuối MPDU).
      - Bảng Byte-Count DRAM `SCD_BC` 20 KiB (`32 * 320 * 2` byte, hỗ trợ `DW_BC_TABLE`) cập nhật trước mọi lệnh `HBUS_TARG_WRPTR`, và tách riêng hàng đợi DQA `Queue 0` (Cmd), `Queue 1` (Aux/Broadcast), `Queue 5` (Client STA) cùng cấu trúc `iwm_tx_cmd` 56 byte chuẩn.
      - Đăng ký `FW_PAGING_BLOCK_CMD (0x4F)` thuộc `IWM_LONG_GROUP (0x01)` (144 byte), khởi tạo đầy đủ `SF_CFG`, `TX_ANT_CFG`, `BT_CONFIG`, `TEMP_REPORT_THS`, `POWER_TABLE`, mở khóa miền tần số LAR `MCC_UPDATE_CMD ("ZZ")` và kích hoạt quét phần cứng UMAC 37 kênh 2.4/5 GHz (`SCAN_CFG_CMD = 0x0C` + `SCAN_REQ_UMAC = 0x0D` v7).
- **Giai đoạn 4b (Driver phần cứng gốc Qualcomm Atheros `ath9k` / `AR9002` + `AR9003` — **AR9280 / AR9285 / AR9287** & **AR9485**):**
  - `kernel/src/net/wifi/ar9002_initvals.rs`, `kernel/src/net/wifi/ar9485_initvals.rs` & `kernel/src/net/wifi/ath9k.rs`: Driver thuần thanh ghi `#![no_std]` (không cần tệp firmware ngoài), tự động giải mã `AR_SREV` phân nhánh song song hai kiến trúc DMA:
    - **Họ `AR9002` Legacy Linked-List DMA (`AR9280` `168c:002a`, `AR9285` `168c:002b`, `AR9287` `168c:002e`):** Đọc EEPROM không nén (`4K`, `9287`, `DEF`), nội suy bảng công suất `PDADC`/`OLPC` (mở khóa `AR_PHY_POWER_TX_RATE_MAX`), nạp 19 bảng INI 2.4 GHz HT20 (trễ 100 µs trên dải analog shift `0x7800..0x78A0`), hiệu chuẩn `CLC`/`PA`/`AGC`, cấu hình `CHANSEL_2G` và vận hành danh sách liên kết `struct ar5416_desc` qua `AR_RXDP (0x000C)` / `AR_CR_RXE (0x04)` & `AR_Q0_TXDP`.
    - **Họ `AR9003` EDMA (`AR9485` `168c:0032`):** Giải nén `EEPROM/OTP` định dạng `AR9300`, khởi tạo `BB/RTC DPLL` (44 MHz), điều chỉnh `SYNTH4/SYNTH7` và thu/phát qua vòng `EDMA` (`ar9003_rxs` 48B, `ar9003_txc` 128B, `ar9003_txs` 36B) — `BUILD-VERIFIED` + `UNIT-TESTED`.
- **Giai đoạn 5 (Driver Fuzzy Realtek Wireless `rtw88` / `rtw89` & Intel Gen 2 TFH `AX200/AX210`):** `PLANNED`.

## 3. Ngữ cảnh & Ràng buộc Kỹ thuật

### 3.1. Khảo sát hiện trạng mã nguồn (`EXISTING`)
1. **Ràng buộc bộ nhớ & Stack:**
   - Kernel không sử dụng heap động (`no alloc`) cho đường truyền mạng; stack của vòng lặp GUI/syscall là **16 KiB** (`main.rs`). Mọi buffer lớn (firmware staging, RX/TX ring, danh sách mạng quét được) bắt buộc đặt ở biến `static` hoặc trang vật lý cấp qua `FRAME_ALLOCATOR`.
2. **Không gian ảo MMIO tách biệt:**
   - `ahci`: `0xffff_c000_0000_0000`
   - `xhci`: `0xffff_c000_0100_0000`
   - `realtek` (LAN): `0xffff_c000_0200_0000`
   - `intel` (LAN): `0xffff_c002_0000_0000`
   - **Cấp mới cho Wi-Fi PCIe:**
     - Intel Wi-Fi (`iwlwifi`): `0xffff_c002_0100_0000` (span `0x40_0000` = 4 MiB, đủ cho cả BAR0 Gen 1/Gen 2/AX210).
     - Realtek Wi-Fi (`rtw88`/`rtw89`): `0xffff_c002_0500_0000` (span `0x10_0000` = 1 MiB).
3. **Thứ tự khởi động trong `kernel/src/main.rs`:**
   - `network::init(&mut mapper)` chạy ở dòng 207 — **trước** `ahci::init(&mut mapper)` (dòng 210) và **trước** `init_vfs()` (khi vào GUI).
   - Hệ quả thiết kế: Bước **ánh xạ MMIO BAR0 + dịch địa chỉ vật lý DMA** (cần `&mut OffsetPageTable`) phải thực hiện ngay trong `network::init()`, trong khi bước **đọc tệp firmware qua `Vfs`** được thực hiện trễ (*lazy firmware load*) ngay khi `Vfs` đã sẵn sàng hoặc khi người dùng mở Wi-Fi.

### 3.2. Sự khác biệt giữa Fuzzy LAN và Fuzzy Wi-Fi
- Trên LAN (`intel.rs`, `realtek.rs`), chip tự chạy PHY/MAC ngay khi bật DMA mà không cần firmware ngoài.
- Trên Wi-Fi PCIe, mỗi dòng silicon cần tệp firmware tương ứng và giao tiếp bằng tập lệnh Host Command theo thế hệ DMA:
  - **Intel (`0x8086`):** Đọc `CSR_HW_REV` (`BAR0 + 0x028`) để phân biệt thế hệ Gen 1 FH DMA (`7260/7265/8265/9260`) và Gen 2 TFH/Context-Info DMA (`9560/AX200/AX201/AX210/AX211`), tự suy ra tiền tố tệp `.ucode` (ví dụ `iwlwifi-cc-a0`, `iwlwifi-QuZ`, `iwlwifi-ty-a0`, `iwlwifi-8265`).
  - **Realtek (`0x10EC`):** Đọc `REG_SYS_CFG1` (`BAR0 + 0x0F0`) để nhận diện chip `RTL8821C`, `RTL8822B`, `RTL8822C` hoặc nhánh `rtw89` (`RTL8852A/B`), tự suy ra tệp `rtw88*_fw.bin`.
  - **MediaTek (`0x14C3`) / Qualcomm Atheros (`0x168C`):** Được bộ quét Fuzzy nhận diện rõ tên hãng/mã chip trên giao diện chẩn đoán mạng để mở rộng module backend tiếp theo mà không cần sửa tầng trên.

## 4. Quyết định Kiến trúc

### 4.1. Phân lớp Module `crate::net::wifi`

```
+-------------------------------------------------------------------+
|         kernel/src/network.rs (ARP / ICMP / DHCP / TCP / SMB)     |
+-------------------------------------------------------------------+
                                 ^
                                 | trait NetDevice (802.3 Ethernet II)
                                 v
+-------------------------------------------------------------------+
|   WifiNetAdapter<P: WifiPhy>  (kernel/src/net/wifi/mod.rs)        |
|   - Cầu nối khung truyền IEEE 802.11 Data (LLC/SNAP) <-> 802.3    |
|   - Quản lý trạng thái kết nối (Scan, Auth, Assoc, WPA2, Bound)   |
|   - Nạp firmware trễ qua VFS (/firmware/wifi/<prefix>...)         |
+-------------------------------------------------------------------+
                                 ^
                                 | trait WifiPhy (802.11 Raw Frames & Radio Control)
                                 v
+--------------------------+--------------------------+-------------+
| Intel Fuzzy WifiPhy      | Realtek Fuzzy WifiPhy    | MockWifiPhy |
| (0x8086 + CSR_HW_REV)    | (0x10EC + REG_SYS_CFG1)  | (Unit Test) |
+--------------------------+--------------------------+-------------+
```

### 4.2. Quy tắc ưu tiên giữa LAN có dây và Wi-Fi trên Laptop
1. Nếu laptop có cả cổng RJ45 LAN (`02:00`) và đang cắm dây (`is_link_up() == true`), `network::init` ưu tiên chọn card LAN có dây làm adapter chính để có tốc độ ổn định nhất, đồng thời vẫn ghi nhận thông tin card Wi-Fi PCIe tìm thấy.
2. Nếu laptop không có cổng LAN (ultrabook đời mới) hoặc cổng LAN đang rút cáp (`Link DOWN`) mà có card Wi-Fi PCIe hỗ trợ, hệ thống sẵn sàng kích hoạt hoặc cho phép chuyển sang adapter Wi-Fi.

### 4.3. Chuyển đổi khung truyền `IEEE 802.11 Data (LLC/SNAP)` ↔ `Ethernet II (802.3)`
- **Phát (`802.3 -> 802.11 To-DS`):**
  - Header 802.11 Data 24 byte (`Frame Control = 0x0108` Data + ToDS, `Addr1 = BSSID`, `Addr2 = SA (Sta MAC)`, `Addr3 = DA (Dst MAC)`).
  - Theo sau bởi header **LLC/SNAP 8 byte**: `AA AA 03 00 00 00 <EtherType BE>` (RFC 1042; riêng AppleTalk/AARP dùng bridge tunnel OUI `00-00-F8`).
  - Nối tiếp bởi payload IP/ARP từ byte thứ 14 của khung Ethernet.
- **Thu (`802.11 From-DS -> 802.3`):**
  - Chấp nhận khung Data (`type == 0x02`, không phải Null-Data, `FromDS == 1, ToDS == 0`), xử lý tự động cả khung có **QoS Control (+2 byte)** và **HT Control (+4 byte)**.
  - Bóc `Addr1 (DA)`, `Addr3 (SA)` cùng `EtherType` từ LLC/SNAP để tái tạo khung Ethernet II 14-byte header chuẩn cho `network::poll`.

### 4.4. Cơ chế Tích hợp Sẵn Firmware Trong ISO (`bundled_fw.rs`) + Mở rộng Động Qua `Vfs`
1. **Nhúng sẵn trong nhân & `.iso` (`kernel/src/net/wifi/bundled_fw.rs`, `tools/firmware/wifi/`):**
   - Tệp chính hãng `iwlwifi-8265-36.ucode` (`2,432,528` byte, bản `36.c8e8e144.0`) được nhúng trực tiếp vào `.rodata` của nhân và đóng gói luôn trong file `.iso`.
   - Khi người dùng ghi `.iso` ra USB/CD và boot trực tiếp trên laptop **Intel Dual Band Wireless-AC 8265**, `IwlWifiCard::probe_fuzzy()` tự động nạp firmware từ `.rodata` lên trạng thái `UCODE_ALIVE (0xCAFE)` ngay lúc khởi động mà **không cần chép tệp thủ công** hay tạo thêm phân vùng FAT32 phụ (đồng thời tiết kiệm 2.5 MiB RAM vì không cần cấp phát buffer staging trung gian).
2. **Mở rộng động qua `Vfs` cho các dòng chip khác:**
   - Với các dòng chip chưa nhúng sẵn trong nhân, bộ nạp firmware vẫn tự động quét theo thứ tự ưu tiên trên mọi mount point trong `Vfs`:
     1. `/firmware/wifi/<ten_tep>`
     2. `/System/Drivers/wifi/<ten_tep>`
     3. `<mount_prefix>/firmware/wifi/<ten_tep>`

## 5. Các phương án đã xem xét

| Phương án | Ưu điểm | Nhược điểm | Quyết định |
|---|---|---|---|
| **A. Cầu nối `802.11 <-> 802.3` bọc quanh `WifiPhy` để implement `NetDevice` + Fuzzy `HW_REV`** | Không phải sửa bất kỳ dòng giao thức ARP/DHCP/TCP/SMB nào; dùng chung 100% stack Wi-Fi cho mọi hãng chip; tự nhận diện biến thể OEM. | Cần viết lớp 802.11 + WPA2 thuần `no_std`. | **Được chọn** |
| B. Nhúng cứng toàn bộ firmware Intel/Realtek vào binary kernel | Không cần đọc file từ `Vfs`. | Làm phình `kernel-x86_64` thêm 10–25 MB, chậm thời gian boot BIOS/UEFI đáng kể. | Từ chối (chỉ nạp từ `Vfs`/FAT32) |
| C. Thay đổi trực tiếp `trait NetDevice` để nhận cả frame 802.11 | Tránh bước copy LLC/SNAP 8 byte. | Phá vỡ toàn bộ `pcnet.rs`, `realtek.rs`, `intel.rs`, `network.rs`, `smb.rs`. | Từ chối |

## 6. Tiêu chí chấp nhận Giai đoạn 1
1. `PciNetInfo::is_wifi()` nhận diện đúng thiết bị PCI `Class = 0x02, Subclass = 0x80` và phân loại sơ bộ họ chip (`WifiVendorFamily`) mà không ảnh hưởng luồng dò card LAN hiện có trên QEMU/VirtualBox.
2. Module `kernel/src/net/wifi/` biên dịch sạch ở chế độ `#![no_std]` (không dùng `alloc`), cung cấp:
   - `WifiPhy` trait & `WifiNetAdapter<P: WifiPhy>` implement `NetDevice`.
   - Bộ chuyển đổi hai chiều `ether_to_dot11` và `dot11_to_ether` xử lý đúng chuẩn khung Data / QoS Data / LLC-SNAP / AARP-IPX bridge tunnel và kiểm tra biên chống tràn buffer.
   - Bộ nạp firmware `firmware::load_from_vfs` đọc tệp theo chunk vào buffer tĩnh không dùng stack lớn.
3. Unit test độc lập `tests/wifi_bridge.rs` chạy `cargo test --test wifi_bridge` pass 100% các kịch bản chuyển đổi khung ARP/DHCP/IPv4/QoS/fragment/malformed và giả lập `MockWifiPhy` qua `NetDevice`.
4. `cargo check` cho toàn bộ workspace (`kernel` target `x86_64-unknown-none`) thành công không lỗi.

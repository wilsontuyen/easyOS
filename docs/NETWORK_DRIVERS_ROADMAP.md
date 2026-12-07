# Lộ Trình Mở Rộng Driver Card Mạng Cho Easy OS (`NetDevice` Roadmap)

Tài liệu này ghi lại lộ trình mở rộng hỗ trợ phần cứng mạng (Ethernet) cho Easy OS, đối chiếu trực tiếp với kiến trúc `#![no_std]` (không dùng `alloc`, DMA tĩnh căn lề trang, non-blocking polling) đang có trong kernel.

---

## 1. Trạng Thái Hiện Tại (Đã Triển Khai)

Hệ thống mạng của Easy OS xoay quanh trait `NetDevice` tại `kernel/src/net/device.rs`, quét PCI `Class = 0x02` (`pci_scan_network`) và nạp mờ (fuzzy) qua `NicBackend` trong `kernel/src/network.rs`:

| Họ phần cứng | Module | Trạng thái | Phạm vi bao phủ |
|---|---|---|---|
| **Intel GbE** (`0x8086`) | `kernel/src/net/intel.rs` | `RUNTIME-VERIFIED` (QEMU `e1000`/`e1000e`), `BUILD-VERIFIED` (PCH LAN) | `e1000` (82540EM/82545EM), `e1000e` (82574L), Intel PCH LAN (`I217`/`I218`/`I219`, `82577`/`82579`) |
| **Realtek PCI/PCIe** (`0x10EC`) | `kernel/src/realtek.rs` | `RUNTIME-VERIFIED` (QEMU `rtl8139`), `BUILD-VERIFIED` (`8168`/`8125`) | `RTL8139` (10/100), `RTL8169`/`8168`/`8111` (GbE cũ & mới), `RTL810xE`, `RTL8125`/`8126` (2.5G/5G) |
| **AMD PCnet** (`0x1022`) | `kernel/src/pcnet.rs` | `RUNTIME-VERIFIED` (QEMU & VirtualBox) | `Am79C970A` / `Am79C973` (PCnet-PCI II / FAST III — mặc định NAT trên VirtualBox) |

**Các ràng buộc kỹ thuật khi viết thêm driver mới:**
1. **Không cấp phát động (`no alloc`):** Mọi vòng descriptor (RX/TX ring) và packet buffer phải đặt trong biến `static` căn lề `#[repr(C, align(4096))]` hoặc `align(2048)`, dịch địa chỉ vật lý qua `OffsetPageTable` và kiểm tra tính liên tục vật lý (contiguous DMA).
2. **Tách biệt không gian ảo MMIO:** Mỗi driver PCI MMIO cần một khung địa chỉ ảo cố định riêng (hiện tại: `ahci` = `0xffff_c000_0000_0000`, `xhci` = `0xffff_c000_0100_0000`, `realtek` = `0xffff_c000_0200_0000`, `intel` = `0xffff_c002_0000_0000`).
3. **Polling không khóa GUI:** Không bật PCI INTx/MSI ở giai đoạn đầu; `transmit()` và `receive()` phải hoàn toàn non-blocking (`NetError::WouldBlock` / `NetError::TxBusy`), giới hạn số gói xử lý mỗi chu kỳ và cài đặt đầy đủ `stop()` để tắt Bus Master DMA khi chuyển card.

---

## 2. Thứ Tự Ưu Tiên Triển Khai (`PLANNED`)

### Giai đoạn 1: `VirtIO-Net` (`0x1AF4:0x1000` Transitional & `0x1AF4:0x1041` Modern) — Ưu tiên #1
* **Lý do chọn đầu tiên:** Chuẩn paravirtualized mặc định trên QEMU, KVM, Proxmox, Cloud VPS và VirtualBox (`virtio-net`). Tốc độ cao, không vướng lỗi timing PHY vật lý, dễ viết bài test tự động trên QEMU (`-device virtio-net-pci`).
* **Lưu ý kỹ thuật cho Easy OS:**
  * **Legacy I/O vs Modern MMIO:** Thiết bị Transitional (`0x1000`) hỗ trợ PCI BAR0 I/O port rất gọn, nhưng trên máy ảo Q35/PCIe đời mới hoặc thiết bị `0x1041` (Modern-only), cấu hình nằm trong **VirtIO PCI Capabilities** (`cap_id = 0x09`: Common Config, Notify, ISR, Device Config) trỏ vào BAR nào đó bất kỳ (BAR1/BAR4). Vì `decode_bars()` hiện tại trong `net/device.rs` chỉ lấy BAR MMIO đầu tiên và BAR I/O đầu tiên, khi làm VirtIO Modern cần bổ sung hàm đọc danh sách PCI Capability `0x09` và giải mã đúng chỉ số `bar` + `offset`.
  * **Virtnet Header:** Mỗi khung gửi/nhận đều kèm `virtio_net_hdr` (10 hoặc 12 byte) đứng trước Ethernet frame — cần chừa sẵn phần đầu này trong static buffer để không phải copy lại payload.
  * **Virtqueue tĩnh:** Dùng 2 Split Virtqueues (RX queue 0, TX queue 1) kích thước 16 hoặc 32 phần tử đặt cố định trong trang 4 KiB.

### Giai đoạn 2: `Qualcomm Atheros` (`0x1969` — họ `atl1c` / `alx`) — Ưu tiên #2
* **Phạm vi máy thật:** Mainboard ASUS, MSI, Gigabyte và laptop Acer/Lenovo giai đoạn 2010–2020, bao gồm toàn bộ dòng gaming **Killer E2200 / E2400 / E2500** (thực chất là chip Atheros `0x1969:0xE091`, `0xE0A1`, `0xE0B1` cùng với `AR8131`/`8151`/`8161`/`8171`).
* **Lưu ý kỹ thuật cho Easy OS:**
  * Cần chia rõ 2 nhánh thanh ghi: `atl1c` (AR8131/8151/8152) và `alx` (AR8161/8162/8171 + Killer E2200/2400/2500). Tuy nhiên cả hai đều dùng kiến trúc **RFD (Receive Free Descriptor) + RRD (Receive Return Descriptor)** và **TPD (Transmit Packet Descriptor)** qua MMIO BAR0, rất hợp với mô hình polling tĩnh hiện có.
  * Lưu ý: Dòng mới hơn `Killer E2600` thực tế đã chuyển sang nhân **Realtek RTL8125** (`0x10EC:0x2600` hoặc `0x10EC:0x8125`), nên có thể tận dụng ngay trong `realtek.rs` bằng cách mở rộng nhận diện Device ID/Vendor phụ.

### Giai đoạn 3: `USB Ethernet` (`CDC-ECM` / `CDC-NCM` + `Realtek RTL8152/8153`) — Ưu tiên #3
* **Lý do đôn lên trước Broadcom:** Laptop mỏng nhẹ đời mới không có cổng RJ45 và mini PC rất hay dùng đầu chuyển USB-LAN hoặc USB tethering từ điện thoại Android.
* **Điều kiện tiên quyết trong kernel:**
  * Hiện tại `kernel/src/xhci.rs` và `kernel/src/usb.rs` mới chỉ cấu hình Control Endpoint 0 và **Interrupt IN** cho bàn phím/chuột HID (`usbhid.rs`).
  * Trước khi viết driver mạng USB, cần nâng cấp `xhci.rs` thêm:
    1. Khởi tạo và lập lịch **Bulk IN / Bulk OUT transfer rings**.
    2. Hỗ trợ `SET_INTERFACE` (chọn Alternate Setting có data endpoints cho CDC-ECM/NCM).
  * Đồng thời `NicBackend` trong `network.rs` hiện đang gắn chặt với `PciNetInfo` (`stop(&mut self, dev: pci::Device)`). Khi có USB NIC, cần tách định danh bus ra khỏi `NetDevice::stop(&mut self)` (thiết bị tự lưu `pci::Device` hoặc USB slot bên trong struct của nó).
* **Thứ tự chip USB:**
  1. `CDC-ECM` (chuẩn chung, khung Ethernet thuần qua Bulk IN/OUT, dễ nhất — test được ngay trên QEMU với `-device usb-net`).
  2. `Realtek RTL8152 / RTL8153` (`0x0BDA:0x8152`, `0x8153`) và `ASIX AX88179 / AX88772` (`0x0B95:0x1790`, `0x7720`).

### Giai đoạn 4: `Broadcom NetXtreme` (`0x14E4` — họ `tg3` BCM57xx) — Ưu tiên #4
* **Phạm vi máy thật:** Máy đồng bộ văn phòng Dell OptiPlex, HP EliteDesk/ProDesk, Lenovo ThinkCentre, Dell Latitude và workstation/server cũ (`BCM5751`, `BCM5754`, `BCM5761`, `BCM57780`, `BCM5720`...).
* **Rủi ro & độ phức tạp:**
  * Cấu trúc 3 vòng (TX Producer, RX Standard Producer, RX Return Ring) + Status Block DMA không khó, nhưng chuỗi khởi tạo phần cứng của `tg3` nhạy cảm với **NVRAM lock, quản lý firmware ASF/APE** (chia sẻ NIC với BMC quản trị từ xa) và PHY SerDes/Copper. Nếu reset sai thứ tự có thể làm treo PHY cho tới khi rút điện nguồn máy thật. Chỉ nên triển khai khi có máy thật BCM57xx để test trực tiếp.

### Giai đoạn 5: Nhóm Bổ Trợ Ảo Hóa Riêng & Máy Cổ / Server (`Tùy Nhu Cầu`)
* **`VMware VMXNET3` (`0x15AD:0x07B0`):** Hiệu năng cao trên VMware Workstation / ESXi. Tuy nhiên VMware mặc định vẫn cấp `e1000` hoặc `e1000e` (Easy OS đã chạy tốt), nên chỉ làm khi cần tối ưu throughput riêng cho ESXi.
* **`Marvell Yukon 2` (`0x11AB` — họ `sky2`, `88E8053`/`88E8056`):** Phủ dòng mainboard Core 2 Duo / thế hệ 1 (2006–2011). Thị phần máy còn sống đang giảm nhanh, ưu tiên thấp.
* **`Intel 10GbE` (`0x8086` — họ `ixgbe` `82599`/`X520`/`X540`/`X550`) & `Mellanox ConnectX` (`0x15B3`):** Chỉ cần khi đưa Easy OS lên môi trường homelab/server 10G+. Lưu ý: phải tách riêng Device ID 10GbE khỏi bộ lọc fuzzy `vendor == 0x8086` của `intel.rs` để driver 1GbE không nhận nhầm card 10GbE!

---

## 3. Việc Nhỏ Cần Lưu Ý Ngay Cho Bộ Lọc Fuzzy `0x8086`

Hiện tại `intel.rs` đang dò mờ theo `vendor == 0x8086 && Class == 02:00`. Trên máy thật có thể gặp:
* Card **Wi-Fi Intel** đôi khi báo `Class = 02:80` (đã được lọc an toàn nhờ `is_ethernet()` kiểm tra `subclass == 0x00`).
* Card **Intel 2.5GbE (`I225` / `I226` — họ `igc`)** và **Intel 10GbE (`ixgbe`)** cũng có `vendor = 0x8086` và `Class = 02:00`, nhưng thanh ghi ring descriptor khác với `e1000/e1000e`. Khi mở rộng hoặc gặp máy đời mới (Intel Gen 12+ dùng `I225-V`/`I226-V`), nên bổ sung:
  1. Kiểm tra sanity thanh ghi `STATUS` / `CTRL` trong `intel.rs` để từ chối an toàn các chip `igc`/`ixgbe`.
  2. Cân nhắc thêm driver **`Intel I225/I226` (`igc`, 2.5GbE)** ngay sau hoặc song song với Atheros, vì đây là chip LAN onboard rất phổ biến trên mainboard PC hiện đại (2021–2026) bên cạnh Realtek RTL8125!

---

## 4. Quy Trình Kiểm Thử Cho Mỗi Driver Mới

Mỗi giai đoạn được thực hiện thành một task nhỏ độc lập theo đúng `AI_RULES.md`:
1. Cấp khung MMIO riêng + khai báo static DMA rings căn lề trang 4 KiB.
2. Cài đặt `NetDevice` (`driver_name`, `mac_address`, `is_link_up`, `stop`, `transmit`, `receive`).
3. Nối vào `probe_candidate()` trong `kernel/src/network.rs`.
4. Kiểm thử tự động trên QEMU (với các card QEMU giả lập được như `virtio-net-pci`, `usb-net`) xác nhận đủ 4 bước: **Nhận MAC thật → Link Up → ARP Probe/Reply → DHCP Bound + Ping ICMP & SMB**.

---

## 5. Kế Hoạch Mở Rộng Hỗ Trợ Card Wi-Fi (Wireless LAN) Cho Easy OS

### 5.1. Bối cảnh kiến trúc mạng hiện tại (`crate::net`)
- **Môi trường:** Rust `#![no_std]`, không dùng `alloc` (hoặc cấp phát tĩnh qua `OffsetPageTable` + buffer DMA liên tục vật lý).
- **Tầng trừu tượng phần cứng (`crate::net::device`):**
  - `trait NetDevice` giao tiếp bằng raw Ethernet frame `802.3` (`transmit(&mut self, frame: &[u8])`, `receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError>`).
  - `pci_scan_network()` quét toàn bộ bus PCI `0..=255` tìm `Class = 0x02` (Network Controller). Hiện tại chỉ nhận các thiết bị Ethernet (`subclass == 0x00`: Intel GbE, Realtek RTL8139/8168/8125, AMD PCnet) và bỏ qua Wi-Fi (`subclass == 0x80`).
- **Tầng giao thức (`crate::network`):** Đã hỗ trợ `poll_network(&mut dyn NetDevice)`, ARP, ICMP Ping, DHCP và fallback IP tĩnh `10.0.2.15`.
- **Hệ thống tệp (`crate::vfs`):** Đã tách lớp VFS thống nhất cho RAMFS và FAT32 (có thể dùng để nạp tệp firmware nhị phân từ ổ đĩa khi cần).

### 5.2. Yêu cầu kỹ thuật khi bổ sung Wi-Fi (`Class = 0x02, Subclass = 0x80`)
Khác với Ethernet có dây, driver Wi-Fi trong Easy OS cần giải quyết thêm 3 lớp trung gian trước khi nối vào `trait NetDevice`:
1. **Nạp Firmware nhị phân (Firmware Loading):** Đọc tệp microcode (`.ucode` / `.bin`) từ hệ thống tệp VFS/FAT32 nạp vào bộ nhớ chip Wi-Fi qua DMA.
2. **Tầng điều khiển IEEE 802.11 (MLME / MAC80211 tối giản):**
   - Quét mạng (Beacon / Probe Request & Probe Response) để lấy danh sách SSID, kênh tần số, BSSID và chuẩn bảo mật.
   - Quy trình kết nối: Authentication → Association → Data transfer.
   - Chuyển đổi khung truyền qua lại giữa **IEEE 802.11 frame** (3 địa chỉ MAC) và **Ethernet II frame (`802.3`)** để tái sử dụng nguyên vẹn tầng ARP/IP/DHCP/ICMP hiện có của `NetDevice`.
3. **Bảo mật kết nối (WPA2-PSK):** Hỗ trợ EAPOL 4-Way Handshake (PBKDF2-SHA1, HMAC-SHA1/256, AES Key Wrap) và mã hóa/giải mã gói dữ liệu AES-CCMP.

### 5.3. Hai hướng triển khai ưu tiên
- **Hướng A — Wi-Fi qua USB Tethering (RNDIS / CDC-NCM) [Khuyến nghị làm trước]:**
  - Khi hoàn thiện USB Host Controller (xHCI/EHCI), triển khai driver chuẩn **USB CDC-NCM** hoặc **RNDIS**.
  - Cho phép cắm điện thoại Android (bật *USB Tethering*) để dùng Wi-Fi/4G ngay lập tức.
  - **Ưu điểm:** Thiết bị USB giao tiếp trực tiếp bằng khung `802.3` Ethernet chuẩn, cắm thẳng vào `trait NetDevice` mà không cần nạp firmware hay xử lý WPA2 trong kernel.
- **Hướng B — Driver Wi-Fi PCIe trực tiếp (`Class = 0x02, Subclass = 0x80`):**
  - **Intel Wireless (`0x8086` — họ `iwlwifi` như AC 7265 / 8265 / 9560 / AX200 / AX210):** Tài liệu cấu trúc hàng đợi TX/RX và định dạng firmware `.ucode` công khai rõ ràng nhất.
  - **Realtek PCIe Wi-Fi (`0x10EC` — họ `rtw88` như RTL8821CE / RTL8822CE):** Phổ biến trên laptop giá rẻ và card PCIe rời.

### 5.4. Prompt mẫu dùng để yêu cầu AI triển khai bước tiếp theo
> *(Copy đoạn prompt dưới đây kèm theo các file `device.rs`, `network.rs`, `vfs.rs` khi bắt đầu làm phần Wi-Fi)*

```text
Tôi đang phát triển kernel Easy OS bằng Rust `#![no_std]` (x86_64, không dùng `alloc`). Hệ thống mạng hiện tại đã có `trait NetDevice` giao tiếp bằng raw Ethernet frame (`802.3`), `pci_scan_network()` quét bus PCI (`Class = 0x02`), tầng mạng ARP/ICMP/DHCP (`network.rs`) và hệ thống tệp `Vfs` đọc được file từ phân vùng FAT32.

Hãy giúp tôi thiết kế và triển khai hỗ trợ Wi-Fi theo từng bước cuốn chiếu mà không làm thay đổi interface của `trait NetDevice`:
1. Mở rộng `crate::net::device` để nhận diện thiết bị Wi-Fi PCI (`class_code == 0x02 && subclass == 0x80`) và tách riêng thông tin `PciNetInfo::is_wifi()`.
2. Thiết kế kiến trúc module `crate::net::wifi` gồm:
   - Lớp chuyển đổi khung truyền `802.11 <-> 802.3` bọc bên ngoài driver phần cứng để implement trực tiếp `trait NetDevice` cho tầng IP/DHCP hiện tại.
   - Cơ chế nạp firmware nhị phân từ `Vfs` vào buffer DMA tĩnh liên tục vật lý.
   - State machine kết nối Wi-Fi (Scan SSID -> Auth -> Assoc -> WPA2-PSK 4-Way Handshake -> Connected).
3. Viết trước khung giao diện `WifiHardware` trait và bộ chuyển đổi `802.11 <-> 802.3` thuần `no_std` (không dùng `alloc`), sau đó chọn một dòng phần cứng cụ thể (Intel `iwlwifi` hoặc USB `CDC-NCM`) để triển khai chi tiết.
```

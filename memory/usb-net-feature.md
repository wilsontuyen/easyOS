---
name: usb-net-feature
description: Hỗ trợ card mạng USB LAN (ASIX AX88772 + CDC-ECM/Realtek) qua tầng xHCI
metadata:
  type: project
---

Tetra kernel/src/usb_net/{mod,asix_ax88772,cdc_ecm}.rs: trait UsbNicOps + UsbNetDevice implements NetDevice, không dùng alloc, buffer cố định.
Log prefix: [USB-NET], [AX88772], [CDC-ECM] ghi vao System Log (crate::log).
Sửa: main.rs (mod usb_net, them log "[USB-NET] start boot probe" truoc poll_and_register, sua log [xHCI] OK dung usb::device_count()), xhci.rs (them bulk_recv_poll khong block, khong doi xhci::start/USB-MSD), network.rs (NicBackend::UsbNet, kich hoat USB khi khong co PCI/Wi-Fi, poll_links(xhci)), drive_manager.rs (poll_and_register khi quet o USB).
Trinh thiet bi ASIX (VID 0x0B95, PID 0x7720/0x772A/0x772B) chay ngay khi boot; CDC-ECM quet configuration, Realtek 0x0BDA/0x8152/0x8153/0x8156 dung SET_CONFIGURATION(2), MAC doc tu string iMACAddress.

=== ASIX EP0 Vendor Request chuan (2026-12-23) ===
- `asix_ax88772.rs` viet lai toan bo bo dieu khien theo Linux asix_devices.c/asix_common.c:
  * Thay `REQ_REG=0x00` bang tap lenh chuan: SW_RESET(0x20), SW_PHY_SELECT(0x22), WRITE_GPIOS(0x1F), WRITE_NODE_ID(0x13), WRITE_MEDIUM_MODE(0x1B), WRITE_RX_CTL(0x10), READ_MEDIUM_STATUS(0x1A), ...
  * Chuoi init: GPIOS(0x00B0) -> SW_PHY_SELECT(0x01) -> SW_RESET(0x0028 IPPD|PRTE) -> delay -> SW_RESET(0x0008 IPRL) -> READ_NODE_ID lay MAC -> WRITE_RX_CTL(0x0000) -> WRITE_MEDIUM_MODE(0x0336) -> WRITE_RX_CTL(0x0088).
  * Log chuan o tung buoc: [AX88772] sw_reset/read_mac/medium_mode/rx_ctl.
  * Giu nguyen ky hieu `init(xhci, dev)` va `link_up(xhci, dev)`, khong su dung `XHCI.as_mut()` ben trong.

=== Sửa #DF double fault (2026-12-23) ===
1. Xoa aliased &mut XHCI (UB): UsbNicOps::init(&mut self, xhci: &mut XhciController, dev) va link_up(...) nhan xhci tu goi goi ngoai cung; xoa toan bo `unsafe { crate::XHCI.as_mut() }` trong asix_ax88772.rs va usb_net/mod.rs (init/link_up/regs/poll_links). transmit/receive con dung XHCI.as_mut() nhung la borrows scope, khong alias voi poll_and_register/poll_links (da ket thuc truoc) -> an toan.
2. Giam kich thước UsbNetDevice tren stack: 3 bo dem rx/stage/tx (2KiB x 3 = ~6KiB) duoc luu o mang static mut RX_BUFS/TX_BUFS/STAGE_BUFS chi boi dev_idx; UsbNetDevice nho gon (~160 byte), khoi tao truc tiep vao slot DEVICES, khong tao tren stack roi move. take_device() tra nho, khong tran stack GUI/syscall 16 KiB.
3. Khong chinh sua file Wi-Fi dung chung (net/wifi/*). Khong them serial log moi. USB-MSD va PCI LAN khong thay doi hanh vi.
cargo check -p kernel: 0 loi, canh bao giam (283->275). cargo build: tao ISO EasyOS v9.9.iso (54.4M) tai D:\SOFT\ISO\Easy OS\.
CAN XAC NHAN: dia chi thanh ghi ASIX + bit lien ket lay tu datasheet, chua chay may thao. CDC-ECM coi lien ket sau bind.

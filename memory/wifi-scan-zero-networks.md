---
name: wifi-scan-zero-networks
description: Wi-Fi quét không nhận được mạng nào (0 mạng) vì poll_scanned_network luôn tra None
metadata:
  type: project
---

Nguyên nhân: `IwlWifiCard::poll_scanned_network()` (`kernel/src/net/wifi/iwlwifi.rs:2715-2717`) luôn trả về `None`, vì vậy `WifiNetAdapter::drain_scan_results()` (`kernel/src/net/wifi/mod.rs`) không bao giờ thêm mạng vào danh sách, `scanned_count` về 0 vĩnh viễn và màn hình hiển thị "0Malgré".

Hai vấn đề đóng góp:
1. `handle_common_notif` xử lý thông báo `SCAN_COMPLETE_UMAC (0x0F)` nhưng chỉ tắt cờ `umac_scan_active` và đếm bộ đếm; chú thích trong code ghi "(no BSS list parsed yet)" — không bao giờ phân tích danh sách BSS từ quét vi mã.
2. `receive_80211` nhận `RX_MPDU (0xC1)` chỉ sao chép thô MPDU vào đệm gọi và trả về độ dài; nó không phân loại khung, không phân tích Beacon/Probe Response qua `mlme::parse_beacon_or_probe_resp`, và không lưu kết quả đâu hết để `poll_scanned_network` trả về.

Phù án: (a) thêm hàng đợi kết quả quét nhỏ vào `IwlWifiCard`, phân tích Beacon/Probe Response từ MPDU RX và đẩy vào hàng đợi, `poll_scanned_network` lấy từ hàng đợi; (b) trong `poll_mlme`, sau 2 lượt UMAC scan hoàn thành không có kết quả BSS, tắt firmware scan và fallback về quét phần mềm từng kênh (Probe Request + Beacon/Probe Response) thay vì khởi động lại UMAC scan vô hạn.

Liên quan: [[kernel-multitasking-stability-fixes]], [[explorer-module-refactor]]

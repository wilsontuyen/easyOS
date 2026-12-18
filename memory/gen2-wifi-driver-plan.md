---
name: gen2-wifi-driver-plan
description: Kế hoạch triển khai driver Wi-Fi Intel Gen 2 TFH/RFH (9560/AX200/AX201/AX210/AX211)
metadata:
  type: project
---

1. Tạo `kernel/src/net/wifi/iwlwifi_gen2.rs`: `pub struct IwlWifiGen2Card` + `WifiPhy`, `probe_fuzzy` (PCI/APM, DMA ctx_info + RFH RX/TF Gen2, nạp firmware qua `iwl_context_info`, kick `UREG_CPU_INIT_RUN`, poll ALIVE, runtime MVM: INIT_EXTENDED_CFG/NVM_GET_INFO/TX_ANT_CFG/PHY_CFG, SCAN_CFG/SCAN_REQ_UMAC, parse RX_MPDU 0xC1).
2. `iwlwifi.rs`: widens `map_mmio`/`clear_pci_retry_timeout` sang `pub(crate)` (không thay đổi hành vi Gen 1); gen2 tái dùng.
3. `mod.rs`: thêm `pub mod iwlwifi_gen2`, biến thể `AnyWifiCard::Gen2`, delegate hết method.
4. `network.rs`: gọi `IwlWifiGen2Card::probe_fuzzy` trước cho Intel; nếu `None` (Gen 1 FH) mới gọi `IwlWifiCard::probe_fuzzy`. `iwlwifi.rs` không sửa nhánh Gen2TfhPending (bỏ trống, gen2 tự claim).
5. Verify: `cargo check -p kernel` 0 lỗi, không làm hỏng `iwlwifi.rs` (Gen 1 AC 8265).

Liên quan: [[audit-kernel-core]], [[ath9k-ar928x-support]].

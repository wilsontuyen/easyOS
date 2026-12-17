---
name: ath9k-unified-driver
description: Kế hoạch và quyết định tái cấu trúc driver ath9k chung AR9002/AR9003
metadata:
  type: project
---

## Mục tiêu
Tái cấu trúc `kernel/src/net/wifi/ath9k.rs` thành driver chung cả hai kiến trúc ath9k (AR9002 Legacy DMA, AR9003 EDMA FIFO), `#![no_std]`, không `alloc`, không mảng lớn lên stack, kiểm soát kích thước `.iso`.

## Quyết định kỹ thuật (đang thi công)

1. **Enumeration mới**:
   - `Ath9kChip::{None, Ar9280(0x080), Ar9285(0x0C0), Ar9287(0x180), Ar938x(0x1C0), Ar9485(0x240), Ar9462(0x280), Qca9565(0x2C0)}` thay cho `Ar9002Chip`.
   - `AtherosSiliconFamily::{LegacyAr9002, Ar9003, QcaAth10k, QcaAth11k12k, UnknownAtheros}`; `label(device_id, chip)` in vùng model chip.
   - `classify_atheros(vendor_id, mac_version, device_id)` phân loại, trả `(family, chip, Option<msg_unsupported>)`.

2. **Sửa `decode_ath9k_srev`**: `(srev >> 4) & 0xFFF` (không phải `& 0x0F`) và `srev & 0x0F` — bản cũ mã hóa sai không thể khớp các hằng `0x080/0x0C0/0x180/...`. Cùng sửa bản sao trong `mod.rs` (`decode_ath9k_srev_pair`).

3. **`probe_fuzzy`**:
   - vendor ≠ 0x168C/0x17CB → `Ok(None)`.
   - vendor 0x17CB → `UnsupportedGeneration("ath11k/ath12k")`, KHÔNG đục MMIO.
   - vendor 0x168C: wake D0, map BAR0, CHỈ ĐỌC `AR_SREV`, phân loại; dòng không hỗ trợ (ath10k QCA6174/QCA9377/QCA988x, SREV lạ) → `UnsupportedGeneration` có tên model, không ghi reg ath9k.
   - Hỗ trợ → cấp DMA, bringup theo family.

4. **AR9003 bringup (`bringup_ar9003_radio`)**: PLL theo chip (AR9485 giữ `init_ar9485_pll`; các chip còn lại bảng DPLL tham chiếu), `restore_eeprom_or_otp` (đã có) + nạp `rx_mask`/`tx_mask` từ `eep_buf[32]` (tx = nibble thấp, rx = nibble cao; mặc định per chip: 1T1R → 0x01/0x01 cho AR9485/QCA9565, 2T2R → 0x03/0x03 cho AR9462/AR938x), `reset_ar9003_to_channel` (tên mới từ `reset_ar9485_to_channel`) có **dừng DMA sạch** trước reset (DIAG_RX_DIS|ABORT, CR=RXD đợi tắt RXE, Q_TXD=0x03FF đợi tắt Q_TXE) rồi mới hạ PHY_ACTIVE + reset RTC, INI per chip, NF cal AR9003, check RF-Kill GPIO AR9003 (cảnh báo, không treo boot).

5. **AR9002**: giữ nguyên logic đã chạy (AR9285_MODES_2G20, set_ar9002_synth_freq_2g, load_and_start_ar9002_nfcal, transmit_legacy_ar9002); `reset_ar9002_to_channel` đã có dừng DMA sạch.

6. **TX Unicast Duration (AR9003 `Ar9003Txc`)**: `txc.ctl15 = 314 (1M CCK) / 60 (6M OFDM)` cho unicast; `txc.ctl18 = chain_sel << 2` với chain_sel theo `tx_mask` (0x01 AR9485/QCA9565, 0x03 AR9462, per-EEPROM AR938x mặc định 0x03).

7. **INI AR9003**: module mới `kernel/src/net/wifi/ar9003_initvals.rs`, overlay DPLL/synth/PMU tối thiểu cho AR938x/AR9462/QCA9565 (2.4 GHz HT20), tái bảng AR9485 đã có cho MAC/BB/Radio core và gain; các giá trị chip mới đánh dấu THAM CHIẾU, cần máy thật.

8. **`tune_channel`**: nhánh AR9003 dùng `fast_tune_ar9003_2g`; fallback reset đầy đủ khi `RFBUS_GRANT` không ổn định (giống AR9285).

9. **Unit tests** (`#[cfg(test)] mod tests` trong ath9k.rs): decode AR_SREV 7 chip, channelSel 2.4 GHz AR9002 & AR9003, checksum `Ar9003Txc`, classify_atheros. Chạy bằng crate riêng vì `cargo test` không hỗ trợ kernel bare-metal.

10. `mod.rs`: `pub mod ath9k;` bỏ `#[cfg(not(test))]` để module biên dịch dưới `cfg(test)` (cho unit test); thêm `pub mod ar9003_initvals;`. Sửa `decode_ath9k_srev_pair` cùng lỗi mask. `label()`接受 `chip: Ath9kChip`.

11. `network.rs`: gọi `Ath9kCard::probe_fuzzy` cho vendor 0x17CB cũng (báo unsupported qua stage).

## Ràng buộc
- Không thay đổi `WifiNetAdapter::pump_mlme_rx`.
- `cargo check` sạch (không cảnh báo mới do code wifi), test const fn phải đúng logic (xác minh bằng crate độc lập).

## Kết quả xác minh (2026-12-17)
- `decode_ath9k_srev` **khôi phục đúng chuẩn phần cứng** (`ath9k_hw_read_revisions`):
  ```rust
  if (srev & 0xFF) == 0xFF {
      ((srev & 0xFFFC_0000) >> 12, (srev >> 8) & 0x0F)
  } else {
      ((srev >> 4) & 0x0F, srev & 0x07)
  }
  ```
  Đồng bộ `decode_ath9k_srev_pair` trong `mod.rs`.
- Unit test `decode_ath9k_srev_all_chips()` viết lại theo định dạng silicon thật `(mac_version << 12) | (mac_rev << 8) | 0xFF`: 7 case + 1 case legacy.
- Thêm `log_warn!` trong `probe_fuzzy` khi `unsupported_msg` (in `dev_id, srev, mac_version, mac_rev`).
- **Sửa 3 hằng số AR9003:**
  - `AR9003_PHY_CCA`: `0xA2C8` → `0x9E1C` (`AR_AGC_BASE 0x9E00 + 0x1C`).
  - Thêm `AR9003_PHY_RX_DELAY = 0xA254`, dùng thay `AR_PHY_RX_DELAY (0x9914)` trong `reset_ar9003_to_channel`.
  - Thêm `AR_CR_RXE_AR9003 = 0x0000_000C`, dùng trong `wait_reg(AR_CR, ...)` của `reset_ar9003_to_channel` (AR9002 giữ `0x0004`).
- **`init_ar9485_pll()`:** `AR_RTC_PLL_CONTROL = 0x1142C` (Linux AR9485/9565, không phải `0x142C`), `udelay_approx(1000)`, ghi `AR_RTC_PLL_CONTROL2 (0x7018) = 0`.
- **`set_ar9485_synth_freq_2g()`:** bỏ `<< 2` trên `chan_sel` (Linux ghi `SYNTH7 = chan_sel | (1<<30)`, không shift); `SYNTH4 bit 1` chỉ ghi khi chip != AR9485.
- **`bringup_ar9003_radio()`:** `AR_WA` bit 14+17 cho AR9485 (Linux hw.c), bit 14+13 cho các chip AR9003 khác.
- **`load_and_start_ar9003_nfcal()`:** trình tự `ENABLE_NF` → clear `NO_UPDATE_NF` → set `NF` trên `AR9003_PHY_AGC_CONTROL (0xA2C4)`; chỉ ghi chain 0. Thêm log `CCA before/after + AGC` để chẩn đoán sai giá trị CCA.
- **`fast_tune_ar9003_2g()`:** AR9485 gọi `reset_ar9003_to_channel(channel)` (reset đầy đủ, không qua fast-tune).
- **`check_ar9003_rf_kill()`:** đọc `AR_GPIO_IN (0x404C)` thay vì `0x4054`; mask `AR9300_GPIO_IN_VAL = 0x0001_FFFF`; chỉ `log_warn!`, không chặn boot.
- **Logs AR9003 mới (tối đa 5 tham số `{}` mỗi dòng):**
  - `restore_eeprom_or_otp`: warn nếu EEPROM/OTP không hợp lệ; info khi nạp thành công (`eep, gain, feat, rf_silent, rx_mask`).
  - `bringup_ar9003_radio`: info cuối (`srev, eep, ACT, CCA, SYNTH7`).
  - `tune_channel` (nhánh Ar9003): log trước-tune `A3prev ch{}: TFC={} RFC={} FCS={} QTXE={}` (kênh trước đó), sau-tune 2 dòng `A3 ch{}` và `A3HW ch{}`.
  - `try_pop_edma_rx_queue`: `serial_println!` + `log_warn!` (giới hạn 3 lần/kênh qua trường `rx_drop_logged`) khi `AR_RX_DONE` set nhưng bỏ gói.
- `cargo check -p kernel`: 218 warning = baseline, không mới; `cargo build` OK → ISO `EasyOS v6.87.iso`.
- Verifier crate `/d/tmp/ath9k_selftest`: **ALL TESTS PASSED**.
- `cargo check --tests` không compile được (kernel bare-metal `#![no_std]` có `panic_handler` riêng) — xác minh qua verifier crate.
- Giá trị DPLL/PMU AR938x/AR9462/QCA9565 trong `ar9003_initvals.rs` vẫn là THAM CHIẾP, cần xác nhận máy thật.

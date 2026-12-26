//! Driver phần cứng gốc (`#![no_std]`, không cần tệp firmware ngoài) cho toàn bộ họ
//! **Qualcomm Atheros `ath9k` (`vendor = 0x168C`)**, hỗ trợ song song cả hai kiến trúc silicon:
//! 1. **Kiến trúc `AR9002` Legacy Linked-List DMA** (`struct ar5416_desc`, `AR_RXDP` / `AR_CR_RXE = 0x04`):
//!    - **AR9280** (`PCI 168c:0029`/`002a`, `SREV 0x080`, 2T2R, `eeprom_def`)
//!    - **AR9285** (`PCI 168c:002b`/`002c`, `SREV 0x0C0`, 1T1R 2.4 GHz, `eeprom_4k`, hiệu chuẩn CLC + PA)
//!    - **AR9287** (`PCI 168c:002d`/`002e`, `SREV 0x180`, 2T2R 2.4 GHz, `eeprom_9287`, Async FIFO v1.3+)
//! 2. **Kiến trúc `AR9003` EDMA FIFO** (`ar9003_rxs` 48B, `ar9003_txc` 128B, `ar9003_txs` 36B):
//!    - **AR938x** (`SREV 0x1C0`, 2T2R, EEPROM/OTP `ar9300_eeprom`)
//!    - **AR9485** (`PCI 168c:0032`/`0037`, `SREV 0x240`, 1T1R 2.4 GHz, giải nén `ar9300_eeprom`/OTP)
//!    - **AR9462** (`SREV 0x280`, 2T2R)
//!    - **QCA9565/AR9565** (`PCI 168c:0036`, `SREV 0x2C0`, 1T1R)
//!
//! Các dòng **ngoài họ ath9k** cùng `vendor = 0x168C` (ath10k: QCA6174/QCA9377/QCA988x) và
//! `vendor = 0x17CB` (ath11k/ath12k) được phân loại thành `AthBringupStage::UnsupportedGeneration`
//! với tên model rõ ràng; driver **KHÔNG** ghi thanh ghi ath9k vào các dòng đó.
//!
//! Giải mã `AR_SREV (0x4020)`: nếu byte thấp = 0xFF thì `mac_version` lấy từ bits [31:18] qua
//! mask `0xFFFC_0000` và `mac_rev` từ bits [15:8]; ngược lại `mac_version` ở bits [7:4],
//! `mac_rev` ở bits [2:0] (khớp `ath9k_hw_read_revisions`). Toàn bộ địa chỉ thanh ghi MAC/PHY,
//! khởi tạo PLL, đọc EEPROM/OTP,
//! nội suy bảng công suất `PDADC`/`OLPC`, nạp bảng INI và quản lý vòng DMA được đối chiếu 1:1 với
//! đặc tả phần cứng Qualcomm Atheros `ath9k` (Dual BSD/ISC).

#![allow(dead_code)]

use crate::{
    memory::FRAME_ALLOCATOR,
    net::{
        device::{delay_ms, wake_pci_d0, NetError, PciNetInfo},
        wifi::{
            ar9002_initvals::{
                AR9280_COMMON, AR9280_MODES_2G20, AR9280_PCIE_SERDES, AR9280_RX_GAIN_13DB_2G20,
                AR9280_RX_GAIN_23DB_2G20, AR9280_RX_GAIN_ORIG_2G20, AR9280_TX_GAIN_HIGH_PWR_2G20,
                AR9280_TX_GAIN_ORIG_2G20, AR9285_COMMON, AR9285_MODES_2G20,
                AR9285_TX_GAIN_HIGH_PWR_2G20, AR9285_TX_GAIN_ORIG_2G20,
                AR9285_TX_GAIN_XE20_HIGH_2G20, AR9285_TX_GAIN_XE20_NORM_2G20,
                AR9287_CCK_FIR_NORMAL, AR9287_COMMON, AR9287_MODES_2G20, AR9287_RX_GAIN_2G20,
                AR9287_TX_GAIN_2G20,
            },
            ar9485_initvals::{
                AR9485_BB_CORE, AR9485_BB_POSTAMBLE_2G20, AR9485_BB_PREAMBLE, AR9485_MAC_CORE,
                AR9485_MAC_POSTAMBLE_2G20, AR9485_PCIE_SERDES, AR9485_RADIO_CORE,
                AR9485_RADIO_POSTAMBLE, AR9485_RX_GAIN_WO_XLNA, AR9485_RX_GAIN_XLNA,
                AR9485_SOC_PREAMBLE, AR9485_TX_GAIN_GREEN_OB_DB_2G20,
                AR9485_TX_GAIN_GREEN_SPUR_2G20, AR9485_TX_GAIN_HIGH_OB_DB_2G20,
                AR9485_TX_GAIN_HIGH_POWER_2G20, AR9485_TX_GAIN_LOW_OB_DB_2G20,
            },
            frame::MAX_DOT11_FRAME_LEN,
            mlme::{channel_to_freq_mhz, parse_beacon_or_probe_resp},
            ScannedNetwork, WifiPhy,
        },
    },
    pci, serial_println,
};
use crate::{log_info, log_warn};
use core::{
    ptr::{copy_nonoverlapping, read_volatile, write_bytes, write_volatile},
    sync::atomic::{fence, Ordering},
};
use x86_64::{
    instructions::port::Port,
    structures::paging::{
        Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate,
    },
    PhysAddr, VirtAddr,
};

const MMIO_ATH9K_BASE: u64 = 0xffff_c002_0500_0000;
const MMIO_ATH9K_SPAN: u64 = 0x0008_0000;
const BAR0_ATH9K_BYTES: u64 = 0x0002_0000; // 128 KiB BAR0 cho toàn bộ dải MAC/PHY/OTP/SYNTH

// Bố cục vùng đệm DMA 32-bit liên tục (36 trang = 144 KiB = 0x24000, không dùng stack GUI)
const ATH_DMA_PAGES: usize = 36;
const HP_RX_COUNT: usize = 8; // <= độ sâu FIFO phần cứng HP (16) của AR9003
const LP_RX_COUNT: usize = 48; // <= độ sâu FIFO phần cứng LP (128) của AR9003
const LEGACY_RX_COUNT: usize = 48; // Số descriptor danh sách liên kết RX của AR9002
const LEGACY_TX_COUNT: usize = 16; // Số descriptor TX của AR9002
const RX_BUF_STRIDE: usize = 2048;
const RX_STATUS_BYTES: usize = 48; // sizeof(struct ar9003_rxs) = 12 * 4
const RX_DATABUF_BYTES: u32 = (RX_BUF_STRIDE - RX_STATUS_BYTES) as u32; // 2000

const TXC_RING_COUNT: usize = 16; // 16 * 128 B = 2048 B
const TXS_RING_COUNT: usize = 32; // 32 * 36 B = 1152 B
const TX_BUF_COUNT: usize = 8; // 8 * 2048 B = 16384 B

// Offset dùng cho AR9003 EDMA:
const OFF_HP_RX_BUFS: usize = 0x00000; // 8 * 2048 = 16 KiB (0x00000..0x04000)
const OFF_LP_RX_BUFS: usize = 0x04000; // 48 * 2048 = 96 KiB (0x04000..0x1C000)
// Offset dùng cho AR9002 Legacy DMA:
const OFF_LEG_RX_BUFS: usize = 0x00000; // 48 * 2048 = 96 KiB (0x00000..0x18000)
const OFF_LEG_RX_DESCS: usize = 0x18000; // 48 * 128 B = 6 KiB (0x18000..0x19800)
const OFF_LEG_TX_DESCS: usize = 0x1C000; // 16 * 128 B = 2 KiB (0x1C000..0x1C800)

// Offset dùng chung / AR9003 TX + vùng nháp EEPROM (tuyệt đối không đặt mảng lớn lên stack):
const OFF_TXC_RING: usize = 0x1C000; // 16 * 128 = 2 KiB (0x1C000..0x1C800)
const OFF_TXS_RING: usize = 0x1D000; // 32 * 36 = 1152 B (0x1D000..0x1D480)
const OFF_TX_BUFS: usize = 0x1E000; // 8 * 2048 = 16 KiB (0x1E000..0x22000)
const OFF_EEP_UNPACK: usize = 0x22000; // 4096 B vùng giải nén EEPROM / bảng nháp VPD PDADC
const OFF_EEP_RAW: usize = 0x23000; // 4096 B vùng đọc thô EEPROM/OTP
const AR9300_EEPROM_STRUCT_BYTES: usize = 1088;

const ATHEROS_VENDOR_ID: u32 = 0x168C;

// Mã phiên bản silicon `macVersion` sau khi giải mã `AR_SREV` (`reg.h:782-805`)
const AR_SREV_VERSION_9280: u32 = 0x080;
const AR_SREV_VERSION_9285: u32 = 0x0C0;
const AR_SREV_VERSION_9287: u32 = 0x180;
const AR_SREV_VERSION_938X: u32 = 0x1C0;
const AR_SREV_VERSION_9485: u32 = 0x240;
const AR_SREV_VERSION_9462: u32 = 0x280;
const AR_SREV_VERSION_9565: u32 = 0x2C0;

const ATHEROS_VENDOR_ATH11K: u32 = 0x17CB; // ath11k/ath12k, không thuộc họ ath9k

// ============================================================================
// Thanh ghi MAC / DMA / QCU / DCU / RTC dùng chung giữa AR9002 và AR9003
// ============================================================================
const AR_CR: usize = 0x0008;
const AR_RXDP: usize = 0x000C; // Con trỏ danh sách descriptor RX của AR9002
const AR_CFG: usize = 0x0014;
const AR_RXBP_THRESH: usize = 0x0018;
const AR_IER: usize = 0x0024;
const AR_TXCFG: usize = 0x0030;
const AR_RXCFG: usize = 0x0034;
const AR_TOPS: usize = 0x0044;
const AR_RXNPTO: usize = 0x0048;
const AR_TXNPTO: usize = 0x004C;
const AR_RPGTO: usize = 0x0050;
const AR_DATABUF_SIZE: usize = 0x0060;
const AR_GTXTO: usize = 0x0064;
const AR_CST: usize = 0x006C;
const AR_HP_RXDP: usize = 0x0074;
const AR_LP_RXDP: usize = 0x0078;

const AR_Q0_TXDP: usize = 0x0800;
const AR_Q_STATUS_RING_START: usize = 0x0830;
const AR_Q_STATUS_RING_END: usize = 0x0834;
const AR_Q_TXE: usize = 0x0840;
const AR_Q_TXD: usize = 0x0880;
const AR_Q0_MISC: usize = 0x09C0;

const AR_D0_QCUMASK: usize = 0x1000;
const AR_D_GBL_IFS_SIFS: usize = 0x1030;
const AR_D0_LCL_IFS: usize = 0x1040;
const AR_D_GBL_IFS_SLOT: usize = 0x1070;
const AR_D0_RETRY_LIMIT: usize = 0x1080;
const AR_D_GBL_IFS_EIFS: usize = 0x10B0;
const AR_D_GBL_IFS_MISC: usize = 0x10F0;
const AR_D0_MISC: usize = 0x1100;

const AR5416_EEPROM_OFFSET: usize = 0x2000;

const AR_RC: usize = 0x4000;
const AR_WA: usize = 0x4004;
const AR_PCIE_PM_CTRL: usize = 0x4014;
const AR_SREV: usize = 0x4020;
const AR_AHB_MODE: usize = 0x4024;
const AR_INTR_SYNC_CAUSE_CLR: usize = 0x4028;
const AR_INTR_SYNC_ENABLE: usize = 0x402C;
const AR_INTR_ASYNC_MASK: usize = 0x4030;
const AR_INTR_SYNC_MASK: usize = 0x4034;
const AR_INTR_ASYNC_ENABLE: usize = 0x403C;

// Khác biệt địa chỉ GPIO / EEPROM Status giữa AR9002 và AR9003 (`reg.h:1177-1260`)
const AR9002_GPIO_INPUT_EN_VAL: usize = 0x4054;
const AR9002_GPIO_IN_OUT: usize = 0x4048;
const AR_FCS_FAIL: usize = 0x8094;
const AR_TFCNT: usize = 0x80EC;
const AR_RFCNT: usize = 0x80F0;
const AR_RCCNT: usize = 0x80F4;
const AR_CCCNT: usize = 0x80F8;
const AR9002_EEPROM_STATUS_DATA: usize = 0x407C;
const AR9002_OBS: usize = 0x4080;

const AR9003_GPIO_OE_OUT: usize = 0x4050;
// Đọc mức logic GPIO đầu vào của AR9003 (thay vì Output Enable 0x4050).
const AR_GPIO_IN: usize = 0x404C;
const AR9300_GPIO_IN_VAL: u32 = 0x0001_FFFF;
const AR9003_GPIO_OUTPUT_MUX1: usize = 0x4068;
const AR9003_GPIO_OUTPUT_MUX2: usize = 0x406C;
const AR9003_GPIO_OUTPUT_MUX3: usize = 0x4070;
const AR9003_EEPROM_STATUS_DATA: usize = 0x4084;

const AR_RTC_RC: usize = 0x7000;
const AR_RTC_PLL_CONTROL: usize = 0x7014;
const AR_RTC_PLL_CONTROL2: usize = 0x7018;
const AR_RTC_RESET: usize = 0x7040;
const AR_RTC_STATUS: usize = 0x7044;
const AR_RTC_SLEEP_CLK: usize = 0x7048;
const AR_RTC_FORCE_WAKE: usize = 0x704C;

// Dải thanh ghi Analog Shift của AR9002 (`0x7800..0x78B8`, bắt buộc trễ 100 us sau mỗi lần ghi)
const AR9287_AN_RF2G3_CH0: usize = 0x7808;
const AR_AN_RF2G1_CH0: usize = 0x7810;
const AR9285_AN_RF2G1: usize = 0x7820;
const AR9285_AN_RF2G2: usize = 0x7824;
const AR9285_AN_RF2G3: usize = 0x7828;
const AR9285_AN_RF2G4: usize = 0x782C;
const AR9285_AN_RF2G5: usize = 0x7830;
const AR_AN_RF2G1_CH1: usize = 0x7834;
const AR9285_AN_RF2G6: usize = 0x7834;
const AR9285_AN_RF2G7: usize = 0x7838;
const AR9285_AN_RF2G8: usize = 0x783C;
const AR9285_AN_RF2G9: usize = 0x7840;
const AR9285_AN_RXTXBB1: usize = 0x7854;
const AR9287_AN_RF2G3_CH1: usize = 0x785C;
const AR_AN_SYNTH9: usize = 0x7868;
const AR9285_AN_TOP2: usize = 0x7868;
const AR9285_AN_TOP3: usize = 0x786C;
const AR_AN_TOP1: usize = 0x7890;
const AR_AN_TOP2: usize = 0x7894;
const AR9287_AN_TXPC0: usize = 0x7898;
const AR9287_AN_TOP2: usize = 0x78B4;

const AR_STA_ID0: usize = 0x8000;
const AR_STA_ID1: usize = 0x8004;
const AR_BSS_ID0: usize = 0x8008;
const AR_BSS_ID1: usize = 0x800C;
const AR_TIME_OUT: usize = 0x8014;
const AR_RSSI_THR: usize = 0x8018;
const AR_USEC: usize = 0x801C;
const AR_MAX_CFP_DUR: usize = 0x8038;
const AR_RX_FILTER: usize = 0x803C;
const AR_MCAST_FIL0: usize = 0x8040;
const AR_MCAST_FIL1: usize = 0x8044;
const AR_DIAG_SW: usize = 0x8048;
const AR_DEF_ANTENNA: usize = 0x8058;
const AR_AES_MUTE_MASK0: usize = 0x805C;
const AR_AES_MUTE_MASK1: usize = 0x8060;
const AR_BSSMSKL: usize = 0x80E0;
const AR_BSSMSKU: usize = 0x80E4;
const AR_PHY_ERR: usize = 0x810C;
const AR_RXFIFO_CFG: usize = 0x8114;
const AR_MAC_PCU_LOGIC_ANALYZER: usize = 0x8264;
const AR_2040_MODE: usize = 0x8318;
const AR_SELFGEN_MASK: usize = 0x832C;
const AR_PCU_TXBUF_CTRL: usize = 0x8340;
const AR_PCU_MISC_MODE2: usize = 0x8344;
const AR_MAC_PCU_ASYNC_FIFO_REG3: usize = 0x8358;

// ============================================================================
// Thanh ghi PHY riêng của dòng AR9002 (`ar9002_phy.h`)
// ============================================================================
const AR9002_PHY_BASE: usize = 0x9800;
const AR9002_PHY_TURBO: usize = 0x9804;
const AR9002_PHY_TEST2: usize = 0x9808;
const AR9002_PHY_TIMING3: usize = 0x9814;
const AR9002_PHY_ACTIVE: usize = 0x981C;
const AR9002_PHY_RF_CTL2: usize = 0x9824;
const AR9002_PHY_RF_CTL3: usize = 0x9828;
const AR9002_PHY_ADC_CTL: usize = 0x982C;
const AR9002_PHY_ADC_SERIAL_CTL: usize = 0x9830;
const AR9002_PHY_RF_CTL4: usize = 0x9834;
const AR9002_PHY_SETTLING: usize = 0x9844;
const AR9002_PHY_RXGAIN: usize = 0x9848;
const AR9002_PHY_DESIRED_SZ: usize = 0x9850;
const AR9002_PHY_AGC_CONTROL: usize = 0x9860;
const AR9002_PHY_CCA: usize = 0x9864;
const AR9280_PHY_MINCCA_PWR_MASK: u32 = 0x1FF0_0000; // bits [28:20] của AR9002_PHY_CCA (0x9864) cho AR9280/AR9285/AR9287
const AR_PHY_AGC_CONTROL_NF: u32 = 0x0000_0002;
const AR_PHY_AGC_CONTROL_ENABLE_NF: u32 = 0x0000_8000;
const AR_PHY_AGC_CONTROL_NO_UPDATE_NF: u32 = 0x0002_0000;
const AR_PHY_AGC_CONTROL_CAL: u32 = 0x0000_0001;
const AR_DIAG_FORCE_RX_CLEAR: u32 = 0x0010_0000;
const AR9002_PHY_SYNTH_CONTROL: usize = 0x9874;

// ============================================================================
// Thanh ghi NF calibration riêng của AR9003 (ar9003_phy.h / ar9003_nfcal)
// ============================================================================
/// Min CCA Power field (bits [28:20]) của thanh ghi PHY_CCA chain 0 trên AR9003.
/// AR_AGC_BASE 0x9E00 + 0x1C = AR_PHY_CCA_0 trong ar9003_phy.h.
/// THAM CHIẾU: địa chỉ cần xác nhận trên máy thật AR9003.
const AR9003_PHY_CCA: usize = 0x9E1C;
const AR9003_PHY_MINCCA_PWR_MASK: u32 = 0x1FF0_0000;
/// AR_SM_BASE 0xA200 + 0x54 = AR_PHY_RX_DELAY trên AR9003 (ar9003_phy.h).
const AR9003_PHY_RX_DELAY: usize = 0xA254;
const AR_PHY_RX_DELAY: usize = 0x9914;
const AR9002_PHY_TIMING_CTRL4: usize = 0x9920;
const AR9002_PHY_POWER_TX_RATE1: usize = 0x9934;
const AR9002_PHY_POWER_TX_RATE2: usize = 0x9938;
const AR9002_PHY_POWER_TX_RATE_MAX: usize = 0x993C;
const AR9002_PHY_FRAME_CTL: usize = 0x9944;
const AR9002_PHY_SWITCH_CHAIN_0: usize = 0x9960;
const AR9002_PHY_SWITCH_COM: usize = 0x9964;
const AR9002_PHY_RFBUS_REQ: usize = 0x997C;
const AR9002_PHY_RX_CHAINMASK: usize = 0x99A4;
const AR9002_PHY_MULTICHAIN_GAIN_CTL: usize = 0x99AC;
const AR9002_PHY_EXT_CCA0: usize = 0x99B8;
const AR9002_PHY_HALFGI: usize = 0x99D0;
const AR9002_PHY_RFBUS_GRANT: usize = 0x9C20;
const AR9002_PHY_MODE: usize = 0xA200;
const AR9002_PHY_CCK_TX_CTRL: usize = 0xA204;
const AR9002_PHY_CCK_DETECT: usize = 0xA208;
const AR9002_PHY_GAIN_2GHZ: usize = 0xA20C;
const AR9002_PHY_FORCE_CLKEN_CCK: usize = 0xA22C;
const AR9002_PHY_POWER_TX_RATE3: usize = 0xA234;
const AR9002_PHY_POWER_TX_RATE4: usize = 0xA238;
const AR9002_PHY_TPCRG1: usize = 0xA258;
const AR9002_PHY_TX_PWRCTRL6_0: usize = 0xA270;
const AR9002_PHY_TX_PWRCTRL6_1: usize = 0xB270;
const AR9002_PHY_TPCRG5: usize = 0xA26C;
const AR9002_PHY_TX_PWRCTRL7: usize = 0xA274;
const AR9002_PHY_TX_PWRCTRL8: usize = 0xA278;
const AR9002_PHY_TX_PWRCTRL9: usize = 0xA27C;
const AR9002_PHY_PDADC_TBL_BASE: usize = 0xA280; // AR_PHY_BASE + (672 << 2)
const AR9002_PHY_TX_GAIN_TBL1: usize = 0xA300;
const AR9002_PHY_CL_CAL_CTL: usize = 0xA358;
const AR9002_PHY_CLC_TBL1: usize = 0xA35C;
const AR9002_PHY_POWER_TX_RATE5: usize = 0xA38C;
const AR9002_PHY_POWER_TX_RATE6: usize = 0xA390;
const AR9002_PHY_TX_PWRCTRL10: usize = 0xA394;
const AR9002_PHY_CH0_TX_PWRCTRL11: usize = 0xA398;
const AR9002_PHY_CH1_TX_PWRCTRL11: usize = 0xB398;
const AR9002_PHY_CAL_CHAINMASK: usize = 0xA39C;
const AR9002_PHY_POWER_TX_SUB: usize = 0xA3C8;
const AR9002_PHY_XPA_CFG: usize = 0xA3D8;
const AR9002_PHY_CH0_TX_PWRCTRL12: usize = 0xA3DC;
const AR9002_PHY_CH0_TX_PWRCTRL13: usize = 0xA3E0;

// ============================================================================
// Thanh ghi PHY / OTP / DPLL riêng của dòng AR9003 (`ar9003_phy.h`)
// ============================================================================
const AR9003_PHY_TIMING3: usize = 0x9808;
const AR9003_PHY_GEN_CTRL: usize = 0xA204;
const AR9003_PHY_MODE: usize = 0xA208;
const AR9003_PHY_ACTIVE: usize = 0xA20C;
const AR9003_PHY_RFBUS_REQ: usize = 0xA23C;
const AR9003_PHY_RFBUS_GRANT: usize = 0xA240;
const AR9003_PHY_SWITCH_CHAIN_0: usize = 0xA284;
const AR9003_PHY_SWITCH_COM: usize = 0xA288;
const AR9003_PHY_SWITCH_COM_2: usize = 0xA28C;
const AR9003_PHY_RX_CHAINMASK: usize = 0xA2A0;
const AR9003_PHY_CAL_CHAINMASK: usize = 0xA2C0;
const AR9003_PHY_AGC_CONTROL: usize = 0xA2C4;
const AR9003_PHY_SYNTH_CONTROL: usize = 0xA340;
const AR9003_PHY_POWER_TX_RATE_BASE: usize = 0xA3C0; // 0xA3C0..=0xA3E4 (9 thanh ghi)

const AR9300_OTP_BASE: usize = 0x14000;
const AR9300_OTP_STATUS: usize = 0x15F18;
const AR9300_OTP_READ_DATA: usize = 0x15F1C;

const AR_PHY_65NM_CH0_SYNTH4: usize = 0x1608C;
const AR_PHY_65NM_CH0_SYNTH7: usize = 0x16098;
const AR_CH0_BB_DPLL1: usize = 0x16180;
const AR_CH0_BB_DPLL2: usize = 0x16184;
const AR_CH0_BB_DPLL3: usize = 0x16188;
const AR_CH0_XTAL: usize = 0x16290;
const AR_PHY_PMU1: usize = 0x16C40;
const AR_PHY_PMU2: usize = 0x16C44;

// Các cờ thanh ghi quan trọng
const AR_CR_RXE_AR9002: u32 = 0x0000_0004;
const AR_CR_RXE_AR9003: u32 = 0x0000_000C; // AR9300 2.0+ / AR9485: RXE = bits [3:2]
const AR_CR_RXD: u32 = 0x0000_0020;

const AR_DIAG_ENCRYPT_DIS: u32 = 0x0000_0008;
const AR_DIAG_DECRYPT_DIS: u32 = 0x0000_0010;
const AR_DIAG_RX_DIS: u32 = 0x0000_0020;
const AR_DIAG_RX_ABORT: u32 = 0x0200_0000;

const AR_STA_ID1_KSRCHDIS: u32 = 0x0008_0000;
const AR_STA_ID1_RTS_USE_DEF: u32 = 0x0080_0000;
const AR_STA_ID1_BASE_RATE_11B: u32 = 0x0200_0000;
const AR_STA_ID1_PRESERVE_SEQNUM: u32 = 0x2000_0000;

const AR_RX_UCAST: u32 = 0x0000_0001;
const AR_RX_MCAST: u32 = 0x0000_0002;
const AR_RX_BCAST: u32 = 0x0000_0004;
const AR_RX_BEACON: u32 = 0x0000_0010;
const AR_RX_PROM: u32 = 0x0000_0020;
const AR_RX_PROBE_REQ: u32 = 0x0000_0080;

const AR_RX_DONE: u32 = 0x0000_0001;
const AR_RX_FRAME_OK: u32 = 0x0000_0002;
const AR_TX_DONE: u32 = 0x0000_0001;

// Mã tốc độ phần cứng Atheros 802.11b/g
const ATH_RATE_1M_CCK: u32 = 0x1B;
const ATH_RATE_6M_OFDM: u32 = 0x0B;

// Tần số cao nhất của băng tần 2.4 GHz (kênh 14 = 2484 MHz). Kênh >= 5 GHz cần lập trình
// thanh ghi synthesizor riêng và bảng INI 5 GHz — chưa có trong kho mã này.
const MAX_2GHZ_FREQ: u16 = 2484;

const AR5416_EEPROM_MAGIC: u16 = 0xA55A;
const AR9300_BASE_ADDR_4K: i32 = 0x0FFF;
const AR9300_BASE_ADDR: i32 = 0x03FF;
const AR9300_BASE_ADDR_512: i32 = 0x01FF;

/// Descriptor DMA Legacy dùng chung cho cả RX và TX của dòng `AR9002` (`struct ar5416_desc`, `mac.h:276`).
/// Căn lề tròn 128 byte (32 * 4) để mỗi descriptor nằm trọn trong một burst PCIe 128B.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Ar5416Desc {
    pub ds_link: u32,
    pub ds_data: u32,
    pub ds_ctl0: u32,
    pub ds_ctl1: u32,
    pub hw: [u32; 20],
    pub pad: [u32; 8],
}

impl Ar5416Desc {
    pub const ZERO: Self = Self {
        ds_link: 0,
        ds_data: 0,
        ds_ctl0: 0,
        ds_ctl1: 0,
        hw: [0; 20],
        pad: [0; 8],
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ar9003Rxs {
    ds_info: u32,
    status1: u32,
    status2: u32,
    status3: u32,
    status4: u32,
    status5: u32,
    status6: u32,
    status7: u32,
    status8: u32,
    status9: u32,
    status10: u32,
    status11: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Ar9003Txc {
    pub info: u32,
    pub link: u32,
    pub data0: u32,
    pub ctl3: u32,
    pub data1: u32,
    pub ctl5: u32,
    pub data2: u32,
    pub ctl7: u32,
    pub data3: u32,
    pub ctl9: u32,
    pub ctl10: u32,
    pub ctl11: u32,
    pub ctl12: u32,
    pub ctl13: u32,
    pub ctl14: u32,
    pub ctl15: u32,
    pub ctl16: u32,
    pub ctl17: u32,
    pub ctl18: u32,
    pub ctl19: u32,
    pub ctl20: u32,
    pub ctl21: u32,
    pub ctl22: u32,
    pub ctl23: u32,
    pub pad: [u32; 8],
}

impl Ar9003Txc {
    pub const ZERO: Self = Self {
        info: 0,
        link: 0,
        data0: 0,
        ctl3: 0,
        data1: 0,
        ctl5: 0,
        data2: 0,
        ctl7: 0,
        data3: 0,
        ctl9: 0,
        ctl10: 0,
        ctl11: 0,
        ctl12: 0,
        ctl13: 0,
        ctl14: 0,
        ctl15: 0,
        ctl16: 0,
        ctl17: 0,
        ctl18: 0,
        ctl19: 0,
        ctl20: 0,
        ctl21: 0,
        ctl22: 0,
        ctl23: 0,
        pad: [0; 8],
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ar9003Txs {
    ds_info: u32,
    status1: u32,
    status2: u32,
    status3: u32,
    status4: u32,
    status5: u32,
    status6: u32,
    status7: u32,
    status8: u32,
}

/// Tính checksum 16-bit bắt buộc cho các con trỏ DMA trong `struct ar9003_txc` (`ar9003_calc_ptr_chksum`).
pub const fn ar9003_calc_ptr_checksum(txc: &Ar9003Txc) -> u16 {
    let sum = txc
        .info
        .wrapping_add(txc.link)
        .wrapping_add(txc.data0)
        .wrapping_add(txc.ctl3)
        .wrapping_add(txc.data1)
        .wrapping_add(txc.ctl5)
        .wrapping_add(txc.data2)
        .wrapping_add(txc.ctl7)
        .wrapping_add(txc.data3)
        .wrapping_add(txc.ctl9);
    (((sum & 0xFFFF) + (sum >> 16)) & 0xFFFF) as u16
}

/// Tính hệ số bộ tổng hợp tần số `channelSel` 2.4 GHz của AR9485 (`ar9003_hw_set_channel`).
/// `div = 120` cho thạch anh 40 MHz (AR9485 thường dùng). Nếu bo mạch dùng thạch anh 25 MHz
/// thì `div = 75` với `((freq % 75) * 0x20000) / 75` — cần đọc `AR_CH0_XTAL (0x16290)` để chọn.
pub const fn ar9485_synth_channel_sel_2g(freq_mhz: u32) -> u32 {
    let div = 120u32;
    let chan_int = (freq_mhz * 4) / div;
    let chan_frac = (((freq_mhz * 4) % div) * 0x20000) / div;
    (chan_int << 17) | chan_frac
}

/// Tính hệ số bộ tổng hợp tần số `CHANSEL_2G` của họ AR9002 (`phy.h:21`, `ar9002_hw_set_channel`).
pub const fn ar9002_synth_channel_sel_2g(freq_mhz: u32) -> u32 {
    (freq_mhz * 0x10000) / 15
}

/// Giải mã thanh ghi `AR_SREV (0x4020)` thành `(mac_version, mac_rev)` khớp `ath9k_hw_read_revisions` (`hw.c:296-315`).
/// `mac_version` và `mac_rev` được trích từ các trường tương ứng của thanh ghi theo cách
/// mà `ath9k_hw_read_revisions` làm trên phần cứng thực; khi byte thấp = 0xFF (mã hóa
/// silicon mới) thì `mac_version` lấy từ phần cao qua mask `0xFFFC_0000`.
pub const fn decode_ath9k_srev(srev: u32) -> (u32, u32) {
    if (srev & 0xFF) == 0xFF {
        ((srev & 0xFFFC_0000) >> 12, (srev >> 8) & 0x0F)
    } else {
        ((srev >> 4) & 0x0F, srev & 0x07)
    }
}

/// Một con chip Qualcomm Atheros xác định unambiguous qua trường `macVersion` của `AR_SREV`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ath9kChip {
    None,
    // AR9002 — Legacy Linked-List DMA (`ar5416_desc`, `AR_RXDP` / `AR_CR_RXE`)
    Ar9280, // 0x080
    Ar9285, // 0x0C0
    Ar9287, // 0x180
    // AR9003 — EDMA FIFO (`ar9003_rxs/txc/txs`)
    Ar938x, // 0x1C0
    Ar9485, // 0x240
    Ar9462, // 0x280
    Qca9565, // 0x2C0
}

impl Ath9kChip {
    /// Họ silicon chứa chip này.
    pub const fn family(self) -> AtherosSiliconFamily {
        match self {
            Ath9kChip::Ar9280 | Ath9kChip::Ar9285 | Ath9kChip::Ar9287 => {
                AtherosSiliconFamily::LegacyAr9002
            }
            Ath9kChip::Ar938x | Ath9kChip::Ar9485 | Ath9kChip::Ar9462 | Ath9kChip::Qca9565 => {
                AtherosSiliconFamily::Ar9003
            }
            Ath9kChip::None => AtherosSiliconFamily::UnknownAtheros,
        }
    }

    /// Mặt nã chain TX/RX mặc định của phần cứng trước khi đọc EEPROM/OTP.
    pub const fn default_chain_mask(self) -> u8 {
        match self {
            // 1T1R
            Ath9kChip::Ar9285 | Ath9kChip::Ar9485 | Ath9kChip::Qca9565 => 0x01,
            // 2T2R (AR938x có thể 3T3R, tuỳ giá trị EEPROM thực tế)
            Ath9kChip::Ar9280 | Ath9kChip::Ar9287 | Ath9kChip::Ar9462 | Ath9kChip::Ar938x => {
                0x03
            }
            Ath9kChip::None => 0x01,
        }
    }

    /// Giá trị `macVersion` trong `AR_SREV` dùng tra bảng phần cứng của chip.
    pub const fn srev_version(self) -> u32 {
        match self {
            Ath9kChip::Ar9280 => AR_SREV_VERSION_9280,
            Ath9kChip::Ar9285 => AR_SREV_VERSION_9285,
            Ath9kChip::Ar9287 => AR_SREV_VERSION_9287,
            Ath9kChip::Ar938x => AR_SREV_VERSION_938X,
            Ath9kChip::Ar9485 => AR_SREV_VERSION_9485,
            Ath9kChip::Ar9462 => AR_SREV_VERSION_9462,
            Ath9kChip::Qca9565 => AR_SREV_VERSION_9565,
            Ath9kChip::None => 0,
        }
    }

    /// Tên model chip, dùng thông báo lỗi cho các dòng không thuộc họ ath9k.
    pub const fn chip_name(self) -> &'static str {
        match self {
            Ath9kChip::Ar9280 => "AR9280",
            Ath9kChip::Ar9285 => "AR9285",
            Ath9kChip::Ar9287 => "AR9287",
            Ath9kChip::Ar938x => "AR938x",
            Ath9kChip::Ar9485 => "AR9485",
            Ath9kChip::Ar9462 => "AR9462",
            Ath9kChip::Qca9565 => "QCA9565/AR9565",
            Ath9kChip::None => "không xác định",
        }
    }
}

/// Họ silicon của con card Qualcomm Atheros đang dò.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AtherosSiliconFamily {
    /// AR9002 — DMA danh sách liên kết (AR9280/AR9285/AR9287).
    LegacyAr9002,
    /// AR9003 — EDMA FIFO (AR938x/AR9485/AR9462/QCA9565).
    Ar9003,
    /// vendor 0x168C nhưng không phải silicon ath9k (QCA6174/QCA9377/QCA988x → driver ath10k).
    QcaAth10k,
    /// vendor 0x17CB (driver ath11k/ath12k).
    QcaAth11k12k,
    /// vendor 0x168C, giá trị `AR_SREV` không thuộc danh sách ath9k đã biết.
    UnknownAtheros,
}

impl AtherosSiliconFamily {
    pub const fn label(self, device_id: u16, chip: Ath9kChip) -> &'static str {
        match self {
            Self::LegacyAr9002 => match chip {
                Ath9kChip::Ar9285 => "Qualcomm Atheros AR9285 Wireless",
                Ath9kChip::Ar9287 => "Qualcomm Atheros AR9287 Wireless",
                Ath9kChip::Ar9280 => "Qualcomm Atheros AR9280 Wireless",
                Ath9kChip::None => match device_id {
                    0x0029 | 0x002A => "Qualcomm Atheros AR9280 Wireless",
                    0x002B | 0x002C => "Qualcomm Atheros AR9285 Wireless",
                    0x002D | 0x002E => "Qualcomm Atheros AR9287 Wireless",
                    _ => "Qualcomm Atheros AR928x Wireless",
                },
                _ => "Qualcomm Atheros AR928x Wireless",
            },
            Self::Ar9003 => match chip {
                Ath9kChip::Ar9485 => match device_id {
                    0x0037 => "Qualcomm Atheros AR9485/AR1111 Wireless",
                    _ => "Qualcomm Atheros AR9485 Wireless",
                },
                Ath9kChip::Ar938x => "Qualcomm Atheros AR938x Wireless",
                Ath9kChip::Ar9462 => "Qualcomm Atheros AR9462 Wireless",
                Ath9kChip::Qca9565 => "Qualcomm Atheros QCA9565/AR9565 Wireless",
                _ => "Qualcomm Atheros AR9003 Wireless",
            },
            Self::QcaAth10k => match device_id {
                0x003E => "Qualcomm Atheros QCA6174 (ath10k, không ath9k)",
                0x0042 => "Qualcomm Atheros QCA9377 (ath10k, không ath9k)",
                0x003C | 0x003D => "Qualcomm Atheros QCA988x (ath10k, không ath9k)",
                _ => "Qualcomm Atheros ath10k (không ath9k)",
            },
            Self::QcaAth11k12k => {
                "Qualcomm Atheros ath11k/ath12k (vendor 0x17CB, không ath9k)"
            }
            Self::UnknownAtheros => match device_id {
                0x003E | 0x0042 | 0x003C | 0x003D => "Qualcomm Atheros (không ath9k)",
                _ => "Qualcomm Atheros 0x168C chưa giải mã được AR_SREV",
            },
        }
    }
}

/// Phân loại con card Qualcomm Atheros qua `vendor_id`, `macVersion` (từ `AR_SREV`) và
/// `device_id`. Trả về `(họ silicon, chip, thông báo lỗi nếu dòng không hỗ trợ)`.
///
/// Các dòng yêu cầu firmware ngoài (ath10k: QCA6174/QCA9377/QCA988x thuộc vendor 0x168C;
/// ath11k/ath12k thuộc vendor 0x17CB) được dẫn về `UnsupportedGeneration` với tên model rõ
/// ràng; driver KHÔNG ghi thanh ghi ath9k vào các dòng này.
pub fn classify_atheros(
    vendor_id: u16,
    mac_version: u32,
    device_id: u16,
) -> (AtherosSiliconFamily, Ath9kChip, Option<&'static str>) {
    if vendor_id == ATHEROS_VENDOR_ATH11K as u16 {
        return (
            AtherosSiliconFamily::QcaAth11k12k,
            Ath9kChip::None,
            Some("Qualcomm Atheros ath11k/ath12k (vendor 0x17CB) cần driver riêng, không ghi thanh ghi ath9k."),
        );
    }
    if vendor_id != ATHEROS_VENDOR_ID as u16 {
        return (
            AtherosSiliconFamily::UnknownAtheros,
            Ath9kChip::None,
            Some("Không phải card Qualcomm Atheros (vendor_id ≠ 0x168C)."),
        );
    }

    let chip = match mac_version {
        AR_SREV_VERSION_9280 => Ath9kChip::Ar9280,
        AR_SREV_VERSION_9285 => Ath9kChip::Ar9285,
        AR_SREV_VERSION_9287 => Ath9kChip::Ar9287,
        AR_SREV_VERSION_938X => Ath9kChip::Ar938x,
        AR_SREV_VERSION_9485 => Ath9kChip::Ar9485,
        AR_SREV_VERSION_9462 => Ath9kChip::Ar9462,
        AR_SREV_VERSION_9565 => Ath9kChip::Qca9565,
        _ => Ath9kChip::None,
    };
    if chip != Ath9kChip::None {
        return (chip.family(), chip, None);
    }

    // vendor 0x168C nhưng SREV không thuộc ath9k -> ath10k hoặc dòng khác
    let msg = match device_id {
        0x003E => "Qualcomm Atheros QCA6174 (ath10k, không thuộc họ ath9k).",
        0x0042 => "Qualcomm Atheros QCA9377 (ath10k, không thuộc họ ath9k).",
        0x003C | 0x003D => "Qualcomm Atheros QCA988x (ath10k, không thuộc họ ath9k).",
        _ => "Qualcomm Atheros 0x168C chưa giải mã được AR_SREV (có thể ath10k/ath11k, cần driver riêng).",
    };
    (AtherosSiliconFamily::QcaAth10k, Ath9kChip::None, Some(msg))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AthBringupStage {
    RadioReady,
    RfKillBlocked,
    UnsupportedGeneration(&'static str),
    HardwareInitFailed(&'static str),
}

#[derive(Clone, Copy)]
struct Ar9485BoardCalib {
    feature_enable: u8,
    tuning_caps: u8,
    txrx_gain: u8,
    rf_silent: u8,
    ant_ctrl_common: u32,
    ant_ctrl_common2: u32,
    ant_ctrl_chain0: u16,
}

impl Ar9485BoardCalib {
    const DEFAULT_H116: Self = Self {
        feature_enable: 0x1D,
        tuning_caps: 0,
        txrx_gain: 0x10,
        rf_silent: 0,
        ant_ctrl_common: 0x0000_0110,
        ant_ctrl_common2: 0x0004_4444,
        ant_ctrl_chain0: 0x0010,
    };
}

/// Dữ liệu hiệu chuẩn bo mạch 2.4 GHz trích từ EEPROM `4K` (AR9285), `AR9287` hoặc `DEF` (AR9280).
#[derive(Clone, Copy)]
struct Ar9002BoardCalib {
    valid: bool,
    eep_rev: u16,
    modal_ver: u8,
    rx_mask: u8,
    tx_mask: u8,
    tx_gain_type: u8,
    rx_gain_type: u8,
    open_loop_pwr_ctrl: u8,
    pwr_table_offset: i8,
    dac_lp_mode: u8,
    desired_scale_cck: u8,
    ant_ctrl_common: u32,
    ant_ctrl_chain: [u32; 2],
    switch_settling: u8,
    tx_rx_atten: [u8; 2],
    rx_tx_margin: [u8; 2],
    adc_desired_size: u8,
    tx_end_to_xpa_off: u8,
    tx_end_to_rx_on: u8,
    tx_frame_to_xpa_on: u8,
    thresh62: u8,
    xpd_gain: u8,
    iq_cal_i: [u8; 2],
    iq_cal_q: [u8; 2],
    pd_gain_overlap: u8,
    xpa_bias_lvl: u8,
    tx_frame_to_data_start: u8,
    tx_frame_to_pa_on: u8,
    bsw_atten: [u8; 2],
    bsw_margin: [u8; 2],
    xatten2_db: [u8; 2],
    xatten2_margin: [u8; 2],
    ob: [u8; 5],
    db1: [u8; 5],
    db2: [u8; 5],
    ob_ch1: u8,
    db_ch1: u8,
    lna_ctl: u8,
    misc_bits: u8,
    antdiv_ctl1: u8,
    antdiv_ctl2: u8,
    bb_desired_scale: u8,
    pwr_dec_2chain: u8,
    pwr_dec_3chain: u8,
    // Điểm hiệu chuẩn công suất 2.4 GHz cho bộ điều khiển vòng kín PDADC / vòng hở OLPC:
    cal_pier_fbin: [u8; 4],
    num_cal_piers: u8,
    // Tối đa 2 chuỗi (chain 0/1) * 4 kênh pier * 2 mức xpdGain * 5 điểm (pwr, vpd) = 80 B mỗi mảng
    cal_pwr_pdg: [[[[u8; 5]; 2]; 4]; 2],
    cal_vpd_pdg: [[[[u8; 5]; 2]; 4]; 2],
    olpc_ref_pwr: [[i8; 4]; 2],
    target_pow2x_cck: u8,
    target_pow2x_ofdm: u8,
    target_pow2x_ht20: u8,
    rf_silent: u16,
}

impl Ar9002BoardCalib {
    const fn default_for(chip: Ath9kChip) -> Self {
        let two_chain = matches!(chip, Ath9kChip::Ar9280 | Ath9kChip::Ar9287);
        let mask = if two_chain { 0x03 } else { 0x01 };
        Self {
            valid: false,
            eep_rev: 0,
            modal_ver: 0,
            rx_mask: mask,
            tx_mask: mask,
            tx_gain_type: 0,
            rx_gain_type: 2, // AR5416_EEP_RXGAIN_ORIG
            open_loop_pwr_ctrl: 0,
            pwr_table_offset: -5,
            dac_lp_mode: 0,
            desired_scale_cck: 0,
            ant_ctrl_common: 0x0000_0110,
            ant_ctrl_chain: [0x0000_0150, 0x0000_0150],
            switch_settling: 0x2C,
            tx_rx_atten: [23, 23],
            rx_tx_margin: [0, 0],
            adc_desired_size: 0xEC, // -20
            tx_end_to_xpa_off: 0,
            tx_end_to_rx_on: 0x02,
            tx_frame_to_xpa_on: 0x0E,
            thresh62: 28,
            xpd_gain: 0,
            iq_cal_i: [0, 0],
            iq_cal_q: [0, 0],
            pd_gain_overlap: 6,
            xpa_bias_lvl: 0,
            tx_frame_to_data_start: 0x0E,
            tx_frame_to_pa_on: 0x0E,
            bsw_atten: [0, 0],
            bsw_margin: [0, 0],
            xatten2_db: [0, 0],
            xatten2_margin: [0, 0],
            ob: [3; 5],
            db1: [3; 5],
            db2: [3; 5],
            ob_ch1: 3,
            db_ch1: 3,
            lna_ctl: 0,
            misc_bits: 0,
            antdiv_ctl1: 0,
            antdiv_ctl2: 0,
            bb_desired_scale: 0,
            pwr_dec_2chain: 0,
            pwr_dec_3chain: 0,
            cal_pier_fbin: [0xFF; 4],
            num_cal_piers: 0,
            cal_pwr_pdg: [[[[0; 5]; 2]; 4]; 2],
            cal_vpd_pdg: [[[[0; 5]; 2]; 4]; 2],
            olpc_ref_pwr: [[28; 4]; 2],
            target_pow2x_cck: 30,  // 15 dBm
            target_pow2x_ofdm: 30, // 15 dBm
            target_pow2x_ht20: 28, // 14 dBm
            rf_silent: 0,
        }
    }
}

pub struct Ath9kCard {
    pub pci_dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub srev: u32,
    pub mac_version: u32,
    pub mac_rev: u32,
    pub family: AtherosSiliconFamily,
    pub chip: Ath9kChip,
    pub stage: AthBringupStage,
    pub rf_kill_blocked: bool,
    mmio: u64,
    mac: [u8; 6],
    calib: Ar9485BoardCalib,
    calib_9002: Ar9002BoardCalib,
    eeprom_loaded: bool,
    dma_phys: u64,
    dma_virt: u64,
    hp_rx_idx: usize,
    lp_rx_idx: usize,
    leg_rx_head: usize,
    leg_rx_tail: usize,
    leg_tx_idx: usize,
    txc_idx: usize,
    txs_tail: usize,
    tx_buf_idx: usize,
    active_channel: u8,
    active_bssid: [u8; 6],
    associated: bool,
    pa_cal_done: bool,
    // Mặt nã chain RX/TX của AR9003 (đọc từ EEPROM/OTP `eep_buf[32]`; mặc định theo loại chip).
    ar9003_rx_mask: u8,
    ar9003_tx_mask: u8,
    assoc_aid: u16,
    last_rssi_dbm: i8,
    last_rx_chan: u8,
    // Buffer thu nhận khung 802.11 khi quét phần mềm (beacon / probe response), đặt ngoài stack GUI.
    scan_buf: [u8; MAX_DOT11_FRAME_LEN],
    // Số lần đã log_warn EDMA rx drop trên kênh hiện tại (giới hạn vài lần mỗi kênh).
    rx_drop_logged: u8,
}

fn map_mmio(
    mapper: &mut OffsetPageTable<'_>,
    dev: pci::Device,
    phys: u64,
    size: u64,
) -> Result<u64, &'static str> {
    let bdf = ((dev.bus as u64) << 8) | ((dev.slot as u64) << 3) | (dev.function as u64);
    let virt_base = MMIO_ATH9K_BASE + bdf * MMIO_ATH9K_SPAN;
    let start = phys & !4095;
    let end = (phys + size + 4095) & !4095;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    let mut frames = FRAME_ALLOCATOR.lock();
    for offset in (0..end - start).step_by(4096) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + offset));
        let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
        if let Some(existing) = mapper.translate_addr(page.start_address()) {
            if existing != frame.start_address() {
                return Err("ath9k: xung đột vùng ánh xạ ảo MMIO");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "ath9k: ánh xạ bảng trang MMIO thất bại")?
                .flush();
        }
    }
    Ok(virt_base + (phys - start))
}

fn clear_pci_retry_timeout(dev: pci::Device) {
    let reg40 = dev.read(0x40);
    if (reg40 & 0x0000_FF00) != 0 {
        dev.write32(0x40, reg40 & !0x0000_FF00);
    }
}

#[inline]
fn udelay_approx(us: u32) {
    for _ in 0..us {
        unsafe {
            let _ = Port::<u8>::new(0x80).read();
        }
    }
}

impl Ath9kCard {
    #[inline]
    fn r32(&self, offset: usize) -> u32 {
        if self.mmio == 0 {
            return u32::MAX;
        }
        unsafe { read_volatile((self.mmio + offset as u64) as *const u32) }
    }

    #[inline]
    fn w32(&self, offset: usize, val: u32) {
        if self.mmio == 0 {
            return;
        }
        unsafe { write_volatile((self.mmio + offset as u64) as *mut u32, val) }
    }

    #[inline]
    fn set_bit(&self, offset: usize, mask: u32) {
        let v = self.r32(offset);
        self.w32(offset, v | mask);
    }

    #[inline]
    fn clear_bit(&self, offset: usize, mask: u32) {
        let v = self.r32(offset);
        self.w32(offset, v & !mask);
    }

    #[inline]
    fn rmw_field(&self, offset: usize, mask: u32, shift: u32, val: u32) {
        let cur = self.r32(offset);
        self.w32(offset, (cur & !mask) | ((val << shift) & mask));
    }

    #[inline]
    fn analog_shift_rmw(&self, offset: usize, mask: u32, shift: u32, val: u32) {
        self.rmw_field(offset, mask, shift, val);
        udelay_approx(100);
    }

    #[inline]
    fn analog_shift_write(&self, offset: usize, val: u32) {
        self.w32(offset, val);
        udelay_approx(100);
    }

    fn wait_reg(&self, offset: usize, mask: u32, expected: u32, timeout_us: u32) -> bool {
        let loops = (timeout_us / 5).max(1);
        for _ in 0..loops {
            let v = self.r32(offset);
            if v != u32::MAX && (v & mask) == expected {
                return true;
            }
            udelay_approx(5);
        }
        false
    }

    pub fn model_label(&self) -> &'static str {
        self.family.label(self.device_id, self.chip)
    }

    #[inline]
    fn is_ar9287_async_fifo(&self) -> bool {
        self.chip == Ath9kChip::Ar9287 && self.mac_rev >= 3
    }

    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        if !info.is_wifi() {
            return Ok(None);
        }
        let vendor_id = info.vendor_id;
        if vendor_id != 0x168C && vendor_id != ATHEROS_VENDOR_ATH11K as u16 {
            return Ok(None);
        }
        let Some(mmio_phys) = info.mmio_base else {
            return Ok(None);
        };

        let provisional_mac = [
            0x02,
            0x16,
            0x8C,
            info.dev.bus,
            info.dev.slot,
            (info.device_id & 0xFF) as u8,
        ];

        // ath11k/ath12k (vendor 0x17CB) không thuộc họ ath9k: KHÔNG đọc/ghi thanh ghi ath9k.
        if vendor_id == ATHEROS_VENDOR_ATH11K as u16 {
            let (_family, _chip, msg) = classify_atheros(vendor_id, 0, info.device_id);
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id,
                device_id: info.device_id,
                srev: 0,
                mac_version: 0,
                mac_rev: 0,
                family: AtherosSiliconFamily::QcaAth11k12k,
                chip: Ath9kChip::None,
                stage: AthBringupStage::UnsupportedGeneration(msg.unwrap_or("")),
                rf_kill_blocked: false,
                mmio: 0,
                mac: provisional_mac,
                calib: Ar9485BoardCalib::DEFAULT_H116,
                calib_9002: Ar9002BoardCalib::default_for(Ath9kChip::None),
                eeprom_loaded: false,
                dma_phys: 0,
                dma_virt: 0,
                hp_rx_idx: 0,
                lp_rx_idx: 0,
                leg_rx_head: 0,
                leg_rx_tail: 0,
                leg_tx_idx: 0,
                txc_idx: 0,
                txs_tail: 0,
                tx_buf_idx: 0,
                active_channel: 1,
                active_bssid: [0xFF; 6],
                associated: false,
                pa_cal_done: false,
                ar9003_rx_mask: 0x01,
                ar9003_tx_mask: 0x01,
                assoc_aid: 0,
                last_rssi_dbm: -65,
                last_rx_chan: 1,
                scan_buf: [0; MAX_DOT11_FRAME_LEN],
                rx_drop_logged: 0,
            }));
        }

        // Đánh thức PCIe D0, bật Bus Master + Memory Space, ánh xạ BAR0 và CHỈ ĐỌC `AR_SREV`
        // để phân loại họ silicon (KHÔNG dựa trên bảng PCI Device ID cứng, KHÔNG ghi reg ath9k
        // vào dòng chưa xác định).
        wake_pci_d0(info.dev);
        clear_pci_retry_timeout(info.dev);

        let cmd = info.dev.read(0x04) as u16;
        info.dev.command((cmd | 0x0406) & !0x0001);
        pci::enable_upstream_bus_master(info.dev);
        pci::disable_msi_msix(info.dev);

        let mmio = map_mmio(mapper, info.dev, mmio_phys, BAR0_ATH9K_BYTES)?;
        let srev = unsafe { read_volatile((mmio + AR_SREV as u64) as *const u32) };
        if srev == u32::MAX {
            return Err("ath9k: BAR0 không phản hồi (0xFFFFFFFF)");
        }

        let (mac_version, mac_rev) = decode_ath9k_srev(srev);
        let (family, chip, unsupported_msg) = classify_atheros(vendor_id, mac_version, info.device_id);

        // Dòng không hỗ trợ (ath10k QCA6174/QCA9377/QCA988x, AR5416/AR9160 radio rời đầu,
        // AR9003 chưa nạp bảng INI, SREV lạ) -> UnsupportedGeneration với thông báo model rõ ràng.
        // KHÔNG ghi thanh ghi ath9k và KHÔNG cấp vùng DMA cho các dòng này.
        if let Some(msg) = unsupported_msg {
            log_warn!(
                "[ATH9K] Card Qualcomm không hỗ trợ: dev_id=0x{:04X} srev=0x{:08X} mac_version=0x{:03X} mac_rev=0x{:X} ({})",
                info.device_id, srev, mac_version, mac_rev, msg
            );
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id,
                device_id: info.device_id,
                srev,
                mac_version,
                mac_rev,
                family,
                chip,
                stage: AthBringupStage::UnsupportedGeneration(msg),
                rf_kill_blocked: false,
                mmio,
                mac: provisional_mac,
                calib: Ar9485BoardCalib::DEFAULT_H116,
                calib_9002: Ar9002BoardCalib::default_for(Ath9kChip::None),
                eeprom_loaded: false,
                dma_phys: 0,
                dma_virt: 0,
                hp_rx_idx: 0,
                lp_rx_idx: 0,
                leg_rx_head: 0,
                leg_rx_tail: 0,
                leg_tx_idx: 0,
                txc_idx: 0,
                txs_tail: 0,
                tx_buf_idx: 0,
                active_channel: 1,
                active_bssid: [0xFF; 6],
                associated: false,
                pa_cal_done: false,
                ar9003_rx_mask: 0x01,
                ar9003_tx_mask: 0x01,
                assoc_aid: 0,
                last_rssi_dbm: -65,
                last_rx_chan: 1,
                scan_buf: [0; MAX_DOT11_FRAME_LEN],
                rx_drop_logged: 0,
            }));
        }

        let (default_ar9003_rx, default_ar9003_tx) = (chip.default_chain_mask(), chip.default_chain_mask());

        let phys_offset = mapper.phys_offset().as_u64();
        let dma_phys = {
            let mut alloc = FRAME_ALLOCATOR.lock();
            alloc
                .alloc_contiguous_32bit(ATH_DMA_PAGES)
                .ok_or("ath9k: thiếu vùng RAM 32-bit liên tục cho vòng DMA")?
                .as_u64()
        };
        let dma_virt = phys_offset + dma_phys;
        unsafe {
            write_bytes(dma_virt as *mut u8, 0, ATH_DMA_PAGES * 4096);
        }

        let mut card = Self {
            pci_dev: info.dev,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            srev,
            mac_version,
            mac_rev,
            family,
            chip,
            stage: AthBringupStage::HardwareInitFailed("Chưa khởi tạo radio Qualcomm Atheros."),
            rf_kill_blocked: false,
            mmio,
            mac: provisional_mac,
            calib: Ar9485BoardCalib {
                txrx_gain: 0x01,
                ..Ar9485BoardCalib::DEFAULT_H116
            },
            calib_9002: Ar9002BoardCalib::default_for(chip),
            eeprom_loaded: false,
            dma_phys,
            dma_virt,
            hp_rx_idx: 0,
            lp_rx_idx: 0,
            leg_rx_head: 0,
            leg_rx_tail: 0,
            leg_tx_idx: 0,
            txc_idx: 0,
            txs_tail: 0,
            tx_buf_idx: 0,
            active_channel: 1,
            active_bssid: [0xFF; 6],
            associated: false,
            pa_cal_done: false,
            ar9003_rx_mask: default_ar9003_rx,
            ar9003_tx_mask: default_ar9003_tx,
            assoc_aid: 0,
            last_rssi_dbm: -65,
            last_rx_chan: 1,
            scan_buf: [0; MAX_DOT11_FRAME_LEN],
            rx_drop_logged: 0,
        };

        let bringup_res = match family {
            AtherosSiliconFamily::LegacyAr9002 => card.bringup_ar9002_radio(),
            AtherosSiliconFamily::Ar9003 => card.bringup_ar9003_radio(),
            _ => unreachable!("classify_atheros đã loại các dòng không hỗ trợ trước khi cấp DMA"),
        };

        match bringup_res {
            Ok(()) => {
                serial_println!(
                    "[ATH9K] {} READY ({:04x}:{:04x} srev=0x{:08x} ver=0x{:x}.{}) eep={} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    card.model_label(),
                    card.vendor_id,
                    card.device_id,
                    card.srev,
                    card.mac_version,
                    card.mac_rev,
                    card.eeprom_loaded,
                    card.mac[0],
                    card.mac[1],
                    card.mac[2],
                    card.mac[3],
                    card.mac[4],
                    card.mac[5],
                );
            }
            Err(err) => {
                card.stage = AthBringupStage::HardwareInitFailed(err);
                serial_println!(
                    "[ATH9K] {} bringup failed: {}",
                    card.model_label(),
                    err
                );
            }
        }

        Ok(Some(card))
    }

    // ========================================================================
    // NHÁNH 1: HỌ AR9002 LEGACY LINKED-LIST DMA (AR9280 / AR9285 / AR9287)
    // ========================================================================
    fn bringup_ar9002_radio(&mut self) -> Result<(), &'static str> {
        self.disable_hw_interrupts();
        self.configure_ar9002_pcie_wa_and_serdes();

        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        udelay_approx(20);
        self.try_capture_bios_sta_mac();

        self.power_on_and_reset_rtc_ar9002(true)?;
        self.init_ar9002_pll();

        // Đọc EEPROM nhà máy không nén (`4K` cho AR9285, `9287` cho AR9287, `DEF` cho AR9280)
        self.load_ar9002_eeprom();

        // Khởi động đầy đủ MAC + Baseband + Radio + Legacy RX/TX DMA trên kênh 1 (2412 MHz)
        self.reset_ar9002_to_channel(1)?;
        self.stage = AthBringupStage::RadioReady;
        log_info!(
            "[ATH9K] bringup AR9002 done: srev=0x{:08X} eeprom={} PHY_ACTIVE=0x{:08X} SYNTH_CONTROL=0x{:08X} GPIO_IN_OUT=0x{:08X}",
            self.srev,
            self.eeprom_loaded,
            self.r32(AR9002_PHY_ACTIVE),
            self.r32(AR9002_PHY_SYNTH_CONTROL),
            self.r32(AR9002_GPIO_IN_OUT)
        );

        // Kiểm tra RF-Kill từ EEPROM AR9002 (bit0: enabled, bit1: polarity, bits 4:2: GPIO số)
        if self.calib_9002.rf_silent & 0x0001 != 0 {
            let polarity = (self.calib_9002.rf_silent >> 1) & 0x0001;
            let gpio_num = ((self.calib_9002.rf_silent >> 2) & 0x0007) as u32;
            let gpio_reg = self.r32(AR9002_GPIO_IN_OUT);
            let gpio_in_val = (gpio_reg >> 12) & 0xFFF;
            let kill_active = if polarity == 0 {
                // Active LOW: RF-Kill active khi bit GPIO = 0
                (gpio_in_val >> gpio_num) & 0x0001 == 0
            } else {
                // Active HIGH: RF-Kill active khi bit GPIO = 1
                (gpio_in_val >> gpio_num) & 0x0001 == 1
            };
            if kill_active {
                log_warn!(
                    "[ATH9K] RF-Kill chặn: eeprom rf_silent=0x{:04X} GPIO{}={} polarity={}",
                    self.calib_9002.rf_silent,
                    gpio_num,
                    (gpio_in_val >> gpio_num) & 0x0001,
                    polarity
                );
            }
        }
        Ok(())
    }

    /// Kiểm tra công tắc RF-Kill phần cứng của AR9003 qua EEPROM/OTP `rf_silent`
    /// (bit0: enabled, bit1: polarity, bits 4:2: số GPIO). Cảnh báo rõ nếu công tắc đang
    /// khóa nhưng KHÔNG treo quá trình khởi động.
    fn check_ar9003_rf_kill(&self) {
        let rf_silent = self.calib.rf_silent; // eep_buf[35]
        if rf_silent & 0x0001 == 0 {
            return;
        }
        let polarity = (rf_silent >> 1) & 0x0001;
        let gpio_num = ((rf_silent >> 2) & 0x0007) as u32;
        // AR9003 đọc mức logic GPIO đầu vào qua AR_GPIO_IN (0x404C); mặt nã chân tuỳ bo mạch/SOC.
        let gpio_val = self.r32(AR_GPIO_IN) & AR9300_GPIO_IN_VAL;
        let level = (gpio_val >> gpio_num) & 0x0001;
        let kill_active = if polarity == 0 {
            // Active LOW: RF-Kill active khi mức GPIO = 0
            level == 0
        } else {
            // Active HIGH: RF-Kill active khi mức GPIO = 1
            level == 1
        };
        if kill_active {
            log_warn!(
                "[ATH9K] RF-Kill chặn: AR9003 eeprom rf_silent=0x{:04X} GPIO{}={} polarity={}",
                rf_silent,
                gpio_num,
                level,
                polarity
            );
        }
    }

    fn configure_ar9002_pcie_wa_and_serdes(&self) {
        self.prog_ini_slice(AR9280_PCIE_SERDES);
        delay_ms(1);

        // `ar9002_hw_configpcipowersave(ah, false)` (`ar9002_hw.c:295-321`)
        let mut wa = match self.chip {
            Ath9kChip::Ar9280 => 0x0040_073B & !(1 << 14),
            _ => (0x004A_050B & !(1 << 14)) | (1 << 6) | (1 << 7),
        };
        if self.chip == Ath9kChip::Ar9285 && (self.r32(AR_AN_SYNTH9) & 0x07) == 0x01 {
            wa |= 1 << 23;
        }
        self.w32(AR_WA, wa);
        self.set_bit(AR_PCIE_PM_CTRL, 0x0008_0000);
    }

    fn power_on_and_reset_rtc_ar9002(&self, force_power_on: bool) -> Result<(), &'static str> {
        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        let need_pon = force_power_on || (self.r32(AR_RTC_STATUS) & 0x0F) != 0x02;
        if need_pon {
            // `ath9k_hw_set_reset_power_on` (`hw.c:1456-1477`): bật `AR_RC_AHB (1)` trước khi hạ `AR_RTC_RESET`
            self.w32(AR_RC, 0x01);
            self.w32(AR_RTC_RESET, 0);
            udelay_approx(10);
            self.w32(AR_RC, 0);
            self.w32(AR_RTC_RESET, 1);
            if !self.wait_reg(AR_RTC_STATUS, 0x0F, 0x02, 20_000) {
                return Err("ath9k: khối nguồn AR_RTC_STATUS của AR928x không bật lên ON");
            }
        }

        // Cold/Warm MAC reset (`AR_RTC_RC = 0x03 -> 0`, `udelay(100)`)
        self.w32(AR_RTC_RC, 0x03);
        udelay_approx(100);
        self.w32(AR_RTC_RC, 0);
        if !self.wait_reg(AR_RTC_RC, 0x03, 0x00, 20_000) {
            return Err("ath9k: quá thời gian nhả reset AR_RTC_RC trên AR928x");
        }
        self.w32(AR_RC, 0);
        Ok(())
    }

    fn init_ar9002_pll(&self) {
        // `ar9002_hw_compute_pll_control` (`ar9002_phy.c:304-328`): 2.4 GHz -> REFDIV=5 [13:10], DIV=0x2C (44 MHz)
        self.w32(AR_RTC_PLL_CONTROL, (5 << 10) | 0x2C);
        delay_ms(1);
        self.w32(AR_RTC_SLEEP_CLK, 1 << 1); // AR_RTC_FORCE_DERIVED_CLK
    }

    fn nvram_read_word_ar9002(&self, word_off: usize) -> Option<u16> {
        let _ = self.r32(AR5416_EEPROM_OFFSET + (word_off << 2));
        if !self.wait_reg(AR9002_EEPROM_STATUS_DATA, 0x0005_0000, 0, 1500) {
            return None;
        }
        Some((self.r32(AR9002_EEPROM_STATUS_DATA) & 0xFFFF) as u16)
    }

    fn load_ar9002_eeprom(&mut self) {
        if self.dma_virt == 0 {
            return;
        }
        let magic = self.nvram_read_word_ar9002(0).unwrap_or(0);
        let word_swap = magic == AR5416_EEPROM_MAGIC.swap_bytes();
        let (start_word, word_count): (usize, usize) = match self.chip {
            Ath9kChip::Ar9285 => (64, 192),  // 384 B đủ phủ toàn bộ ar5416_eeprom_4k
            Ath9kChip::Ar9287 => (128, 256), // 512 B đủ phủ toàn bộ ar9287_eeprom
            Ath9kChip::Ar9280 => (256, 600), // 1200 B đủ phủ toàn bộ ar5416_eeprom_def
            _ => return,
        };

        let raw = unsafe {
            core::slice::from_raw_parts_mut(
                (self.dma_virt + OFF_EEP_RAW as u64) as *mut u8,
                word_count * 2,
            )
        };
        for i in 0..word_count {
            let Some(mut w) = self.nvram_read_word_ar9002(start_word + i) else {
                return;
            };
            if word_swap {
                w = w.swap_bytes();
            }
            let le = w.to_le_bytes();
            raw[i * 2] = le[0];
            raw[i * 2 + 1] = le[1];
        }

        let eep_misc = raw[7];
        let big_endian = (eep_misc & 0x01) != 0;
        let len_field = if big_endian {
            u16::from_be_bytes([raw[0], raw[1]])
        } else {
            u16::from_le_bytes([raw[0], raw[1]])
        };
        let ver_raw = if big_endian {
            u16::from_be_bytes([raw[4], raw[5]])
        } else {
            u16::from_le_bytes([raw[4], raw[5]])
        };
        if len_field == 0 || len_field == 0xFFFF || ((ver_raw >> 12) & 0x0F) != 0x0E {
            return;
        }

        // Kiểm tra checksum XOR 16-bit trên vùng dữ liệu hợp lệ
        let cksum_words = ((len_field as usize) / 2).min(word_count);
        if cksum_words >= 8 {
            let mut xor_sum: u16 = 0;
            for i in 0..cksum_words {
                xor_sum ^= u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
            }
            if xor_sum != 0xFFFF && magic != AR5416_EEPROM_MAGIC && !word_swap {
                return;
            }
        }

        let rd_u32 = |buf: &[u8], off: usize| -> u32 {
            let b = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
            if big_endian {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        };

        let cand_mac = [raw[12], raw[13], raw[14], raw[15], raw[16], raw[17]];
        if cand_mac != [0; 6] && cand_mac != [0xFF; 6] && (cand_mac[0] & 1) == 0 {
            self.mac = cand_mac;
        }

        let mut c = Ar9002BoardCalib::default_for(self.chip);
        c.valid = true;
        c.eep_rev = ver_raw & 0x0FFF;
        c.rx_mask = (raw[18] & 0x03).max(1);
        c.tx_mask = (raw[19] & 0x03).max(1);
        c.rf_silent = if big_endian {
            u16::from_be_bytes([raw[20], raw[21]])
        } else {
            u16::from_le_bytes([raw[20], raw[21]])
        };

        match self.chip {
            Ath9kChip::Ar9285 => {
                // `struct ar5416_eeprom_4k`: base (0..32), custData (32..52), modalHeader (52..120)
                c.rx_mask = 0x01;
                c.tx_mask = 0x01;
                c.tx_gain_type = raw[31];
                c.ant_ctrl_chain[0] = rd_u32(raw, 52);
                c.ant_ctrl_common = rd_u32(raw, 56);
                c.switch_settling = raw[61];
                c.tx_rx_atten[0] = raw[62];
                c.rx_tx_margin[0] = raw[63];
                c.adc_desired_size = raw[64];
                c.tx_end_to_xpa_off = raw[67];
                c.tx_end_to_rx_on = raw[68];
                c.tx_frame_to_xpa_on = raw[69];
                c.thresh62 = raw[70];
                c.xpd_gain = raw[72];
                c.iq_cal_i[0] = raw[74];
                c.iq_cal_q[0] = raw[75];
                c.pd_gain_overlap = raw[76];
                let ob01 = raw[77];
                let db1_01 = raw[78];
                c.xpa_bias_lvl = raw[79];
                c.tx_frame_to_data_start = raw[80];
                c.tx_frame_to_pa_on = raw[81];
                c.bsw_atten[0] = raw[83];
                c.bsw_margin[0] = raw[84];
                c.xatten2_db[0] = raw[86];
                c.xatten2_margin[0] = raw[87];
                let db2_01 = raw[88];
                c.modal_ver = raw[89];
                let ob23 = raw[90];
                let ob4_ad1 = raw[91];
                let db1_23 = raw[92];
                let db1_4_ad2 = raw[93];
                let db2_23 = raw[94];
                let db2_4 = raw[95];
                c.bb_desired_scale = raw[98] & 0x1F;

                if c.modal_ver >= 3 {
                    c.antdiv_ctl1 = (ob4_ad1 >> 4) & 0x0F;
                    c.antdiv_ctl2 = (db1_4_ad2 >> 4) & 0x0F;
                }
                if c.modal_ver >= 2 {
                    c.ob = [
                        ob01 & 0x0F,
                        (ob01 >> 4) & 0x0F,
                        ob23 & 0x0F,
                        (ob23 >> 4) & 0x0F,
                        ob4_ad1 & 0x0F,
                    ];
                    c.db1 = [
                        db1_01 & 0x0F,
                        (db1_01 >> 4) & 0x0F,
                        db1_23 & 0x0F,
                        (db1_23 >> 4) & 0x0F,
                        db1_4_ad2 & 0x0F,
                    ];
                    c.db2 = [
                        db2_01 & 0x0F,
                        (db2_01 >> 4) & 0x0F,
                        db2_23 & 0x0F,
                        (db2_23 >> 4) & 0x0F,
                        db2_4 & 0x0F,
                    ];
                } else if c.modal_ver == 1 {
                    c.ob = [ob01 & 0x0F, (ob01 >> 4) & 0x0F, (ob01 >> 4) & 0x0F, (ob01 >> 4) & 0x0F, (ob01 >> 4) & 0x0F];
                    c.db1 = [db1_01 & 0x0F, (db1_01 >> 4) & 0x0F, (db1_01 >> 4) & 0x0F, (db1_01 >> 4) & 0x0F, (db1_01 >> 4) & 0x0F];
                    c.db2 = [db2_01 & 0x0F, (db2_01 >> 4) & 0x0F, (db2_01 >> 4) & 0x0F, (db2_01 >> 4) & 0x0F, (db2_01 >> 4) & 0x0F];
                } else {
                    c.ob = [ob01 & 0x0F; 5];
                    c.db1 = [db1_01 & 0x0F; 5];
                    c.db2 = [db1_01 & 0x0F; 5];
                }

                // calFreqPier2G[3] tại +120..123, calPierData2G[1][3] tại +123..183 (mỗi pier = 20B: pwr[2][5] + vpd[2][5])
                let mut piers = 0usize;
                for p in 0..3 {
                    let fb = raw[120 + p];
                    if fb == 0xFF || fb == 0 {
                        break;
                    }
                    c.cal_pier_fbin[p] = fb;
                    let base = 123 + p * 20;
                    for g in 0..2 {
                        for k in 0..5 {
                            c.cal_pwr_pdg[0][p][g][k] = raw[base + g * 5 + k];
                            c.cal_vpd_pdg[0][p][g][k] = raw[base + 10 + g * 5 + k];
                        }
                    }
                    piers += 1;
                }
                c.num_cal_piers = piers as u8;
                // calTargetPowerCck[3] tại +183 (3*5=15B), calTargetPower2G[3] tại +198 (15B), HT20[3] tại +213 (3*9=27B)
                if raw[184] > 0 && raw[184] <= 60 {
                    c.target_pow2x_cck = raw[184];
                }
                if raw[199] > 0 && raw[199] <= 60 {
                    c.target_pow2x_ofdm = raw[199];
                }
                if raw[214] > 0 && raw[214] <= 60 {
                    c.target_pow2x_ht20 = raw[214];
                }
            }
            Ath9kChip::Ar9287 => {
                // `struct ar9287_eeprom`: base (0..64), custData (64..96), modalHeader (96..195)
                c.open_loop_pwr_ctrl = raw[31];
                c.pwr_table_offset = raw[32] as i8;
                if c.pwr_table_offset == 0 {
                    c.pwr_table_offset = -5;
                }
                c.ant_ctrl_chain[0] = rd_u32(raw, 96);
                c.ant_ctrl_chain[1] = rd_u32(raw, 100);
                c.ant_ctrl_common = rd_u32(raw, 104);
                c.switch_settling = raw[110];
                c.tx_rx_atten = [raw[111], raw[112]];
                c.rx_tx_margin = [raw[113], raw[114]];
                c.adc_desired_size = raw[115];
                c.tx_end_to_xpa_off = raw[116];
                c.tx_end_to_rx_on = raw[117];
                c.tx_frame_to_xpa_on = raw[118];
                c.thresh62 = raw[119];
                c.xpd_gain = raw[122];
                c.iq_cal_i = [raw[124], raw[125]];
                c.iq_cal_q = [raw[126], raw[127]];
                c.pd_gain_overlap = raw[128];
                c.xpa_bias_lvl = raw[129];
                c.tx_frame_to_data_start = raw[130];
                c.tx_frame_to_pa_on = raw[131];
                c.bsw_atten = [raw[133], raw[134]];
                c.bsw_margin = [raw[135], raw[136]];
                c.modal_ver = raw[138];
                c.db1[0] = raw[139];
                c.db2[0] = raw[140];
                c.ob[0] = raw[141]; // ob_cck
                c.ob[1] = raw[142]; // ob_psk
                c.ob[2] = raw[143]; // ob_qam
                c.ob[3] = raw[144]; // ob_pal_off

                // calFreqPier2G[3] tại +195..198; calPierData2G[2][3] (mỗi union = 40B) tại +198..438
                let mut piers = 0usize;
                for p in 0..3 {
                    let fb = raw[195 + p];
                    if fb == 0xFF || fb == 0 {
                        break;
                    }
                    c.cal_pier_fbin[p] = fb;
                    for ch in 0..2 {
                        let base = 198 + (ch * 3 + p) * 40;
                        c.olpc_ref_pwr[ch][p] = raw[base] as i8;
                    }
                    piers += 1;
                }
                c.num_cal_piers = piers as u8;
                // calTargetPowerCck[3] tại +438 (15B), calTargetPower2G[3] tại +453 (15B), HT20[3] tại +468
                if raw[439] > 0 && raw[439] <= 60 {
                    c.target_pow2x_cck = raw[439];
                }
                if raw[454] > 0 && raw[454] <= 60 {
                    c.target_pow2x_ofdm = raw[454];
                }
                if raw[469] > 0 && raw[469] <= 60 {
                    c.target_pow2x_ht20 = raw[469];
                }
            }
            Ath9kChip::Ar9280 => {
                // `struct ar5416_eeprom_def`: base (0..64), custData (64..128), modal[0]=5G (128..232), modal[1]=2G (232..336)
                c.rx_gain_type = raw[34];
                c.open_loop_pwr_ctrl = raw[36];
                c.dac_lp_mode = raw[37];
                c.tx_gain_type = raw[38];
                c.desired_scale_cck = raw[40];
                let pto = raw[41] as i8;
                c.pwr_table_offset = if pto != 0 { pto } else { -5 };

                c.ant_ctrl_chain[0] = rd_u32(raw, 232);
                c.ant_ctrl_chain[1] = rd_u32(raw, 236);
                c.ant_ctrl_common = rd_u32(raw, 244);
                c.switch_settling = raw[251];
                c.tx_rx_atten = [raw[252], raw[253]];
                c.rx_tx_margin = [raw[255], raw[256]];
                c.adc_desired_size = raw[258];
                c.tx_end_to_xpa_off = raw[263];
                c.tx_end_to_rx_on = raw[264];
                c.tx_frame_to_xpa_on = raw[265];
                c.thresh62 = raw[266];
                c.xpd_gain = raw[270];
                c.iq_cal_i = [raw[272], raw[273]];
                c.iq_cal_q = [raw[275], raw[276]];
                c.pd_gain_overlap = raw[278];
                c.ob[0] = raw[279];
                c.db1[0] = raw[280];
                c.xpa_bias_lvl = raw[281];
                c.pwr_dec_2chain = raw[282];
                c.pwr_dec_3chain = raw[283];
                c.tx_frame_to_data_start = raw[284];
                c.tx_frame_to_pa_on = raw[285];
                c.bsw_atten = [raw[287], raw[288]];
                c.bsw_margin = [raw[290], raw[291]];
                c.xatten2_db = [raw[294], raw[295]];
                c.xatten2_margin = [raw[297], raw[298]];
                c.ob_ch1 = raw[300];
                c.db_ch1 = raw[301];
                c.lna_ctl = raw[302];
                c.misc_bits = raw[303];
            }
            _ => return,
        }

        self.calib_9002 = c;
        self.eeprom_loaded = true;
    }

    fn prog_ar9002_ini_slice(&self, table: &[(u32, u32)]) {
        for (i, &(reg, val)) in table.iter().enumerate() {
            self.w32(reg as usize, val);
            // `ar5008_phy.c:762-765`: thanh ghi shift analog `0x7800..0x78A0` trên PCIe bắt buộc trễ 100 us
            if (0x7800..0x78A0).contains(&reg) {
                udelay_approx(100);
            } else if (i & 0x1F) == 0x1F {
                udelay_approx(1);
            }
        }
    }

    fn enable_ar9287_async_fifo(&self) {
        if self.is_ar9287_async_fifo() {
            self.set_bit(AR_MAC_PCU_ASYNC_FIFO_REG3, 0x0000_0400); // DATAPATH_SEL
            self.set_bit(AR9002_PHY_MODE, 0x80); // ASYNCFIFO
            self.clear_bit(AR_MAC_PCU_ASYNC_FIFO_REG3, 0x8000_0000); // SOFT_RESET
            self.set_bit(AR_MAC_PCU_ASYNC_FIFO_REG3, 0x8000_0000);
        }
    }

    fn set_ar9002_channel_regs_ht20(&self) {
        let dac_fifo = if matches!(self.chip, Ath9kChip::Ar9285 | Ath9kChip::Ar9287) {
            self.r32(AR9002_PHY_TURBO) & 0x0000_0800
        } else {
            0
        };
        // HT_EN (0x40) | SHORT_GI_40 (0x80) | WALSH (0x100) | SINGLE_HT_LTF1 (0x200)
        self.w32(AR9002_PHY_TURBO, 0x0000_03C0 | dac_fifo);
        self.w32(AR_2040_MODE, 0);
        self.w32(AR_GTXTO, 25 << 16);
        self.w32(AR_CST, 0x0F << 16);
    }

    fn set_ar9002_delta_slope(&self, freq_mhz: u32) {
        let compute = |scaled: u32| -> (u32, u32) {
            let mut msb = 31u32;
            while msb > 0 {
                if ((scaled >> msb) & 1) != 0 {
                    break;
                }
                msb -= 1;
            }
            let coef_exp = 38u32.saturating_sub(msb);
            let shift = 24u32.saturating_sub(coef_exp);
            let half = if shift > 0 { 1u32 << (shift - 1) } else { 0 };
            let man = scaled.wrapping_add(half) >> shift;
            let exp = coef_exp.saturating_sub(16);
            (man, exp)
        };

        let base_scaled = 0x6400_0000u32 / freq_mhz.max(2400);
        let (man, exp) = compute(base_scaled);
        self.rmw_field(AR9002_PHY_TIMING3, 0xFFFE_0000, 17, man);
        self.rmw_field(AR9002_PHY_TIMING3, 0x0001_E000, 13, exp);

        let (gi_man, gi_exp) = compute((9 * base_scaled) / 10);
        self.rmw_field(AR9002_PHY_HALFGI, 0x0007_FFF0, 4, gi_man);
        self.rmw_field(AR9002_PHY_HALFGI, 0x0000_000F, 0, gi_exp);
    }

    fn set_ar9002_synth_freq_2g(&self, freq_mhz: u32) {
        if self.chip == Ath9kChip::Ar9287 {
            self.prog_ar9002_ini_slice(AR9287_CCK_FIR_NORMAL);
        } else {
            self.clear_bit(AR9002_PHY_CCK_TX_CTRL, 0x0000_0010);
        }
        let chan_sel = ar9002_synth_channel_sel_2g(freq_mhz) & 0x03FF_FFFF;
        let reg32 = (self.r32(AR9002_PHY_SYNTH_CONTROL) & 0xC000_0000)
            | (1 << 29) // bMode = 1 (2.4 GHz)
            | (1 << 28) // fracMode = 1
            | chan_sel;
        self.w32(AR9002_PHY_SYNTH_CONTROL, reg32);
    }

    fn apply_ar9002_board_values(&self) {
        let c = &self.calib_9002;
        if !c.valid {
            return;
        }

        match self.chip {
            Ath9kChip::Ar9285 => {
                // `ath9k_hw_4k_set_board_values` (`eeprom_4k.c:756-1032`)
                self.w32(AR9002_PHY_SWITCH_COM, c.ant_ctrl_common);
                self.w32(AR9002_PHY_SWITCH_CHAIN_0, c.ant_ctrl_chain[0]);
                self.rmw_field(
                    AR9002_PHY_TIMING_CTRL4,
                    0x0000_07FF,
                    0,
                    ((c.iq_cal_i[0] as u32 & 0x3F) << 5) | (c.iq_cal_q[0] as u32 & 0x1F),
                );

                let atten = if c.eep_rev >= 3 { c.tx_rx_atten[0] } else { 23 };
                if c.eep_rev >= 3 {
                    for blk in [0usize, 0x1000usize] {
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0001_F000, 12, c.bsw_margin[0] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0000_003F, 0, c.bsw_atten[0] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x003E_0000, 17, c.xatten2_margin[0] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0000_0FC0, 6, c.xatten2_db[0] as u32);
                    }
                }
                for blk in [0usize, 0x1000usize] {
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x0000_3F80, 7, atten as u32);
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x001F_C000, 14, c.rx_tx_margin[0] as u32);
                }

                // Chuyển mạch phân tập ăng-ten LNA1/LNA2 của AR9285 (`AR_PHY_MULTICHAIN_GAIN_CTL`)
                if c.modal_ver >= 3 {
                    let ad1 = c.antdiv_ctl1 as u32;
                    let ad2 = c.antdiv_ctl2 as u32;
                    let mut mc = self.r32(AR9002_PHY_MULTICHAIN_GAIN_CTL) & !0x7F00_0000;
                    mc |= (ad1 & 0x1) << 24;
                    mc |= (ad2 & 0x3) << 25;
                    mc |= ((ad2 >> 2) & 0x3) << 27;
                    mc |= ((ad1 >> 1) & 0x1) << 29;
                    mc |= ((ad1 >> 2) & 0x1) << 30;
                    self.w32(AR9002_PHY_MULTICHAIN_GAIN_CTL, mc);

                    let cck_det = (self.r32(AR9002_PHY_CCK_DETECT) & !0x2000)
                        | (((ad1 >> 3) & 0x1) << 13);
                    self.w32(AR9002_PHY_CCK_DETECT, cck_det);
                }

                // Nạp OB / DB1 / DB2 qua thanh ghi analog shift (trễ 100 us mỗi lần)
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x00E0_0000, 21, c.ob[0] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x001C_0000, 18, c.ob[1] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0003_8000, 15, c.ob[2] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0000_7000, 12, c.ob[3] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0000_0E00, 9, c.ob[4] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0000_01C0, 6, c.db1[0] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0000_0038, 3, c.db1[1] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G3, 0x0000_0007, 0, c.db1[2] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0xE000_0000, 29, c.db1[3] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x1C00_0000, 26, c.db1[4] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x0380_0000, 23, c.db2[0] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x0070_0000, 20, c.db2[1] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x000E_0000, 17, c.db2[2] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x0001_C000, 14, c.db2[3] as u32);
                self.analog_shift_rmw(AR9285_AN_RF2G4, 0x0000_3800, 11, c.db2[4] as u32);

                if c.tx_gain_type == 0 && c.bb_desired_scale != 0 {
                    let s = c.bb_desired_scale as u32;
                    let m6 = 1 | (1 << 5) | (1 << 10) | (1 << 15) | (1 << 20) | (1 << 25);
                    for r in [AR9002_PHY_TX_PWRCTRL8, AR9002_PHY_TX_PWRCTRL10, AR9002_PHY_CH0_TX_PWRCTRL12] {
                        let v = (self.r32(r) & !(m6 * 0x1F)) | (m6 * s);
                        self.w32(r, v);
                    }
                    let m3 = 1 | (1 << 5) | (1 << 15);
                    let v9 = (self.r32(AR9002_PHY_TX_PWRCTRL9) & !(m3 * 0x1F)) | (m3 * s);
                    self.w32(AR9002_PHY_TX_PWRCTRL9, v9);
                    let m2 = 1 | (1 << 5);
                    for r in [AR9002_PHY_CH0_TX_PWRCTRL11, AR9002_PHY_CH0_TX_PWRCTRL13] {
                        let v = (self.r32(r) & !(m2 * 0x1F)) | (m2 * s);
                        self.w32(r, v);
                    }
                }
            }
            Ath9kChip::Ar9287 => {
                // `ath9k_hw_ar9287_set_board_values` (`eeprom_9287.c:849-960`)
                self.w32(AR9002_PHY_SWITCH_COM, c.ant_ctrl_common);
                for ch in 0..2usize {
                    let blk = ch * 0x1000;
                    self.w32(AR9002_PHY_SWITCH_CHAIN_0 + blk, c.ant_ctrl_chain[ch]);
                    self.rmw_field(
                        AR9002_PHY_TIMING_CTRL4 + blk,
                        0x0000_07FF,
                        0,
                        ((c.iq_cal_i[ch] as u32 & 0x3F) << 5) | (c.iq_cal_q[ch] as u32 & 0x1F),
                    );
                    self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0001_F000, 12, c.bsw_margin[ch] as u32);
                    self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0000_003F, 0, c.bsw_atten[ch] as u32);
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x0000_3F80, 7, c.tx_rx_atten[ch] as u32);
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x001F_C000, 14, c.rx_tx_margin[ch] as u32);
                }

                let bias_bits = ((c.db1[0] as u32 & 0x7) << 29)
                    | ((c.db2[0] as u32 & 0x7) << 26)
                    | ((c.ob[0] as u32 & 0x7) << 23)
                    | ((c.ob[1] as u32 & 0x7) << 20)
                    | ((c.ob[2] as u32 & 0x7) << 17)
                    | ((c.ob[3] as u32 & 0x7) << 14);
                for reg in [AR9287_AN_RF2G3_CH0, AR9287_AN_RF2G3_CH1] {
                    let cur = self.r32(reg) & !0xFFFF_C000;
                    self.analog_shift_write(reg, cur | bias_bits);
                }
                self.analog_shift_rmw(AR9287_AN_TOP2, 0xC000_0000, 30, c.xpa_bias_lvl as u32);
            }
            Ath9kChip::Ar9280 => {
                // `ath9k_hw_def_set_board_values` (`eeprom_def.c:466-635`)
                self.w32(AR9002_PHY_SWITCH_COM, c.ant_ctrl_common & 0xFFFF);
                for ch in 0..2usize {
                    let blk = ch * 0x1000;
                    self.w32(AR9002_PHY_SWITCH_CHAIN_0 + blk, c.ant_ctrl_chain[ch]);
                    self.rmw_field(
                        AR9002_PHY_TIMING_CTRL4 + blk,
                        0x0000_07FF,
                        0,
                        ((c.iq_cal_i[ch] as u32 & 0x3F) << 5) | (c.iq_cal_q[ch] as u32 & 0x1F),
                    );
                    let atten = if c.eep_rev >= 3 { c.tx_rx_atten[ch] } else { 23 };
                    if c.eep_rev >= 3 {
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0001_F000, 12, c.bsw_margin[ch] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0000_003F, 0, c.bsw_atten[ch] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x003E_0000, 17, c.xatten2_margin[ch] as u32);
                        self.rmw_field(AR9002_PHY_GAIN_2GHZ + blk, 0x0000_0FC0, 6, c.xatten2_db[ch] as u32);
                    }
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x0000_3F80, 7, atten as u32);
                    self.rmw_field(AR9002_PHY_RXGAIN + blk, 0x001F_C000, 14, c.rx_tx_margin[ch] as u32);
                }

                self.analog_shift_rmw(AR_AN_RF2G1_CH0, 0x0380_0000, 23, c.ob[0] as u32);
                self.analog_shift_rmw(AR_AN_RF2G1_CH0, 0x1C00_0000, 26, c.db1[0] as u32);
                self.analog_shift_rmw(AR_AN_RF2G1_CH1, 0x0380_0000, 23, c.ob_ch1 as u32);
                self.analog_shift_rmw(AR_AN_RF2G1_CH1, 0x1C00_0000, 26, c.db_ch1 as u32);
                self.analog_shift_rmw(AR_AN_TOP2, 0xC000_0000, 30, c.xpa_bias_lvl as u32);
                self.analog_shift_rmw(AR_AN_TOP2, 0x0020_0000, 21, u32::from((c.lna_ctl & 0x20) != 0));
                self.rmw_field(AR9002_PHY_XPA_CFG, 1, 0, u32::from((c.lna_ctl & 0x40) != 0));

                if c.eep_rev >= 0x13 {
                    self.rmw_field(AR9002_PHY_CCK_TX_CTRL, 0x0000_000C, 2, c.misc_bits as u32);
                }
                if c.eep_rev >= 0x14 {
                    self.analog_shift_rmw(AR_AN_TOP1, 0x0004_0000, 18, c.dac_lp_mode as u32);
                    self.rmw_field(AR9002_PHY_FRAME_CTL, 0x0000_0038, 3, (c.misc_bits >> 2) as u32);
                    self.rmw_field(AR9002_PHY_TX_PWRCTRL9, 0x0000_7C00, 10, c.desired_scale_cck as u32);
                }
            }
            _ => return,
        }

        // Các thanh ghi thời gian chuyển mạch TX/RX và ngưỡng CCA chung cho AR9280/AR9285/AR9287
        self.rmw_field(AR9002_PHY_SETTLING, 0x0000_3F80, 7, c.switch_settling as u32);
        self.rmw_field(AR9002_PHY_DESIRED_SZ, 0x0000_00FF, 0, c.adc_desired_size as u32);
        let ctl4 = ((c.tx_end_to_xpa_off as u32) << 24)
            | ((c.tx_end_to_xpa_off as u32) << 16)
            | ((c.tx_frame_to_xpa_on as u32) << 8)
            | (c.tx_frame_to_xpa_on as u32);
        self.w32(AR9002_PHY_RF_CTL4, ctl4);
        self.rmw_field(AR9002_PHY_RF_CTL3, 0x00FF_0000, 16, c.tx_end_to_rx_on as u32);
        self.rmw_field(AR9002_PHY_CCA, 0x000F_F000, 12, c.thresh62 as u32);
        self.rmw_field(AR9002_PHY_EXT_CCA0, 0x0000_00FF, 0, c.thresh62 as u32);
        if c.eep_rev >= 2 || self.chip == Ath9kChip::Ar9287 {
            self.rmw_field(AR9002_PHY_RF_CTL2, 0x0000_00FF, 0, c.tx_frame_to_data_start as u32);
            self.rmw_field(AR9002_PHY_RF_CTL2, 0x0000_FF00, 8, c.tx_frame_to_pa_on as u32);
        }
    }

    fn apply_ar9002_txpower(&self, freq_mhz: u32) {
        let c = &self.calib_9002;
        let fbin = freq_mhz.saturating_sub(2300) as u8;

        // 1. Khởi tạo OLPC cho AR9287 (`ar9287_eeprom_olpc_set_pdadcs`, `eeprom_9287.c:312-351`)
        if self.chip == Ath9kChip::Ar9287 && c.open_loop_pwr_ctrl != 0 {
            self.set_bit(AR9002_PHY_TX_PWRCTRL9, 0x8000_0000);
            self.analog_shift_rmw(AR9287_AN_TXPC0, 0x0000_C000, 14, 2);
            for r in [AR9002_PHY_TX_PWRCTRL6_0, AR9002_PHY_TX_PWRCTRL6_1] {
                let v = (self.r32(r) & !0x0300_0000) | (0x03 << 24);
                self.w32(r, v);
            }
            let piers = (c.num_cal_piers as usize).min(3);
            for ch in 0..2usize {
                if (c.tx_mask & (1 << ch)) == 0 {
                    continue;
                }
                let ref_pwr = if piers == 0 {
                    28i32
                } else {
                    let mut chosen = c.olpc_ref_pwr[ch][0] as i32;
                    for p in 0..piers {
                        if fbin <= c.cal_pier_fbin[p] {
                            chosen = if p == 0 || fbin == c.cal_pier_fbin[p] {
                                c.olpc_ref_pwr[ch][p] as i32
                            } else {
                                ((c.olpc_ref_pwr[ch][p - 1] as i32) + (c.olpc_ref_pwr[ch][p] as i32)) / 2
                            };
                            break;
                        }
                        chosen = c.olpc_ref_pwr[ch][p] as i32;
                    }
                    chosen
                };
                let reg = if ch == 0 {
                    AR9002_PHY_CH0_TX_PWRCTRL11
                } else {
                    AR9002_PHY_CH1_TX_PWRCTRL11
                };
                let cur = self.r32(reg) & !0x00FF_0000;
                self.w32(reg, cur | (((ref_pwr as u32) & 0xFF) << 16));
            }
        }

        // 2. Nạp bảng VPD PDADC vòng kín cho AR9285 (`ath9k_hw_set_4k_power_cal_table`, `eeprom_4k.c:283-384`)
        if self.chip == Ath9kChip::Ar9285
            && c.valid
            && c.num_cal_piers > 0
            && self.dma_virt != 0
        {
            self.program_ar9285_pdadc_table(fbin);
        }

        // 3. Ghi công suất mục tiêu theo tốc độ (cộng bù `-pwr_table_offset * 2`, thường là `+10` half-dB)
        // và BẮT BUỘC mở `AR9002_PHY_POWER_TX_RATE_MAX = 63` (vì bảng INI Common ghi 0 vào `0x993C`!).
        let delta = (-(c.pwr_table_offset as i16) * 2).clamp(0, 20) as u8;
        let p_cck = (c.target_pow2x_cck.saturating_add(delta)).min(63) as u32;
        let p_ofdm = (c.target_pow2x_ofdm.saturating_add(delta)).min(63) as u32;
        let p_ht20 = (c.target_pow2x_ht20.saturating_add(delta)).min(63) as u32;

        let pack4 = |v: u32| (v & 0x3F) | ((v & 0x3F) << 8) | ((v & 0x3F) << 16) | ((v & 0x3F) << 24);
        self.w32(AR9002_PHY_POWER_TX_RATE1, pack4(p_ofdm));
        self.w32(AR9002_PHY_POWER_TX_RATE2, pack4(p_ofdm));
        self.w32(AR9002_PHY_POWER_TX_RATE3, pack4(p_cck));
        self.w32(AR9002_PHY_POWER_TX_RATE4, pack4(p_cck));
        self.w32(AR9002_PHY_POWER_TX_RATE5, pack4(p_ht20));
        self.w32(AR9002_PHY_POWER_TX_RATE6, pack4(p_ht20));
        if self.chip == Ath9kChip::Ar9280 {
            self.w32(
                AR9002_PHY_POWER_TX_SUB,
                ((c.pwr_dec_3chain as u32 & 0x3F) << 6) | (c.pwr_dec_2chain as u32 & 0x3F),
            );
        }
        self.w32(AR9002_PHY_POWER_TX_RATE_MAX, 63);
    }

    fn program_ar9285_pdadc_table(&self, fbin: u8) {
        let c = &self.calib_9002;
        let mut xpd_vals = [0u16; 2];
        let mut num_xpd = 0usize;
        for i in 1..=4usize {
            let bit = 4 - i;
            if ((c.xpd_gain >> bit) & 1) != 0 {
                if num_xpd < 2 {
                    xpd_vals[num_xpd] = bit as u16;
                    num_xpd += 1;
                }
            }
        }
        if num_xpd == 0 {
            return;
        }

        let overlap = if c.eep_rev >= 2 && c.pd_gain_overlap != 0 {
            c.pd_gain_overlap as i16
        } else {
            (self.r32(AR9002_PHY_TPCRG5) & 0x0F) as i16
        };

        self.rmw_field(AR9002_PHY_TPCRG1, 0x0000_C000, 14, ((num_xpd - 1) & 0x3) as u32);
        self.rmw_field(AR9002_PHY_TPCRG1, 0x0003_0000, 16, xpd_vals[0] as u32);
        self.rmw_field(AR9002_PHY_TPCRG1, 0x000C_0000, 18, xpd_vals[1] as u32);
        self.rmw_field(AR9002_PHY_TPCRG1, 0x0030_0000, 20, 0);

        // Dùng vùng nháp DMA `OFF_EEP_UNPACK` (không dùng stack!) cho bảng VPD (2*64B) và PDADC (128B)
        let scratch = unsafe {
            core::slice::from_raw_parts_mut((self.dma_virt + OFF_EEP_UNPACK as u64) as *mut u8, 512)
        };
        scratch.fill(0);

        let piers = (c.num_cal_piers as usize).min(3);
        let (idx_l, idx_r) = if fbin <= c.cal_pier_fbin[0] || piers == 1 {
            (0usize, 0usize)
        } else if fbin >= c.cal_pier_fbin[piers - 1] {
            (piers - 1, piers - 1)
        } else {
            let mut l = 0usize;
            let mut r = piers - 1;
            for p in 0..(piers - 1) {
                if fbin == c.cal_pier_fbin[p] {
                    l = p;
                    r = p;
                    break;
                }
                if fbin < c.cal_pier_fbin[p + 1] {
                    l = p;
                    r = p + 1;
                    break;
                }
            }
            (l, r)
        };

        let interp = |t: i32, sl: i32, sr: i32, tl: i32, tr: i32| -> i32 {
            if sr == sl {
                tl
            } else {
                ((t - sl) * tr + (sr - t) * tl) / (sr - sl)
            }
        };

        let fill_vpd = |p_min: u8, p_max: u8, p_list: &[u8; 5], v_list: &[u8; 5], out: &mut [u8]| {
            let mut curr = p_min;
            let steps = ((p_max.saturating_sub(p_min)) / 2) as usize;
            for slot in out.iter_mut().take(steps.min(63) + 1) {
                let mut il = 0usize;
                let mut ir = 1usize;
                if curr <= p_list[0] {
                    il = 0;
                    ir = 1;
                } else if curr >= p_list[4] {
                    il = 3;
                    ir = 4;
                } else {
                    for k in 0..4 {
                        if curr < p_list[k + 1] {
                            il = k;
                            ir = k + 1;
                            break;
                        }
                    }
                }
                *slot = interp(
                    curr as i32,
                    p_list[il] as i32,
                    p_list[ir] as i32,
                    v_list[il] as i32,
                    v_list[ir] as i32,
                )
                .clamp(0, 255) as u8;
                curr = curr.saturating_add(2);
            }
        };

        let mut min_pwr = [0u8; 2];
        let mut max_pwr = [0u8; 2];
        for g in 0..num_xpd {
            if idx_l == idx_r {
                min_pwr[g] = c.cal_pwr_pdg[0][idx_l][g][0];
                max_pwr[g] = c.cal_pwr_pdg[0][idx_l][g][4];
                fill_vpd(
                    min_pwr[g],
                    max_pwr[g],
                    &c.cal_pwr_pdg[0][idx_l][g],
                    &c.cal_vpd_pdg[0][idx_l][g],
                    &mut scratch[g * 64..(g + 1) * 64],
                );
            } else {
                min_pwr[g] = c.cal_pwr_pdg[0][idx_l][g][0].max(c.cal_pwr_pdg[0][idx_r][g][0]);
                max_pwr[g] = c.cal_pwr_pdg[0][idx_l][g][4].min(c.cal_pwr_pdg[0][idx_r][g][4]);
                let (vpd_i, tmp_lr) = scratch.split_at_mut(128);
                fill_vpd(
                    min_pwr[g],
                    max_pwr[g],
                    &c.cal_pwr_pdg[0][idx_l][g],
                    &c.cal_vpd_pdg[0][idx_l][g],
                    &mut tmp_lr[0..64],
                );
                fill_vpd(
                    min_pwr[g],
                    max_pwr[g],
                    &c.cal_pwr_pdg[0][idx_r][g],
                    &c.cal_vpd_pdg[0][idx_r][g],
                    &mut tmp_lr[64..128],
                );
                let steps = ((max_pwr[g].saturating_sub(min_pwr[g])) / 2) as usize;
                for j in 0..=steps.min(63) {
                    vpd_i[g * 64 + j] = interp(
                        fbin as i32,
                        c.cal_pier_fbin[idx_l] as i32,
                        c.cal_pier_fbin[idx_r] as i32,
                        tmp_lr[j] as i32,
                        tmp_lr[64 + j] as i32,
                    )
                    .clamp(0, 255) as u8;
                }
            }
        }

        let (vpd_tbl, pdadc_area) = scratch.split_at_mut(128);
        let pdadc = &mut pdadc_area[..128];
        let mut bounds = [58u16; 4];
        let mut k = 0usize;

        for g in 0..num_xpd {
            bounds[g] = if g + 1 == num_xpd {
                (max_pwr[g] as u16) / 2
            } else {
                ((max_pwr[g] as u16) + (min_pwr[g + 1] as u16)) / 4
            }
            .min(63);

            let mut ss: i16 = if g == 0 {
                -((min_pwr[g] as i16) / 2)
            } else {
                (bounds[g - 1] as i16) - ((min_pwr[g] as i16) / 2) - overlap + 1
            };

            let vpd_g = &vpd_tbl[g * 64..(g + 1) * 64];
            let step_low = ((vpd_g[1] as i16) - (vpd_g[0] as i16)).max(1);
            while ss < 0 && k < 127 {
                pdadc[k] = ((vpd_g[0] as i16) + ss * step_low).clamp(0, 255) as u8;
                k += 1;
                ss += 1;
            }

            let sz = (((max_pwr[g].saturating_sub(min_pwr[g])) / 2) + 1) as i16;
            let tgt = (bounds[g] as i16) + overlap - ((min_pwr[g] as i16) / 2);
            let max_idx = tgt.min(sz);
            while ss < max_idx && k < 127 {
                if ss >= 0 && (ss as usize) < 64 {
                    pdadc[k] = vpd_g[ss as usize];
                    k += 1;
                }
                ss += 1;
            }

            let step_hi = if sz >= 2 {
                ((vpd_g[(sz - 1) as usize] as i16) - (vpd_g[(sz - 2) as usize] as i16)).max(1)
            } else {
                1
            };
            if tgt >= max_idx && sz >= 1 {
                while ss <= tgt && k < 127 {
                    let val = (vpd_g[(sz - 1) as usize] as i16) + (ss - max_idx + 1) * step_hi;
                    pdadc[k] = val.clamp(0, 255) as u8;
                    k += 1;
                    ss += 1;
                }
            }
        }
        if k > 0 {
            let last = pdadc[k - 1];
            while k < 128 {
                pdadc[k] = last;
                k += 1;
            }
        }

        let tpcrg5 = ((overlap as u32) & 0x0F)
            | (((bounds[0] as u32) & 0x3F) << 4)
            | (((bounds[1] as u32) & 0x3F) << 10)
            | (((bounds[2] as u32) & 0x3F) << 16)
            | (((bounds[3] as u32) & 0x3F) << 22);
        self.w32(AR9002_PHY_TPCRG5, tpcrg5);

        for j in 0..32usize {
            let w = u32::from_le_bytes([
                pdadc[j * 4],
                pdadc[j * 4 + 1],
                pdadc[j * 4 + 2],
                pdadc[j * 4 + 3],
            ]);
            self.w32(AR9002_PHY_PDADC_TBL_BASE + j * 4, w);
        }
    }

    fn init_ar9002_clocks_qcu_and_dma(&mut self) {
        // Xung nhịp MAC 2.4 GHz của AR9002: 117 MHz cho AR9287 v1.3+ Async FIFO, 44 MHz cho các chip còn lại (`hw.c:47-52`)
        let clockrate: u32 = if self.is_ar9287_async_fifo() { 117 } else { 44 };
        if self.is_ar9287_async_fifo() {
            self.w32(AR_USEC, 0x12E0_0074);
            self.w32(AR_D_GBL_IFS_EIFS, 363 * clockrate);
        } else {
            let cur_usec = self.r32(AR_USEC);
            self.w32(AR_USEC, (cur_usec & !0x7F) | (clockrate - 1));
            self.w32(AR_D_GBL_IFS_EIFS, 85 * clockrate);
        }
        self.w32(AR_D_GBL_IFS_SIFS, 10 * clockrate);
        self.w32(AR_D_GBL_IFS_SLOT, 9 * clockrate);
        self.w32(
            AR_TIME_OUT,
            ((48 * clockrate) << 16) | (64 * clockrate), // CTS 48 us, ACK 64 us (`hw.c:1129-1130`)
        );
        self.w32(AR_RSSI_THR, 0x0000_0702);
        self.w32(AR_MAX_CFP_DUR, 0);

        // Khởi tạo QCU 0 -> DCU 0 (`ath9k_hw_resettxqueue`)
        self.w32(AR_Q_TXD, 0x03FF);
        udelay_approx(10);
        self.w32(AR_Q_TXD, 0);
        self.w32(AR_D0_QCUMASK, 1 << 0);
        self.w32(AR_D0_LCL_IFS, 15 | (1023 << 10) | (2 << 20));
        self.w32(AR_D0_RETRY_LIMIT, 10 | (10 << 4) | (32 << 8) | (32 << 14));
        self.w32(AR_Q0_MISC, 0x0000_0800);
        self.w32(AR_D0_MISC, 0x0000_1102);

        // Workaround đặc thù của AR9287 v1.3+ (`hw.c:1998-2005`)
        if self.is_ar9287_async_fifo() {
            self.set_bit(AR_MAC_PCU_LOGIC_ANALYZER, 0x2000_0000);
            self.rmw_field(AR_AHB_MODE, 0x0000_00C0, 6, 3);
            self.set_bit(AR_PCU_MISC_MODE2, 0x0002_0000);
        }

        // `ath9k_hw_set_dma` cho AR9002 (`hw.c:1203-1260`):
        self.w32(AR_CFG, 0);
        self.set_bit(AR_AHB_MODE, 0x0000_0004); // AR_AHB_PREFETCH_RD_EN
        // AR_TXCFG: DMASZ_128B (5) | FTRIG_512B (8 << 4)
        self.rmw_field(AR_TXCFG, 0x0000_03F7, 0, (8 << 4) | 5);
        self.rmw_field(AR_RXCFG, 0x07, 0, 5);
        self.w32(AR_RXFIFO_CFG, 0x0200);
        let txbuf_usable = if self.chip == Ath9kChip::Ar9285 {
            0x0380 // AR9285 dùng nửa kích thước TX FIFO (`AR_9285_PCU_TXBUF_CTRL_USABLE_SIZE`)
        } else {
            0x0700
        };
        self.w32(AR_PCU_TXBUF_CTRL, txbuf_usable);
        self.w32(AR9002_OBS, 8);

        self.leg_tx_idx = 0;
        self.tx_buf_idx = 0;
        unsafe {
            write_bytes(
                (self.dma_virt + OFF_LEG_TX_DESCS as u64) as *mut u8,
                0,
                LEGACY_TX_COUNT * core::mem::size_of::<Ar5416Desc>(),
            );
        }
        fence(Ordering::SeqCst);
    }

    /// Hiệu chuẩn Carrier Leak (CLC) + PA Offset cho AR9285 và hiệu chuẩn AGC cho AR9280/AR9287 (`ar9002_calib.c:747-890`).
    fn run_ar9002_init_calibration(&mut self) {
        if self.chip == Ath9kChip::Ar9285 {
            let run_cl_cal = || -> bool {
                self.set_bit(AR9002_PHY_CL_CAL_CTL, 0x02);
                self.set_bit(AR9002_PHY_CL_CAL_CTL, 0x01);
                self.set_bit(AR9002_PHY_TURBO, 0x04); // DYN2040_EN
                self.clear_bit(AR9002_PHY_AGC_CONTROL, 0x0001_0000); // FLTR_CAL
                self.clear_bit(AR9002_PHY_TPCRG1, 0x0040_0000); // PD_CAL_ENABLE
                self.set_bit(AR9002_PHY_AGC_CONTROL, 0x01);
                let ok1 = self.wait_reg(AR9002_PHY_AGC_CONTROL, 0x01, 0, 20_000);
                self.clear_bit(AR9002_PHY_TURBO, 0x04);
                self.clear_bit(AR9002_PHY_CL_CAL_CTL, 0x01);
                self.clear_bit(AR9002_PHY_CL_CAL_CTL, 0x02);
                if !ok1 {
                    return false;
                }
                self.clear_bit(AR9002_PHY_ADC_CTL, 0x8000); // OFF_PWDADC
                self.set_bit(AR9002_PHY_AGC_CONTROL, 0x0001_0000);
                self.set_bit(AR9002_PHY_TPCRG1, 0x0040_0000);
                self.set_bit(AR9002_PHY_AGC_CONTROL, 0x01);
                let ok2 = self.wait_reg(AR9002_PHY_AGC_CONTROL, 0x01, 0, 20_000);
                self.set_bit(AR9002_PHY_ADC_CTL, 0x8000);
                self.clear_bit(AR9002_PHY_CL_CAL_CTL, 0x02);
                self.clear_bit(AR9002_PHY_AGC_CONTROL, 0x0001_0000);
                ok2
            };

            if run_cl_cal() {
                let txgain_max = ((self.r32(AR9002_PHY_TX_PWRCTRL7) >> 13) & 0x3F) as usize;
                let mut gain_mask = 0u32;
                let mut clc_num = 0usize;
                for i in 0..=txgain_max.min(31) {
                    let clc_gain = (self.r32(AR9002_PHY_TX_GAIN_TBL1 + i * 4) >> 1) & 0x0F;
                    if (gain_mask & (1 << clc_gain)) == 0 {
                        gain_mask |= 1 << clc_gain;
                        clc_num += 1;
                    }
                }
                let mut zeros = 0usize;
                for i in 0..clc_num.min(16) {
                    let v = self.r32(AR9002_PHY_CLC_TBL1 + i * 4);
                    if ((v >> 16) & 0x7FF) == 0 {
                        zeros += 1;
                    }
                    if ((v >> 5) & 0x7FF) == 0 {
                        zeros += 1;
                    }
                }
                if zeros > 6 {
                    let rf2g5_org = self.r32(AR9285_AN_RF2G5);
                    let xe = (self.r32(AR_AN_SYNTH9) & 0x07) == 0x01;
                    let ic50 = if xe { 0x0500 } else { 0x0400 };
                    self.analog_shift_write(AR9285_AN_RF2G5, (rf2g5_org & 0xFFFF_F8FF) | ic50);
                    let _ = run_cl_cal();
                    self.analog_shift_write(AR9285_AN_RF2G5, rf2g5_org);
                }
            }

            // `ar9285_hw_pa_cal` (`ar9002_calib.c:541-643`) khi không dùng high-power PA ngoài.
            // Chỉ chạy 1 lần khi khởi động để tránh ghi đè thanh ghi analog lặp lại mỗi lần đổi kênh.
            if !self.pa_cal_done && self.calib_9002.tx_gain_type != 1 {
                let saved_regs: [usize; 7] = [
                    AR9285_AN_TOP3,
                    AR9285_AN_RXTXBB1,
                    AR9285_AN_RF2G1,
                    AR9285_AN_RF2G2,
                    AR9285_AN_TOP2,
                    AR9285_AN_RF2G8,
                    AR9285_AN_RF2G7,
                ];
                let mut saved_vals = [0u32; 7];
                for (idx, &r) in saved_regs.iter().enumerate() {
                    saved_vals[idx] = self.r32(r);
                }
                self.clear_bit(AR9285_AN_RF2G6, 0x01);
                self.set_bit(AR9002_PHY_TEST2, 1 << 27);
                self.analog_shift_rmw(AR9285_AN_TOP3, 0x0080_0000, 23, 1);
                self.analog_shift_rmw(AR9285_AN_RXTXBB1, 0x0000_0020, 5, 1);
                self.analog_shift_rmw(AR9285_AN_RXTXBB1, 0x0000_0080, 7, 1);
                self.analog_shift_rmw(AR9285_AN_RXTXBB1, 0x0000_0100, 8, 1);
                self.analog_shift_rmw(AR9285_AN_RF2G2, 0x0000_1000, 12, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G7, 0x0000_0002, 1, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G1, 0x0000_0800, 11, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G1, 0x0200_0000, 25, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G1, 0x0100_0000, 24, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G1, 0x0080_0000, 23, 0);
                self.analog_shift_rmw(AR9285_AN_RF2G8, 0x0001_C000, 14, 7);
                self.analog_shift_rmw(AR9285_AN_RF2G7, 0xE000_0000, 29, 0);
                let ccomp_org = (self.r32(AR9285_AN_RF2G6) >> 11) & 0x0F;
                self.analog_shift_rmw(AR9285_AN_RF2G6, 0x0000_7800, 11, 0x0F);

                self.w32(AR9285_AN_TOP2, 0xCA03_58A0);
                udelay_approx(30);
                self.rmw_field(AR9285_AN_RF2G6, 0x03F0_0000, 20, 0);
                self.rmw_field(AR9285_AN_RF2G3, 0x0200_0000, 25, 0);

                for i in (1..=6u32).rev() {
                    let bit = 1u32 << (19 + i);
                    let v = self.r32(AR9285_AN_RF2G6) | bit;
                    self.w32(AR9285_AN_RF2G6, v);
                    udelay_approx(2);
                    let spare9 = (self.r32(AR9285_AN_RF2G9) >> 9) & 0x01;
                    let v2 = (self.r32(AR9285_AN_RF2G6) & !bit) | (spare9 << (19 + i));
                    self.w32(AR9285_AN_RF2G6, v2);
                }
                self.rmw_field(AR9285_AN_RF2G3, 0x0200_0000, 25, 1);
                udelay_approx(2);
                let spare0 = (self.r32(AR9285_AN_RF2G9) >> 9) & 0x01;
                self.rmw_field(AR9285_AN_RF2G3, 0x0200_0000, 25, spare0);

                self.set_bit(AR9285_AN_RF2G6, 0x01);
                self.clear_bit(AR9002_PHY_TEST2, 1 << 27);
                for (idx, &r) in saved_regs.iter().enumerate() {
                    self.analog_shift_write(r, saved_vals[idx]);
                }
                self.analog_shift_rmw(AR9285_AN_RF2G6, 0x0000_7800, 11, ccomp_org);
                self.pa_cal_done = true;
            }
        } else {
            if self.chip == Ath9kChip::Ar9280 {
                self.clear_bit(AR9002_PHY_ADC_CTL, 0x8000);
            }
            self.set_bit(AR9002_PHY_AGC_CONTROL, 0x0001_0000);
            self.set_bit(AR9002_PHY_AGC_CONTROL, 0x01);
            let _ = self.wait_reg(AR9002_PHY_AGC_CONTROL, 0x01, 0, 20_000);
            if self.chip == Ath9kChip::Ar9280 {
                self.set_bit(AR9002_PHY_ADC_CTL, 0x8000);
            }
            self.clear_bit(AR9002_PHY_AGC_CONTROL, 0x0001_0000);
        }
    }

    // Nạp Noise Floor danh định -95 dBm vào AR9002_PHY_CCA và kích hoạt AGC NF calibration
    // (`ar9002_hw_nfcal` / `ar9002_nfcal` trong Linux calib.c + ipxe ath9k_calib.c)
    fn load_and_start_ar9002_nfcal(&self) {
        // Noise Floor -95 dBm vào field [28:20] của AR9002_PHY_CCA (0x9864) cho AR9280/AR9285/AR9287
        let nf_val: u32 = ((-95i32 as u32) & 0x1FF) << 20;
        let mut cca = self.r32(AR9002_PHY_CCA);
        cca = (cca & !AR9280_PHY_MINCCA_PWR_MASK) | (nf_val & AR9280_PHY_MINCCA_PWR_MASK);
        self.w32(AR9002_PHY_CCA, cca);

        // AR9280/AR9287 có 2 chain -> ghi thêm vào CCA chain 1 (0xA864)
        if self.calib_9002.rx_mask == 0x03 {
            let mut cca2 = self.r32(0xA864);
            cca2 = (cca2 & !AR9280_PHY_MINCCA_PWR_MASK) | (nf_val & AR9280_PHY_MINCCA_PWR_MASK);
            self.w32(0xA864, cca2);
        }

        // Bước 1: tắt ENABLE_NF + NO_UPDATE_NF, bật NF, chờ bit NF về 0 (timeout 10 ms)
        let mut agc = self.r32(AR9002_PHY_AGC_CONTROL);
        agc &= !(AR_PHY_AGC_CONTROL_ENABLE_NF | AR_PHY_AGC_CONTROL_NO_UPDATE_NF);
        agc |= AR_PHY_AGC_CONTROL_NF;
        self.w32(AR9002_PHY_AGC_CONTROL, agc);
        let _ = self.wait_reg(AR9002_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_NF, 0, 10_000);

        // Bước 2: bật lại ENABLE_NF, tắt NO_UPDATE_NF, bật NF lại (không cần chờ xong)
        agc = self.r32(AR9002_PHY_AGC_CONTROL);
        agc |= AR_PHY_AGC_CONTROL_ENABLE_NF;
        agc &= !AR_PHY_AGC_CONTROL_NO_UPDATE_NF;
        agc |= AR_PHY_AGC_CONTROL_NF;
        self.w32(AR9002_PHY_AGC_CONTROL, agc);
    }

    /// Noise Floor Calibration chuẩn cho AR9003 (`ar9003_hw_nfcal`):
    /// nạp `-95 dBm` vào thanh ghi CCA chain 0 (`AR9003_PHY_CCA = 0x9E1C`) rồi
    /// kích bit NF (0x02) trên `AR9003_PHY_AGC_CONTROL (0xA2C4)` để tránh kẹt CCA/TX.
    ///
    /// Chain 1/2 (AR9462/AR938x 2T2R): offset `AR_PHY_CCA_1` / `AR_PHY_CCA_2` trong
    /// `ar9003_phy.h` chưa được xác nhận trên máy thật -> chỉ ghi chain 0 để tránh
    /// ghi nhầm thanh ghi khác. Các chip 1T1R (AR9485/QCA9565) chỉ dùng chain 0.
    fn load_and_start_ar9003_nfcal(&self) {
        let nf_val: u32 = ((-95i32 as u32) & 0x1FF) << 20;

        let cca_before = self.r32(AR9003_PHY_CCA);
        let mut cca = cca_before;
        cca = (cca & !AR9003_PHY_MINCCA_PWR_MASK) | (nf_val & AR9003_PHY_MINCCA_PWR_MASK);
        self.w32(AR9003_PHY_CCA, cca);
        // Đọc lại để xác nhận giá trị đã nạp vào AR_PHY_CCA_0 (bits [28:20]) trước khi
        // kích hoạt AR_CR = 0 và mở RX filter trong reset_ar9003_to_channel().
        let cca_after = self.r32(AR9003_PHY_CCA);
        let agc_val = self.r32(AR9003_PHY_AGC_CONTROL);
        log_info!(
            "[ATH9K] NFcal CCA before=0x{:08X} after=0x{:08X} AGC=0x{:08X}",
            cca_before,
            cca_after,
            agc_val
        );
        // Nếu thanh ghi không nắm giữ giá trị, ghi lại một lần (tham chiếu, cần máy thật xác nhận).
        if (cca_after & AR9003_PHY_MINCCA_PWR_MASK) != (nf_val & AR9003_PHY_MINCCA_PWR_MASK) {
            self.w32(AR9003_PHY_CCA, cca);
        }

        // Bước 1: xóa ENABLE_NF + NO_UPDATE_NF, bật NF, chờ NF tự xóa (đã xong hiệu chuẩn trước đó).
        let mut agc = self.r32(AR9003_PHY_AGC_CONTROL);
        agc &= !(AR_PHY_AGC_CONTROL_ENABLE_NF | AR_PHY_AGC_CONTROL_NO_UPDATE_NF);
        agc |= AR_PHY_AGC_CONTROL_NF;
        self.w32(AR9003_PHY_AGC_CONTROL, agc);
        let _ = self.wait_reg(AR9003_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_NF, 0, 10_000);

        // Bước 2: bật ENABLE_NF, xóa NO_UPDATE_NF, bật NF (không chờ lâu — phần cứng tự chạy xong).
        let mut agc = self.r32(AR9003_PHY_AGC_CONTROL);
        agc |= AR_PHY_AGC_CONTROL_ENABLE_NF;
        agc &= !AR_PHY_AGC_CONTROL_NO_UPDATE_NF;
        agc |= AR_PHY_AGC_CONTROL_NF;
        self.w32(AR9003_PHY_AGC_CONTROL, agc);
        udelay_approx(100);
        let cca_final = self.r32(AR9003_PHY_CCA);
        log_info!(
            "[ATH9K] NFcal CCA final=0x{:08X} (MINCCA_PWR=0x{:X})",
            cca_final,
            (cca_final & AR9003_PHY_MINCCA_PWR_MASK) >> 20
        );
    }

    fn setup_legacy_rx_ring(&mut self) {
        self.leg_rx_head = 0;
        self.leg_rx_tail = LEGACY_RX_COUNT - 1;
        let desc_stride = core::mem::size_of::<Ar5416Desc>();

        for i in 0..LEGACY_RX_COUNT {
            let buf_phys = (self.dma_phys + (OFF_LEG_RX_BUFS + i * RX_BUF_STRIDE) as u64) as u32;
            let desc_off = OFF_LEG_RX_DESCS + i * desc_stride;
            let desc_virt = (self.dma_virt + desc_off as u64) as *mut Ar5416Desc;
            let next_phys = if i + 1 < LEGACY_RX_COUNT {
                (self.dma_phys + (OFF_LEG_RX_DESCS + (i + 1) * desc_stride) as u64) as u32
            } else {
                0
            };

            let mut d = Ar5416Desc::ZERO;
            d.ds_link = next_phys;
            d.ds_data = buf_phys;
            d.ds_ctl1 = (RX_BUF_STRIDE as u32) & 0x0FFF; // 2048 = 0x800
            unsafe {
                write_volatile(desc_virt, d);
            }
        }
        fence(Ordering::SeqCst);

        let head_phys = (self.dma_phys + OFF_LEG_RX_DESCS as u64) as u32;
        self.w32(AR_RXDP, head_phys);
        self.w32(AR_CR, AR_CR_RXE_AR9002);
    }

    fn reset_ar9002_to_channel(&mut self, channel: u8) -> Result<(), &'static str> {
        let freq = channel_to_freq_mhz(channel).unwrap_or(2412) as u32;
        if freq > 2484 {
            return Err("ath9k: trình điều khiển AR928x hiện cấu hình dải 2.4 GHz");
        }
        self.active_channel = channel;

        // Dừng sạch RX/TX DMA trước khi reset RTC để tránh treo bus PCIe khi đổi kênh trên AR9285.
        self.set_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        self.w32(AR_CR, AR_CR_RXD);
        let _ = self.wait_reg(AR_CR, AR_CR_RXE_AR9002, 0, 2000);
        self.w32(AR_Q_TXD, 0x03FF);
        let _ = self.wait_reg(AR_Q_TXE, 0x03FF, 0, 2000);

        self.w32(AR9002_PHY_ACTIVE, 0);
        self.power_on_and_reset_rtc_ar9002(false)?;
        self.init_ar9002_pll();
        self.disable_hw_interrupts();

        // Tắt JTAG trên GPIO (`hw.c:1950`) và bật Async FIFO nếu là AR9287 v1.3+
        self.set_bit(AR9002_GPIO_INPUT_EN_VAL, 0x0002_0000);
        self.enable_ar9287_async_fifo();

        // `ar5008_hw_process_ini` (`ar5008_phy.c:741-815`): Modes -> RxGain -> TxGain -> Common
        self.w32(AR9002_PHY_BASE, 0x0000_0007);
        self.w32(AR9002_PHY_ADC_SERIAL_CTL, 1);
        self.w32(AR9002_PHY_ADC_SERIAL_CTL, 0);

        match self.chip {
            Ath9kChip::Ar9285 => {
                self.prog_ar9002_ini_slice(AR9285_MODES_2G20);
                let is_xe20 = (self.r32(AR_AN_SYNTH9) & 0x07) == 0x01;
                let tx_tbl = match (self.calib_9002.tx_gain_type == 1, is_xe20) {
                    (true, true) => AR9285_TX_GAIN_XE20_HIGH_2G20,
                    (true, false) => AR9285_TX_GAIN_HIGH_PWR_2G20,
                    (false, true) => AR9285_TX_GAIN_XE20_NORM_2G20,
                    (false, false) => AR9285_TX_GAIN_ORIG_2G20,
                };
                self.prog_ar9002_ini_slice(tx_tbl);
                self.prog_ar9002_ini_slice(AR9285_COMMON);
            }
            Ath9kChip::Ar9287 => {
                self.prog_ar9002_ini_slice(AR9287_MODES_2G20);
                self.prog_ar9002_ini_slice(AR9287_RX_GAIN_2G20);
                self.prog_ar9002_ini_slice(AR9287_TX_GAIN_2G20);
                self.prog_ar9002_ini_slice(AR9287_COMMON);
            }
            Ath9kChip::Ar9280 => {
                self.prog_ar9002_ini_slice(AR9280_MODES_2G20);
                let rx_tbl = if self.calib_9002.eep_rev >= 0x11 {
                    match self.calib_9002.rx_gain_type {
                        0 => AR9280_RX_GAIN_23DB_2G20,
                        1 => AR9280_RX_GAIN_13DB_2G20,
                        _ => AR9280_RX_GAIN_ORIG_2G20,
                    }
                } else {
                    AR9280_RX_GAIN_ORIG_2G20
                };
                self.prog_ar9002_ini_slice(rx_tbl);
                let tx_tbl = if self.calib_9002.eep_rev >= 0x13 && self.calib_9002.tx_gain_type == 1 {
                    AR9280_TX_GAIN_HIGH_PWR_2G20
                } else {
                    AR9280_TX_GAIN_ORIG_2G20
                };
                self.prog_ar9002_ini_slice(tx_tbl);
                self.prog_ar9002_ini_slice(AR9280_COMMON);
            }
            _ => return Err("ath9k: đoạn AR9003 không dùng thanh ghi AR9002"),
        }

        // `ar5008_hw_override_ini`: chặn RX tạm thời + tắt AES/keycache phần cứng để WPA2 CCMP phần mềm hoạt động sạch
        self.set_bit(
            AR_DIAG_SW,
            AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT | AR_DIAG_ENCRYPT_DIS | AR_DIAG_DECRYPT_DIS,
        );
        let mut misc2 = self.r32(AR_PCU_MISC_MODE2) & !(0x0000_0040 | 0x0010_0000);
        if self.chip == Ath9kChip::Ar9287 {
            misc2 &= !0x0200_0000;
        }
        misc2 |= 0x0000_0080; // CFP_IGNORE
        self.w32(AR_PCU_MISC_MODE2, misc2);

        self.set_ar9002_channel_regs_ht20();

        let rx_mask = (self.calib_9002.rx_mask & 0x03).max(1) as u32;
        let tx_mask = (self.calib_9002.tx_mask & 0x03).max(1) as u32;
        self.w32(AR9002_PHY_RX_CHAINMASK, rx_mask);
        self.w32(AR9002_PHY_CAL_CHAINMASK, rx_mask);
        self.w32(AR_SELFGEN_MASK, tx_mask);

        self.apply_ar9002_txpower(freq);

        let mut rf_mode = 0x04u32; // AR_PHY_MODE_DYNAMIC
        if self.is_ar9287_async_fifo() {
            rf_mode |= 0x80;
        }
        self.w32(AR9002_PHY_MODE, rf_mode);

        self.set_ar9002_delta_slope(freq);
        self.clear_bit(AR9002_PHY_FORCE_CLKEN_CCK, 0x0000_0040);
        self.apply_ar9002_board_values();
        self.program_mac_addresses_and_filter();
        self.set_ar9002_synth_freq_2g(freq);
        self.init_ar9002_clocks_qcu_and_dma();

        // `ar5008_hw_init_bb`: kích hoạt PHY và chờ khóa pha bộ tổng hợp tần số
        let rx_delay = self.r32(AR_PHY_RX_DELAY) & 0x3FFF;
        self.w32(AR9002_PHY_ACTIVE, 1);
        udelay_approx((rx_delay / 10).clamp(200, 3000));

        self.run_ar9002_init_calibration();
        self.load_and_start_ar9002_nfcal();
        if rx_mask == 0x03 {
            self.w32(AR9002_PHY_RX_CHAINMASK, rx_mask);
            self.w32(AR9002_PHY_CAL_CHAINMASK, rx_mask);
        }

        // Khởi tạo danh sách liên kết 48 RX descriptors, nạp `AR_RXDP`, bật `AR_CR_RXE (0x04)` rồi mở cổng PCU RX
        self.setup_legacy_rx_ring();
        self.clear_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        Ok(())
    }

    fn fast_tune_ar9002_2g(&mut self, channel: u8) -> Result<(), NetError> {
        let Some(freq) = channel_to_freq_mhz(channel) else {
            return Err(NetError::InvalidFrame);
        };
        if channel > 13 || freq > 2484 {
            return Err(NetError::InvalidFrame);
        }
        if self.active_channel == channel {
            self.w32(AR_CR, AR_CR_RXE_AR9002);
            return Ok(());
        }

        // Theo `hw.c:1794`, AR9280/AR9285 PCIe không hỗ trợ fast channel change đáng tin cậy
        // -> thực hiện reset kênh đầy đủ (~3 ms/kênh) để loại trừ sai lệch PLL/PHY/NF/RX ring
        if self.chip == Ath9kChip::Ar9280 || self.chip == Ath9kChip::Ar9285 {
            return self
                .reset_ar9002_to_channel(channel)
                .map_err(NetError::Hardware);
        }

        let _ = self.wait_reg(AR_Q_TXE, 1, 0, 2500);
        self.w32(AR9002_PHY_RFBUS_REQ, 1);
        if !self.wait_reg(AR9002_PHY_RFBUS_GRANT, 1, 1, 1500) {
            self.w32(AR9002_PHY_RFBUS_REQ, 0);
            return self
                .reset_ar9002_to_channel(channel)
                .map_err(NetError::Hardware);
        }

        self.set_ar9002_channel_regs_ht20();
        self.set_ar9002_synth_freq_2g(freq as u32);
        self.apply_ar9002_txpower(freq as u32);
        self.set_ar9002_delta_slope(freq as u32);
        let rx_delay = self.r32(AR_PHY_RX_DELAY) & 0x3FFF;
        self.w32(AR9002_PHY_ACTIVE, 1);
        udelay_approx((rx_delay / 10).clamp(150, 1500));
        self.w32(AR9002_PHY_RFBUS_REQ, 0);

        // Nạp Noise Floor sau khi nhả RFBus (chi cho kênh dùng fast path, AR9280/AR9285 đi qua reset đầy đủ)
        self.load_and_start_ar9002_nfcal();

        self.active_channel = channel;
        self.ensure_legacy_rx_alive();

        // Đảm bảo RX không bị disable/abort sau mỗi lần đổi kênh, và AR_RX_FILTER
        // được đặt đúng (có BCAST + BEACON) để nhận khung Beacon/Probe Response.
        self.clear_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        self.program_mac_addresses_and_filter();
        Ok(())
    }

    fn ensure_legacy_rx_alive(&self) {
        if self.dma_virt == 0 || self.mmio == 0 {
            return;
        }
        let cr = self.r32(AR_CR);
        if (cr & AR_CR_RXE_AR9002) == 0 {
            log_warn!(
                "[ATH9K] AR_CR=0x{:08X} RXE tắt, đang bật lại RX ring",
                cr
            );
            let desc_stride = core::mem::size_of::<Ar5416Desc>();
            let head_off = OFF_LEG_RX_DESCS + self.leg_rx_head * desc_stride;
            let head_virt = (self.dma_virt + head_off as u64) as *const Ar5416Desc;
            let st8 = unsafe { read_volatile(&(*head_virt).hw[8]) };
            if (st8 & AR_RX_DONE) == 0 {
                let head_phys = (self.dma_phys + head_off as u64) as u32;
                self.w32(AR_RXDP, head_phys);
            }
            self.w32(AR_CR, AR_CR_RXE_AR9002);
            log_info!(
                "[ATH9K] AR_CR sau khi bật RX=0x{:08X}",
                self.r32(AR_CR)
            );
        }
    }

    fn try_pop_legacy_rx_ring(&mut self, out_buf: &mut [u8]) -> Option<usize> {
        if self.dma_virt == 0 || self.mmio == 0 {
            return None;
        }
        let desc_stride = core::mem::size_of::<Ar5416Desc>();

        for _ in 0..LEGACY_RX_COUNT {
            let head = self.leg_rx_head;
            let desc_off = OFF_LEG_RX_DESCS + head * desc_stride;
            let desc_virt = (self.dma_virt + desc_off as u64) as *mut Ar5416Desc;
            let desc_phys = (self.dma_phys + desc_off as u64) as u32;

            fence(Ordering::SeqCst);
            let st8 = unsafe { read_volatile(&(*desc_virt).hw[8]) };
            if (st8 & AR_RX_DONE) == 0 {
                self.ensure_legacy_rx_alive();
                break;
            }

            let st0 = unsafe { read_volatile(&(*desc_virt).hw[0]) };
            let st1 = unsafe { read_volatile(&(*desc_virt).hw[1]) };
            let st4 = unsafe { read_volatile(&(*desc_virt).hw[4]) };

            serial_println!(
                "[ATH9K] RX desc head={} st8=0x{:08X} st1=0x{:08X}",
                head, st8, st1
            );

            let frame_ok = (st8 & AR_RX_FRAME_OK) != 0;
            let more = (st1 & 0x0000_1000) != 0;
            let raw_len = (st1 & 0x0FFF) as usize;

            let mut copied_len: Option<usize> = None;
            // Atheros đính kèm 4 byte FCS ở cuối khung 802.11 (`raw_len = mpdu_len + 4`)
            if frame_ok && !more && raw_len >= 14 && raw_len <= RX_BUF_STRIDE {
                let mpdu_len = raw_len - 4;
                serial_println!(
                    "[ATH9K] Frame OK len={} mpdu={} rssi_comb={} rssi_ant0={}",
                    raw_len,
                    mpdu_len,
                    ((st4 >> 24) & 0xFF) as i8,
                    (st0 & 0xFF) as i8
                );
                if mpdu_len <= out_buf.len() {
                    let rssi_comb = ((st4 >> 24) & 0xFF) as i8;
                    let rssi_ant0 = (st0 & 0xFF) as i8;
                    let rssi_rel = if rssi_comb > 0 && rssi_comb != -128 {
                        rssi_comb as i16
                    } else {
                        rssi_ant0 as i16
                    };
                    if (1..=95).contains(&rssi_rel) {
                        self.last_rssi_dbm = (-95i16 + rssi_rel).clamp(-100, -15) as i8;
                    }
                    self.last_rx_chan = self.active_channel;

                    let buf_virt =
                        (self.dma_virt + (OFF_LEG_RX_BUFS + head * RX_BUF_STRIDE) as u64) as *const u8;
                    let payload_slice = unsafe { core::slice::from_raw_parts(buf_virt, mpdu_len) };
                    out_buf[..mpdu_len].copy_from_slice(payload_slice);
                    copied_len = Some(mpdu_len);
                }
            }

            // Tái chế descriptor vừa đọc về cuối danh sách liên kết (`ath_rx_buf_link`)
            let buf_phys =
                (self.dma_phys + (OFF_LEG_RX_BUFS + head * RX_BUF_STRIDE) as u64) as u32;
            let mut fresh = Ar5416Desc::ZERO;
            fresh.ds_link = 0;
            fresh.ds_data = buf_phys;
            fresh.ds_ctl1 = (RX_BUF_STRIDE as u32) & 0x0FFF;
            unsafe {
                write_volatile(desc_virt, fresh);
            }
            fence(Ordering::SeqCst);

            let prev_tail = self.leg_rx_tail;
            let tail_virt =
                (self.dma_virt + (OFF_LEG_RX_DESCS + prev_tail * desc_stride) as u64) as *mut Ar5416Desc;
            unsafe {
                write_volatile(&mut (*tail_virt).ds_link, desc_phys);
            }
            fence(Ordering::SeqCst);

            self.leg_rx_tail = head;
            self.leg_rx_head = (head + 1) % LEGACY_RX_COUNT;

            // Đánh thức bộ đọc danh sách liên kết RX (`ath9k_hw_rxena`) và khôi phục ngay nếu vừa chạm EOL
            self.w32(AR_CR, AR_CR_RXE_AR9002);
            self.ensure_legacy_rx_alive();

            if let Some(n) = copied_len {
                crate::net::wifi::SWEEP_RX_PKTS.fetch_add(1, Ordering::Relaxed);
                return Some(n);
            }
        }

        None
    }

    fn transmit_legacy_ar9002(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        let _ = self.wait_reg(AR_Q_TXE, 1, 0, 3000);

        let buf_slot = self.tx_buf_idx;
        self.tx_buf_idx = (self.tx_buf_idx + 1) % TX_BUF_COUNT;
        let desc_slot = self.leg_tx_idx;
        self.leg_tx_idx = (self.leg_tx_idx + 1) % LEGACY_TX_COUNT;

        let pkt_off = OFF_TX_BUFS + buf_slot * RX_BUF_STRIDE;
        let pkt_virt = (self.dma_virt + pkt_off as u64) as *mut u8;
        let pkt_phys = (self.dma_phys + pkt_off as u64) as u32;

        unsafe {
            copy_nonoverlapping(dot11_frame.as_ptr(), pkt_virt, dot11_frame.len());
        }

        let is_multicast = (dot11_frame[4] & 1) != 0;
        let is_data = (dot11_frame[0] & 0x0C) == 0x08;
        let hw_rate = if is_multicast || !is_data {
            ATH_RATE_1M_CCK
        } else {
            ATH_RATE_6M_OFDM
        };
        let tries: u32 = if is_multicast { 1 } else { 8 };
        let pkt_len_with_fcs = (dot11_frame.len() + 4) as u32;
        let chain_sel = (self.calib_9002.tx_mask & 0x03).max(1) as u32;

        // `ar9002_set_txdesc` (`ar9002_mac.c:212-314`):
        let mut desc = Ar5416Desc::ZERO;
        desc.ds_link = 0;
        desc.ds_data = pkt_phys;
        // ds_ctl0: FrameLen | XmitPower0 (0x3F = tuân theo bảng rate power) | ClrDestMask (bit 24)
        desc.ds_ctl0 = (pkt_len_with_fcs & 0x0FFF) | (0x3F << 16) | 0x0100_0000;
        // ds_ctl1: BufLen | NoAck (bit 24 cho khung quảng bá), FrameType = NORMAL (0)
        desc.ds_ctl1 =
            ((dot11_frame.len() as u32) & 0x0FFF) | (if is_multicast { 0x0100_0000 } else { 0 });
        // hw[0] = ds_ctl2: XmitDataTries0 [19:16] | DurUpdateEna (bit 15)
        desc.hw[0] = (tries << 16) | (if is_multicast { 0 } else { 0x0000_8000 });
        // hw[1] = ds_ctl3: XmitRate0 [7:0]
        desc.hw[1] = hw_rate;
        // hw[2] = ds_ctl4: AR_PacketDur0 [14:0] - thoi gian cho ACK cua khung unicast
        // (SIFS 10 us + ACK 1M CCK 304 us = 314 us; ACK 6M OFDM khoang 60 us).
        if !is_multicast {
            desc.hw[2] = if hw_rate == ATH_RATE_1M_CCK { 314 } else { 60 };
        }
        // hw[5] = ds_ctl7: ChainSel0 tại bits [4:2]
        desc.hw[5] = chain_sel << 2;

        let desc_off = OFF_LEG_TX_DESCS + desc_slot * core::mem::size_of::<Ar5416Desc>();
        let desc_virt = (self.dma_virt + desc_off as u64) as *mut Ar5416Desc;
        let desc_phys = (self.dma_phys + desc_off as u64) as u32;
        unsafe {
            write_volatile(desc_virt, desc);
        }
        fence(Ordering::SeqCst);

        self.w32(AR_Q0_TXDP, desc_phys);
        self.w32(AR_Q_TXE, 1 << 0);

        // Xác nhận trạng thái phát cho khung Management (Auth / AssocReq / Deauth, không phải ProbeReq).
        // (dot11_frame[0] & 0x0C) == 0x00 -> type = Management; (dot11_frame[0] & 0xF0) != 0x40 -> không phải Probe Request.
        let is_mgmt_not_probe = (dot11_frame[0] & 0x0C) == 0x00 && (dot11_frame[0] & 0xF0) != 0x40;
        if is_mgmt_not_probe {
            let _ = self.wait_reg(AR_Q_TXE, 1, 0, 15_000);
            fence(Ordering::SeqCst);
            let st1 = unsafe { read_volatile(&(*desc_virt).hw[11]) };
            let st9 = unsafe { read_volatile(&(*desc_virt).hw[19]) };
            log_info!(
                "[ATH9K] TX mgmt f0={} QTXE={} TFC={} st1={} st9={}",
                dot11_frame[0],
                self.r32(AR_Q_TXE),
                self.r32(AR_TFCNT),
                st1,
                st9
            );
        }

        Ok(())
    }

    // ========================================================================
    // NHÁNH 2: HỌ AR9003 EDMA FIFO (AR9485)
    // ========================================================================
    fn bringup_ar9003_radio(&mut self) -> Result<(), &'static str> {
        self.disable_hw_interrupts();

        let wa = self.r32(AR_WA);
        let base_wa = if wa == 0 || wa == u32::MAX {
            0x0040_073F
        } else if self.chip == Ath9kChip::Ar9485 {
            // AR9485: bit 14 + bit 17 (Linux hw.c nhánh AR_SREV_9485).
            wa | (1 << 14) | (1 << 17)
        } else {
            wa | (1 << 14) | (1 << 13)
        };
        self.w32(AR_WA, base_wa);
        udelay_approx(20);
        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        udelay_approx(20);

        self.try_capture_bios_sta_mac();

        self.power_on_and_reset_rtc_ar9485()?;
        self.init_ar9003_pll()?;
        self.restore_eeprom_or_otp();

        self.reset_ar9003_to_channel(1)?;
        self.stage = AthBringupStage::RadioReady;

        // Cảnh báo RF-Kill từ EEPROM/OTP (công tắc phần cứng khóa) — KHÔNG treo boot.
        self.check_ar9003_rf_kill();

        log_info!(
            "[ATH9K] AR9003 bringup: srev=0x{:08X} eep={} ACT=0x{:08X} CCA=0x{:08X} SYNTH7=0x{:08X}",
            self.srev,
            self.eeprom_loaded,
            self.r32(AR9003_PHY_ACTIVE),
            self.r32(AR9003_PHY_CCA),
            self.r32(AR_PHY_65NM_CH0_SYNTH7)
        );
        Ok(())
    }

    /// Lập trình PLL/DDPLL theo từng chip AR9003. AR9485 giữ chuỗi đã chạy; các chip còn
    /// lại áp bảng DPLL/synth/PMU tham chiếu từ `ar9003_initvals.rs` (cần máy thật xác nhận).
    fn init_ar9003_pll(&self) -> Result<(), &'static str> {
        match self.chip {
            Ath9kChip::Ar9485 => {
                self.init_ar9485_pll();
                Ok(())
            }
            _ => {
                if let Some(table) = super::ar9003_initvals::ar9003_dpll_synth_2g20(self.chip.srev_version()) {
                    for &(reg, val) in table {
                        self.w32(reg as usize, val);
                    }
                }
                self.w32(AR_RTC_PLL_CONTROL, (5 << 10) | 0x2C);
                delay_ms(1);
                self.w32(AR_RTC_SLEEP_CLK, 1 << 1);
                Ok(())
            }
        }
    }

    fn disable_hw_interrupts(&self) {
        self.w32(AR_IER, 0);
        self.w32(AR_INTR_ASYNC_ENABLE, 0);
        self.w32(AR_INTR_ASYNC_MASK, 0);
        self.w32(AR_INTR_SYNC_ENABLE, 0);
        self.w32(AR_INTR_SYNC_MASK, 0);
        let sync = self.r32(AR_INTR_SYNC_CAUSE_CLR);
        if sync != 0 && sync != u32::MAX {
            self.w32(AR_INTR_SYNC_CAUSE_CLR, sync);
        }
    }

    fn try_capture_bios_sta_mac(&mut self) {
        let st = self.r32(AR_RTC_STATUS);
        if st == u32::MAX || (st & 0x0F) != 0x02 {
            return;
        }
        let id0 = self.r32(AR_STA_ID0);
        let id1 = self.r32(AR_STA_ID1);
        if id0 != 0 && id0 != u32::MAX {
            let b0 = id0.to_le_bytes();
            let b1 = (id1 & 0xFFFF).to_le_bytes();
            let cand = [b0[0], b0[1], b0[2], b0[3], b1[0], b1[1]];
            if cand != [0; 6] && cand != [0xFF; 6] && (cand[0] & 1) == 0 {
                self.mac = cand;
            }
        }
    }

    fn power_on_and_reset_rtc_ar9485(&self) -> Result<(), &'static str> {
        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        if (self.r32(AR_RTC_STATUS) & 0x0F) != 0x02 {
            self.w32(AR_RTC_RESET, 0);
            udelay_approx(20);
            self.w32(AR_RTC_RESET, 1);
            if !self.wait_reg(AR_RTC_STATUS, 0x0F, 0x02, 20_000) {
                return Err("ath9k: khối nguồn AR_RTC_STATUS không bật lên ON");
            }
        }

        self.w32(AR_RC, 0);
        self.w32(AR_RTC_RC, 0x03);
        udelay_approx(60);
        self.w32(AR_RTC_RC, 0);
        if !self.wait_reg(AR_RTC_RC, 0x0F, 0x00, 20_000) {
            return Err("ath9k: quá thời gian nhả reset AR_RTC_RC");
        }
        self.w32(AR_RC, 0);
        Ok(())
    }

    fn init_ar9485_pll(&self) {
        self.w32(AR_CH0_BB_DPLL2, (1 << 16) | (0x40 << 19) | (0x04 << 26));
        self.w32(AR_CH0_BB_DPLL1, (0x05 << 27) | (0x58 << 18));
        let dpll2_cfg =
            (1 << 30) | (0x04 << 26) | (0x40 << 19) | (1 << 18) | (1 << 16) | (1 << 13);
        self.w32(AR_CH0_BB_DPLL2, dpll2_cfg);
        let dpll3 = (self.r32(AR_CH0_BB_DPLL3) & !(0x7F << 23)) | (0x06 << 23);
        self.w32(AR_CH0_BB_DPLL3, dpll3);
        udelay_approx(20);
        self.w32(AR_CH0_BB_DPLL2, dpll2_cfg & !(1 << 16));
        delay_ms(1);

        self.w32(AR_RTC_PLL_CONTROL, 0x1142C);
        udelay_approx(1000);
        self.w32(AR_RTC_PLL_CONTROL2, 0x0000_0000);
        delay_ms(1);
        self.w32(AR_RTC_SLEEP_CLK, 1 << 1);
    }

    fn nvram_read_word_eeprom_ar9485(&self, word_off: usize) -> Option<u16> {
        let _ = self.r32(AR5416_EEPROM_OFFSET + (word_off << 2));
        if !self.wait_reg(AR9003_EEPROM_STATUS_DATA, 0x0005_0000, 0, 1500) {
            return None;
        }
        Some((self.r32(AR9003_EEPROM_STATUS_DATA) & 0xFFFF) as u16)
    }

    fn read_eeprom_rev(&self, mut address: i32, out: &mut [u8]) -> bool {
        if address < 0 || ((address as usize + out.len()) / 2) > 4095 {
            return false;
        }
        let mut pos = 0usize;
        let mut count = out.len();

        if (address & 1) == 0 && count > 0 {
            let Some(w) = self.nvram_read_word_eeprom_ar9485((address / 2) as usize) else {
                return false;
            };
            out[pos] = (w & 0xFF) as u8;
            address -= 1;
            pos += 1;
            count -= 1;
        }
        while count >= 2 {
            if address < 0 {
                return false;
            }
            let Some(w) = self.nvram_read_word_eeprom_ar9485((address / 2) as usize) else {
                return false;
            };
            out[pos] = (w >> 8) as u8;
            out[pos + 1] = (w & 0xFF) as u8;
            address -= 2;
            pos += 2;
            count -= 2;
        }
        if count == 1 {
            if address < 0 {
                return false;
            }
            let Some(w) = self.nvram_read_word_eeprom_ar9485((address / 2) as usize) else {
                return false;
            };
            out[pos] = (w >> 8) as u8;
        }
        true
    }

    fn otp_read_word(&self, word_addr: usize) -> Option<u32> {
        let _ = self.r32(AR9300_OTP_BASE + (word_addr << 2));
        if !self.wait_reg(AR9300_OTP_STATUS, 0x07, 0x04, 1500) {
            return None;
        }
        Some(self.r32(AR9300_OTP_READ_DATA))
    }

    fn read_otp_rev(&self, address: i32, out: &mut [u8]) -> bool {
        for (i, slot) in out.iter_mut().enumerate() {
            let cur = address - (i as i32);
            if cur < 0 {
                return false;
            }
            let shift = 8 * ((cur as usize) & 3);
            let Some(w) = self.otp_read_word((cur as usize) / 4) else {
                return false;
            };
            *slot = ((w >> shift) & 0xFF) as u8;
        }
        true
    }

    fn read_cal_bytes(&self, use_otp: bool, addr: i32, out: &mut [u8]) -> bool {
        if use_otp {
            self.read_otp_rev(addr, out)
        } else {
            self.read_eeprom_rev(addr, out)
        }
    }

    fn apply_template_header(eep_buf: &mut [u8], template_id: u8) {
        eep_buf.fill(0);
        eep_buf[0] = 2;
        eep_buf[1] = template_id;
        let (txrx_mask, feat, gain, ant_com, ant_com2, ant_ch0): (u8, u8, u8, u32, u32, u16) =
            match template_id {
                3 => (0x77, 0x0D, 0x10, 0x110, 0x44444, 0x0150),
                4 => (0x33, 0x0D, 0x10, 0x110, 0x44444, 0x0010),
                5 => (0x77, 0x0D, 0x00, 0x110, 0x22222, 0x0010),
                6 => (0x77, 0x0D, 0x21, 0x110, 0x44444, 0x0150),
                _ => (0x77, 0x0C, 0x00, 0x110, 0x22222, 0x0150),
            };
        eep_buf[32] = txrx_mask;
        eep_buf[42] = feat;
        eep_buf[48] = gain;
        eep_buf[53..57].copy_from_slice(&ant_com.to_le_bytes());
        eep_buf[57..61].copy_from_slice(&ant_com2.to_le_bytes());
        eep_buf[61..63].copy_from_slice(&ant_ch0.to_le_bytes());
    }

    fn restore_eeprom_or_otp(&mut self) {
        let probes: [(bool, i32); 5] = [
            (false, AR9300_BASE_ADDR_4K),
            (false, AR9300_BASE_ADDR),
            (false, AR9300_BASE_ADDR_512),
            (true, AR9300_BASE_ADDR),
            (true, AR9300_BASE_ADDR_512),
        ];

        let mut found: Option<(bool, i32)> = None;
        for &(use_otp, base) in &probes {
            let mut hdr = [0u8; 4];
            if self.read_cal_bytes(use_otp, base, &mut hdr) {
                let w = u32::from_le_bytes(hdr);
                if w != 0 && w != u32::MAX {
                    found = Some((use_otp, base));
                    break;
                }
            }
        }

        let Some((use_otp, mut cptr)) = found else {
            return;
        };

        let eep_buf = unsafe {
            core::slice::from_raw_parts_mut(
                (self.dma_virt + OFF_EEP_UNPACK as u64) as *mut u8,
                AR9300_EEPROM_STRUCT_BYTES,
            )
        };
        let raw_buf = unsafe {
            core::slice::from_raw_parts_mut((self.dma_virt + OFF_EEP_RAW as u64) as *mut u8, 2048)
        };

        Self::apply_template_header(eep_buf, 2);
        let mut applied_blocks = 0usize;

        for _ in 0..32 {
            if cptr < 6 || !self.read_cal_bytes(use_otp, cptr, &mut raw_buf[..4]) {
                break;
            }
            let hdr_u32 = u32::from_le_bytes([raw_buf[0], raw_buf[1], raw_buf[2], raw_buf[3]]);
            if hdr_u32 == 0 || hdr_u32 == u32::MAX {
                break;
            }

            let code = ((raw_buf[0] >> 5) & 0x07) as usize;
            let reference = (raw_buf[0] & 0x1F) | ((raw_buf[1] >> 2) & 0x20);
            let length =
                (((raw_buf[1] as usize) << 4) & 0x07F0) | (((raw_buf[2] as usize) >> 4) & 0x000F);

            if length == 0 || length > 2040 || (length as i32) > cptr {
                cptr -= 4;
                continue;
            }

            let total_read = 4 + length + 2;
            if !self.read_cal_bytes(use_otp, cptr, &mut raw_buf[..total_read]) {
                break;
            }

            let mut cksum: u16 = 0;
            for &b in &raw_buf[4..4 + length] {
                cksum = cksum.wrapping_add(b as u16);
            }
            let expected = u16::from_le_bytes([raw_buf[4 + length], raw_buf[4 + length + 1]]);
            if cksum == expected {
                if code == 0 && length == AR9300_EEPROM_STRUCT_BYTES {
                    eep_buf.copy_from_slice(&raw_buf[4..4 + length]);
                    applied_blocks += 1;
                } else if code == 3 {
                    if reference != 0 {
                        Self::apply_template_header(eep_buf, reference);
                    }
                    if Self::uncompress_block(eep_buf, &raw_buf[4..4 + length]) {
                        applied_blocks += 1;
                    }
                }
            }

            cptr -= total_read as i32;
        }

        if applied_blocks == 0 {
            log_warn!("[ATH9K] AR9003 EEPROM/OTP khong hop le");
            return;
        }

        self.eeprom_loaded = true;
        let cand_mac = [
            eep_buf[2], eep_buf[3], eep_buf[4], eep_buf[5], eep_buf[6], eep_buf[7],
        ];
        if cand_mac != [0; 6] && cand_mac != [0xFF; 6] && (cand_mac[0] & 1) == 0 {
            self.mac = cand_mac;
        }

        self.calib = Ar9485BoardCalib {
            rf_silent: eep_buf[35],
            tuning_caps: eep_buf[40],
            feature_enable: eep_buf[42],
            txrx_gain: eep_buf[48],
            ant_ctrl_common: u32::from_le_bytes([
                eep_buf[53],
                eep_buf[54],
                eep_buf[55],
                eep_buf[56],
            ]),
            ant_ctrl_common2: u32::from_le_bytes([
                eep_buf[57],
                eep_buf[58],
                eep_buf[59],
                eep_buf[60],
            ]),
            ant_ctrl_chain0: u16::from_le_bytes([eep_buf[61], eep_buf[62]]),
        };

        // Mặt nã chain TX/RX từ EEPROM/OTP `eep_buf[32]` (nibble thấp = TX, nibble cao = RX),
        // giới hạn theo sức chứa chain của từng chip; nếu EEPROM không có/không hợp lệ dùng giá trị
        // mặc định đã đặt trong `bringup_ar9003_radio`.
        let txrx = eep_buf[32];
        let mut tx_mask = (txrx & 0x0F).min(0x07);
        let mut rx_mask = ((txrx >> 4) & 0x0F).min(0x07);
        let max_mask = self.chip.default_chain_mask();
        if tx_mask == 0 || tx_mask > max_mask {
            tx_mask = max_mask;
        }
        if rx_mask == 0 || rx_mask > max_mask {
            rx_mask = max_mask;
        }
        self.ar9003_tx_mask = tx_mask as u8;
        self.ar9003_rx_mask = rx_mask as u8;

        log_info!(
            "[ATH9K] EEPROM/OTP ok: eep={} gain={} feat=0x{:02X} rf_silent=0x{:02X} rx_mask=0x{:02X}",
            self.eeprom_loaded,
            self.calib.txrx_gain,
            self.calib.feature_enable,
            self.calib.rf_silent,
            self.ar9003_rx_mask
        );
    }

    fn uncompress_block(mptr: &mut [u8], block: &[u8]) -> bool {
        let mut it = 0usize;
        let mut spot = 0usize;
        while it + 2 <= block.len() {
            let offset = block[it] as usize;
            let length = block[it + 1] as usize;
            spot = spot.saturating_add(offset);
            if length > 0 {
                if it + 2 + length > block.len() || spot + length > mptr.len() {
                    return false;
                }
                mptr[spot..spot + length].copy_from_slice(&block[it + 2..it + 2 + length]);
                spot += length;
            }
            it += 2 + length;
        }
        true
    }

    fn prog_ini_slice(&self, table: &[(u32, u32)]) {
        for (i, &(reg, val)) in table.iter().enumerate() {
            self.w32(reg as usize, val);
            if (i & 0x1F) == 0x1F {
                udelay_approx(1);
            }
        }
    }

    fn configure_ar9003_gpio_output_mux(&self, gpio: u32, mux_type: u32) {
        if gpio >= 16 {
            return;
        }
        let addr = if gpio > 11 {
            AR9003_GPIO_OUTPUT_MUX3
        } else if gpio > 5 {
            AR9003_GPIO_OUTPUT_MUX2
        } else {
            AR9003_GPIO_OUTPUT_MUX1
        };
        let shift = (gpio % 6) * 5;
        let cur = self.r32(addr);
        self.w32(addr, (cur & !(0x1F << shift)) | ((mux_type & 0x1F) << shift));
        let oe_shift = gpio * 2;
        let oe = self.r32(AR9003_GPIO_OE_OUT);
        self.w32(
            AR9003_GPIO_OE_OUT,
            (oe & !(0x3 << oe_shift)) | (0x3 << oe_shift),
        );
    }

    fn write_pmu_checked(&self, reg: usize, val: u32) -> bool {
        self.w32(reg, val);
        for _ in 0..100 {
            if self.r32(reg) == val {
                return true;
            }
            self.w32(reg, val);
            udelay_approx(10);
        }
        false
    }

    fn apply_ar9485_board_values(&self) {
        let rx_gain_idx = self.calib.txrx_gain & 0x0F;
        if rx_gain_idx == 0 {
            self.configure_ar9003_gpio_output_mux(9, 1);
        }

        self.rmw_field(
            AR9003_PHY_SWITCH_COM,
            0x0000_FFFF,
            0,
            self.calib.ant_ctrl_common,
        );
        self.rmw_field(
            AR9003_PHY_SWITCH_COM_2,
            0x00FF_FFFF,
            0,
            self.calib.ant_ctrl_common2,
        );
        self.rmw_field(
            AR9003_PHY_SWITCH_CHAIN_0,
            0x0000_0FFF,
            0,
            self.calib.ant_ctrl_chain0 as u32,
        );

        if (self.calib.feature_enable & (1 << 4)) != 0 {
            let pmu2_clr = self.r32(AR_PHY_PMU2) & !(1 << 21);
            if self.write_pmu_checked(AR_PHY_PMU2, pmu2_clr) {
                let pmu1_val = (5 << 1)
                    | (7 << 4)
                    | (2 << 8)
                    | (2 << 14)
                    | (6 << 17)
                    | (1 << 20)
                    | (3 << 24)
                    | (1 << 28);
                if self.write_pmu_checked(AR_PHY_PMU1, pmu1_val) {
                    let pmu2_mid = (self.r32(AR_PHY_PMU2) & !0xFFC0_0000) | (4 << 26);
                    if self.write_pmu_checked(AR_PHY_PMU2, pmu2_mid) {
                        let pmu2_pgm = (self.r32(AR_PHY_PMU2) & !(1 << 21)) | (1 << 21);
                        let _ = self.write_pmu_checked(AR_PHY_PMU2, pmu2_pgm);
                    }
                }
            }
        }

        if (self.calib.feature_enable & 0x40) != 0 {
            let caps = (self.calib.tuning_caps & 0x7F) as u32;
            self.rmw_field(AR_CH0_XTAL, 0x7F00_0000, 24, caps);
            self.rmw_field(AR_CH0_XTAL, 0x00FE_0000, 17, caps);
        }

        for i in 0..9usize {
            self.w32(AR9003_PHY_POWER_TX_RATE_BASE + i * 4, 0x2020_2020);
        }
    }

    fn set_ar9485_delta_slope(&self, freq_mhz: u32) {
        let coef_scaled = 0x6400_0000u32 / freq_mhz.max(2400);
        let mut msb = 31u32;
        while msb > 0 {
            if ((coef_scaled >> msb) & 1) != 0 {
                break;
            }
            msb -= 1;
        }
        let coef_exp = 38u32.saturating_sub(msb);
        let shift = 24u32.saturating_sub(coef_exp);
        let half = if shift > 0 { 1u32 << (shift - 1) } else { 0 };
        let ds_coef_man = coef_scaled.wrapping_add(half) >> shift;
        let ds_coef_exp = coef_exp.saturating_sub(16);

        self.rmw_field(AR9003_PHY_TIMING3, 0xFFFE_0000, 17, ds_coef_man);
        self.rmw_field(AR9003_PHY_TIMING3, 0x0001_E000, 13, ds_coef_exp);
    }

    fn set_ar9485_synth_freq_2g(&self, freq_mhz: u32) {
        let chan_sel = ar9485_synth_channel_sel_2g(freq_mhz);
        self.w32(AR9003_PHY_SYNTH_CONTROL, 1 << 29);
        // Linux ar9003_hw_set_channel: SYNTH4 bit 1 chỉ thiết lập khi KHÔNG phải AR9485.
        if self.chip != Ath9kChip::Ar9485 {
            self.set_bit(AR_PHY_65NM_CH0_SYNTH4, 1 << 1);
        }
        // Linux ar9003_hw_set_channel: SYNTH7 = (chan_sel << 2) | (1 << 30) cho fracMode/loadSynthChannel,
        // rồi | (1 << 31) để nạp kênh sintetizer.
        let base = (chan_sel << 2) | (1 << 30);
        self.w32(AR_PHY_65NM_CH0_SYNTH7, base);
        self.w32(AR_PHY_65NM_CH0_SYNTH7, base | (1 << 31));
        log_info!(
            "[ATH9K] SYNTH7 freq={} reg=0x{:08X}",
            freq_mhz,
            self.r32(AR_PHY_65NM_CH0_SYNTH7)
        );
    }

    fn program_mac_addresses_and_filter(&self) {
        let sta0 = u32::from_le_bytes([self.mac[0], self.mac[1], self.mac[2], self.mac[3]]);
        let sta1 = (u16::from_le_bytes([self.mac[4], self.mac[5]]) as u32)
            | AR_STA_ID1_KSRCHDIS
            | AR_STA_ID1_RTS_USE_DEF
            | AR_STA_ID1_BASE_RATE_11B
            | AR_STA_ID1_PRESERVE_SEQNUM;
        self.w32(AR_STA_ID0, sta0);
        self.w32(AR_STA_ID1, sta1);

        let bss0 = u32::from_le_bytes([
            self.active_bssid[0],
            self.active_bssid[1],
            self.active_bssid[2],
            self.active_bssid[3],
        ]);
        let bss1 = (u16::from_le_bytes([self.active_bssid[4], self.active_bssid[5]]) as u32)
            | (((self.assoc_aid & 0x3FFF) as u32) << 16);
        self.w32(AR_BSS_ID0, bss0);
        self.w32(AR_BSS_ID1, bss1);

        self.w32(AR_BSSMSKL, 0xFFFF_FFFF);
        self.w32(AR_BSSMSKU, 0x0000_FFFF);
        self.w32(AR_MCAST_FIL0, 0xFFFF_FFFF);
        self.w32(AR_MCAST_FIL1, 0xFFFF_FFFF);
        self.w32(AR_DEF_ANTENNA, 1);

        let mut rx_filter =
            AR_RX_UCAST | AR_RX_MCAST | AR_RX_BCAST | AR_RX_BEACON | AR_RX_PROBE_REQ;
        if !self.associated {
            rx_filter |= AR_RX_PROM;
        }
        self.w32(AR_RX_FILTER, rx_filter);
        self.w32(AR_PHY_ERR, 0);
    }

    fn init_ar9485_clocks_and_qcu0(&mut self) {
        // Xung nhịp 2.4 GHz OFDM/HT20 trên Atheros = 44 MHz (`ATH9K_CLOCK_RATE_2GHZ_OFDM = 44`, `AR_USEC = 43`)
        let cur_usec = self.r32(AR_USEC);
        self.w32(AR_USEC, (cur_usec & !0x7F) | 43);
        self.w32(AR_D_GBL_IFS_SIFS, 10 * 44);
        self.w32(AR_D_GBL_IFS_SLOT, 9 * 44);
        self.w32(AR_D_GBL_IFS_EIFS, 85 * 44);
        self.w32(AR_TIME_OUT, ((48 * 44) << 16) | (64 * 44));
        self.w32(AR_RSSI_THR, 0x0000_0702);
        self.w32(AR_MAX_CFP_DUR, 0);

        self.w32(AR_Q_TXD, 0x03FF);
        udelay_approx(10);
        self.w32(AR_Q_TXD, 0);
        self.w32(AR_D0_QCUMASK, 1 << 0);
        self.w32(AR_D0_LCL_IFS, 15 | (1023 << 10) | (2 << 20));
        self.w32(AR_D0_RETRY_LIMIT, 10 | (10 << 4) | (32 << 8) | (32 << 14));
        self.w32(AR_Q0_MISC, 0x0000_0800);
        self.w32(AR_D0_MISC, 0x0000_1102);

        self.w32(AR_CFG, 0);
        self.rmw_field(AR_TXCFG, 0x07, 0, 5);
        self.rmw_field(AR_RXCFG, 0x07, 0, 5);
        self.w32(AR_RXFIFO_CFG, 0x0200);
        self.w32(AR_PCU_TXBUF_CTRL, 0x0700);
        self.w32(AR_TOPS, 8);
        self.w32(AR_RXNPTO, 8);
        self.w32(AR_TXNPTO, 16);
        self.w32(AR_RPGTO, 8);
        self.w32(AR_AES_MUTE_MASK0, 0xFFFF_FFFC);
        self.w32(AR_AES_MUTE_MASK1, 0x0000_FFFF);

        self.txc_idx = 0;
        self.txs_tail = 0;
        self.tx_buf_idx = 0;
        unsafe {
            write_bytes(
                (self.dma_virt + OFF_TXC_RING as u64) as *mut u8,
                0,
                TXC_RING_COUNT * core::mem::size_of::<Ar9003Txc>(),
            );
            write_bytes(
                (self.dma_virt + OFF_TXS_RING as u64) as *mut u8,
                0,
                TXS_RING_COUNT * core::mem::size_of::<Ar9003Txs>(),
            );
        }
        fence(Ordering::SeqCst);
        let txs_start = (self.dma_phys + OFF_TXS_RING as u64) as u32;
        let txs_end = txs_start + (TXS_RING_COUNT * core::mem::size_of::<Ar9003Txs>()) as u32;
        self.w32(AR_Q_STATUS_RING_START, txs_start);
        self.w32(AR_Q_STATUS_RING_END, txs_end);
    }

    fn setup_edma_rx_fifos(&mut self) {
        self.hp_rx_idx = 0;
        self.lp_rx_idx = 0;
        self.w32(AR_DATABUF_SIZE, RX_DATABUF_BYTES);
        self.w32(AR_RXBP_THRESH, (1 << 8) | 1);

        for i in 0..HP_RX_COUNT {
            let off = OFF_HP_RX_BUFS + i * RX_BUF_STRIDE;
            unsafe {
                write_bytes((self.dma_virt + off as u64) as *mut u8, 0, RX_STATUS_BYTES);
            }
            fence(Ordering::SeqCst);
            self.w32(AR_HP_RXDP, (self.dma_phys + off as u64) as u32);
        }
        for i in 0..LP_RX_COUNT {
            let off = OFF_LP_RX_BUFS + i * RX_BUF_STRIDE;
            unsafe {
                write_bytes((self.dma_virt + off as u64) as *mut u8, 0, RX_STATUS_BYTES);
            }
            fence(Ordering::SeqCst);
            self.w32(AR_LP_RXDP, (self.dma_phys + off as u64) as u32);
        }
    }

    fn reset_ar9003_to_channel(&mut self, channel: u8) -> Result<(), &'static str> {
        let freq = channel_to_freq_mhz(channel).unwrap_or(2412) as u32;
        if freq > 2484 {
            return Err("ath9k: AR9003 chỉ hỗ trợ băng tần 2.4 GHz");
        }
        self.active_channel = channel;

        // Dừng RX/TX DMA sạch trước khi reset RTC (quy tắc dùng chung AR9002/AR9003):
        // khóa RX, chờ RXE tắt, chờ TXE tắt, rồi mới hạ PHY_ACTIVE + reset RTC. Tránh treo
        // bus PCIe khi chuyển kênh quét và kết nối WPA2.
        self.set_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        self.w32(AR_CR, AR_CR_RXD);
        let _ = self.wait_reg(AR_CR, AR_CR_RXE_AR9003, 0, 2000);
        self.w32(AR_Q_TXD, 0x03FF);
        let _ = self.wait_reg(AR_Q_TXE, 0x03FF, 0, 2000);

        self.w32(AR9003_PHY_ACTIVE, 0);
        self.power_on_and_reset_rtc_ar9485()?;
        self.init_ar9003_pll()?;
        self.disable_hw_interrupts();

        // MAC/Baseband/Radio core 2.4 GHz HT20 (bảng chung họ AR9003, tái bảng AR9485 đã chạy).
        self.prog_ini_slice(AR9485_SOC_PREAMBLE);
        self.prog_ini_slice(AR9485_BB_PREAMBLE);
        self.prog_ini_slice(AR9485_MAC_CORE);
        self.prog_ini_slice(AR9485_BB_CORE);
        self.prog_ini_slice(AR9485_RADIO_CORE);
        self.prog_ini_slice(AR9485_MAC_POSTAMBLE_2G20);
        self.prog_ini_slice(AR9485_BB_POSTAMBLE_2G20);
        self.prog_ini_slice(AR9485_RADIO_POSTAMBLE);

        let rx_gain_idx = self.calib.txrx_gain & 0x0F;
        if rx_gain_idx == 0 {
            self.prog_ini_slice(AR9485_RX_GAIN_XLNA);
        } else {
            self.prog_ini_slice(AR9485_RX_GAIN_WO_XLNA);
        }

        let tx_gain_idx = (self.calib.txrx_gain >> 4) & 0x0F;
        let tx_gain_tbl = match tx_gain_idx {
            1 => AR9485_TX_GAIN_HIGH_OB_DB_2G20,
            3 => AR9485_TX_GAIN_HIGH_POWER_2G20,
            5 => AR9485_TX_GAIN_GREEN_OB_DB_2G20,
            6 => AR9485_TX_GAIN_GREEN_SPUR_2G20,
            _ => AR9485_TX_GAIN_LOW_OB_DB_2G20,
        };
        self.prog_ini_slice(tx_gain_tbl);
        self.prog_ini_slice(AR9485_PCIE_SERDES);

        self.set_bit(
            AR_DIAG_SW,
            AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT | AR_DIAG_ENCRYPT_DIS | AR_DIAG_DECRYPT_DIS,
        );
        let misc2 = (self.r32(AR_PCU_MISC_MODE2) & !0x0000_0040) | 0x0200_1000;
        self.w32(AR_PCU_MISC_MODE2, misc2);

        self.w32(AR9003_PHY_MODE, 0x04);
        let gen_ctrl = (self.r32(AR9003_PHY_GEN_CTRL) | 0x0000_1005) & !0x0000_0010;
        self.w32(AR9003_PHY_GEN_CTRL, gen_ctrl);

        // Mặt nã chain RX/TX từ EEPROM/OTP `eep_buf[32]` (đã nạp trong restore_eeprom_or_otp),
        // mặc định theo loại chip nếu EEPROM không có.
        self.w32(AR9003_PHY_RX_CHAINMASK, self.ar9003_rx_mask as u32);
        self.w32(AR9003_PHY_CAL_CHAINMASK, self.ar9003_rx_mask as u32);
        self.w32(AR_SELFGEN_MASK, self.ar9003_tx_mask as u32);

        self.set_ar9485_delta_slope(freq);
        self.apply_ar9485_board_values();
        self.set_ar9485_synth_freq_2g(freq);

        self.program_mac_addresses_and_filter();
        self.init_ar9485_clocks_and_qcu0();

        let rx_delay = self.r32(AR9003_PHY_RX_DELAY) & 0x3FFF;
        self.w32(AR9003_PHY_ACTIVE, 1);
        udelay_approx((rx_delay / 10).clamp(200, 3000));

        self.set_bit(AR9003_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_CAL);
        let _ = self.wait_reg(AR9003_PHY_AGC_CONTROL, AR_PHY_AGC_CONTROL_CAL, 0, 20_000);

        // Noise Floor Calibration chuẩn AR9003: nạp -95 dBm vào CCA (từng chain theo rx_mask)
        // rồi kích hoạt bit NF trên AR9003_PHY_AGC_CONTROL để tránh kẹt CCA/TX.
        self.load_and_start_ar9003_nfcal();

        self.w32(AR_CR, 0);
        self.setup_edma_rx_fifos();
        self.w32(AR_CR, 0);
        self.clear_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        Ok(())
    }

    fn fast_tune_ar9003_2g(&mut self, channel: u8) -> Result<(), NetError> {
        let Some(freq) = channel_to_freq_mhz(channel) else {
            return Err(NetError::InvalidFrame);
        };
        if channel > 13 || freq > 2484 {
            return Err(NetError::InvalidFrame);
        }
        if self.active_channel == channel {
            return Ok(());
        }

        // AR9485 (1T1R) không tin cậy trên fast-tune channel change -> reset kênh đầy đủ
        // tương tự AR9002 để loại trừ sai lệch PLL/PHY/NF/RX ring.
        if self.chip == Ath9kChip::Ar9485 {
            return self
                .reset_ar9003_to_channel(channel)
                .map_err(NetError::Hardware);
        }

        let _ = self.wait_reg(AR_Q_TXE, 1, 0, 2500);

        self.w32(AR9003_PHY_RFBUS_REQ, 1);
        if !self.wait_reg(AR9003_PHY_RFBUS_GRANT, 1, 1, 1500) {
            self.w32(AR9003_PHY_RFBUS_REQ, 0);
            // RFBUS_GRANT không ổn định -> reset kênh đầy đủ tương tự AR9002 để loại trừ
            // sai lệch PLL/PHY/NF/RX ring, đảm bảo quét kênh và kết nối WPA2 mượt mà.
            return self
                .reset_ar9003_to_channel(channel)
                .map_err(NetError::Hardware);
        }

        self.set_ar9485_synth_freq_2g(freq as u32);
        self.set_ar9485_delta_slope(freq as u32);
        udelay_approx(150);
        self.w32(AR9003_PHY_RFBUS_REQ, 0);

        self.active_channel = channel;
        self.w32(AR_CR, 0);
        Ok(())
    }

    /// Điều khiển kênh. Hiện tại chỉ lập trình thanh ghi cho băng tần 2.4 GHz; kênh 5 GHz
    /// được nhận diện nhưng trả lỗi rõ ràng vì chưa có bảng INI / register synthesizor 5 GHz.
    fn tune_channel(&mut self, channel: u8) -> Result<(), NetError> {
        let freq = channel_to_freq_mhz(channel).ok_or(NetError::InvalidFrame)?;
        if freq > MAX_2GHZ_FREQ {
            log_warn!("[ATH9K] Kênh {} (>2484 MHz) chưa hỗ trợ", channel);
            return Err(NetError::Hardware(
                "Kênh 5 GHz chưa lập trình thanh ghi synthesizor ath9k (cần bảng INI 5 GHz).",
            ));
        }
        log_info!("[ATH9K] Chuyển kênh {} ({} MHz)", channel, freq);
        // Reset bộ đếm log drop cho kênh mới.
        self.rx_drop_logged = 0;
        // Log bộ đếm MIB của kênh trước đó (trước khi reset xóa số liệu) cho nhánh Ar9003.
        if self.family == AtherosSiliconFamily::Ar9003 {
            log_info!(
                "[ATH9K] A3prev ch{}: TFC={} RFC={} FCS={} QTXE={}",
                self.active_channel,
                self.r32(AR_TFCNT),
                self.r32(AR_RFCNT),
                self.r32(AR_FCS_FAIL),
                self.r32(AR_Q_TXE)
            );
        }
        let res = if self.family == AtherosSiliconFamily::LegacyAr9002 {
            self.fast_tune_ar9002_2g(channel)
        } else {
            self.fast_tune_ar9003_2g(channel)
        };
        if self.family == AtherosSiliconFamily::LegacyAr9002 {
            log_info!(
                "[ATH9K] ch{}: TFC={} RFC={} GPIO={} CCA={}",
                channel,
                self.r32(AR_TFCNT),
                self.r32(AR_RFCNT),
                (self.r32(AR9002_GPIO_IN_OUT) >> 12) & 0xFFF,
                self.r32(AR9002_PHY_CCA)
            );
        } else if self.family == AtherosSiliconFamily::Ar9003 {
            log_info!(
                "[ATH9K] A3 ch{}: TFC={} RFC={} RCC={} CCC={}",
                channel,
                self.r32(AR_TFCNT),
                self.r32(AR_RFCNT),
                self.r32(AR_RCCNT),
                self.r32(AR_CCCNT)
            );
            log_info!(
                "[ATH9K] A3HW ch{}: FCS={} gain={} rfs=0x{:02X} GPIO={}",
                channel,
                self.r32(AR_FCS_FAIL),
                self.calib.txrx_gain,
                self.calib.rf_silent,
                self.r32(AR_GPIO_IN) & AR9300_GPIO_IN_VAL
            );
        }
        log_info!(
            "[ATH9K] Sau tune kênh {}: AR_CR=0x{:08X} AR_RX_FILTER=0x{:08X} AR_DIAG_SW=0x{:08X}",
            channel,
            self.r32(AR_CR),
            self.r32(AR_RX_FILTER),
            self.r32(AR_DIAG_SW)
        );
        res
    }

    fn drain_tx_status_ring(&mut self) {
        if self.dma_virt == 0 || self.family == AtherosSiliconFamily::LegacyAr9002 {
            return;
        }
        let txs_base = (self.dma_virt + OFF_TXS_RING as u64) as *mut Ar9003Txs;
        for _ in 0..TXS_RING_COUNT {
            let entry_ptr = unsafe { txs_base.add(self.txs_tail) };
            fence(Ordering::SeqCst);
            let st8 = unsafe { read_volatile(&(*entry_ptr).status8) };
            if (st8 & AR_TX_DONE) == 0 {
                break;
            }
            unsafe {
                write_bytes(entry_ptr as *mut u8, 0, core::mem::size_of::<Ar9003Txs>());
            }
            self.txs_tail = (self.txs_tail + 1) % TXS_RING_COUNT;
        }
    }

    fn try_pop_edma_rx_queue(&mut self, is_hp: bool, out_buf: &mut [u8]) -> Option<usize> {
        if self.dma_virt == 0 || self.mmio == 0 {
            return None;
        }
        let (base_off, count, rxdp_reg, cur_idx) = if is_hp {
            (OFF_HP_RX_BUFS, HP_RX_COUNT, AR_HP_RXDP, self.hp_rx_idx)
        } else {
            (OFF_LP_RX_BUFS, LP_RX_COUNT, AR_LP_RXDP, self.lp_rx_idx)
        };

        let mut inspected = 0usize;
        let mut idx = cur_idx;
        while inspected < count {
            let buf_off = base_off + idx * RX_BUF_STRIDE;
            let buf_virt = (self.dma_virt + buf_off as u64) as *mut u8;
            let buf_phys = (self.dma_phys + buf_off as u64) as u32;
            let rxs_ptr = buf_virt as *const Ar9003Rxs;

            fence(Ordering::SeqCst);
            let st11 = unsafe { read_volatile(&(*rxs_ptr).status11) };
            if (st11 & AR_RX_DONE) == 0 {
                break;
            }

            let ds_info = unsafe { read_volatile(&(*rxs_ptr).ds_info) };
            let st1 = unsafe { read_volatile(&(*rxs_ptr).status1) };
            let st2 = unsafe { read_volatile(&(*rxs_ptr).status2) };
            let st5 = unsafe { read_volatile(&(*rxs_ptr).status5) };

            idx = (idx + 1) % count;
            if is_hp {
                self.hp_rx_idx = idx;
            } else {
                self.lp_rx_idx = idx;
            }
            inspected += 1;

            let valid_desc =
                ((ds_info >> 16) == ATHEROS_VENDOR_ID) && ((ds_info & 0x0000_C000) == 0);
            let frame_ok = (st11 & AR_RX_FRAME_OK) != 0;
            let raw_len = (st2 & 0x0FFF) as usize;

            if !(valid_desc
                && frame_ok
                && raw_len >= 14
                && RX_STATUS_BYTES + raw_len <= RX_BUF_STRIDE)
            {
                serial_println!(
                    "[ATH9K] EDMA rx drop: hp={} info=0x{:08X} st2=0x{:08X} st11=0x{:08X}",
                    is_hp,
                    ds_info,
                    st2,
                    st11
                );
                if self.rx_drop_logged < 3 {
                    log_warn!(
                        "[ATH9K] EDMA rx drop: hp={} info=0x{:08X} st2=0x{:08X} st11=0x{:08X}",
                        is_hp,
                        ds_info,
                        st2,
                        st11
                    );
                    self.rx_drop_logged += 1;
                }
            }

            let mut copied_len: Option<usize> = None;
            if valid_desc
                && frame_ok
                && raw_len >= 14
                && RX_STATUS_BYTES + raw_len <= RX_BUF_STRIDE
            {
                let mpdu_len = raw_len - 4;
                if mpdu_len <= out_buf.len() {
                    let rssi_comb = ((st5 >> 24) & 0xFF) as i8;
                    let rssi_ant0 = (st1 & 0xFF) as i8;
                    let rssi_rel = if rssi_comb > 0 && rssi_comb != -128 {
                        rssi_comb as i16
                    } else {
                        rssi_ant0 as i16
                    };
                    if (1..=95).contains(&rssi_rel) {
                        self.last_rssi_dbm = (-95i16 + rssi_rel).clamp(-100, -15) as i8;
                    }
                    self.last_rx_chan = self.active_channel;

                    let payload_slice = unsafe {
                        core::slice::from_raw_parts(buf_virt.add(RX_STATUS_BYTES), mpdu_len)
                    };
                    out_buf[..mpdu_len].copy_from_slice(payload_slice);
                    copied_len = Some(mpdu_len);
                }
            }

            unsafe {
                write_bytes(buf_virt, 0, RX_STATUS_BYTES);
            }
            fence(Ordering::SeqCst);
            self.w32(rxdp_reg, buf_phys);

            if let Some(n) = copied_len {
                crate::net::wifi::SWEEP_RX_PKTS.fetch_add(1, Ordering::Relaxed);
                self.w32(AR_CR, 0);
                return Some(n);
            }
        }

        None
    }
}

impl WifiPhy for Ath9kCard {
    fn driver_name(&self) -> &'static str {
        self.model_label()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn needs_firmware(&self) -> bool {
        // Họ ath9k (AR928x & AR9485) không dùng firmware ngoài; trả `true` nếu phần cứng hoặc DMA chưa sẵn sàng.
        self.stage != AthBringupStage::RadioReady || self.dma_virt == 0 || self.mmio == 0
    }

    fn firmware_candidates(&self) -> &'static [&'static str] {
        &[]
    }

    fn load_firmware(&mut self, _image: &[u8]) -> Result<(), NetError> {
        if self.stage == AthBringupStage::RadioReady {
            Ok(())
        } else {
            Err(NetError::Hardware(match self.stage {
                AthBringupStage::UnsupportedGeneration(msg) => msg,
                AthBringupStage::HardwareInitFailed(msg) => msg,
                AthBringupStage::RfKillBlocked => {
                    "Công tắc phần cứng RF-Kill đang khóa Wi-Fi Qualcomm."
                }
                AthBringupStage::RadioReady => "",
            }))
        }
    }

    fn start_scan(&mut self) -> Result<(), NetError> {
        match self.stage {
            AthBringupStage::RadioReady => {
                self.associated = false;
                self.assoc_aid = 0;
                self.active_bssid = [0xFF; 6];
                self.program_mac_addresses_and_filter();
                log_info!("[ATH9K] Bắt đầu quét Wi-Fi, kênh 1");
                self.tune_channel(1)
            }
            AthBringupStage::UnsupportedGeneration(msg)
            | AthBringupStage::HardwareInitFailed(msg) => Err(NetError::Hardware(msg)),
            AthBringupStage::RfKillBlocked => Err(NetError::Hardware(
                "Công tắc phần cứng RF-Kill đang khóa Wi-Fi Qualcomm.",
            )),
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        if self.stage != AthBringupStage::RadioReady {
            return None;
        }

        // Đọc trực tiếp vào self.scan_buf (không cấp phát buffer tạm trên stack) để tránh
        // tốn ~2.4 KiB stack mỗi lần gọi. Dùng raw pointer để tránh double-borrow giữa
        // receiver &mut self và argument &mut self.scan_buf.
        for _ in 0..16 {
            let dot11_len = {
                let buf: *mut [u8; MAX_DOT11_FRAME_LEN] = &mut self.scan_buf;
                match self.receive_80211(unsafe { &mut *buf }) {
                    Ok(n) => n,
                    Err(NetError::WouldBlock) => return None,
                    Err(_) => continue,
                }
            };
            if dot11_len == 0 {
                continue;
            }

            let fallback_ch = if self.last_rx_chan != 0 {
                self.last_rx_chan
            } else {
                self.active_channel
            };
            log_info!(
                "[ATH9K] RX frame {} byte, RSSI {} dBm, kênh {}",
                dot11_len,
                self.last_rssi_dbm,
                fallback_ch
            );
            if let Some(net) =
                parse_beacon_or_probe_resp(&self.scan_buf[..dot11_len], fallback_ch, self.last_rssi_dbm)
            {
                return Some(net);
            }
            // Khung không phải Beacon/Probe Response (Data/Control/ACK do AR_RX_PROM) -> bỏ qua,
            // đọc khung kế tiếp trong cùng một lượt gọi.
        }
        None
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        if self.stage != AthBringupStage::RadioReady {
            return Err(NetError::Hardware("Radio Qualcomm Atheros chưa sẵn sàng."));
        }
        self.tune_channel(channel)
    }

    fn last_rx_rssi_dbm(&self) -> i8 {
        self.last_rssi_dbm
    }

    fn last_rx_channel(&self) -> u8 {
        self.last_rx_chan
    }

    fn uses_firmware_scan(&self) -> bool {
        false
    }

    fn is_firmware_scan_active(&self) -> bool {
        false
    }

    fn prepare_station_context(&mut self, bssid: [u8; 6], channel: u8) -> Result<(), NetError> {
        if self.stage != AthBringupStage::RadioReady {
            return Err(NetError::Hardware("Radio Qualcomm Atheros chưa sẵn sàng."));
        }
        self.associated = false;
        self.assoc_aid = 0;
        self.active_bssid = bssid;
        self.tune_channel(channel)?;
        self.program_mac_addresses_and_filter();
        Ok(())
    }

    fn on_associated(&mut self, bssid: [u8; 6], aid: u16) {
        self.associated = true;
        self.assoc_aid = aid;
        self.active_bssid = bssid;
        self.program_mac_addresses_and_filter();
    }

    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        if self.stage != AthBringupStage::RadioReady || self.dma_virt == 0 || self.mmio == 0 {
            return Err(NetError::LinkDown);
        }
        if dot11_frame.len() < 24 || dot11_frame.len() + 4 > RX_BUF_STRIDE {
            return Err(NetError::InvalidFrame);
        }

        if self.family == AtherosSiliconFamily::LegacyAr9002 {
            return self.transmit_legacy_ar9002(dot11_frame);
        }

        self.drain_tx_status_ring();
        let _ = self.wait_reg(AR_Q_TXE, 1, 0, 3000);

        let buf_slot = self.tx_buf_idx;
        self.tx_buf_idx = (self.tx_buf_idx + 1) % TX_BUF_COUNT;
        let txc_slot = self.txc_idx;
        self.txc_idx = (self.txc_idx + 1) % TXC_RING_COUNT;

        let pkt_off = OFF_TX_BUFS + buf_slot * RX_BUF_STRIDE;
        let pkt_virt = (self.dma_virt + pkt_off as u64) as *mut u8;
        let pkt_phys = (self.dma_phys + pkt_off as u64) as u32;

        unsafe {
            copy_nonoverlapping(dot11_frame.as_ptr(), pkt_virt, dot11_frame.len());
        }

        let is_multicast = (dot11_frame[4] & 1) != 0;
        let is_data = (dot11_frame[0] & 0x0C) == 0x08;
        let hw_rate = if is_multicast || !is_data {
            ATH_RATE_1M_CCK
        } else {
            ATH_RATE_6M_OFDM
        };
        let tries: u32 = if is_multicast { 1 } else { 8 };
        let pkt_len_with_fcs = (dot11_frame.len() + 4) as u32;

        let mut txc = Ar9003Txc::ZERO;
        txc.info = (ATHEROS_VENDOR_ID << 16) | (1 << 15) | (1 << 14) | 0x17;
        txc.link = 0;
        txc.data0 = pkt_phys;
        txc.ctl3 = ((dot11_frame.len() as u32) << 16) & 0x0FFF_0000;
        txc.ctl10 = ar9003_calc_ptr_checksum(&txc) as u32;
        txc.ctl11 = (pkt_len_with_fcs & 0x0FFF) | (0x3F << 16) | 0x0100_0000;
        txc.ctl12 = if is_multicast { 0x0100_0000 } else { 0 };
        txc.ctl13 = (tries << 16) | (if is_multicast { 0 } else { 0x0000_8000 });
        txc.ctl14 = hw_rate;
        // TX Unicast Duration (PacketDur0): ACK 1M CCK = 314 us, ACK 6M OFDM ≈ 60 us.
        if !is_multicast {
            txc.ctl15 = if hw_rate == ATH_RATE_1M_CCK { 314 } else { 60 };
        }
        // ChainSel theo mặt nã TX của chip (1T1R AR9485/QCA9565 = 0x01, 2T2R AR9462 = 0x03,
        // AR938x theo EEPROM, mặc định 0x03).
        txc.ctl18 = (self.ar9003_tx_mask as u32 & 0x07) << 2;
        txc.ctl19 = 0x2000_0000;

        let txc_off = OFF_TXC_RING + txc_slot * core::mem::size_of::<Ar9003Txc>();
        let txc_virt = (self.dma_virt + txc_off as u64) as *mut Ar9003Txc;
        let txc_phys = (self.dma_phys + txc_off as u64) as u32;
        unsafe {
            write_volatile(txc_virt, txc);
        }
        fence(Ordering::SeqCst);

        self.w32(AR_Q0_TXDP, txc_phys);
        self.w32(AR_Q_TXE, 1 << 0);
        Ok(())
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.stage != AthBringupStage::RadioReady || self.dma_virt == 0 || self.mmio == 0 {
            return Err(NetError::WouldBlock);
        }

        if self.family == AtherosSiliconFamily::LegacyAr9002 {
            if let Some(n) = self.try_pop_legacy_rx_ring(buf) {
                return Ok(n);
            }
            return Err(NetError::WouldBlock);
        }

        self.drain_tx_status_ring();
        if let Some(n) = self.try_pop_edma_rx_queue(true, buf) {
            return Ok(n);
        }
        if let Some(n) = self.try_pop_edma_rx_queue(false, buf) {
            return Ok(n);
        }
        Err(NetError::WouldBlock)
    }

    fn clear_station_context(&mut self) {
        if self.stage == AthBringupStage::RadioReady && self.mmio != 0 {
            // Chờ tối đa ~5 ms cho khung Deauth trong hàng đợi TX hoàn tất.
            let _ = self.wait_reg(AR_Q_TXE, 1, 0, 5_000);
            // Reset trạng thái liên kết và BSSID.
            self.associated = false;
            self.assoc_aid = 0;
            self.active_bssid = [0xFF; 6];
            // Khôi phục AR_BSS_ID0/1 và bật lại AR_RX_PROM trong AR_RX_FILTER.
            self.program_mac_addresses_and_filter();
            log_info!("[ATH9K] clear_station_context: đã reset trạng thái liên kết");
        }
    }

    fn stop_hw(&mut self, dev: pci::Device) {
        if self.mmio != 0 {
            self.disable_hw_interrupts();
            self.w32(AR_Q_TXD, 0x03FF);
            self.w32(AR_CR, AR_CR_RXD);
            self.set_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
            if self.family == AtherosSiliconFamily::LegacyAr9002 {
                self.w32(AR9002_PHY_ACTIVE, 0);
            } else {
                self.w32(AR9003_PHY_ACTIVE, 0);
            }
        }
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !0x0004);
    }
}

/// Kiểm tra đơn giản logic thuần tính toán (không cần phần cứng):
/// giải mã `AR_SREV`, hệ số `channelSel` 2.4 GHz và checksum con trỏ `ar9003_txc`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_ath9k_srev_all_chips() {
        // Định dạng AR_SREV trên silicon thật: (mac_version << 12) | (mac_rev << 8) | 0xFF.
        let cases: [(u32, u32, u32); 7] = [
            (0x0008_02FF, 0x080, 2), // AR9280
            (0x000C_02FF, 0x0C0, 2), // AR9285
            (0x0018_03FF, 0x180, 3), // AR9287
            (0x001C_02FF, 0x1C0, 2), // AR938x
            (0x0024_01FF, 0x240, 1), // AR9485
            (0x0028_02FF, 0x280, 2), // AR9462
            (0x002C_01FF, 0x2C0, 1), // QCA9565
        ];
        for (srev, ver, rev) in cases {
            let (v, r) = decode_ath9k_srev(srev);
            assert_eq!((v, r), (ver, rev), "srev=0x{:08X}", srev);
        }
        // Giá trị legacy (byte thấp khác 0xFF): mac_version ở bits [7:4], macRev ở bits [2:0].
        assert_eq!(decode_ath9k_srev(0x0000_00E2), (0x0E, 2));
    }

    #[test]
    fn channel_sel_2g_ar9002_and_ar9003() {
        // AR9002: CHANSEL_2G = (freq * 0x10000) / 15 (kênh 1 = 2412 MHz ... kênh 14 = 2484 MHz).
        assert_eq!(ar9002_synth_channel_sel_2g(2412), 0x00A0_CCCC);
        assert_eq!(ar9002_synth_channel_sel_2g(2437), 0x00A2_7777);
        assert_eq!(ar9002_synth_channel_sel_2g(2462), 0x00A4_2222);
        assert_eq!(ar9002_synth_channel_sel_2g(2484), 0x00A5_9999);
        // AR9003/AR9485: div = 120, nguyên 17 bit + phân số nằm ở các bit dưới (có thể chồng bit vào trường nguyên, giữ nguyên hành vi mã gốc).
        assert_eq!(ar9485_synth_channel_sel_2g(2412), 0x00A0_CCCC);
        assert_eq!(ar9485_synth_channel_sel_2g(2484), 0x00A5_9999);
    }

    #[test]
    fn ar9003_txc_pointer_checksum() {
        let mut txc = Ar9003Txc::ZERO;
        txc.info = 0x168C_0017;
        txc.link = 0x0000_1000;
        txc.data0 = 0x2000_0000;
        txc.ctl3 = 0x0000_0300;
        txc.data1 = 0x0000_0400;
        txc.ctl5 = 0x0000_0500;
        txc.data2 = 0x0000_0600;
        txc.ctl7 = 0x0000_0700;
        txc.data3 = 0x0000_0800;
        txc.ctl9 = 0x0000_0900;

        let cksum = ar9003_calc_ptr_checksum(&txc);
        let words = [
            txc.info, txc.link, txc.data0, txc.ctl3, txc.data1, txc.ctl5, txc.data2,
            txc.ctl7, txc.data3, txc.ctl9,
        ];
        assert_eq!(cksum, ar9003_ptr_checksum_words(&words));
        assert_eq!(ar9003_calc_ptr_checksum(&Ar9003Txc::ZERO), 0);
    }

    #[test]
    fn classify_atheros_all_families() {
        // Hỗ trợ đầy đủ cả hai kiến trúc ath9k (vendor = 0x168C).
        let (fam, chip, msg) = classify_atheros(0x168C, 0x0C0, 0x002B);
        assert_eq!(fam, AtherosSiliconFamily::LegacyAr9002);
        assert_eq!(chip, Ath9kChip::Ar9285);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x080, 0x0029);
        assert_eq!(fam, AtherosSiliconFamily::LegacyAr9002);
        assert_eq!(chip, Ath9kChip::Ar9280);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x180, 0x002D);
        assert_eq!(fam, AtherosSiliconFamily::LegacyAr9002);
        assert_eq!(chip, Ath9kChip::Ar9287);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x1C0, 0x0030);
        assert_eq!(fam, AtherosSiliconFamily::Ar9003);
        assert_eq!(chip, Ath9kChip::Ar938x);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x240, 0x0032);
        assert_eq!(fam, AtherosSiliconFamily::Ar9003);
        assert_eq!(chip, Ath9kChip::Ar9485);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x240, 0x0037);
        assert_eq!(chip, Ath9kChip::Ar9485);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x280, 0x0034);
        assert_eq!(fam, AtherosSiliconFamily::Ar9003);
        assert_eq!(chip, Ath9kChip::Ar9462);
        assert!(msg.is_none());

        let (fam, chip, msg) = classify_atheros(0x168C, 0x2C0, 0x0036);
        assert_eq!(fam, AtherosSiliconFamily::Ar9003);
        assert_eq!(chip, Ath9kChip::Qca9565);
        assert!(msg.is_none());

        // ath10k cùng vendor 0x168C nhưng không phải silicon ath9k.
        let (fam, _chip, msg) = classify_atheros(0x168C, 0xDEAD, 0x003E);
        assert_eq!(fam, AtherosSiliconFamily::QcaAth10k);
        assert!(msg.is_some());
        assert!(msg.unwrap().contains("QCA6174"));

        let (fam, _chip, msg) = classify_atheros(0x168C, 0xDEAD, 0x0042);
        assert_eq!(fam, AtherosSiliconFamily::QcaAth10k);
        assert!(msg.unwrap().contains("QCA9377"));

        let (fam, _chip, msg) = classify_atheros(0x168C, 0xDEAD, 0x003C);
        assert_eq!(fam, AtherosSiliconFamily::QcaAth10k);
        assert!(msg.unwrap().contains("QCA988x"));

        let (fam, _chip, msg) = classify_atheros(0x168C, 0xDEAD, 0x1234);
        assert_eq!(fam, AtherosSiliconFamily::QcaAth10k);
        assert!(msg.is_some());

        // ath11k/ath12k (vendor 0x17CB).
        let (fam, _chip, msg) = classify_atheros(0x17CB, 0, 0x0001);
        assert_eq!(fam, AtherosSiliconFamily::QcaAth11k12k);
        assert!(msg.is_some());
        assert!(msg.unwrap().contains("ath11k/ath12k"));

        // Không phải Atheros.
        let (fam, _chip, msg) = classify_atheros(0x8086, 0, 0);
        assert_eq!(fam, AtherosSiliconFamily::UnknownAtheros);
        assert!(msg.is_some());
    }

    #[test]
    fn chip_family_and_default_mask() {
        assert_eq!(Ath9kChip::Ar9285.family(), AtherosSiliconFamily::LegacyAr9002);
        assert_eq!(Ath9kChip::Ar9485.family(), AtherosSiliconFamily::Ar9003);
        assert_eq!(Ath9kChip::Qca9565.family(), AtherosSiliconFamily::Ar9003);
        // 1T1R: AR9285/AR9485/QCA9565; 2T2R: AR9280/AR9287/AR9462/AR938x.
        assert_eq!(Ath9kChip::Ar9285.default_chain_mask(), 0x01);
        assert_eq!(Ath9kChip::Ar9485.default_chain_mask(), 0x01);
        assert_eq!(Ath9kChip::Qca9565.default_chain_mask(), 0x01);
        assert_eq!(Ath9kChip::Ar9280.default_chain_mask(), 0x03);
        assert_eq!(Ath9kChip::Ar9287.default_chain_mask(), 0x03);
        assert_eq!(Ath9kChip::Ar9462.default_chain_mask(), 0x03);
        assert_eq!(Ath9kChip::Ar938x.default_chain_mask(), 0x03);
        assert_eq!(Ath9kChip::Ar9485.srev_version(), AR_SREV_VERSION_9485);
        assert_eq!(Ath9kChip::Qca9565.srev_version(), AR_SREV_VERSION_9565);
    }
}

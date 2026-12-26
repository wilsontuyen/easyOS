//! Driver phần cứng mờ (Fuzzy) cho dòng **Intel Wireless (`iwlwifi`, `vendor = 0x8086`)**
//! ưu tiên thế hệ Gen 1 / 8000-series (**Intel Dual Band Wireless-AC 8265**, AC 8260, AC 7265, 7260).
//!
//! Mọi thanh ghi FH / RSCSR / TCSR / PRPH / SCD đều được đối chiếu 1:1 với đặc tả phần cứng
//! `if_iwmreg.h` / `iwl-fh.h` cho chip Intel AC 8265 (`8086:24FD`):
//! - Kênh nạp firmware `FH_SRVC_CHNL (9)`: `SRAM_ADDR = 0x19C8`, `TFDIB_CTRL0/1 = 0x1948/0x194C`,
//!   `TX_CONFIG = 0x1E20`, `TX_BUF_STS = 0x1E28` (`0x0010_1003`), chờ cờ `CSR_INT_BIT_FH_TX (1 << 27)`.
//! - Vòng nhận RX Queue 0: `FH_RSCSR_CHNL0 = 0x1BC0..0x1BCC`, `RCSR_CONFIG = 0x1C00` (`RBDCB_SIZE = 8 << 20`).
//! - Mở khóa vi xử lý kép 8000/8265: ghi PRPH `RELEASE_CPU_RESET (0x300C) = 0x0100_0000` trước khi nạp
//!   các section CPU1/CPU2 và chốt luỹ tiến `FH_UCODE_LOAD_STATUS (0x1AF0)` -> `0xFFFF` -> `0xFFFF_FFFF`.
//! - Đọc MAC gốc từ PRPH `WFMP_MAC_ADDR_0/1 (0xA03080/0xA03084)` & NVM `MAC_OVERRIDE (11)`, lưu/phát lại
//!   bảng hiệu chuẩn RF `CALIB_RES_NOTIF_PHY_DB (0x6B -> 0x6C)` và kích hoạt hàng đợi DQA (`Queue 0` Cmd, `Queue 1` TX).

#![allow(dead_code)]

use crate::{
    memory::FRAME_ALLOCATOR,
    net::{
        device::{delay_ms, wake_pci_d0, NetError, PciNetInfo},
        wifi::{
            bundled_fw::lookup_bundled_firmware,
            firmware::{IntelDmaGen, IntelSiliconFamily},
            iwl_tlv::{
                parse_iwl_ucode, FwSectionSet, ParsedIwlFirmware, DEFAULT_N_SCAN_CHANNELS,
                IWL_API_ADAPTIVE_DWELL, IWL_API_ADAPTIVE_DWELL_V2, IWL_API_QUOTA_LOW_LATENCY,
                IWL_API_SCAN_EXT_CHAN_VER, IWL_API_STA_TYPE, IWL_API_WIFI_MCC_UPDATE,
                IWL_CAPA_BINDING_CDB_SUPPORT, IWL_CAPA_CDB_SUPPORT, IWL_CAPA_CT_KILL_BY_FW,
                IWL_CAPA_DS_PARAM_SET_IE, IWL_CAPA_LAR_MULTI_MCC, IWL_CAPA_LAR_SUPPORT,
                IWL_CAPA_LAR_SUPPORT_V3, IWL_CAPA_SOC_LATENCY_SUPPORT, IWL_CAPA_UMAC_SCAN,
                IWL_CAPA_WFA_TPC_REP_IE,
            },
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
    structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate},
    PhysAddr, VirtAddr,
};

const MMIO_IWLWIFI_BASE: u64 = 0xffff_c002_0100_0000;
const MMIO_IWLWIFI_SPAN: u64 = 0x0040_0000;
const BAR0_MAP_BYTES: u64 = 0x0001_0000;

// Kích thước các vùng đệm DMA 32-bit liên tục vật lý
const CTRL_DMA_PAGES: usize = 107; // 428 KiB = 0x6B000 (bao gồm SCD_BC 32KB + Aux/Client TFDs + CmdStage 4KB)
const FW_STAGING_PAGES: usize = 640; // 2.5 MiB (chỉ cấp phát khi dòng chip chưa có firmware nhúng sẵn)
const UMAC_PAGING_PAGES: usize = 136; // 544 KiB: 4 KiB CSS + 16 * 32 KiB UMAC DRAM Paging
pub const MAX_UCODE_BYTES: usize = FW_STAGING_PAGES * 4096;

// Bố cục bên trong CTRL_DMA_PAGES (428 KiB = 0x6B000)
// OFF_SCD_BC mở rộng thành 32 * 512 * 2 = 32768 B (0x8000) khớp stride 1024 byte/queue của Gen 1 FH;
// tất cả OFF_* đứng sau dịch chuyển thêm +0x3000 để không chồng lấn.
const OFF_RX_FREE_BD: usize = 0x00000; // 256 * 4 = 1024 B (align 256)
const OFF_RX_STATUS: usize = 0x00400; // 16 B (align 16)
const OFF_CMD_TFDS: usize = 0x01000; // 256 * 128 = 32768 B (Cmd Queue 0 / 9)
const OFF_SCD_BC: usize = 0x09000; // 32 * 512 * 2 = 32768 B (0x8000) Scheduler Byte-Count DRAM (align 1024)
const OFF_CMD_BUFS: usize = 0x11000; // 16 * 2048 = 32768 B (0x11000..0x19000)
const OFF_RX_BUFS: usize = 0x19000; // 32 * 4096 = 131072 B (0x19000..0x39000)
const OFF_FH_CHUNK: usize = 0x39000; // 65536 B (0x39000..0x49000)
const OFF_AUX_TFDS: usize = 0x49000; // 256 * 128 = 32768 B (DQA Aux Queue 1: 0x49000..0x51000)
const OFF_DATA_TFDS: usize = 0x51000; // 256 * 128 = 32768 B (DQA Client Mgmt/Data Queue 5: 0x51000..0x59000)
const OFF_TX_BUFS: usize = 0x59000; // 16 * 2048 = 32768 B (0x59000..0x61000)
const OFF_CALIB_DB: usize = 0x61000; // 32768 B lưu các gói CALIB_RES_NOTIF_PHY_DB từ pha INIT (0x61000..0x69000)
const OFF_KW_PAGE: usize = 0x6A000; // 4096 B Keep-Warm (PHẢI căn 4 KiB theo FH_KW_MEM_ADDR_REG)
const OFF_CMD_STAGE: usize = 0x69000; // 4096 B vùng dựng lệnh lớn (UMAC Scan / PHY_DB) không tốn stack GUI
const CALIB_DB_CAP: usize = 32768;
const FH_MAX_CHUNK: usize = 0xFFFC;

const RX_BD_RING_LEN: usize = 256;
const RX_POOL_COUNT: usize = 32;
const CMD_POOL_COUNT: usize = 8;
const CMD_SLOT_SIZE: usize = 4096;
const TX_POOL_COUNT: usize = 16;

// Chỉ số hàng đợi chuẩn DQA & Non-DQA (`if_iwmreg.h`)
const DQA_CMD_QUEUE_ID: usize = 0;
const LEGACY_CMD_QUEUE_ID: usize = 9;
const DQA_AUX_QUEUE_ID: usize = 1;
const DQA_CLIENT_QUEUE_ID: usize = 5; // IWM_DQA_MIN_MGMT_QUEUE + 0

const TX_FIFO_BE: u8 = 1;
const TX_FIFO_MCAST: u8 = 5;
const TX_FIFO_CMD: u8 = 7;

// Nếu true, tắt UMAC scan để dễ dàng đối chiếu giữa quét firmware và quét mềm.
const FORCE_SOFT_SCAN: bool = false;

// Nếu true (và FORCE_SOFT_SCAN = true), bỏ qua send_phy_context_cmd() trong
// program_radio_channel() để đối chiếu nếu PHY_CONTEXT_CMD vẫn bị từ chối/crash.
const SKIP_PHY_CTXT_IN_SOFT_SCAN: bool = false;

// ============================================================================
// Thanh ghi CSR (MMIO BAR0)
// ============================================================================
const CSR_HW_IF_CONFIG_REG: usize = 0x000;
const CSR_INT_COALESCING: usize = 0x004;
const CSR_INT: usize = 0x008;
const CSR_INT_MASK: usize = 0x00C;
const CSR_FH_INT_STATUS: usize = 0x010;
const CSR_RESET: usize = 0x020;
const CSR_GP_CNTRL: usize = 0x024;
const CSR_HW_REV: usize = 0x028;
const CSR_GIO_REG: usize = 0x03C;
const CSR_GIO_CHICKEN_BITS: usize = 0x100;
const CSR_HW_REV_WA_REG: usize = 0x22C;
const CSR_DBG_HPET_MEM_REG: usize = 0x240;

const CSR_UCODE_DRV_GP1_CLR: usize = 0x05C;
const CSR_MAC_SHADOW_REG_CTRL: usize = 0x0A8;
const SCD_GP_CTRL: u32 = 0xA02C00 + 0x1A8;
const FH_TSSR_TX_STATUS_REG: usize = 0x1EB0;
const CSR_HW_IF_CONFIG_NIC_READY: u32 = 1 << 22;
const CSR_HW_IF_CONFIG_HAP_WAKE_L1A: u32 = 1 << 19;
const CSR_HW_IF_CONFIG_PREPARE: u32 = 1 << 27;

const CSR_INT_BIT_ALIVE: u32 = 1 << 0;
const CSR_INT_BIT_WAKEUP: u32 = 1 << 1;
const CSR_INT_BIT_SW_RX: u32 = 1 << 3;
const CSR_INT_BIT_RF_KILL: u32 = 1 << 7;
const CSR_INT_BIT_SW_ERR: u32 = 1 << 25;
const CSR_INT_BIT_FH_TX: u32 = 1 << 27;
const CSR_INT_BIT_RX_PERIODIC: u32 = 1 << 28;
const CSR_INT_BIT_HW_ERR: u32 = 1 << 29;
const CSR_INT_BIT_FH_RX: u32 = 1 << 31;

const CSR_INI_SET_MASK: u32 = CSR_INT_BIT_FH_RX
    | CSR_INT_BIT_HW_ERR
    | CSR_INT_BIT_RX_PERIODIC
    | CSR_INT_BIT_FH_TX
    | CSR_INT_BIT_SW_ERR
    | CSR_INT_BIT_RF_KILL
    | CSR_INT_BIT_SW_RX
    | CSR_INT_BIT_WAKEUP
    | CSR_INT_BIT_ALIVE;

const CSR_FH_INT_TX_MASK: u32 = (1 << 1) | (1 << 0);
const CSR_FH_INT_RX_MASK: u32 = (1 << 30) | (1 << 17) | (1 << 16);

const CSR_RESET_SW_RESET: u32 = 1 << 7;
const CSR_RESET_MASTER_DISABLED: u32 = 1 << 8;
const CSR_RESET_STOP_MASTER: u32 = 1 << 9;

const CSR_GP_CNTRL_MAC_CLOCK_READY: u32 = 1 << 0;
const CSR_GP_CNTRL_INIT_DONE: u32 = 1 << 2;
const CSR_GP_CNTRL_MAC_ACCESS_REQ: u32 = 1 << 3;
const CSR_GP_CNTRL_GOING_TO_SLEEP: u32 = 1 << 4;
const CSR_GP_CNTRL_HW_RF_KILL_SW: u32 = 1 << 27;

const CSR_GIO_L0S_ENABLED: u32 = 1 << 1;
const CSR_GIO_CHICKEN_L1A_NO_L0S_RX: u32 = 1 << 23;
const CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER: u32 = 1 << 29;

// ============================================================================
// HBUS & PRPH
// ============================================================================
const HBUS_TARG_MEM_WADDR: usize = 0x410;
const HBUS_TARG_MEM_WDAT: usize = 0x418;
const HBUS_TARG_MEM_RADDR: usize = 0x40C;
const HBUS_TARG_MEM_RDAT: usize = 0x41C;
const HBUS_TARG_PRPH_WADDR: usize = 0x444;
const HBUS_TARG_PRPH_RADDR: usize = 0x448;
const HBUS_TARG_PRPH_WDAT: usize = 0x44C;
const HBUS_TARG_PRPH_RDAT: usize = 0x450;
const HBUS_TARG_WRPTR: usize = 0x460;

const APMG_CLK_EN_REG: u32 = 0x003004;
const RELEASE_CPU_RESET_REG: u32 = 0x00300C;
const RELEASE_CPU_RESET_BIT: u32 = 0x0100_0000;
const APMG_PCIDEV_STT_REG: u32 = 0x003010;
const APMG_CLK_VAL_DMA_CLK_RQT: u32 = 1 << 9;
const APMG_PCIDEV_STT_VAL_L1_ACT_DIS: u32 = 1 << 11;

const LMPM_CHICK: u32 = 0xA01FF8;
const LMPM_CHICK_EXTENDED_ADDR_SPACE: u32 = 1 << 0;
const WFPM_CTRL_REG: u32 = 0xA03030;
const WFPM_ENABLE_BIT: u32 = 0x8000_0000;
const AUX_MISC_REG: u32 = 0xA200B0;
const WFMP_MAC_ADDR_0: u32 = 0xA03080;
const WFMP_MAC_ADDR_1: u32 = 0xA03084;

// Scheduler PRPH (khớp tuyệt đối `if_iwmreg.h`)
const SCD_BASE: u32 = 0xA02C00;
const SCD_SRAM_BASE_ADDR: u32 = SCD_BASE + 0x000;
const SCD_DRAM_BASE_ADDR: u32 = SCD_BASE + 0x008;
const SCD_TXFACT: u32 = SCD_BASE + 0x010;
const SCD_QUEUE_RDPTR_BASE: u32 = SCD_BASE + 0x068;
const SCD_QUEUECHAIN_SEL: u32 = SCD_BASE + 0x0E8;
const SCD_INTERRUPT_MASK: u32 = SCD_BASE + 0x108;
const SCD_QUEUE_STATUS_BITS_BASE: u32 = SCD_BASE + 0x10C;
const SCD_CHAINEXT_EN: u32 = SCD_BASE + 0x244;
const SCD_AGGR_SEL: u32 = SCD_BASE + 0x248;
const SCD_EN_CTRL: u32 = SCD_BASE + 0x254;

const SCD_CONTEXT_MEM_LOWER_BOUND: u32 = 0x600;
const SCD_TRANS_TBL_MEM_UPPER_BOUND: u32 = 0x808;

// ============================================================================
// FH (Flow Handler DMA — khớp tuyệt đối `if_iwmreg.h` / `iwl-fh.h`)
// ============================================================================
const FH_TFDIB_LOWER_BOUND: usize = 0x1900;
const FH_KW_MEM_ADDR_REG: usize = 0x197C;
const FH_SRVC_LOWER_BOUND: usize = 0x19C8;
const FH_MEM_CBBC_0_15_LOWER_BOUND: usize = 0x19D0;
const FH_UCODE_LOAD_STATUS: usize = 0x1AF0;

// RSCSR Channel 0 (0x1BC0..0x1BD0)
const FH_RSCSR_CHNL0_STTS_WPTR_REG: usize = 0x1BC0;
const FH_RSCSR_CHNL0_RBDCB_BASE_REG: usize = 0x1BC4;
const FH_RSCSR_CHNL0_RBDCB_WPTR_REG: usize = 0x1BC8;
const FH_RSCSR_CHNL0_RDPTR_REG: usize = 0x1BCC;

// RCSR Channel 0 (0x1C00..)
const FH_MEM_RCSR_CHNL0_CONFIG_REG: usize = 0x1C00;
const FH_MEM_RCSR_CHNL0_FLUSH_RB_REQ: usize = 0x1C10;
const FH_MEM_RCSR_CHNL0_RBDCB_WPTR: usize = 0x1C80;

// TCSR (0x1D00 + 0x20 * chnl)
const FH_TCSR_LOWER_BOUND: usize = 0x1D00;
const FH_SRVC_CHNL: usize = 9;
const FH_SRVC_CHNL_SRAM_ADDR_REG: usize = FH_SRVC_LOWER_BOUND; // 0x19C8 + (9 - 9)*4 = 0x19C8!
const FH_SRVC_TFDIB_CTRL0: usize = FH_TFDIB_LOWER_BOUND + FH_SRVC_CHNL * 8; // 0x1948
const FH_SRVC_TFDIB_CTRL1: usize = FH_TFDIB_LOWER_BOUND + FH_SRVC_CHNL * 8 + 4; // 0x194C
const FH_SRVC_TX_CONFIG: usize = FH_TCSR_LOWER_BOUND + FH_SRVC_CHNL * 0x20; // 0x1E20!
const FH_SRVC_TX_BUF_STS: usize = FH_TCSR_LOWER_BOUND + FH_SRVC_CHNL * 0x20 + 0x08; // 0x1E28!
const FH_TX_CHICKEN_BITS_REG: usize = 0x1E98;

const FH_RCSR_RX_CONFIG_CHNL_EN_ENABLE: u32 = 0x8000_0000;
const FH_RCSR_CHNL0_RX_IGNORE_RXF_EMPTY: u32 = 0x0000_0004;
const FH_RCSR_CHNL0_RX_CONFIG_IRQ_DEST_INT_HOST: u32 = 0x0000_1000;
const FH_RCSR_RX_CONFIG_REG_VAL_RB_SIZE_4K: u32 = 0x0000_0000;
const FH_RX_RB_TIMEOUT: u32 = 0x11;
const FH_RX_QUEUE_SIZE_LOG: u32 = 8; // 2^8 = 256 RBDs

const FH_TCSR_TX_CONFIG_DMA_CREDIT_ENABLE: u32 = 0x0000_0008;
const FH_TCSR_TX_CONFIG_CIRQ_HOST_ENDTFD: u32 = 0x0010_0000;
const FH_TCSR_TX_CONFIG_DMA_CHNL_PAUSE: u32 = 0x0000_0000;
const FH_TCSR_TX_CONFIG_DMA_CHNL_ENABLE: u32 = 0x8000_0000;
const FH_SRVC_BUF_STS_ONE_TB_VALID: u32 = (1 << 20) | (1 << 12) | 0x03; // 0x0010_1003

// Tập lệnh MVM Host Commands & Notifications (đối chiếu 1:1 `if_iwmreg.h`)
const MVM_CMD_ALIVE: u8 = 0x01;
const MVM_CMD_INIT_COMPLETE: u8 = 0x04;
const MVM_CMD_PHY_CONTEXT: u8 = 0x08;
const MVM_CMD_SCAN_CFG: u8 = 0x0C; // trong MVM_GROUP_LONG (0x01)
const MVM_CMD_SCAN_REQ_UMAC: u8 = 0x0D; // trong MVM_GROUP_LONG (0x01)
const MVM_CMD_SCAN_ABORT_UMAC: u8 = 0x0E; // trong MVM_GROUP_LONG (0x01)
const MVM_NOTIF_SCAN_COMPLETE_UMAC: u8 = 0x0F;
const MVM_CMD_ADD_STA: u8 = 0x18;
const MVM_CMD_REMOVE_STA: u8 = 0x19;
const MVM_CMD_TX: u8 = 0x1C;
const MVM_REPLY_TX: u8 = 0x1C;
const MVM_CMD_SCD_QUEUE_CFG: u8 = 0x1D;
/// TXPATH_FLUSH (cmd = 0x1E, grp = 0): flush toàn bộ TID của sta_id trước khi xóa queue TX.
const MVM_CMD_TXPATH_FLUSH: u8 = 0x1E;
const MVM_CMD_MAC_CONTEXT: u8 = 0x28;
const MVM_CMD_TIME_EVENT: u8 = 0x29;
const MVM_CMD_BINDING_CONTEXT: u8 = 0x2B;
const MVM_CMD_TIME_QUOTA: u8 = 0x2C;
const MVM_CMD_FW_PAGING_BLOCK: u8 = 0x4F; // trong MVM_GROUP_LONG (0x01)
const MVM_CMD_PHY_CONFIGURATION: u8 = 0x6A;
const MVM_NOTIF_CALIB_RES_PHY_DB: u8 = 0x6B;
const MVM_CMD_PHY_DB: u8 = 0x6C;
const MVM_CMD_POWER_TABLE: u8 = 0x77;
const MVM_CMD_NVM_ACCESS: u8 = 0x88;
const MVM_CMD_TX_ANT_CFG: u8 = 0x98;
const MVM_CMD_BT_CONFIG: u8 = 0x9B;
const MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC: u8 = 0xB5;
const MVM_REPLY_RX_PHY: u8 = 0xC0; // IWM_REPLY_RX_PHY_CMD = 0xC0!
const MVM_REPLY_RX_MPDU: u8 = 0xC1; // IWM_REPLY_RX_MPDU_CMD = 0xC1!
const MVM_CMD_MCC_UPDATE: u8 = 0xC8;
const MVM_CMD_MCAST_FILTER: u8 = 0xD0;
const MVM_CMD_SF_CFG: u8 = 0xD1;
const MVM_CMD_LTR_CONFIG: u8 = 0xEE;

const MVM_GROUP_LONG: u8 = 0x01;
const MVM_GROUP_SYSTEM: u8 = 0x02;
const MVM_GROUP_PHY_OPS: u8 = 0x04;
const MVM_GROUP_DATA_PATH: u8 = 0x05;

const MVM_SUBCMD_SOC_CONF: u8 = 0x01;
const MVM_SUBCMD_TEMP_REPORT_THS: u8 = 0x04;
const MVM_SUBCMD_DQA_ENABLE: u8 = 0x00;

const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;
const FH_RSCSR_FRAME_INVALID: u32 = 0x5555_0000;
const FH_RSCSR_FRAME_ALIGN: usize = 0x40; // 64-byte alignment giữa các gói RX trong cùng 1 RBD 4KB
const TLV_FLAGS_DW_BC_TABLE: u32 = 1 << 4;

const TX_CMD_FLG_ACK: u32 = 1 << 3;
const TX_CMD_FLG_BT_DIS: u32 = 1 << 12;
const TX_CMD_FLG_SEQ_CTL: u32 = 1 << 13;

const RATE_MCS_ANT_A_MSK: u32 = 1 << 14;
const RATE_MCS_CCK_MSK: u32 = 1 << 9; // RATE_MCS_CCK_POS = 9, 0x200 đúng chuẩn fw-api-rs.h
const RATE_1M_PLCP: u32 = 10;
const RATE_6M_PLCP: u32 = 13;

const FW_CTXT_ACTION_ADD: u32 = 1;
const FW_CTXT_ACTION_MODIFY: u32 = 2;

const AP_STA_ID: u8 = 0; // IWM_STATION_ID = 0
const AUX_BCAST_STA_ID: u8 = 1; // IWM_AUX_STA_ID = 1
const MAC_INDEX_AUX: u32 = 4; // IWM_MAC_INDEX_AUX = 4
const STA_TYPE_LINK: u8 = 0; // IWM_STA_LINK = 0
const STA_TYPE_AUX_ACTIVITY: u8 = 4; // IWM_STA_AUX_ACTIVITY = 4

// Bảng ánh xạ 51 kênh NVM chuẩn của dòng Intel 8000 (`iwm_nvm_channels_8000` trong `if_iwm.c`)
const IWM_NVM_CHANNELS_8000_LIST: [u8; 51] = [
    // 2.4 GHz (14 kênh)
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14,
    // 5 GHz (37 kênh)
    36, 40, 44, 48, 52, 56, 60, 64, 68, 72, 76, 80, 84, 88, 92, 96, 100, 104, 108, 112, 116, 120,
    124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165, 169, 173, 177, 181,
];

const DEFAULT_SAFE_2G_CHANNELS: [u8; 11] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

// Tập kênh quét chuẩn Dual-Band 2.4 GHz (1..13) + 5 GHz (UNII-1 / UNII-2 / UNII-2e / UNII-3)
const UMAC_DUAL_BAND_CHANNELS: [u8; 37] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112,
    116, 120, 124, 128, 132, 136, 140, 149, 153, 157, 161, 165,
];

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RbStatus {
    closed_rb_num: u16,
    closed_fr_num: u16,
    finished_rb_num: u16,
    finished_fr_num: u16,
    __reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IwlTfd {
    __pad: [u8; 3],
    num_tbs: u8,
    tbs: [[u8; 6]; 20],
    __pad_end: u32,
}

impl IwlTfd {
    const ZERO: Self = Self {
        __pad: [0; 3],
        num_tbs: 0,
        tbs: [[0; 6]; 20],
        __pad_end: 0,
    };

    fn set_tb(&mut self, idx: usize, phys: u64, len: u16) {
        let lo = (phys & 0xFFFF_FFFF) as u32;
        let hi_n_len = (((phys >> 32) as u16) & 0x000F) | (len << 4);
        let tb = &mut self.tbs[idx];
        tb[0..4].copy_from_slice(&lo.to_le_bytes());
        tb[4..6].copy_from_slice(&hi_n_len.to_le_bytes());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IwlBringupStage {
    AwaitingFirmware,
    RfKillBlocked,
    Gen2TfhPending,
    FirmwareLoadFailed(&'static str),
    FirmwareAlive,
    DirectHardwareReady,
}

pub struct IwlWifiCard {
    pub pci_dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub hw_rev: u32,
    pub family: IntelSiliconFamily,
    pub stage: IwlBringupStage,
    pub rf_kill_blocked: bool,
    pub loaded_fw_name: &'static str,
    mmio: u64,
    mac: [u8; 6],
    fw_version: [u8; 48],
    fw_version_len: usize,
    phy_sku: u32,
    dw_bc_table: bool,
    dqa_mode: bool,
    umac_scan_supported: bool,
    umac_scan_active: bool,
    n_scan_channels: u8,
    api_flags: [u32; 4],
    capa_flags: [u32; 4],
    scd_base_addr: u32,
    cmd_qid: usize,
    ctrl_phys: u64,
    ctrl_virt: u64,
    fw_phys: u64,
    fw_virt: u64,
    paging_phys: u64,
    paging_virt: u64,
    /// Độ dài thực tế của blob .ucode đã đọc từ VFS vào `fw_virt` (dùng cho recovery fallback).
    fw_raw_len: usize,
    calib_db_used: usize,
    init_calib_received: bool,
    init_complete_received: bool,
    rx_read_idx: u16,
    rx_buf_offset: usize,
    rx_write_posted: u16,
    cmd_write_idx: u8,
    aux_tx_write_idx: u8,
    client_tx_write_idx: u8,
    phy_ctxt_added: bool,
    mac_ctxt_added: bool,
    binding_added: bool,
    aux_sta_added: bool,
    ap_sta_added: bool,
    aux_txq_enabled: bool,
    client_txq_enabled: bool,
    active_channel: u8,
    active_bssid: [u8; 6],
    last_rssi_dbm: i8,
    last_rx_chan: u8,
    cmd_timeouts: u32,
    fw_crashed: bool,
    conn_rx_dbg: u8,
    lmac_err_tbl_ptr: u32,
    umac_err_tbl_ptr: u32,
    valid_channels: [u8; 51],
    valid_channel_count: usize,
    // Hàng đợi kết quả quét (Beacon/Probe Response) nhận từ đường RX trong khi UMAC scan chạy.
    scan_results: [ScannedNetwork; 16],
    scan_q_head: usize,
    scan_q_tail: usize,
    scan_q_count: usize,
}

fn map_mmio(
    mapper: &mut OffsetPageTable<'_>,
    dev: pci::Device,
    phys: u64,
    size: u64,
) -> Result<u64, &'static str> {
    let bdf = ((dev.bus as u64) << 8) | ((dev.slot as u64) << 3) | (dev.function as u64);
    let virt_base = MMIO_IWLWIFI_BASE + bdf * MMIO_IWLWIFI_SPAN;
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
                return Err("iwlwifi: xung đột vùng ánh xạ ảo MMIO");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "iwlwifi: ánh xạ bảng trang MMIO thất bại")?
                .flush();
        }
    }
    Ok(virt_base + (phys - start))
}

fn clear_pci_retry_timeout(dev: pci::Device) {
    let reg40 = dev.read(0x40);
    if (reg40 & 0x0000_FF00) != 0 {
        let cleared = reg40 & !0x0000_FF00;
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            let addr = 0x8000_0000u32
                | (dev.bus as u32) << 16
                | (dev.slot as u32) << 11
                | (dev.function as u32) << 8
                | 0x40;
            Port::<u32>::new(0xCF8).write(addr);
            Port::<u32>::new(0xCFC).write(cleared);
        });
    }
}

impl IwlWifiCard {
    #[inline]
    fn r8(&self, offset: usize) -> u8 {
        unsafe { read_volatile((self.mmio + offset as u64) as *const u8) }
    }

    #[inline]
    fn w8(&self, offset: usize, val: u8) {
        unsafe { write_volatile((self.mmio + offset as u64) as *mut u8, val) }
    }

    #[inline]
    fn r32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.mmio + offset as u64) as *const u32) }
    }

    #[inline]
    fn w32(&self, offset: usize, val: u32) {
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

    fn grab_nic_access(&self) -> bool {
        self.set_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
        // Silicon 8000 / AC 8265 yêu cầu trễ tối thiểu ~2 us sau khi bật MAC_ACCESS_REQ (`iwm_nic_lock`).
        for _ in 0..4 {
            unsafe {
                let _ = Port::<u8>::new(0x80).read();
            }
        }
        for _ in 0..15_000 {
            let val = self.r32(CSR_GP_CNTRL);
            if val != u32::MAX
                && (val & (CSR_GP_CNTRL_MAC_CLOCK_READY | CSR_GP_CNTRL_GOING_TO_SLEEP))
                    == CSR_GP_CNTRL_MAC_CLOCK_READY
            {
                return true;
            }
            unsafe {
                let _ = Port::<u8>::new(0x80).read();
            }
        }
        false
    }

    fn release_nic_access(&self) {
        self.clear_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
    }

    fn read_prph_no_grab(&self, addr: u32) -> u32 {
        self.w32(HBUS_TARG_PRPH_RADDR, (addr & 0x000F_FFFF) | (3 << 24));
        fence(Ordering::SeqCst);
        self.r32(HBUS_TARG_PRPH_RDAT)
    }

    fn write_prph_no_grab(&self, addr: u32, val: u32) {
        self.w32(HBUS_TARG_PRPH_WADDR, (addr & 0x000F_FFFF) | (3 << 24));
        fence(Ordering::SeqCst);
        self.w32(HBUS_TARG_PRPH_WDAT, val);
    }

    fn write_sram_dwords_no_grab(&self, sram_addr: u32, zero_dwords: usize) {
        self.w32(HBUS_TARG_MEM_WADDR, sram_addr);
        fence(Ordering::SeqCst);
        for _ in 0..zero_dwords {
            self.w32(HBUS_TARG_MEM_WDAT, 0);
        }
    }

    fn write_sram_u32_no_grab(&self, sram_addr: u32, val: u32) {
        self.w32(HBUS_TARG_MEM_WADDR, sram_addr);
        fence(Ordering::SeqCst);
        self.w32(HBUS_TARG_MEM_WDAT, val);
    }

    /// Đọc 1 word từ SRAM của firmware qua HBUS (không cần giữ MAC access — giả sử caller đã grab).
    fn read_sram_u32_no_grab(&self, sram_addr: u32) -> u32 {
        self.w32(HBUS_TARG_MEM_RADDR, sram_addr);
        fence(Ordering::SeqCst);
        self.r32(HBUS_TARG_MEM_RDAT)
    }

    /// Dump bảng lỗi firmware (LMAC + UMAC) khi phát hiện CSR_INT_BIT_SW_ERR / HW_ERR lần đầu.
    /// Đọc trực tiếp từ SRAM qua con trỏ bảng lỗi đã lưu từ gói ALIVE.
    fn dump_fw_error_tables(&self) {
        // LMAC error table
        if self.lmac_err_tbl_ptr != 0 && self.lmac_err_tbl_ptr != u32::MAX {
            if self.grab_nic_access() {
                let base = self.lmac_err_tbl_ptr;
                let valid = self.read_sram_u32_no_grab(base + 0x00);
                let error_id = self.read_sram_u32_no_grab(base + 0x04);
                let blink2 = self.read_sram_u32_no_grab(base + 0x10);
                let ilink1 = self.read_sram_u32_no_grab(base + 0x14);
                let data1 = self.read_sram_u32_no_grab(base + 0x1C);
                let data2 = self.read_sram_u32_no_grab(base + 0x20);
                self.release_nic_access();
                log_warn!(
                    "[IWL] LMAC v={} e={} b2={} i1={} d1={} d2={}",
                    valid, error_id, blink2, ilink1, data1, data2
                );
            }
        } else {
            log_warn!(
                "[IWL] ERR_PTR lmac={} umac={}",
                self.lmac_err_tbl_ptr,
                self.umac_err_tbl_ptr
            );
        }
        // UMAC error table
        if self.umac_err_tbl_ptr != 0 && self.umac_err_tbl_ptr != u32::MAX {
            if self.grab_nic_access() {
                let base = self.umac_err_tbl_ptr;
                let valid = self.read_sram_u32_no_grab(base + 0x00);
                let error_id = self.read_sram_u32_no_grab(base + 0x04);
                let blink1 = self.read_sram_u32_no_grab(base + 0x08);
                let blink2 = self.read_sram_u32_no_grab(base + 0x0C);
                let data1 = self.read_sram_u32_no_grab(base + 0x18);
                let data2 = self.read_sram_u32_no_grab(base + 0x1C);
                self.release_nic_access();
                log_warn!(
                    "[IWL] UMAC v={} e={} b1={} b2={} d1={} d2={}",
                    valid, error_id, blink1, blink2, data1, data2
                );
            }
        }
    }

    fn write_targ_wrptr(&self, qid: usize, wptr: u32) {
        let val = ((qid as u32) << 8) | (wptr & 0xFF);
        // `HBUS_TARG_WRPTR (0x460)` là thanh ghi HBUS ánh xạ trực tiếp tại `BAR0 + 0x460`
        // (`IWM_WRITE(sc, IWM_HBUS_TARG_WRPTR, ...)` trong `if_iwm.c`), cần giữ `MAC_ACCESS_REQ`.
        if self.grab_nic_access() {
            self.w32(HBUS_TARG_WRPTR, val);
            self.release_nic_access();
        } else {
            self.w32(HBUS_TARG_WRPTR, val);
        }
    }

    /// Đọc địa chỉ MAC gốc của nhà máy Intel từ thanh ghi PRPH `WFMP_MAC_ADDR_0/1` (`0xA03080/0xA03084`)
    /// đồng thời hiệu chỉnh bước silicon C-step cho họ 8000 / AC 8265 (`AUX_MISC_REG`).
    fn try_read_wfmp_mac(&mut self) {
        if !self.grab_nic_access() {
            return;
        }
        if self.family.uses_8000_dual_cpu_loader() {
            let wfpm = self.read_prph_no_grab(WFPM_CTRL_REG);
            self.write_prph_no_grab(WFPM_CTRL_REG, wfpm | WFPM_ENABLE_BIT);
            let hw_step = (self.read_prph_no_grab(AUX_MISC_REG) >> 24) & 0x0F;
            if hw_step == 0x3 {
                // IWM_SILICON_C_STEP = 2 (`if_iwm.c`: AC 8265 C-step)
                self.hw_rev = (self.hw_rev & !0x0C) | (2 << 2);
            }
        }
        let m0 = self.read_prph_no_grab(WFMP_MAC_ADDR_0);
        let m1 = self.read_prph_no_grab(WFMP_MAC_ADDR_1);
        self.release_nic_access();

        if m0 != 0 && m0 != u32::MAX {
            let b0 = m0.to_le_bytes();
            let b1 = m1.to_le_bytes();
            let cand = [b0[3], b0[2], b0[1], b0[0], b1[1], b1[0]];
            if cand != [0; 6] && cand != [0xFF; 6] && (cand[0] & 1) == 0 {
                self.mac = cand;
            }
        }
    }

    pub fn fw_version_str(&self) -> &str {
        core::str::from_utf8(&self.fw_version[..self.fw_version_len]).unwrap_or("")
    }

    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        if !info.is_wifi() || info.vendor_id != 0x8086 {
            return Ok(None);
        }
        let Some(mmio_phys) = info.mmio_base else {
            return Ok(None);
        };

        wake_pci_d0(info.dev);
        clear_pci_retry_timeout(info.dev);

        let cmd = info.dev.read(0x04) as u16;
        info.dev.command((cmd | 0x0406) & !0x0001);
        // BIOS có thể để Root Port/Bridge phía trên với Bus Master = 0 (chặn DMA của card),
        // và MSI/MSI-X bật sẵn (làm CSR_INT không còn là kênh báo ngắt).
        pci::enable_upstream_bus_master(info.dev);
        pci::disable_msi_msix(info.dev);

        let mmio = map_mmio(mapper, info.dev, mmio_phys, BAR0_MAP_BYTES)?;
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_REV as u64) as *const u32) };
        if hw_rev == u32::MAX {
            return Err("iwlwifi: BAR0 không phản hồi (0xFFFFFFFF)");
        }

        unsafe {
            write_volatile((mmio + CSR_INT_MASK as u64) as *mut u32, 0);
            write_volatile((mmio + CSR_INT as u64) as *mut u32, u32::MAX);
            write_volatile((mmio + CSR_FH_INT_STATUS as u64) as *mut u32, u32::MAX);
        }

        let Some(family) = IntelSiliconFamily::resolve_fuzzy(info.device_id, hw_rev) else {
            return Ok(None);
        };

        let gp_cntrl = unsafe { read_volatile((mmio + CSR_GP_CNTRL as u64) as *const u32) };
        let rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;

        let provisional_mac = [
            0x02,
            0x80,
            0x86,
            info.dev.bus,
            info.dev.slot,
            (info.device_id & 0xFF) as u8,
        ];

        let mut default_chans = [0u8; 51];
        default_chans[..DEFAULT_SAFE_2G_CHANNELS.len()]
            .copy_from_slice(&DEFAULT_SAFE_2G_CHANNELS);

        if family.dma_gen() != IntelDmaGen::Gen1Fh {
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id: info.vendor_id,
                device_id: info.device_id,
                hw_rev,
                family,
                stage: IwlBringupStage::Gen2TfhPending,
                rf_kill_blocked,
                loaded_fw_name: "",
                mmio,
                mac: provisional_mac,
                fw_version: [0; 48],
                fw_version_len: 0,
                phy_sku: 0,
                dw_bc_table: true,
                dqa_mode: true,
                umac_scan_supported: false,
                umac_scan_active: false,
                n_scan_channels: DEFAULT_N_SCAN_CHANNELS,
                api_flags: [0; 4],
                capa_flags: [0; 4],
                scd_base_addr: 0,
                cmd_qid: DQA_CMD_QUEUE_ID,
                ctrl_phys: 0,
                ctrl_virt: 0,
                fw_phys: 0,
                fw_virt: 0,
                paging_phys: 0,
                paging_virt: 0,
                fw_raw_len: 0,
                calib_db_used: 0,
                init_calib_received: false,
                init_complete_received: false,
                rx_read_idx: 0,
                rx_buf_offset: 0,
                rx_write_posted: 0,
                cmd_write_idx: 0,
                aux_tx_write_idx: 0,
                client_tx_write_idx: 0,
                phy_ctxt_added: false,
                mac_ctxt_added: false,
                binding_added: false,
                aux_sta_added: false,
                ap_sta_added: false,
                aux_txq_enabled: false,
                client_txq_enabled: false,
                active_channel: 1,
                active_bssid: [0; 6],
                last_rssi_dbm: -60,
                last_rx_chan: 1,
                cmd_timeouts: 0,
                fw_crashed: false,
                conn_rx_dbg: 0,
                lmac_err_tbl_ptr: 0,
                umac_err_tbl_ptr: 0,
                valid_channels: default_chans,
                valid_channel_count: DEFAULT_SAFE_2G_CHANNELS.len(),
                scan_results: [ScannedNetwork::EMPTY; 16],
                scan_q_head: 0,
                scan_q_tail: 0,
                scan_q_count: 0,
            }));
        }

        let has_bundled = lookup_bundled_firmware(family.firmware_candidates()).is_some();
        let phys_offset = mapper.phys_offset().as_u64();
        let (ctrl_phys, fw_phys, paging_phys) = {
            let mut alloc = FRAME_ALLOCATOR.lock();
            let c = alloc
                .alloc_contiguous_32bit(CTRL_DMA_PAGES)
                .ok_or("iwlwifi: thiếu vùng RAM 32-bit liên tục cho vòng DMA")?;
            let f = if has_bundled {
                0
            } else {
                alloc
                    .alloc_contiguous_32bit(FW_STAGING_PAGES)
                    .ok_or("iwlwifi: thiếu vùng RAM 32-bit liên tục cho firmware .ucode")?
                    .as_u64()
            };
            let p = alloc
                .alloc_contiguous_32bit(UMAC_PAGING_PAGES)
                .ok_or("iwlwifi: thiếu vùng RAM 32-bit liên tục cho UMAC paging")?;
            (c.as_u64(), f, p.as_u64())
        };
        let ctrl_virt = phys_offset + ctrl_phys;
        let fw_virt = if fw_phys != 0 {
            phys_offset + fw_phys
        } else {
            0
        };
        let paging_virt = phys_offset + paging_phys;

        unsafe {
            write_bytes(ctrl_virt as *mut u8, 0, CTRL_DMA_PAGES * 4096);
            write_bytes(paging_virt as *mut u8, 0, UMAC_PAGING_PAGES * 4096);
        }

        let stage = if rf_kill_blocked {
            IwlBringupStage::RfKillBlocked
        } else {
            IwlBringupStage::AwaitingFirmware
        };

        let mut card = Self {
            pci_dev: info.dev,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            hw_rev,
            family,
            stage,
            rf_kill_blocked,
            loaded_fw_name: "",
            mmio,
            mac: provisional_mac,
            fw_version: [0; 48],
            fw_version_len: 0,
            phy_sku: 0,
            dw_bc_table: true,
            dqa_mode: true,
            umac_scan_supported: false,
            umac_scan_active: false,
            n_scan_channels: DEFAULT_N_SCAN_CHANNELS,
            api_flags: [0; 4],
            capa_flags: [0; 4],
            scd_base_addr: 0,
            cmd_qid: DQA_CMD_QUEUE_ID,
            ctrl_phys,
            ctrl_virt,
            fw_phys,
            fw_virt,
            paging_phys,
            paging_virt,
            fw_raw_len: 0,
            calib_db_used: 0,
            init_calib_received: false,
            init_complete_received: false,
            rx_read_idx: 0,
            rx_buf_offset: 0,
            rx_write_posted: 248,
            cmd_write_idx: 0,
            aux_tx_write_idx: 0,
            client_tx_write_idx: 0,
            phy_ctxt_added: false,
            mac_ctxt_added: false,
            binding_added: false,
            aux_sta_added: false,
            ap_sta_added: false,
            aux_txq_enabled: false,
            client_txq_enabled: false,
            active_channel: 1,
            active_bssid: [0; 6],
            last_rssi_dbm: -60,
            last_rx_chan: 1,
            cmd_timeouts: 0,
            fw_crashed: false,
            conn_rx_dbg: 0,
            lmac_err_tbl_ptr: 0,
            umac_err_tbl_ptr: 0,
            valid_channels: default_chans,
            valid_channel_count: DEFAULT_SAFE_2G_CHANNELS.len(),
            scan_results: [ScannedNetwork::EMPTY; 16],
            scan_q_head: 0,
            scan_q_tail: 0,
            scan_q_count: 0,
        };

        if card.apm_init().is_ok() {
            card.try_read_wfmp_mac();
        }

        serial_println!(
            "[IWLWIFI] Probed {} ({:04x}:{:04x} hw_rev=0x{:08x}) rf_kill={} ctrl_dma=0x{:08x} bundled={}",
            family.label(),
            info.vendor_id,
            info.device_id,
            hw_rev,
            if rf_kill_blocked { "BLOCKED" } else { "OPEN" },
            ctrl_phys,
            has_bundled
        );

        if !rf_kill_blocked {
            if let Some((fw_name, fw_blob)) = lookup_bundled_firmware(family.firmware_candidates())
            {
                match card.boot_ucode(fw_blob) {
                    Ok(()) => {
                        card.loaded_fw_name = fw_name;
                        serial_println!("[IWLWIFI] Auto-boot bundled ucode OK: {}", fw_name);
                    }
                    Err(err) => {
                        serial_println!("[IWLWIFI] Auto-boot bundled ucode failed: {}", err);
                    }
                }
            }
        }

        Ok(Some(card))
    }

    fn prepare_card_hw(&self) -> bool {
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_NIC_READY);
        for _ in 0..50 {
            if (self.r32(CSR_HW_IF_CONFIG_REG) & CSR_HW_IF_CONFIG_NIC_READY) != 0 {
                return true;
            }
            delay_ms(1);
        }
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_PREPARE);
        for _ in 0..150 {
            self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_NIC_READY);
            if (self.r32(CSR_HW_IF_CONFIG_REG) & CSR_HW_IF_CONFIG_NIC_READY) != 0 {
                return true;
            }
            delay_ms(1);
        }
        false
    }

    fn stop_master_and_reset(&self) {
        self.w32(CSR_INT_MASK, 0);
        self.w32(CSR_INT, u32::MAX);
        self.w32(CSR_FH_INT_STATUS, u32::MAX);

        self.set_bit(CSR_RESET, CSR_RESET_STOP_MASTER);
        for _ in 0..100 {
            if (self.r32(CSR_RESET) & CSR_RESET_MASTER_DISABLED) != 0 {
                break;
            }
            delay_ms(1);
        }
        self.set_bit(CSR_RESET, CSR_RESET_SW_RESET);
        delay_ms(5);
    }

    fn apm_init(&self) -> Result<(), &'static str> {
        if !self.prepare_card_hw() {
            return Err("iwlwifi: card không bật cờ NIC_READY");
        }

        if !self.family.uses_8000_dual_cpu_loader() {
            self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER);
        }
        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_L1A_NO_L0S_RX);
        self.set_bit(CSR_DBG_HPET_MEM_REG, 0xFFFF_0000);
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_HAP_WAKE_L1A);
        self.set_bit(CSR_GIO_REG, CSR_GIO_L0S_ENABLED);
        self.set_bit(CSR_HW_REV_WA_REG, 0x0001_0000);

        self.set_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_INIT_DONE);
        let mut clock_ok = false;
        for _ in 0..50 {
            if (self.r32(CSR_GP_CNTRL) & CSR_GP_CNTRL_MAC_CLOCK_READY) != 0 {
                clock_ok = true;
                break;
            }
            delay_ms(1);
        }
        if !clock_ok {
            return Err("iwlwifi: xung nhịp MAC_CLOCK_READY không phản hồi");
        }

        if !self.grab_nic_access() {
            return Err("iwlwifi: không giữ được quyền truy cập MAC/PRPH");
        }
        self.write_prph_no_grab(APMG_CLK_EN_REG, APMG_CLK_VAL_DMA_CLK_RQT);
        delay_ms(1);
        let stt = self.read_prph_no_grab(APMG_PCIDEV_STT_REG);
        self.write_prph_no_grab(APMG_PCIDEV_STT_REG, stt | APMG_PCIDEV_STT_VAL_L1_ACT_DIS);
        if self.family.uses_8000_dual_cpu_loader() {
            let wfpm = self.read_prph_no_grab(WFPM_CTRL_REG);
            self.write_prph_no_grab(WFPM_CTRL_REG, wfpm | WFPM_ENABLE_BIT);
        }
        self.release_nic_access();

        Ok(())
    }

    /// Khởi tạo vòng RX Legacy (`0x1BC0..0x1C00`) và các vòng TFD cho Cmd Queue (`0`/`9`), Aux Queue (`1`) & Client Queue (`5`).
    fn init_rx_and_tx_queues(&mut self) -> Result<(), &'static str> {
        unsafe {
            write_bytes(self.ctrl_virt as *mut u8, 0, OFF_FH_CHUNK);
            write_bytes(
                (self.ctrl_virt + OFF_AUX_TFDS as u64) as *mut u8,
                0,
                OFF_CALIB_DB - OFF_AUX_TFDS,
            );
        }
        self.rx_read_idx = 0;
        self.rx_buf_offset = 0;
        self.rx_write_posted = 248;
        self.cmd_write_idx = 0;
        self.aux_tx_write_idx = 0;
        self.client_tx_write_idx = 0;
        self.scd_base_addr = 0;
        self.umac_scan_active = false;
        self.scan_q_head = 0;
        self.scan_q_tail = 0;
        self.scan_q_count = 0;
        self.phy_ctxt_added = false;
        self.mac_ctxt_added = false;
        self.binding_added = false;
        self.aux_sta_added = false;
        self.ap_sta_added = false;
        self.aux_txq_enabled = false;
        self.client_txq_enabled = false;
        self.fw_crashed = false;

        let rx_bd_ptr = (self.ctrl_virt + OFF_RX_FREE_BD as u64) as *mut u32;
        for i in 0..RX_BD_RING_LEN {
            let buf_phys = self.ctrl_phys + (OFF_RX_BUFS + (i % RX_POOL_COUNT) * 4096) as u64;
            unsafe {
                write_volatile(rx_bd_ptr.add(i), (buf_phys >> 8) as u32);
            }
        }
        fence(Ordering::SeqCst);

        if !self.grab_nic_access() {
            return Err("iwlwifi: mất MAC access khi cấu hình vòng RX/TX");
        }

        self.nic_config();

        // 1. Tắt RX DMA và xóa toàn bộ con trỏ RSCSR (`0x1BC0..0x1BCC`)
        self.w32(FH_MEM_RCSR_CHNL0_CONFIG_REG, 0);
        for _ in 0..1000 {
            unsafe {
                let _ = Port::<u8>::new(0x80).read();
            }
        }
        self.w32(FH_MEM_RCSR_CHNL0_RBDCB_WPTR, 0);
        self.w32(FH_MEM_RCSR_CHNL0_FLUSH_RB_REQ, 0);
        self.w32(FH_RSCSR_CHNL0_RDPTR_REG, 0);
        self.w32(FH_RSCSR_CHNL0_RBDCB_WPTR_REG, 0);

        // 2. Nạp địa chỉ vật lý vòng RX BD (align 256 -> >> 8) và RX Status (align 16 -> >> 4)
        let rx_bd_phys = self.ctrl_phys + OFF_RX_FREE_BD as u64;
        let rx_stts_phys = self.ctrl_phys + OFF_RX_STATUS as u64;
        self.w32(FH_RSCSR_CHNL0_RBDCB_BASE_REG, (rx_bd_phys >> 8) as u32);
        self.w32(FH_RSCSR_CHNL0_STTS_WPTR_REG, (rx_stts_phys >> 4) as u32);

        // 3. Bật RX Channel 0 với `RBDCB_SIZE = 8 << 20` (256 phần tử)
        let rx_cfg = FH_RCSR_RX_CONFIG_CHNL_EN_ENABLE
            | FH_RCSR_CHNL0_RX_IGNORE_RXF_EMPTY
            | FH_RCSR_CHNL0_RX_CONFIG_IRQ_DEST_INT_HOST
            | (FH_RX_RB_TIMEOUT << 4)
            | FH_RCSR_RX_CONFIG_REG_VAL_RB_SIZE_4K
            | (FH_RX_QUEUE_SIZE_LOG << 20);
        self.w32(FH_MEM_RCSR_CHNL0_CONFIG_REG, rx_cfg);
        self.w8(CSR_INT_COALESCING, 0x40);

        // 4. Keep-warm page & TFD base cho Command Queue + Aux Queue (1) + Client Queue (5) (`iwm_nic_tx_init`)
        let kw_phys = self.ctrl_phys + OFF_KW_PAGE as u64;
        self.w32(FH_KW_MEM_ADDR_REG, (kw_phys >> 4) as u32);

        let cmd_tfd_phys = self.ctrl_phys + OFF_CMD_TFDS as u64;
        let aux_tfd_phys = self.ctrl_phys + OFF_AUX_TFDS as u64;
        let data_tfd_phys = self.ctrl_phys + OFF_DATA_TFDS as u64;
        self.w32(
            FH_MEM_CBBC_0_15_LOWER_BOUND + self.cmd_qid * 4,
            (cmd_tfd_phys >> 8) as u32,
        );
        self.w32(
            FH_MEM_CBBC_0_15_LOWER_BOUND + DQA_AUX_QUEUE_ID * 4,
            (aux_tfd_phys >> 8) as u32,
        );
        self.w32(
            FH_MEM_CBBC_0_15_LOWER_BOUND + DQA_CLIENT_QUEUE_ID * 4,
            (data_tfd_phys >> 8) as u32,
        );

        // `iwm_nic_tx_init`: bật 31 hàng đợi + auto-active; `iwm_nic_init`: MAC_SHADOW_REG_CTRL.
        let scd_gp = self.read_prph_no_grab(SCD_GP_CTRL);
        self.write_prph_no_grab(SCD_GP_CTRL, scd_gp | (1 << 18) | 1);
        self.set_bit(CSR_MAC_SHADOW_REG_CTRL, 0x800F_FFFF);

        self.release_nic_access();

        // Ghi WPTR = 248 (0xF8) sau khi nhả khóa NIC giống đúng `iwm_nic_rx_legacy_init`.
        self.w32(FH_RSCSR_CHNL0_RBDCB_WPTR_REG, 248);
        Ok(())
    }

    /// `iwm_nic_config`: lập `CSR_HW_IF_CONFIG_REG` theo bước/dash của MAC và cấu hình radio trong PHY_SKU.
    fn nic_config(&self) {
        if self.phy_sku == 0 {
            return;
        }
        let rev = self.hw_rev;
        let sku = self.phy_sku;
        let reg_val = ((rev >> 2) & 3) << 2
            | (rev & 3)
            | ((sku & 3) << 10)
            | (((sku >> 2) & 3) << 14)
            | (((sku >> 4) & 3) << 12);
        let mask: u32 = 0x3 | 0xC | 0xC00 | 0x3000 | 0xC000 | 0x200 | 0x100;
        let v = self.r32(CSR_HW_IF_CONFIG_REG);
        self.w32(CSR_HW_IF_CONFIG_REG, (v & !mask) | reg_val);
    }

    fn retire_current_rx_rbd(&mut self) {
        let slot = (self.rx_read_idx as usize) % RX_POOL_COUNT;
        let rbd_head = (self.ctrl_virt + (OFF_RX_BUFS + slot * 4096) as u64) as *mut u64;
        unsafe {
            write_volatile(rbd_head, 0);
        }
        self.rx_read_idx = (self.rx_read_idx + 1) & 0x0FFF;
        self.rx_buf_offset = 0;
        self.replenish_rx_ring();
    }

    /// Bóc gói `struct iwm_rx_packet` kế tiếp bên trong vòng RBD 4 KiB (hỗ trợ nhiều gói căn chỉnh 64-byte trên cùng 1 RBD!).
    fn pop_next_rx_packet(&mut self) -> Option<(usize, usize)> {
        let stts_ptr = (self.ctrl_virt + OFF_RX_STATUS as u64) as *const RbStatus;
        fence(Ordering::SeqCst);
        let closed = unsafe { read_volatile(stts_ptr).closed_rb_num } & 0x0FFF;

        while self.rx_read_idx != closed {
            if self.rx_buf_offset + 8 >= 4096 {
                self.retire_current_rx_rbd();
                continue;
            }
            let slot = (self.rx_read_idx as usize) % RX_POOL_COUNT;
            let cur_off = self.rx_buf_offset;
            let pkt_ptr =
                (self.ctrl_virt + (OFF_RX_BUFS + slot * 4096 + cur_off) as u64) as *const u8;
            let hdr = unsafe { core::slice::from_raw_parts(pkt_ptr, 8) };
            let len_n_flags = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let code = hdr[4];
            let flags = hdr[5];
            let idx = hdr[6];
            let qid_clean = hdr[7] & !0x80;

            if len_n_flags == FH_RSCSR_FRAME_INVALID
                || (qid_clean == 0 && idx == 0 && code == 0 && flags == 0)
            {
                self.retire_current_rx_rbd();
                continue;
            }

            let pkt_len = (len_n_flags & 0x3FFF) as usize;
            let total_bytes = 4 + pkt_len;
            if pkt_len < 4 || cur_off + total_bytes > 4096 {
                self.retire_current_rx_rbd();
                continue;
            }

            let next_off = (cur_off + total_bytes + (FH_RSCSR_FRAME_ALIGN - 1))
                & !(FH_RSCSR_FRAME_ALIGN - 1);
            self.rx_buf_offset = next_off;

            return Some((OFF_RX_BUFS + slot * 4096 + cur_off, total_bytes));
        }

        None
    }

    #[inline]
    fn has_api(&self, bit: usize) -> bool {
        let w = bit / 32;
        let s = bit % 32;
        w < 4 && ((self.api_flags[w] >> s) & 1) != 0
    }

    #[inline]
    fn has_capa(&self, bit: usize) -> bool {
        let w = bit / 32;
        let s = bit % 32;
        w < 4 && ((self.capa_flags[w] >> s) & 1) != 0
    }

    #[inline]
    fn valid_tx_ant(&self) -> u8 {
        let m = ((self.phy_sku >> 16) & 0x0F) as u8;
        if m != 0 { m } else { 0x03 }
    }

    #[inline]
    fn valid_rx_ant(&self) -> u8 {
        let m = ((self.phy_sku >> 20) & 0x0F) as u8;
        if m != 0 { m } else { 0x03 }
    }

    /// Cập nhật bảng Byte-Count của bộ lập lịch phần cứng (`iwm_update_sched`).
    fn update_scd_bc_tbl(&self, qid: usize, idx: u8, sta_id: u8, frame_len: u16) {
        if qid >= 32 {
            return;
        }
        let mut bc = frame_len.wrapping_add(8);
        if self.dw_bc_table {
            bc = (bc + 3) / 4;
        }
        let val: u16 = ((sta_id as u16) << 12) | (bc & 0x0FFF);
        let tbl_base = (self.ctrl_virt + OFF_SCD_BC as u64) as *mut u16;
        let q_off = qid * 512;
        let i = idx as usize;
        unsafe {
            write_volatile(tbl_base.add(q_off + i), val);
            if i < 64 {
                write_volatile(tbl_base.add(q_off + 256 + i), val);
            }
        }
    }

    fn replenish_rx_ring(&mut self) {
        let target_wptr = (self.rx_read_idx.wrapping_add(248)) & 0x00F8;
        if target_wptr != self.rx_write_posted {
            self.rx_write_posted = target_wptr;
            self.w32(FH_RSCSR_CHNL0_RBDCB_WPTR_REG, target_wptr as u32);
        }
    }

    /// Đẩy một khối dữ liệu `<= FH_MAX_CHUNK` từ DRAM host vào `sram_dst` qua kênh `FH_SRVC_CHNL (9)`.
    fn dma_upload_sram_chunk(&self, sram_dst: u32, data: &[u8]) -> Result<(), &'static str> {
        if data.is_empty() {
            return Ok(());
        }
        let chunk_virt = (self.ctrl_virt + OFF_FH_CHUNK as u64) as *mut u8;
        let chunk_phys = self.ctrl_phys + OFF_FH_CHUNK as u64;
        if data.len() > 65536 {
            return Err("iwlwifi: khối firmware vượt 64 KiB");
        }

        unsafe {
            copy_nonoverlapping(data.as_ptr(), chunk_virt, data.len());
        }
        fence(Ordering::SeqCst);

        let extended_addr = (0x0004_0000..=0x0005_7FFF).contains(&sram_dst);
        if extended_addr {
            if !self.grab_nic_access() {
                return Err("iwlwifi: mất MAC access khi bật LMPM_CHICK");
            }
            let chick = self.read_prph_no_grab(LMPM_CHICK);
            self.write_prph_no_grab(LMPM_CHICK, chick | LMPM_CHICK_EXTENDED_ADDR_SPACE);
            self.release_nic_access();
        }

        // Xóa sạch cờ hoàn tất FH_TX trước khi phát lệnh DMA kênh 9.
        self.w32(CSR_FH_INT_STATUS, CSR_FH_INT_TX_MASK);
        self.w32(CSR_INT, CSR_INT_BIT_FH_TX);

        if !self.grab_nic_access() {
            return Err("iwlwifi: mất MAC access khi nạp chunk firmware");
        }

        self.w32(FH_SRVC_TX_CONFIG, FH_TCSR_TX_CONFIG_DMA_CHNL_PAUSE);
        self.w32(FH_SRVC_CHNL_SRAM_ADDR_REG, sram_dst);
        self.w32(FH_SRVC_TFDIB_CTRL0, (chunk_phys & 0xFFFF_FFFF) as u32);
        self.w32(
            FH_SRVC_TFDIB_CTRL1,
            (((chunk_phys >> 32) as u32 & 0x0F) << 28) | (data.len() as u32),
        );
        self.w32(FH_SRVC_TX_BUF_STS, FH_SRVC_BUF_STS_ONE_TB_VALID);
        self.w32(
            FH_SRVC_TX_CONFIG,
            FH_TCSR_TX_CONFIG_DMA_CHNL_ENABLE | FH_TCSR_TX_CONFIG_CIRQ_HOST_ENDTFD,
        );

        self.release_nic_access();

        // Chờ `CSR_INT_BIT_FH_TX (1 << 27)` hoặc `CSR_FH_INT_STATUS & CSR_FH_INT_TX_MASK` (tối đa ~500 ms).
        let mut done = false;
        for _ in 0..50_000 {
            let csr_int = self.r32(CSR_INT);
            let fh_int = self.r32(CSR_FH_INT_STATUS);
            if (csr_int != u32::MAX && (csr_int & CSR_INT_BIT_FH_TX) != 0)
                || (fh_int != u32::MAX && (fh_int & CSR_FH_INT_TX_MASK) != 0)
            {
                self.w32(CSR_FH_INT_STATUS, CSR_FH_INT_TX_MASK);
                self.w32(CSR_INT, CSR_INT_BIT_FH_TX);
                done = true;
                break;
            }
            for _ in 0..10 {
                unsafe {
                    let _ = Port::<u8>::new(0x80).read();
                }
            }
        }

        if self.grab_nic_access() {
            self.w32(FH_SRVC_TX_CONFIG, FH_TCSR_TX_CONFIG_DMA_CHNL_PAUSE);
            if extended_addr {
                let chick = self.read_prph_no_grab(LMPM_CHICK);
                self.write_prph_no_grab(LMPM_CHICK, chick & !LMPM_CHICK_EXTENDED_ADDR_SPACE);
            }
            self.release_nic_access();
        }

        if !done {
            serial_println!(
                "[IWLWIFI] FH9 timeout dst=0x{:x} len={} CSR_INT=0x{:08x} FH_INT=0x{:08x} TSSR=0x{:08x} CFG=0x{:08x} STS=0x{:08x} PCIcmd=0x{:08x}",
                sram_dst,
                data.len(),
                self.r32(CSR_INT),
                self.r32(CSR_FH_INT_STATUS),
                self.r32(FH_TSSR_TX_STATUS_REG),
                self.r32(FH_SRVC_TX_CONFIG),
                self.r32(FH_SRVC_TX_BUF_STS),
                self.pci_dev.read(0x04)
            );
            return Err("iwlwifi: quá thời gian chờ DMA kênh FH 9 khi nạp .ucode");
        }
        Ok(())
    }

    /// Nạp toàn bộ tập section của một pha firmware (`INIT` hoặc `RT`) theo đúng giao thức 8000 / AC 8265.
    fn upload_and_start_image(&mut self, blob: &[u8], img: &FwSectionSet) -> Result<(), &'static str> {
        let dual_8000 = self.family.uses_8000_dual_cpu_loader();

        // `iwm_start_fw`: xóa cờ RFKILL/CMD_BLOCKED, xóa ngắt, bật riêng ngắt FH_TX để nạp firmware.
        self.w32(CSR_UCODE_DRV_GP1_CLR, 0x2);
        self.w32(CSR_UCODE_DRV_GP1_CLR, 0x4);
        self.w32(CSR_FH_INT_STATUS, u32::MAX);
        self.w32(CSR_INT, u32::MAX);
        self.w32(CSR_INT_MASK, CSR_INT_BIT_FH_TX);
        self.w32(CSR_UCODE_DRV_GP1_CLR, 0x2);
        self.w32(CSR_UCODE_DRV_GP1_CLR, 0x2);

        if dual_8000 {
            if !self.grab_nic_access() {
                return Err("iwlwifi: không giữ được PRPH để nhả RELEASE_CPU_RESET");
            }
            self.w32(FH_UCODE_LOAD_STATUS, 0);
            // BẮT BUỘC trên dòng 8000 / AC 8265 (`iwm_load_firmware_8000`): nhả CPU reset trước khi bơm section!
            self.write_prph_no_grab(RELEASE_CPU_RESET_REG, RELEASE_CPU_RESET_BIT);
            self.release_nic_access();
        }

        if dual_8000 {
            for cpu_idx in 0..=1u8 {
                let shift_param: u32 = if cpu_idx == 0 { 0 } else { 16 };
                let mut sec_num: u32 = 0x1;

                for sec in img.active_sections() {
                    if sec.is_paging || sec.cpu_index != cpu_idx {
                        continue;
                    }
                    let raw = sec.slice(blob);
                    let mut off = 0usize;
                    while off < raw.len() {
                        let take = (raw.len() - off).min(FH_MAX_CHUNK);
                        self.dma_upload_sram_chunk(
                            sec.sram_offset + off as u32,
                            &raw[off..off + take],
                        )?;
                        off += take;
                    }

                    if !self.grab_nic_access() {
                        return Err("iwlwifi: mất MAC access khi cập nhật FH_UCODE_LOAD_STATUS");
                    }
                    let val = self.r32(FH_UCODE_LOAD_STATUS) | (sec_num << shift_param);
                    self.w32(FH_UCODE_LOAD_STATUS, val);
                    self.release_nic_access();
                    sec_num = (sec_num << 1) | 0x1;
                }

                if !self.grab_nic_access() {
                    return Err("iwlwifi: mất MAC access khi chốt FH_UCODE_LOAD_STATUS");
                }
                if cpu_idx == 0 {
                    self.w32(FH_UCODE_LOAD_STATUS, 0x0000_FFFF);
                } else {
                    self.w32(FH_UCODE_LOAD_STATUS, 0xFFFF_FFFF);
                }
                self.release_nic_access();
            }
        } else {
            for sec in img.active_sections() {
                if sec.is_paging {
                    continue;
                }
                let raw = sec.slice(blob);
                let mut off = 0usize;
                while off < raw.len() {
                    let take = (raw.len() - off).min(FH_MAX_CHUNK);
                    self.dma_upload_sram_chunk(
                        sec.sram_offset + off as u32,
                        &raw[off..off + take],
                    )?;
                    off += take;
                }
            }
            self.w32(CSR_RESET, 0);
        }

        // Sau khi nạp xong các section, bật đủ mặt nạ `CSR_INI_SET_MASK` (`iwm_enable_interrupts`)
        // để chốt trạng thái RX/coalescing/ALIVE nội bộ (ngắt vật lý PCI INTx & MSI vẫn đang khóa).
        self.w32(CSR_INT_MASK, CSR_INI_SET_MASK);
        Ok(())
    }

    fn ack_csr_ints(&mut self) {
        let csr_int = self.r32(CSR_INT);
        if csr_int != 0 && csr_int != u32::MAX {
            // Kiểm tra lỗi firmware trước khi xóa CSR_INT — nếu xóa sạch cờ SW_ERR/HW_ERR
            // thì driver sẽ không bao giờ biết firmware đã chết.
            if csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR) != 0 && !self.fw_crashed {
                self.fw_crashed = true;
                log_warn!(
                    "[IWL] CRASH_ASYNC csr=0x{:08x}",
                    csr_int
                );
                self.dump_fw_error_tables();
            }
            let fh = self.r32(CSR_FH_INT_STATUS);
            if fh != 0 && fh != u32::MAX {
                self.w32(CSR_FH_INT_STATUS, fh);
            }
            self.w32(CSR_INT, csr_int);
        }
    }

    /// Xử lý các thông báo nền chung từ firmware (`RX_PHY = 0xC0`, `SCAN_COMPLETE_UMAC = 0x0F/0xB5`, `CALIB_RES_PHY_DB = 0x6B`, `INIT_COMPLETE = 0x04`).
    fn handle_common_notif(&mut self, pkt: &[u8]) {
        if pkt.len() < 8 {
            return;
        }
        let code = pkt[4];
        let flags_or_grp = pkt[5];

        if code == MVM_REPLY_RX_PHY && flags_or_grp == 0 && pkt.len() >= 8 + 32 {
            // struct iwm_rx_phy_info tại pkt[8..]:
            // - channel (u16) tại offset +22 (`pkt[30..32]`)
            // - non_cfg_phy[1] (`ENERGY_ANT_ABC_IDX`) tại offset +28 (`pkt[36..40]`)
            let chan = u16::from_le_bytes([pkt[30], pkt[31]]);
            if (1..=196).contains(&chan) {
                self.last_rx_chan = chan as u8;
            }
            let mut best_rssi: Option<i8> = None;
            for &e in &[pkt[36], pkt[37], pkt[38]] {
                if (15..=115).contains(&e) {
                    let dbm = -(e as i8);
                    best_rssi = Some(match best_rssi {
                        Some(cur) if cur >= dbm => cur,
                        _ => dbm,
                    });
                }
            }
            if let Some(dbm) = best_rssi {
                self.last_rssi_dbm = dbm;
            }
        } else if (code == MVM_NOTIF_SCAN_COMPLETE_UMAC
            && (flags_or_grp == 0 || flags_or_grp == MVM_GROUP_LONG))
            || (code == MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC
                && (flags_or_grp == 0 || flags_or_grp == MVM_GROUP_LONG))
        {
            if code == MVM_NOTIF_SCAN_COMPLETE_UMAC {
                self.umac_scan_active = false;
                crate::net::wifi::UMAC_SCAN_COMPLETE.fetch_add(1, Ordering::Relaxed);
                log_info!("Wi-Fi: thông báo hoàn tất quét UMAC đã nhận");
                serial_println!("[IWLWIFI] UMAC scan complete notification received (no BSS list parsed yet)");
            } else {
                crate::net::wifi::UMAC_SCAN_ITER_COMPLETE.fetch_add(1, Ordering::Relaxed);
                serial_println!("[IWLWIFI] UMAC scan iter complete notification received");
            }
        } else if code == MVM_NOTIF_CALIB_RES_PHY_DB && flags_or_grp == 0 && pkt.len() >= 12 {
            // struct iwm_calib_res_notif_phy_db: [type: u16, length: u16, data[length]]
            let sec_type = u16::from_le_bytes([pkt[8], pkt[9]]);
            let data_len = u16::from_le_bytes([pkt[10], pkt[11]]) as usize;
            let entry_len = 4 + data_len;
            if 8 + entry_len > pkt.len() {
                log_warn!(
                    "[IWL] CAL_DROP t={} dlen={} plen={} used={}",
                    sec_type,
                    data_len,
                    pkt.len(),
                    self.calib_db_used
                );
            } else if entry_len > 4080 {
                log_warn!(
                    "[IWL] CAL_DROP t={} dlen={} plen={} used={}",
                    sec_type,
                    data_len,
                    pkt.len(),
                    self.calib_db_used
                );
            } else if self.calib_db_used + 2 + entry_len > CALIB_DB_CAP {
                log_warn!(
                    "[IWL] CAL_DROP t={} dlen={} plen={} used={}",
                    sec_type,
                    data_len,
                    pkt.len(),
                    self.calib_db_used
                );
            } else {
                let dst =
                    (self.ctrl_virt + (OFF_CALIB_DB + self.calib_db_used) as u64) as *mut u8;
                let bl = (entry_len as u16).to_le_bytes();
                unsafe {
                    write_volatile(dst, bl[0]);
                    write_volatile(dst.add(1), bl[1]);
                    copy_nonoverlapping(pkt[8..8 + entry_len].as_ptr(), dst.add(2), entry_len);
                }
                self.calib_db_used += 2 + entry_len;
                self.init_calib_received = true;
                log_info!(
                    "[IWL] CAL t={} dlen={} plen={}",
                    sec_type,
                    data_len,
                    pkt.len()
                );
            }
        } else if code == MVM_CMD_INIT_COMPLETE && flags_or_grp == 0 {
            self.init_complete_received = true;
        } else if code == MVM_CMD_TX && pkt.len() >= 10 {
            // struct iwx_tx_resp (hoặc tương tự) tại pkt[8..]: tx_status u16 tại offset +20
            let tx_status = if pkt.len() >= 32 {
                u16::from_le_bytes([pkt[28], pkt[29]])
            } else {
                0
            };
            let tx_qid = pkt[7] & 0x7F;
            // Luôn log TX_RESP trên hàng đợi trạm khách (DQA_CLIENT_QUEUE_ID) để theo dõi
            // khung EAPOL Msg 2/4 có truyền thành công (st == 0) hay bị lỗi, cùng với
            // mọi lỗi TX_RESP trên các hàng đợi khác (tránh spam log TX_RESP bình thường).
            if tx_status != 0 || tx_qid == DQA_CLIENT_QUEUE_ID as u8 {
                log_info!(
                    "[IWL] TX_RESP fl=0x{:02x} idx={} qid={} st=0x{:04x} len={}",
                    flags_or_grp,
                    pkt[6],
                    tx_qid,
                    tx_status,
                    pkt.len()
                );
            }
        }
    }

    fn wait_for_alive(&mut self, timeout_ms: u32) -> Result<(), &'static str> {
        let mut waited = 0u32;

        while waited < timeout_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
                self.w32(CSR_INT, csr_int);
                return Err("iwlwifi: vi xử lý Wi-Fi báo lỗi SW_ERR/HW_ERR khi khởi động");
            }
            self.ack_csr_ints();

            while let Some((off, total_bytes)) = self.pop_next_rx_packet() {
                let pkt = unsafe {
                    core::slice::from_raw_parts((self.ctrl_virt + off as u64) as *const u8, total_bytes)
                };
                let cmd_id = pkt[4];
                let group_id = pkt[5];

                if cmd_id == MVM_CMD_ALIVE && group_id == 0 && total_bytes >= 12 {
                    let status = u16::from_le_bytes([pkt[8], pkt[9]]);
                    let payload_len = total_bytes - 8;
                    if payload_len >= 68 {
                        // alive_resp_v2 / v3: scd_base_ptr ở offset +40 của payload (`pkt[48..52]`)
                        self.scd_base_addr =
                            u32::from_le_bytes([pkt[48], pkt[49], pkt[50], pkt[51]]);
                        // Con trỏ bảng lỗi firmware (AC 8265): LMAC tại payload +20, UMAC tại payload +60.
                        self.lmac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[28], pkt[29], pkt[30], pkt[31]]);
                        self.umac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[68], pkt[69], pkt[70], pkt[71]]);
                    } else if payload_len >= 44 {
                        // alive_resp_v1: scd_base_ptr ở offset +36 của payload (`pkt[44..48]`)
                        self.scd_base_addr =
                            u32::from_le_bytes([pkt[44], pkt[45], pkt[46], pkt[47]]);
                    }
                    serial_println!(
                        "[IWLWIFI] RX UCODE_ALIVE status=0x{:04x} len={} scd_base=0x{:08x}",
                        status,
                        payload_len,
                        self.scd_base_addr
                    );
                    if status == IWL_ALIVE_STATUS_OK {
                        return Ok(());
                    }
                    return Err("iwlwifi: gói ALIVE trả về trạng thái khác 0xCAFE");
                }
            }

            delay_ms(2);
            waited += 2;
        }

        Err("iwlwifi: hết thời gian chờ gói UCODE_ALIVE từ card Wi-Fi")
    }

    /// Kích hoạt TX Scheduler sau khi nhận `ALIVE` khớp nguyên văn `iwm_post_alive` + `iwm_enable_ac_txq`.
    fn post_alive_init_scheduler(&mut self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            return Err("iwlwifi: không giữ được PRPH trong post_alive");
        }

        let prph_scd = self.read_prph_no_grab(SCD_SRAM_BASE_ADDR);
        // Ưu tiên scd_base_ptr từ PRPH (đọc trực tiếp từ phần cứng sau ALIVE); chỉ fallback
        // sang giá trị từ gói ALIVE nếu PRPH không hợp lệ (0 hoặc 0xFFFFFFFF) tránh lệch offset
        // trong alive_resp_v3 của firmware AC 8265.
        let scd_base = if prph_scd != 0 && prph_scd != u32::MAX {
            prph_scd
        } else {
            self.scd_base_addr
        };
        self.scd_base_addr = scd_base;
        let clear_dwords =
            ((SCD_TRANS_TBL_MEM_UPPER_BOUND - SCD_CONTEXT_MEM_LOWER_BOUND) / 4) as usize;
        self.write_sram_dwords_no_grab(scd_base + SCD_CONTEXT_MEM_LOWER_BOUND, clear_dwords);

        let bc_phys = self.ctrl_phys + OFF_SCD_BC as u64;
        self.write_prph_no_grab(SCD_DRAM_BASE_ADDR, (bc_phys >> 10) as u32);
        self.write_prph_no_grab(SCD_CHAINEXT_EN, 0);
        // Bỏ chọn chaining giữa các hàng đợi SCD (khớp if_iwmreg.h).
        self.write_prph_no_grab(SCD_QUEUECHAIN_SEL, 0);

        // Kích hoạt Command Queue (`cmd_qid = 0` trên DQA AC 8265, hoặc `9` trên legacy) với `TX_FIFO_CMD = 7`
        let qid = self.cmd_qid as u32;
        self.w32(HBUS_TARG_WRPTR, qid << 8);
        self.write_prph_no_grab(SCD_QUEUE_STATUS_BITS_BASE + qid * 4, 1 << 19);
        let aggr = self.read_prph_no_grab(SCD_AGGR_SEL);
        self.write_prph_no_grab(SCD_AGGR_SEL, aggr & !(1 << qid));
        self.write_prph_no_grab(SCD_QUEUE_RDPTR_BASE + qid * 4, 0);
        let q_ctx_off = scd_base + SCD_CONTEXT_MEM_LOWER_BOUND + qid * 8;
        self.write_sram_u32_no_grab(q_ctx_off, 0);
        self.write_sram_u32_no_grab(q_ctx_off + 4, (64 << 0) | (64 << 16));
        self.write_prph_no_grab(
            SCD_QUEUE_STATUS_BITS_BASE + qid * 4,
            (1 << 3) | ((TX_FIFO_CMD as u32) << 0) | (1 << 4) | 0x017F_0000,
        );
        let en_ctrl = self.read_prph_no_grab(SCD_EN_CTRL);
        self.write_prph_no_grab(SCD_EN_CTRL, en_ctrl | (1 << qid));
        // Mở mask ngắt SCD cho hàng đợi lệnh để SCD kéo TFD từ qid.
        let int_mask = self.read_prph_no_grab(SCD_INTERRUPT_MASK);
        self.write_prph_no_grab(SCD_INTERRUPT_MASK, int_mask | (1 << qid));

        // Bật toàn bộ TX FIFOs và 8 kênh FH TX DMA (`0x1D00 + ch * 0x20`)
        self.write_prph_no_grab(SCD_TXFACT, 0xFF);
        for ch in 0..8usize {
            let reg = FH_TCSR_LOWER_BOUND + ch * 0x20;
            self.w32(
                reg,
                FH_TCSR_TX_CONFIG_DMA_CHNL_ENABLE | FH_TCSR_TX_CONFIG_DMA_CREDIT_ENABLE,
            );
        }
        self.set_bit(FH_TX_CHICKEN_BITS_REG, 0x0000_0002);

        log_info!(
            "[IWL] SCH dqa={} qid={} scd=0x{:08x} prph=0x{:08x} umac_scan={} n_ch={}",
            self.dqa_mode as u32,
            self.cmd_qid,
            self.scd_base_addr,
            prph_scd,
            self.umac_scan_supported as u32,
            self.n_scan_channels
        );
        self.release_nic_access();
        Ok(())
    }

    /// Cấu hình UMAC DRAM Paging (`IWM_FW_PAGING_BLOCK_CMD = 0x4F` thuộc `IWM_LONG_GROUP = 0x01`, `144` byte).
    fn setup_umac_dram_paging(&mut self, blob: &[u8], img: &FwSectionSet) {
        let mut paging_secs = [super::iwl_tlv::FwSection::EMPTY; 16];
        let mut p_count = 0usize;
        for s in img.active_sections() {
            if s.is_paging && p_count < paging_secs.len() {
                paging_secs[p_count] = *s;
                p_count += 1;
            }
        }
        if p_count < 2 || self.paging_virt == 0 {
            return;
        }

        unsafe {
            write_bytes(self.paging_virt as *mut u8, 0, UMAC_PAGING_PAGES * 4096);
        }

        let css = paging_secs[0].slice(blob);
        let css_copy = css.len().min(4096);
        unsafe {
            copy_nonoverlapping(css.as_ptr(), self.paging_virt as *mut u8, css_copy);
        }

        let blocks_base_virt = self.paging_virt + 4096;
        let blocks_base_phys = self.paging_phys + 4096;
        let max_paged_bytes = (UMAC_PAGING_PAGES - 1) * 4096;
        let mut cursor = 0usize;

        for s in &paging_secs[1..p_count] {
            let raw = s.slice(blob);
            if cursor >= max_paged_bytes {
                break;
            }
            let take = raw.len().min(max_paged_bytes - cursor);
            unsafe {
                copy_nonoverlapping(
                    raw.as_ptr(),
                    (blocks_base_virt + cursor as u64) as *mut u8,
                    take,
                );
            }
            cursor += take;
        }
        fence(Ordering::SeqCst);

        let num_32k_blocks = ((cursor + 32767) / 32768).min(16);
        let tail_bytes = cursor % 32768;
        let pages_in_last = if tail_bytes == 0 {
            8u32
        } else {
            ((tail_bytes + 4095) / 4096) as u32
        };

        // struct iwm_fw_paging_cmd: [flags:4, block_size:4, block_num:4, device_phy_addr[33]:132] = 144 byte!
        let mut cmd = [0u8; 12 + 33 * 4];
        let mut flags = (1u32 << 8) | (pages_in_last & 0x0F);
        if img.is_secured {
            flags |= 1u32 << 9;
        }
        let block_num = num_32k_blocks as u32;
        cmd[0..4].copy_from_slice(&flags.to_le_bytes());
        cmd[4..8].copy_from_slice(&15u32.to_le_bytes());
        cmd[8..12].copy_from_slice(&block_num.to_le_bytes());

        cmd[12..16].copy_from_slice(&((self.paging_phys >> 12) as u32).to_le_bytes());
        for bi in 0..num_32k_blocks {
            let b_phys = blocks_base_phys + (bi * 32768) as u64;
            let off = 16 + bi * 4;
            cmd[off..off + 4].copy_from_slice(&((b_phys >> 12) as u32).to_le_bytes());
        }

        let _ = self.send_host_cmd_sync(MVM_CMD_FW_PAGING_BLOCK, MVM_GROUP_LONG, &cmd, 120);
    }

    fn read_nvm_mac_override(&mut self) {
        // struct iwm_nvm_access_cmd: [op_code:1, target:1, type:2, offset:2, length:2]
        // 1) MAC_OVERRIDE (section 11)
        let mac_ovr: [u8; 8] = [0x00, 0x00, 11, 0x00, 0x00, 0x00, 0x20, 0x00];
        let _ = self.send_host_cmd_sync(MVM_CMD_NVM_ACCESS, 0, &mac_ovr, 60);
        // 2) REGULATORY (section 3) — lấy danh sách kênh hợp lệ trong NVM (51 * u16 = 102 byte)
        let reg_sec: [u8; 8] = [0x00, 0x00, 3, 0x00, 0x00, 0x00, 0x80, 0x00];
        let _ = self.send_host_cmd_sync(MVM_CMD_NVM_ACCESS, 0, &reg_sec, 60);
    }

    /// Cấu hình Smart-FIFO (`IWM_REPLY_SF_CFG_CMD = 0xD1`, 92 byte, `ASYNC`).
    fn send_sf_config(&mut self, state_val: u32, associated: bool) {
        let mut sf = [0u8; 92];
        sf[0..4].copy_from_slice(&state_val.to_le_bytes());
        sf[4..8].copy_from_slice(&4096u32.to_le_bytes()); // IWM_SF_W_MARK_SCAN
        sf[8..12].copy_from_slice(&8192u32.to_le_bytes()); // IWM_SF_W_MARK_MIMO2
        for i in 0..10usize {
            let off = 12 + i * 4;
            sf[off..off + 4].copy_from_slice(&1_000_000u32.to_le_bytes());
        }
        let full_timers: [(u32, u32); 5] = if associated {
            [(2016, 320), (2016, 320), (10016, 2016), (2016, 320), (2016, 320)]
        } else {
            [(400, 160); 5]
        };
        for (scn, &(aging, idle)) in full_timers.iter().enumerate() {
            let off = 52 + scn * 8;
            sf[off..off + 4].copy_from_slice(&aging.to_le_bytes());
            sf[off + 4..off + 8].copy_from_slice(&idle.to_le_bytes());
        }
        self.send_host_cmd_async(MVM_CMD_SF_CFG, 0, &sf);
        delay_ms(1);
    }

    fn send_tx_ant_cfg(&mut self) -> bool {
        let valid = (self.valid_tx_ant() as u32).to_le_bytes();
        self.send_host_cmd_sync(MVM_CMD_TX_ANT_CFG, 0, &valid, 60)
    }

    fn send_bt_init_conf(&mut self) -> bool {
        // struct iwm_bt_coex_cmd: [mode = IWM_BT_COEX_WIFI(3), enabled_modules = HIGH_BAND_RET(1<<4)]
        let mut bt = [0u8; 8];
        bt[0..4].copy_from_slice(&3u32.to_le_bytes());
        bt[4..8].copy_from_slice(&(1u32 << 4).to_le_bytes());
        self.send_host_cmd_sync(MVM_CMD_BT_CONFIG, 0, &bt, 60)
    }

    fn send_soc_conf(&mut self) -> bool {
        let mut soc = [0u8; 8];
        soc[0..4].copy_from_slice(&1u32.to_le_bytes()); // DISCRETE = 1
        self.send_host_cmd_sync(MVM_SUBCMD_SOC_CONF, MVM_GROUP_SYSTEM, &soc, 60)
    }

    fn send_temp_report_ths_cmd(&mut self) -> bool {
        // struct iwm_temp_report_ths_cmd: 4 + 8 * 2 = 20 byte 0
        let cmd = [0u8; 20];
        self.send_host_cmd_sync(MVM_SUBCMD_TEMP_REPORT_THS, MVM_GROUP_PHY_OPS, &cmd, 60)
    }

    fn send_power_table_cmd(&mut self) -> bool {
        // struct iwm_device_power_cmd: [flags = 0 (CAM / luôn thức), reserved = 0]
        // Giữ MAC luôn thức để tránh rớt xung nhịp khi host polling ghi HBUS_TARG_WRPTR.
        let cmd: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
        self.send_host_cmd_sync(MVM_CMD_POWER_TABLE, 0, &cmd, 60)
    }

    fn send_ltr_config(&mut self) -> bool {
        // struct iwl_ltr_config_cmd: 32 byte (PCIe LTR chỉ cần thiết khi bật, giữ hàm để dùng lại sau này).
        let mut ltr = [0u8; 32];
        ltr[0..4].copy_from_slice(&1u32.to_le_bytes());
        self.send_host_cmd_sync(MVM_CMD_LTR_CONFIG, 0, &ltr, 40)
    }

    /// Mở khóa kênh tần số LAR (Location Aware Regulatory) theo cấu hình quốc gia mặc định trong NVM (`"ZZ"`).
    fn send_update_mcc_cmd(&mut self, alpha2: [u8; 2]) -> bool {
        let mcc: u16 = ((alpha2[0] as u16) << 8) | (alpha2[1] as u16);
        let source_id: u8 =
            if self.has_api(IWL_API_WIFI_MCC_UPDATE) || self.has_capa(IWL_CAPA_LAR_MULTI_MCC) {
                0x10 // IWM_MCC_SOURCE_GET_CURRENT
            } else {
                0x00 // IWM_MCC_SOURCE_OLD_FW
            };
        // struct iwl_mcc_update_cmd: mcc:u16, source_id:u8, reserved:u8, key:u32=0, reserved2:[u8;20]=0 => 28 byte.
        let mut cmd = [0u8; 28];
        cmd[0..2].copy_from_slice(&mcc.to_le_bytes());
        cmd[2] = source_id;
        cmd[3] = 0;
        let len = if self.has_capa(IWL_CAPA_LAR_SUPPORT_V3) {
            28
        } else {
            4
        };
        self.send_host_cmd_sync(MVM_CMD_MCC_UPDATE, 0, &cmd[..len], 300)
    }

    fn run_init_calibration(&mut self, flow_trigger: u32, event_trigger: u32) {
        self.calib_db_used = 0;
        self.init_calib_received = false;
        self.init_complete_received = false;

        self.send_sf_config(3, false); // IWM_SF_INIT_OFF = 3
        self.send_tx_ant_cfg();

        let phy_cfg = if self.phy_sku != 0 {
            self.phy_sku
        } else {
            0x0033_0018
        };
        let mut phy_cmd = [0u8; 12];
        phy_cmd[0..4].copy_from_slice(&phy_cfg.to_le_bytes());
        phy_cmd[4..8].copy_from_slice(&flow_trigger.to_le_bytes());
        phy_cmd[8..12].copy_from_slice(&event_trigger.to_le_bytes());
        let _ = self.send_host_cmd_sync(MVM_CMD_PHY_CONFIGURATION, 0, &phy_cmd, 100);

        // Chờ đủ cả hai sự kiện `CALIB_RES_NOTIF_PHY_DB (0x6B)` và `INIT_COMPLETE (0x04)` giống `iwm_run_init_mvm_ucode`
        let mut waited = 0u32;
        while waited < 1800 && !(self.init_calib_received && self.init_complete_received) {
            self.ack_csr_ints();
            while let Some((off, total_bytes)) = self.pop_next_rx_packet() {
                let pkt = unsafe {
                    core::slice::from_raw_parts((self.ctrl_virt + off as u64) as *const u8, total_bytes)
                };
                self.handle_common_notif(pkt);
            }
            delay_ms(2);
            waited += 2;
        }
        serial_println!(
            "[IWLWIFI] INIT calibration done: calib_bytes={} calib_ok={} init_done={}",
            self.calib_db_used,
            self.init_calib_received,
            self.init_complete_received
        );
        if self.calib_db_used == 0 || !self.init_complete_received {
            log_warn!(
                "[IWL] INIT_CAL bytes={} ok={} done={}",
                self.calib_db_used,
                self.init_calib_received as u8,
                self.init_complete_received as u8
            );
        }
    }

    /// Khởi tạo đầy đủ vi mã Runtime theo đúng trình tự `iwm_init_hw` trên AC 8265.
    fn init_runtime_mvm_pipeline(&mut self, rt_flow: u32, rt_event: u32) {
        // Dừng toàn bộ pipeline nếu firmware đã crash SW_ERR/HW_ERR.
        // send_host_cmd_sync() sẽ trả về false ngay lập tức khi fw_crashed == true.

        // 1. Cấu hình chuỗi ăng-ten phát hợp lệ (TX_ANT = 0x98)
        let ok = self.send_tx_ant_cfg();
        if !ok {
            log_warn!("[IWL] STEP c=0x98 ok={}", ok as u8);
        }
        if self.fw_crashed {
            return;
        }

        // 2. Phát lại toàn bộ bảng hiệu chuẩn RF `PHY_DB_CMD (0x6C)` dùng vùng DMA `OFF_CMD_STAGE` (0 byte stack)
        let calib_base = (self.ctrl_virt + OFF_CALIB_DB as u64) as *const u8;
        let stage_ptr = (self.ctrl_virt + OFF_CMD_STAGE as u64) as *mut u8;
        let mut pos = 0usize;
        let mut phy_db_count: usize = 0;
        let mut phy_db_ok = true;
        while pos + 2 <= self.calib_db_used {
            let entry_len =
                unsafe { u16::from_le_bytes([*calib_base.add(pos), *calib_base.add(pos + 1)]) }
                    as usize;
            pos += 2;
            if entry_len == 0 || pos + entry_len > self.calib_db_used {
                break;
            }
            if entry_len <= 4080 {
                let slice = unsafe {
                    copy_nonoverlapping(calib_base.add(pos), stage_ptr, entry_len);
                    core::slice::from_raw_parts(stage_ptr as *const u8, entry_len)
                };
                let ok = self.send_host_cmd_sync(MVM_CMD_PHY_DB, 0, slice, 60);
                if !ok {
                    phy_db_ok = false;
                    log_warn!("[IWL] STEP c=0x6C ok={}", ok as u8);
                }
                phy_db_count = phy_db_count.saturating_add(1);
            }
            pos += entry_len;
            if self.fw_crashed {
                return;
            }
        }
        log_info!(
            "[IWL] PHY_DB sent={} bytes={} phy_sku=0x{:08x}",
            phy_db_count,
            self.calib_db_used,
            self.phy_sku
        );
        if !phy_db_ok {
            log_warn!("[IWL] STEP c=0x6C ok=0");
        }
        if self.fw_crashed {
            return;
        }

        // 3. `PHY_CONFIGURATION_CMD (0x6A)` cho ảnh Runtime
        let phy_cfg = if self.phy_sku != 0 {
            self.phy_sku
        } else {
            0x0033_0018
        };
        let mut phy_cmd = [0u8; 12];
        phy_cmd[0..4].copy_from_slice(&phy_cfg.to_le_bytes());
        phy_cmd[4..8].copy_from_slice(&rt_flow.to_le_bytes());
        phy_cmd[8..12].copy_from_slice(&rt_event.to_le_bytes());
        let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONFIGURATION, 0, &phy_cmd, 80);
        if !ok {
            log_warn!("[IWL] STEP c=0x6A ok={}", ok as u8);
        }
        if self.fw_crashed {
            return;
        }

        // 4. BT Coex (0x9B) + SoC Latency + DQA Enable
        let ok = self.send_bt_init_conf();
        if !ok {
            log_warn!("[IWL] STEP c=0x9B ok={}", ok as u8);
        }
        if self.fw_crashed {
            return;
        }
        if self.has_capa(IWL_CAPA_SOC_LATENCY_SUPPORT) {
            let ok = self.send_soc_conf();
            if !ok {
                log_warn!("[IWL] STEP c=0x01 ok={}", ok as u8);
            }
            if self.fw_crashed {
                return;
            }
        }
        if self.dqa_mode {
            let dqa_payload = (DQA_CMD_QUEUE_ID as u32).to_le_bytes();
            let ok = self.send_host_cmd_sync(
                MVM_SUBCMD_DQA_ENABLE,
                MVM_GROUP_DATA_PATH,
                &dqa_payload,
                60,
            );
            if !ok {
                log_warn!("[IWL] STEP c=0x00 ok={}", ok as u8);
            }
            if self.fw_crashed {
                return;
            }
        }

        // 5. Thêm Auxiliary Station + SCD_QUEUE_CFG (ADD_STA = 0x18, SCD_CFG = 0x1D)
        let ok = self.ensure_aux_sta_ready();
        if !ok {
            log_warn!("[IWL] STEP c=0x18/0x1D ok={}", ok as u8);
        }
        if self.fw_crashed {
            return;
        }

        // 6. Cấu hình CT-Kill (0x04), Power Table (0x77), MCC (0xC8)
        //    (LTR_CONFIG (0xEE) bỏ qua — chỉ cần thiết khi PCIe LTR bật, không bắt buộc cho quét/kết nối Wi-Fi.)
        //    (trước PHY_CONTEXT để firmware có bối cảnh regulatory khi khởi tạo ngữ cảnh PHY)
        if self.fw_crashed {
            return;
        }
        if self.has_capa(IWL_CAPA_CT_KILL_BY_FW) {
            let ok = self.send_temp_report_ths_cmd();
            if !ok {
                log_warn!("[IWL] STEP c=0x04 ok={}", ok as u8);
            }
            if self.fw_crashed {
                return;
            }
        }
        let ok = self.send_power_table_cmd();
        if !ok {
            log_warn!("[IWL] STEP c=0x77 ok={}", ok as u8);
        }
        if self.fw_crashed {
            return;
        }
        if self.has_capa(IWL_CAPA_LAR_SUPPORT) {
            let ok = self.send_update_mcc_cmd(*b"ZZ");
            if !ok {
                log_warn!("[IWL] STEP c=0xC8 ok={}", ok as u8);
            }
            if self.fw_crashed {
                return;
            }
        }

        // 7. Nạp cấu hình quét UMAC (`SCAN_CFG_CMD`) và phát ngay lượt quét 2.4G + 5G đầu tiên
        if self.umac_scan_supported {
            // Smart-FIFO IWM_SF_INIT_OFF (3) trước khi mở radio quét, khớp iwm_init_hw.
            let _ = self.send_sf_config(3, false);
            if self.fw_crashed {
                return;
            }
            self.configure_umac_scan();
            if self.fw_crashed {
                return;
            }
            let _ = self.trigger_umac_scan();
        }
    }

    fn enable_dqa_or_legacy_txq(&mut self, sta_id: u8, qid: usize, fifo: u8, tid: u8) -> bool {
        if self.dqa_mode {
            let wptr = if qid == DQA_CLIENT_QUEUE_ID {
                self.client_tx_write_idx as u32
            } else {
                self.aux_tx_write_idx as u32
            };
            self.write_targ_wrptr(qid, wptr);
            // struct iwm_scd_txq_cfg_cmd (12 byte)
            let cfg: [u8; 12] = [
                0, // token
                sta_id,
                tid,
                qid as u8,
                1, // enable = 1
                0, // aggregate = 0
                fifo,
                64, // window = IWM_FRAME_LIMIT (64)
                0,
                0, // ssn = 0
                0,
                0,
            ];
            let ok = self.send_host_cmd_sync(MVM_CMD_SCD_QUEUE_CFG, 0, &cfg, 60);
            if ok && self.grab_nic_access() {
                let q = qid as u32;
                let en_ctrl = self.read_prph_no_grab(SCD_EN_CTRL);
                self.write_prph_no_grab(SCD_EN_CTRL, en_ctrl | (1 << q));
                let int_mask = self.read_prph_no_grab(SCD_INTERRUPT_MASK);
                self.write_prph_no_grab(SCD_INTERRUPT_MASK, int_mask | (1 << q));
                self.release_nic_access();
            }
            ok
        } else if self.grab_nic_access() {
            let prph_scd = self.read_prph_no_grab(SCD_SRAM_BASE_ADDR);
            let scd_base = if self.scd_base_addr != 0 {
                self.scd_base_addr
            } else {
                prph_scd
            };
            let q = qid as u32;
            self.w32(HBUS_TARG_WRPTR, q << 8);
            self.write_prph_no_grab(SCD_QUEUE_STATUS_BITS_BASE + q * 4, 1 << 19);
            self.write_prph_no_grab(SCD_QUEUE_RDPTR_BASE + q * 4, 0);
            let q_ctx_off = scd_base + SCD_CONTEXT_MEM_LOWER_BOUND + q * 8;
            self.write_sram_u32_no_grab(q_ctx_off, 0);
            self.write_sram_u32_no_grab(q_ctx_off + 4, (64 << 0) | (64 << 16));
            self.write_prph_no_grab(
                SCD_QUEUE_STATUS_BITS_BASE + q * 4,
                (1 << 3) | ((fifo as u32) << 0) | (1 << 4) | 0x017F_0000,
            );
            let en_ctrl = self.read_prph_no_grab(SCD_EN_CTRL);
            self.write_prph_no_grab(SCD_EN_CTRL, en_ctrl | (1 << q));
            self.release_nic_access();
            true
        } else {
            false
        }
    }

    fn ensure_aux_sta_ready(&mut self) -> bool {
        // Khớp if_iwm.c iwm_add_aux_sta: cấu hình SCD_QUEUE_CFG trước, sau đó mới ADD_STA.
        let mut ok = true;
        if !self.aux_txq_enabled {
            ok = self.enable_dqa_or_legacy_txq(AUX_BCAST_STA_ID, DQA_AUX_QUEUE_ID, TX_FIFO_MCAST, 8);
            if !ok {
                log_warn!("[IWL] STEP c=0x1D ok=0");
            }
            self.aux_txq_enabled = true;
        }
        if !self.aux_sta_added {
            let ok_sta = self.send_add_sta_v10(
                AUX_BCAST_STA_ID,
                MAC_INDEX_AUX,
                [0; 6],
                false,
                STA_TYPE_AUX_ACTIVITY,
                0,
                1u32 << DQA_AUX_QUEUE_ID,
            );
            if !ok_sta {
                log_warn!("[IWL] STEP c=0x18 ok=0");
            }
            ok = ok && ok_sta;
            self.aux_sta_added = true;
        }
        ok
    }

    fn ensure_client_txq_ready(&mut self) {
        if !self.client_txq_enabled {
            let qid = if self.dqa_mode {
                DQA_CLIENT_QUEUE_ID
            } else {
                DQA_AUX_QUEUE_ID
            };
            if self.enable_dqa_or_legacy_txq(AP_STA_ID, qid, TX_FIFO_BE, 8) {
                self.client_txq_enabled = true;
            } else {
                log_warn!("[IWL] STEP client_txq c=0x1D ok=0");
            }
        }
    }

    /// Cấu hình bảng tham số quét UMAC (`IWM_SCAN_CFG_CMD = 0x0C`, `IWM_LONG_GROUP = 0x01`, `36 + n_scan_channels` byte).
    fn configure_umac_scan(&mut self) {
        let max_ch = (self.n_scan_channels as usize).clamp(1, 64);
        let avail = self.valid_channel_count.clamp(1, self.valid_channels.len());
        let nchan = avail.min(max_ch);
        let real_cmd_size = 36 + max_ch;
        let stage_ptr = (self.ctrl_virt + OFF_CMD_STAGE as u64) as *mut u8;

        let flags: u32 = (1 << 0)  // SCAN_CONFIG_FLAG_ACTIVATE
            | (1 << 3)             // SCAN_CONFIG_FLAG_ALLOW_CHUB_REQS
            | (1 << 8)             // SCAN_CONFIG_FLAG_SET_TX_CHAINS
            | (1 << 9)             // SCAN_CONFIG_FLAG_SET_RX_CHAINS
            | (1 << 10)            // SCAN_CONFIG_FLAG_SET_AUX_STA_ID
            | (1 << 11)            // SCAN_CONFIG_FLAG_SET_ALL_TIMES
            | (1 << 13)            // SCAN_CONFIG_FLAG_SET_CHANNEL_FLAGS
            | (1 << 14)            // SCAN_CONFIG_FLAG_SET_LEGACY_RATES
            | (1 << 15)            // SCAN_CONFIG_FLAG_SET_MAC_ADDR
            | (1 << 17)            // SCAN_CONFIG_FLAG_CLEAR_FRAGMENTED
            | ((nchan as u32) << 26);
        let basic_and_supp_rates: u32 = 0x0FFF | (0x0FFF << 16);

        unsafe {
            write_bytes(stage_ptr, 0, real_cmd_size);
        }
        let cfg = unsafe { core::slice::from_raw_parts_mut(stage_ptr, real_cmd_size) };
        cfg[0..4].copy_from_slice(&flags.to_le_bytes());
        cfg[4..8].copy_from_slice(&(self.valid_tx_ant() as u32).to_le_bytes());
        cfg[8..12].copy_from_slice(&(self.valid_rx_ant() as u32).to_le_bytes());
        cfg[12..16].copy_from_slice(&basic_and_supp_rates.to_le_bytes());
        cfg[24] = 10; // dwell_active
        cfg[25] = 110; // dwell_passive
        cfg[26] = 44; // dwell_fragmented
        cfg[27] = 90; // dwell_extended
        cfg[28..34].copy_from_slice(&self.mac);
        cfg[34] = AUX_BCAST_STA_ID;
        cfg[35] = 0;
        for i in 0..nchan {
            cfg[36 + i] = self.valid_channels[i];
        }

        let slice = unsafe { core::slice::from_raw_parts(stage_ptr as *const u8, real_cmd_size) };
        let ok = self.send_host_cmd_sync(MVM_CMD_SCAN_CFG, MVM_GROUP_LONG, slice, 100);
        if !ok {
            log_warn!("[IWL] STEP c=0x0C ok=0");
        }
        serial_println!("[IWLWIFI] Configured UMAC scan ({} channels) ok={}", nchan, ok);
    }

    fn abort_umac_scan_if_active(&mut self) {
        if !self.umac_scan_active {
            return;
        }
        let abort_cmd = [0u8; 8]; // struct iwm_umac_scan_abort: [uid = 0, flags = 0]
        let _ = self.send_host_cmd_sync(MVM_CMD_SCAN_ABORT_UMAC, MVM_GROUP_LONG, &abort_cmd, 60);
        self.umac_scan_active = false;
    }

    /// Phát lệnh quét phần cứng UMAC toàn dải 2.4 GHz & 5 GHz (`IWM_SCAN_REQ_UMAC = 0x0D`, `IWM_LONG_GROUP = 0x01`).
    fn trigger_umac_scan(&mut self) -> Result<(), NetError> {
        // Firmware đã crash SW_ERR/HW_ERR: không gửi thêm lệnh quét nào, không tràn log.
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }
        self.abort_umac_scan_if_active();
        self.ensure_aux_sta_ready();

        let adwell_v2 = self.has_api(IWL_API_ADAPTIVE_DWELL_V2);
        let adwell = self.has_api(IWL_API_ADAPTIVE_DWELL);
        let ext_chan = self.has_api(IWL_API_SCAN_EXT_CHAN_VER);

        let base_size = if adwell_v2 {
            52usize // IWM_SCAN_REQ_UMAC_SIZE_V8
        } else if adwell {
            48usize // IWM_SCAN_REQ_UMAC_SIZE_V7 (iwlwifi-8265-36.ucode)
        } else {
            36usize // IWM_SCAN_REQ_UMAC_SIZE_V1
        };
        let preq_hdr_size = if ext_chan { 20usize } else { 16usize };
        let max_ch = (self.n_scan_channels as usize).clamp(1, 64);
        let nchan = self.valid_channel_count.clamp(1, self.valid_channels.len()).min(max_ch);
        let sched_bytes = 12usize;
        let tail_size = sched_bytes + preq_hdr_size + 512 + 20 * 34;
        let tail_off = base_size + max_ch * 8;
        let req_len = tail_off + tail_size;
        if 8 + req_len > CMD_SLOT_SIZE {
            return Err(NetError::InvalidFrame);
        }

        let stage_ptr = (self.ctrl_virt + OFF_CMD_STAGE as u64) as *mut u8;
        unsafe {
            write_bytes(stage_ptr, 0, req_len);
        }
        let req = unsafe { core::slice::from_raw_parts_mut(stage_ptr, req_len) };

        // Header chung (0..16): [flags=0, uid=0, ooc_priority=HIGH(2), general_flags:u16, reserved=0, scan_start_mac_id=0]
        req[8..12].copy_from_slice(&2u32.to_le_bytes()); // IWM_SCAN_PRIORITY_HIGH = 2
        // Chỉ giữ PASS_ALL | ITER_COMPLETE, cộng ADAPTIVE_DWELL hoặc EXTENDED_DWELL.
        // Bỏ PASSIVE (1 << 3) để firmware tự quyết định active/passive theo bảng regulatory;
        // bỏ RRM_ENABLED (1 << 8) vì khung Probe Request chưa chèn đủ IE TPC Report.
        let mut gen_flags: u16 = (1 << 2) | (1 << 5); // PASS_ALL | ITER_COMPLETE
        if adwell {
            gen_flags |= 1 << 13; // ADAPTIVE_DWELL
        } else {
            gen_flags |= 1 << 10; // EXTENDED_DWELL
        }
        req[12..14].copy_from_slice(&gen_flags.to_le_bytes());

        if adwell_v2 {
            req[16] = 10;
            req[17] = 10;
            req[19] = 2;
            req[20] = 10;
            req[21] = 0x02; // ALLOW_CHNL_REORDER
            req[22..24].copy_from_slice(&300u16.to_le_bytes());
            req[40..44].copy_from_slice(&2u32.to_le_bytes());
            req[44] = 110;
            req[45] = 110;
            req[48] = 0;
            req[49] = nchan as u8;
        } else if adwell {
            // v7 (iwlwifi-8265-36.ucode): header 48 byte
            req[16] = 10; // active_dwell
            req[17] = 110; // passive_dwell
            req[18] = 44; // fragmented_dwell
            req[19] = 2; // adwell_default_n_aps
            req[20] = 10; // adwell_default_n_aps_social
            req[22..24].copy_from_slice(&300u16.to_le_bytes()); // adwell_max_budget = 300 TU
            req[40..44].copy_from_slice(&2u32.to_le_bytes()); // scan_priority = HIGH (2)
            req[44] = 0; // channel.flags
            req[45] = nchan as u8; // channel.count
        } else {
            req[16] = 90;
            req[17] = 10;
            req[18] = 110;
            req[19] = 44;
            req[28..32].copy_from_slice(&2u32.to_le_bytes());
            req[32] = 0;
            req[33] = nchan as u8;
        }

        // Bảng kênh `struct iwm_scan_channel_cfg_umac` (8 byte mỗi kênh)
        for i in 0..nchan {
            let coff = base_size + i * 8;
            req[coff + 4] = self.valid_channels[i];
            req[coff + 5] = 1; // iter_count = 1
        }

        // Phần đuôi `tail` (`schedule[0]`: interval=0, iter_count=1, reserved=0; sau đó là khung mẫu `Probe Request`)
        let tail_off = base_size + max_ch * 8;
        req[tail_off..tail_off + 2].copy_from_slice(&0u16.to_le_bytes()); // schedule[0].interval = 0
        req[tail_off + 2] = 1; // schedule[0].iter_count = 1
        req[tail_off + 3] = 0; // schedule[0].reserved = 0

        let preq_off = tail_off + sched_bytes;
        let frame_off = preq_off + preq_hdr_size;

        // 1) 802.11 Probe Request MAC header (24 byte) — firmware tự chèn SSID IE sau header
        req[frame_off] = 0x40; // Mgmt Probe Request
        req[frame_off + 1] = 0x00;
        req[frame_off + 4..frame_off + 10].fill(0xFF);
        req[frame_off + 10..frame_off + 16].copy_from_slice(&self.mac);
        req[frame_off + 16..frame_off + 22].fill(0xFF);
        let mut cursor = 24usize;

        // mac_header segment: offset = 0, len = 24
        req[preq_off..preq_off + 2].copy_from_slice(&0u16.to_le_bytes());
        req[preq_off + 2..preq_off + 4].copy_from_slice(&24u16.to_le_bytes());

        // 2) band_data[0] (2.4 GHz IEs: Supported Rates + Extended Rates + DS Params nếu có)
        let b2g_start = cursor;
        let ie_2g_rates: [u8; 16] = [
            1, 8, 0x82, 0x84, 0x8B, 0x96, 0x0C, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6C,
        ];
        req[frame_off + cursor..frame_off + cursor + ie_2g_rates.len()]
            .copy_from_slice(&ie_2g_rates);
        cursor += ie_2g_rates.len();
        // Tạm bỏ DS_PARAM_SET_IE ([3, 1, 0]) để khớp với việc tắt RRM_ENABLED.
        let b2g_len = cursor - b2g_start;
        req[preq_off + 4..preq_off + 6].copy_from_slice(&(b2g_start as u16).to_le_bytes());
        req[preq_off + 6..preq_off + 8].copy_from_slice(&(b2g_len as u16).to_le_bytes());

        // 3) band_data[1] (5 GHz IEs: Supported OFDM Rates)
        let b5g_start = cursor;
        let ie_5g_rates: [u8; 10] = [1, 8, 0x8C, 0x12, 0x98, 0x24, 0xB0, 0x48, 0x60, 0x6C];
        req[frame_off + cursor..frame_off + cursor + ie_5g_rates.len()]
            .copy_from_slice(&ie_5g_rates);
        cursor += ie_5g_rates.len();
        let b5g_len = cursor - b5g_start;
        req[preq_off + 8..preq_off + 10].copy_from_slice(&(b5g_start as u16).to_le_bytes());
        req[preq_off + 10..preq_off + 12].copy_from_slice(&(b5g_len as u16).to_le_bytes());

        // common_data segment: offset = cursor, len = 0
        let common_seg_off = if ext_chan { preq_off + 16 } else { preq_off + 12 };
        req[common_seg_off..common_seg_off + 2].copy_from_slice(&(cursor as u16).to_le_bytes());
        req[common_seg_off + 2..common_seg_off + 4].copy_from_slice(&0u16.to_le_bytes());

        let slice = unsafe { core::slice::from_raw_parts(stage_ptr as *const u8, req_len) };
        crate::net::wifi::UMAC_SCAN_CMD_SENT.fetch_add(1, Ordering::Relaxed);
        log_info!("[IWL] SCAN_REQ v={} len={} ch={} gfl=0x{:04x}",
            if adwell_v2 { 8 } else if adwell { 7 } else { 1 },
            req_len, nchan, gen_flags);
        log_info!("[IWL] SCAN_DBG v={} len={} ch={}/{} toff={} poff={}",
            if adwell_v2 { 8 } else if adwell { 7 } else { 1 },
            req_len, nchan, max_ch, tail_off, preq_off);
        log_info!("Wi-Fi: bắt đầu lệnh quét UMAC ({} kênh)", nchan);
        if !self.send_host_cmd_sync(MVM_CMD_SCAN_REQ_UMAC, MVM_GROUP_LONG, slice, 1000) {
            log_warn!("Wi-Fi: hết thời gian chính lệnh quét UMAC");
            serial_println!("[IWLWIFI] UMAC scan request rejected/timed out");
            return Err(NetError::Hardware(if self.cmd_timeouts > 0 {
                "Firmware Wi-Fi không phản hồi lệnh (hết thời gian)."
            } else {
                "Card Wi-Fi từ chối lệnh quét UMAC."
            }));
        }
        crate::net::wifi::UMAC_SCAN_CMD_OK.fetch_add(1, Ordering::Relaxed);
        self.umac_scan_active = true;
        serial_println!("[IWLWIFI] UMAC scan started across {} channels", nchan);
        Ok(())
    }

    fn enqueue_host_cmd(&mut self, cmd_id: u8, group_id: u8, payload: &[u8]) -> Option<u8> {
        let hdr_len = if group_id == 0 { 4 } else { 8 };
        if hdr_len + payload.len() > CMD_SLOT_SIZE {
            return None;
        }

        let idx = self.cmd_write_idx;
        let slot = (idx as usize) % CMD_POOL_COUNT;
        let cmd_virt = (self.ctrl_virt + (OFF_CMD_BUFS + slot * CMD_SLOT_SIZE) as u64) as *mut u8;
        let cmd_phys = self.ctrl_phys + (OFF_CMD_BUFS + slot * CMD_SLOT_SIZE) as u64;
        let total_len = hdr_len + payload.len();

        unsafe {
            if group_id == 0 {
                // struct iwm_cmd_header (4 byte): [code, flags=0, idx, qid]
                write_volatile(cmd_virt, cmd_id);
                write_volatile(cmd_virt.add(1), 0);
                write_volatile(cmd_virt.add(2), idx);
                write_volatile(cmd_virt.add(3), self.cmd_qid as u8);
            } else {
                // struct iwm_cmd_header_wide (8 byte): [opcode, group_id, idx, qid, len_lo, len_hi, 0, version=0]
                let plen = payload.len() as u16;
                write_volatile(cmd_virt, cmd_id);
                write_volatile(cmd_virt.add(1), group_id);
                write_volatile(cmd_virt.add(2), idx);
                write_volatile(cmd_virt.add(3), self.cmd_qid as u8);
                write_volatile(cmd_virt.add(4), (plen & 0xFF) as u8);
                write_volatile(cmd_virt.add(5), (plen >> 8) as u8);
                write_volatile(cmd_virt.add(6), 0);
                write_volatile(cmd_virt.add(7), 0);
            }
            copy_nonoverlapping(payload.as_ptr(), cmd_virt.add(hdr_len), payload.len());

            let tfd_ptr = ((self.ctrl_virt + OFF_CMD_TFDS as u64) as *mut IwlTfd).add(idx as usize);
            let mut tfd = IwlTfd::ZERO;
            tfd.num_tbs = 1;
            tfd.set_tb(0, cmd_phys, total_len as u16);
            write_volatile(tfd_ptr, tfd);
        }
        self.update_scd_bc_tbl(self.cmd_qid, idx, 0, 0);
        fence(Ordering::SeqCst);

        self.cmd_write_idx = self.cmd_write_idx.wrapping_add(1);
        self.write_targ_wrptr(self.cmd_qid, self.cmd_write_idx as u32);
        log_info!(
            "Wi-Fi: enqueue host cmd id=0x{:02x} grp=0x{:02x} idx={} qid={} wptr={} total_len={}",
            cmd_id, group_id, idx, self.cmd_qid, self.cmd_write_idx as u32, total_len
        );
        Some(idx)
    }

    fn send_host_cmd_async(&mut self, cmd_id: u8, group_id: u8, payload: &[u8]) {
        let _ = self.enqueue_host_cmd(cmd_id, group_id, payload);
    }

    fn send_host_cmd_sync(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        payload: &[u8],
        wait_ms: u32,
    ) -> bool {
        // Firmware đã crash SW_ERR/HW_ERR: không gửi thêm lệnh host nào, không tràn log.
        if self.fw_crashed {
            return false;
        }
        // Sau >= 3 timeout liên tiếp: không gửi thêm lệnh mới để tránh làm tràn log và crash thêm.
        if self.cmd_timeouts >= 3 {
            return false;
        }

        let Some(sent_idx) = self.enqueue_host_cmd(cmd_id, group_id, payload) else {
            return false;
        };

        let mut waited = 0u32;
        let mut rx_popped: u32 = 0;
        let mut fw_err_logged = false;
        while waited < wait_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX
                && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
                && !fw_err_logged
            {
                fw_err_logged = true;
                self.fw_crashed = true;
                log_warn!(
                    "[IWL] CRASH c=0x{:02x} g=0x{:02x} idx={} csr=0x{:08x}",
                    cmd_id,
                    group_id,
                    sent_idx,
                    csr_int
                );
                self.dump_fw_error_tables();
                self.ack_csr_ints();
                return false;
            }
            self.ack_csr_ints();

            while let Some((off, total_bytes)) = self.pop_next_rx_packet() {
                rx_popped = rx_popped.saturating_add(1);
                let pkt = unsafe {
                    core::slice::from_raw_parts((self.ctrl_virt + off as u64) as *const u8, total_bytes)
                };
                self.handle_common_notif(pkt);
                // Parse RX MPDU (Beacon/Probe Response) vào scan_queue ngay cả khi đang
                // chờ ACK của host command khác — tránh nuốt Beacon trong lúc đợi SCAN_REQ_UMAC.
                let _ = self.handle_rx_mpdu(pkt);

                let r_cmd = pkt[4];
                let r_flags = pkt[5];
                let r_idx = pkt[6];
                // Bit 7 cua byte qid co the duoc firmware dat (nhan voi hdr[7] & !0x80 o pop_next_rx_packet),
                // nen bo qua no khi so sanh voi cmd_qid cua host.
                let r_qid = pkt[7] & 0x7F;

                if r_cmd == MVM_CMD_NVM_ACCESS && (r_flags & 0x40) == 0 && total_bytes >= 16 {
                    // struct iwm_nvm_access_resp: [offset:2, length:2, type:2, status:2, data...]
                    let data_len = u16::from_le_bytes([pkt[10], pkt[11]]) as usize;
                    let sec_type = u16::from_le_bytes([pkt[12], pkt[13]]);
                    let status = u16::from_le_bytes([pkt[14], pkt[15]]);
                    if status == 0 && 16 + data_len <= total_bytes {
                        if sec_type == 11 && data_len >= 8 {
                            // MAC_OVERRIDE (11): IWM_MAC_ADDRESS_OVERRIDE_8000 = 1 u16 (+2 byte) -> pkt[18..24]
                            let cand = [pkt[18], pkt[19], pkt[20], pkt[21], pkt[22], pkt[23]];
                            let reserved = [0x02, 0xCC, 0xAA, 0xFF, 0xEE, 0x00];
                            if cand != [0; 6]
                                && cand != [0xFF; 6]
                                && cand != reserved
                                && (cand[0] & 1) == 0
                            {
                                self.mac = cand;
                            }
                        } else if sec_type == 3 && data_len >= 28 {
                            // REGULATORY (3): mảng u16 flags tương ứng 1:1 với IWM_NVM_CHANNELS_8000_LIST
                            let words = (data_len / 2).min(IWM_NVM_CHANNELS_8000_LIST.len());
                            let mut tmp = [0u8; 51];
                            let mut cnt = 0usize;
                            for i in 0..words {
                                let ch_flags =
                                    u16::from_le_bytes([pkt[16 + i * 2], pkt[17 + i * 2]]);
                                let ch = IWM_NVM_CHANNELS_8000_LIST[i];
                                if (ch_flags & 1) != 0 && UMAC_DUAL_BAND_CHANNELS.contains(&ch) {
                                    tmp[cnt] = ch;
                                    cnt += 1;
                                }
                            }
                            if cnt > 0 {
                                self.valid_channels = tmp;
                                self.valid_channel_count = cnt;
                                serial_println!(
                                    "[IWLWIFI] NVM regulatory valid channels: {}",
                                    cnt
                                );
                            }
                        }
                    }
                } else if r_cmd == MVM_CMD_MCC_UPDATE
                    && group_id == 0
                    && (r_flags & 0x40) == 0
                    && total_bytes >= 20
                {
                    // struct iwm_mcc_update_resp_v3 (hdr + 16 + n*4) hoặc v1 (hdr + 12 + n*4)
                    let resp_v3 = self.has_capa(IWL_CAPA_LAR_SUPPORT_V3);
                    let hdr_off = if resp_v3 { 8 + 12 } else { 8 + 8 };
                    let arr_off = hdr_off + 4;
                    if total_bytes >= arr_off {
                        let n_ch = u32::from_le_bytes([
                            pkt[hdr_off],
                            pkt[hdr_off + 1],
                            pkt[hdr_off + 2],
                            pkt[hdr_off + 3],
                        ]) as usize;
                        if arr_off + n_ch * 4 <= total_bytes {
                            let limit = n_ch.min(IWM_NVM_CHANNELS_8000_LIST.len());
                            let mut tmp = [0u8; 51];
                            let mut cnt = 0usize;
                            for i in 0..limit {
                                let entry = u32::from_le_bytes([
                                    pkt[arr_off + i * 4],
                                    pkt[arr_off + i * 4 + 1],
                                    pkt[arr_off + i * 4 + 2],
                                    pkt[arr_off + i * 4 + 3],
                                ]);
                                let ch = IWM_NVM_CHANNELS_8000_LIST[i];
                                if (entry & 1) != 0 && UMAC_DUAL_BAND_CHANNELS.contains(&ch) {
                                    tmp[cnt] = ch;
                                    cnt += 1;
                                }
                            }
                            if cnt > 0 {
                                self.valid_channels = tmp;
                                self.valid_channel_count = cnt;
                                log_info!(
                                    "[IWL] MCC_RESP len={} n_ch={} valid_ch={}",
                                    total_bytes,
                                    n_ch,
                                    self.valid_channel_count
                                );
                                serial_println!(
                                    "[IWLWIFI] LAR MCC valid channels updated: {}",
                                    cnt
                                );
                            }
                        }
                    }
                }

                // Gói RX khong phai thong bao RX_PHY (0xC0) / RX_MPDU (0xC1) va khong khoi cua
                // (qid, idx) lenh da gui: firmware co the tra phan hoi lech qid/idx.
                if self.cmd_timeouts <= 6
                    && r_cmd != MVM_REPLY_RX_PHY
                    && r_cmd != MVM_REPLY_RX_MPDU
                    && !(r_qid == (self.cmd_qid as u8) && r_idx == sent_idx)
                {
                    log_info!(
                        "[IWL] RX unexpected cmd=0x{:02x} flags=0x{:02x} idx={} qid={} len={}",
                        r_cmd,
                        r_flags,
                        r_idx,
                        pkt[7],
                        total_bytes
                    );
                }

                // Lệnh SCAN_REQ_UMAC có thể nhận lại thông báo quét (không trùng qid/idx lệnh host).
                if cmd_id == MVM_CMD_SCAN_REQ_UMAC && group_id == MVM_GROUP_LONG
                    && (r_flags & 0x40) == 0
                    && (r_cmd == MVM_CMD_SCAN_REQ_UMAC
                        || r_cmd == MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC
                        || r_cmd == MVM_NOTIF_SCAN_COMPLETE_UMAC)
                {
                    return true;
                }

                // Phản hồi của Host Command luôn trả về đúng `(qid == cmd_qid, idx == sent_idx)` (`iwm_cmd_done`)
                if r_qid == (self.cmd_qid as u8) && r_idx == sent_idx {
                    if (r_flags & 0x40) != 0 {
                        serial_println!(
                            "[IWLWIFI] Host cmd failed: grp=0x{:02x} cmd=0x{:02x} flags=0x{:02x}",
                            group_id,
                            cmd_id,
                            r_flags
                        );
                        log_warn!(
                            "[IWL] REJ c=0x{:02x} g=0x{:02x} fl=0x{:02x} len={}",
                            cmd_id,
                            group_id,
                            r_flags,
                            total_bytes
                        );
                        return false;
                    }
                    return true;
                }
            }

            delay_ms(2);
            waited += 2;
        }
        // Kiểm tra CSR_INT sau khi thoát vòng chờ — firmware có thể crash đúng khi hết thời gian,
        // trước khi driver tính là timeout và tăng cmd_timeouts.
        let csr_int = self.r32(CSR_INT);
        if csr_int != u32::MAX
            && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
        {
            self.fw_crashed = true;
            self.dump_fw_error_tables();
            self.ack_csr_ints();
            return false;
        }
        self.cmd_timeouts = self.cmd_timeouts.saturating_add(1);
        crate::net::wifi::HOST_CMD_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        serial_println!(
            "[IWLWIFI] Host cmd timeout: grp=0x{:02x} cmd=0x{:02x} sent_idx={} cur_write_idx={} cmd_timeouts={} CSR_INT=0x{:08x} FH_INT=0x{:08x} RBD_WPTR={} RBD_RDPTR={} rx_read={} rx_posted={} rx_popped={}",
            group_id, cmd_id, sent_idx, self.cmd_write_idx, self.cmd_timeouts,
            self.r32(CSR_INT), self.r32(CSR_FH_INT_STATUS),
            self.r32(FH_RSCSR_CHNL0_RBDCB_WPTR_REG),
            self.r32(FH_RSCSR_CHNL0_RDPTR_REG),
            self.rx_read_idx, self.rx_write_posted,
            rx_popped
        );
        log_warn!("Wi-Fi: hết thời gian chính lệnh host cmd=0x{:02x} grp=0x{:02x}", cmd_id, group_id);
        if self.cmd_timeouts <= 6 {
            log_warn!(
                "[IWL] TO c={} g={} idx={} pop={} r_idx={}",
                cmd_id,
                group_id,
                sent_idx,
                rx_popped,
                self.rx_read_idx
            );
            let csr_int = self.r32(CSR_INT);
            let fh_int = self.r32(CSR_FH_INT_STATUS);
            let rbd_wptr = self.r32(FH_RSCSR_CHNL0_RBDCB_WPTR_REG);
            let rbd_rdptr = self.r32(FH_RSCSR_CHNL0_RDPTR_REG);
            let stts_ptr =
                (self.ctrl_virt + OFF_RX_STATUS as u64) as *const RbStatus;
            let closed_rb_num = unsafe { read_volatile(stts_ptr).closed_rb_num };
            log_warn!(
                "[IWL] ST int={} fh={} w={} rd={} crb={}",
                csr_int,
                fh_int,
                rbd_wptr,
                rbd_rdptr,
                closed_rb_num
            );
            // Lần timeout đầu tiên: dump bảng lỗi firmware ngay cả khi CSR_INT == 0
            // (firmware có thể chết im lặng không bật lại SW_ERR) và tra cứu SCD/TX.
            if self.cmd_timeouts == 1 {
                self.dump_fw_error_tables();
                if self.grab_nic_access() {
                    let qid = self.cmd_qid as u32;
                    let scd_rdptr = self.read_prph_no_grab(SCD_QUEUE_RDPTR_BASE + qid * 4);
                    let scd_en_ctrl = self.read_prph_no_grab(SCD_EN_CTRL);
                    let scd_int_mask = self.read_prph_no_grab(SCD_INTERRUPT_MASK);
                    let scd_txfact = self.read_prph_no_grab(SCD_TXFACT);
                    let tssr = self.r32(FH_TSSR_TX_STATUS_REG);
                    let cbbc5 = self.r32(FH_MEM_CBBC_0_15_LOWER_BOUND + DQA_CLIENT_QUEUE_ID * 4);
                    let gp = self.r32(CSR_GP_CNTRL);
                    self.release_nic_access();
                    log_warn!(
                        "[IWL] SCD qid={} rdptr={} en_ctrl={} int_mask={}",
                        qid,
                        scd_rdptr,
                        scd_en_ctrl,
                        scd_int_mask
                    );
                    log_info!(
                        "[IWL] TX_DIAG txf={} tssr={} cbbc5={} gp={}",
                        scd_txfact,
                        tssr,
                        cbbc5,
                        gp
                    );
                }
            }
        }
        false
    }

    /// Gửi lệnh `IWM_PHY_CONTEXT_CMD (0x08)` chuẩn 36 byte (`struct iwm_phy_context_cmd`).
    fn send_phy_context_cmd(&mut self, ctxt_id: u32, action: u32, channel: u8) -> bool {
        let mut phy_ctxt = [0u8; 36];
        phy_ctxt[0..4].copy_from_slice(&ctxt_id.to_le_bytes()); // id_and_color
        phy_ctxt[4..8].copy_from_slice(&action.to_le_bytes());
        phy_ctxt[8..12].copy_from_slice(&0u32.to_le_bytes()); // apply_time = 0
        phy_ctxt[12..16].copy_from_slice(&0u32.to_le_bytes()); // tx_param_color = 0
        phy_ctxt[16] = if channel <= 14 { 1 } else { 0 }; // IWM_PHY_BAND_24 = 1, IWM_PHY_BAND_5 = 0
        phy_ctxt[17] = channel;
        phy_ctxt[18] = 0; // IWM_PHY_VHT_CHANNEL_MODE20 = 0
        phy_ctxt[19] = 0; // IWM_PHY_VHT_CTRL_POS_1_BELOW = 0
        let txchain: u32 = self.valid_tx_ant() as u32;
        let rxchain: u32 = ((self.valid_rx_ant() as u32) << 1) | (1 << 10) | (1 << 12);
        phy_ctxt[20..24].copy_from_slice(&txchain.to_le_bytes());
        phy_ctxt[24..28].copy_from_slice(&rxchain.to_le_bytes());
        phy_ctxt[28..32].copy_from_slice(&0u32.to_le_bytes());
        phy_ctxt[32..36].copy_from_slice(&0u32.to_le_bytes());
        log_info!(
            "[IWL] PHY_CTXT ctxt={} act={} ch={} txchain=0x{:08x} rxchain=0x{:08x} len={}",
            ctxt_id,
            action,
            channel,
            txchain,
            rxchain,
            phy_ctxt.len()
        );
        self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, 0, &phy_ctxt, 40)
    }

    fn program_radio_channel(&mut self, channel: u8) -> Result<(), NetError> {
        let Some(_freq) = channel_to_freq_mhz(channel) else {
            return Err(NetError::InvalidFrame);
        };
        self.active_channel = channel;

        if FORCE_SOFT_SCAN && SKIP_PHY_CTXT_IN_SOFT_SCAN {
            // Bỏ qua PHY_CONTEXT_CMD khi đang kiểm tra quét mềm.
            self.phy_ctxt_added = true;
        } else {
            let action = if self.phy_ctxt_added {
                FW_CTXT_ACTION_MODIFY
            } else {
                FW_CTXT_ACTION_ADD
            };
            self.phy_ctxt_added = self.send_phy_context_cmd(0, action, channel);
            if !self.phy_ctxt_added || self.fw_crashed {
                return Err(NetError::LinkDown);
            }
        }

        self.update_mac_context(false, 0);

        if !self.binding_added && !self.fw_crashed {
            // struct iwm_binding_cmd (MAX_MACS_IN_BINDING = 3, 28 byte):
            //   bind[0..4]  = id_and_color = 0
            //   bind[4..8]  = action = FW_CTXT_ACTION_ADD
            //   bind[8..12] = macs[0] = 0
            //   bind[12..16] = macs[1] = 0xFFFF_FFFF
            //   bind[16..20] = macs[2] = 0xFFFF_FFFF
            //   bind[20..24] = phy = 0
            //   bind[24..28] = lmac_id
            let mut bind = [0u8; 28];
            bind[0..4].copy_from_slice(&0u32.to_le_bytes());
            bind[4..8].copy_from_slice(&FW_CTXT_ACTION_ADD.to_le_bytes());
            bind[8..12].copy_from_slice(&0u32.to_le_bytes()); // macs[0] = 0
            for k in 1..3 {
                bind[8 + k * 4..12 + k * 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            }
            bind[20..24].copy_from_slice(&0u32.to_le_bytes()); // phy = 0
            let lmac_id: u32 = if channel > 14 && self.has_capa(IWL_CAPA_CDB_SUPPORT) {
                1
            } else {
                0
            };
            bind[24..28].copy_from_slice(&lmac_id.to_le_bytes());
            let bind_len = if self.has_capa(IWL_CAPA_BINDING_CDB_SUPPORT) {
                28
            } else {
                24
            };
            self.binding_added = self.send_host_cmd_sync(MVM_CMD_BINDING_CONTEXT, 0, &bind[..bind_len], 40);
        }

        self.ensure_aux_sta_ready();
        Ok(())
    }

    /// Gửi `IWM_MAC_CONTEXT_CMD (0x28)` chuẩn 148 byte (`sizeof(struct iwm_mac_ctx_cmd)`).
    fn update_mac_context(&mut self, is_assoc: bool, aid: u16) {
        let mut mc = [0u8; 148];
        let action = if self.mac_ctxt_added {
            FW_CTXT_ACTION_MODIFY
        } else {
            FW_CTXT_ACTION_ADD
        };
        mc[0..4].copy_from_slice(&0u32.to_le_bytes()); // id_and_color = 0
        mc[4..8].copy_from_slice(&action.to_le_bytes());
        mc[8..12].copy_from_slice(&5u32.to_le_bytes()); // IWM_FW_MAC_TYPE_BSS_STA = 5
        mc[12..16].copy_from_slice(&0u32.to_le_bytes()); // tsf_id = 0
        mc[16..22].copy_from_slice(&self.mac);
        let bssid = if self.active_bssid == [0; 6] {
            [0xFF; 6]
        } else {
            self.active_bssid
        };
        mc[24..30].copy_from_slice(&bssid);
        let cck_rates: u32 = if self.active_channel <= 14 { 0x0F } else { 0 };
        mc[32..36].copy_from_slice(&cck_rates.to_le_bytes());
        mc[36..40].copy_from_slice(&0xFFu32.to_le_bytes());
        if self.active_channel <= 14 {
            mc[48..52].copy_from_slice(&(1u32 << 0).to_le_bytes()); // short_slot
        }
        let mut filter_flags: u32 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 6); // ACCEPT_GRP | DIS_DECRYPT | DIS_GRP_DECRYPT | IN_BEACON
        mc[52..56].copy_from_slice(&filter_flags.to_le_bytes());

        // EDCA mặc định cho 4 hàng đợi AC (`ac[0..4]` tại byte `60..92`, 8 byte mỗi AC)
        let edca_defaults: [(u16, u16, u8, u16); 4] = [
            (15, 1023, 7, 0),   // BK (fifo 0)
            (15, 1023, 3, 0),   // BE (fifo 1)
            (7, 15, 2, 3008),   // VI (fifo 2)
            (3, 7, 2, 1504),    // VO (fifo 3)
        ];
        for (txf, &(cw_min, cw_max, aifsn, txop)) in edca_defaults.iter().enumerate() {
            let off = 60 + txf * 8;
            mc[off..off + 2].copy_from_slice(&cw_min.to_le_bytes());
            mc[off + 2..off + 4].copy_from_slice(&cw_max.to_le_bytes());
            mc[off + 4] = aifsn;
            mc[off + 5] = 1u8 << txf;
            mc[off + 6..off + 8].copy_from_slice(&txop.to_le_bytes());
        }

        // struct iwm_mac_data_sta bắt đầu tại offset 100!
        // Giữ mc[100..104] = 0 (is_assoc = 0) cho đến khi dtim_tsf/dtim_time đồng bộ từ Beacon,
        // tránh LMAC assert 0x3520 khi is_assoc = 1 nhưng dtim_tsf = 0.
        // LƯU Ý: is_assoc đang bị ép về 0 ngay cả sau on_associated(). Nếu AP không trả lời
        // Msg 3/4 (Deauth reason=15), có thể do firmware chưa đánh trạm là "associated"
        // và lọc bỏ khung Data/EAPOL đến. Xem log TX_RESP/TX_DATA ở trên để đối chiếu.
        mc[100..104].copy_from_slice(&0u32.to_le_bytes());
        if is_assoc {
            log_info!(
                "[IWL] MAC_CTXT is_assoc=1 (on_associated) nhưng ép mc[100..104]=0, aid={}",
                aid
            );
        }

        let _ = self.send_host_cmd_sync(MVM_CMD_MAC_CONTEXT, 0, &mc, 40);
        self.mac_ctxt_added = true;
    }

    /// Gửi `IWM_ADD_STA (0x18)` chuẩn `ADD_STA_CMD_API_S_VER_10` (48 byte) hoặc `v7` (40 byte).
    #[allow(clippy::too_many_arguments)]
    fn send_add_sta_v10(
        &mut self,
        sta_id: u8,
        mac_id_n_color: u32,
        addr: [u8; 6],
        modify: bool,
        station_type: u8,
        assoc_id: u16,
        tfd_queue_msk: u32,
    ) -> bool {
        let mut cmd = [0u8; 48];
        cmd[0] = if modify { 1 } else { 0 };
        cmd[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes()); // tid_disable_tx = 0xFFFF (tắt A-MPDU)
        cmd[4..8].copy_from_slice(&mac_id_n_color.to_le_bytes());
        if !modify {
            cmd[8..14].copy_from_slice(&addr);
        }
        cmd[16] = sta_id;
        if self.has_api(IWL_API_STA_TYPE) {
            // struct iwl_mvm_add_sta_cmd (ADD_STA_CMD_API_S_VER_10, 48 byte):
            //   cmd[0..1] = mode, cmd[2..4] = tid_disable_tx, cmd[4..8] = mac_id_n_color,
            //   cmd[8..14] = addr, cmd[16] = sta_id, cmd[34] = station_type,
            //   cmd[35] = sleep_state_flags (=0), cmd[36..38] = assoc_id,
            //   cmd[38..40] = beamform_flags (=0), cmd[40..44] = tfd_queue_msk,
            //   cmd[44..48] = rx_ba_window + sp_type + reserved (=0).
            cmd[34] = station_type;
            cmd[36..38].copy_from_slice(&(assoc_id & 0x3FFF).to_le_bytes());
            cmd[40..44].copy_from_slice(&tfd_queue_msk.to_le_bytes());
            self.send_host_cmd_sync(MVM_CMD_ADD_STA, 0, &cmd[..48], 40)
        } else {
            // struct iwm_add_sta_cmd_v7 (40 byte)
            cmd[36..40].copy_from_slice(&tfd_queue_msk.to_le_bytes());
            self.send_host_cmd_sync(MVM_CMD_ADD_STA, 0, &cmd[..40], 40)
        }
    }

    /// Bảo vệ phiên Auth / Assoc / WPA2 EAPOL bằng `IWM_TIME_EVENT_CMD (0x29)` chuẩn 36 byte (`iwm_protect_session`).
    fn send_session_time_event(&mut self) {
        let mut te = [0u8; 36];
        te[0..4].copy_from_slice(&0u32.to_le_bytes()); // id_and_color = 0
        te[4..8].copy_from_slice(&FW_CTXT_ACTION_ADD.to_le_bytes());
        te[8..12].copy_from_slice(&0u32.to_le_bytes()); // IWM_TE_BSS_STA_AGGRESSIVE_ASSOC = 0
        te[12..16].copy_from_slice(&0u32.to_le_bytes()); // apply_time = 0
        te[16..20].copy_from_slice(&50u32.to_le_bytes()); // max_delay = 50 TU
        te[20..24].copy_from_slice(&0u32.to_le_bytes()); // depends_on = 0
        te[24..28].copy_from_slice(&1u32.to_le_bytes()); // interval = 1
        te[28..32].copy_from_slice(&2000u32.to_le_bytes()); // duration = 2000 TU (~2 giây)
        te[32] = 1; // repeat = 1
        te[33] = 0; // max_frags = IWM_TE_V2_FRAG_NONE
        let policy: u16 = (1 << 0) | (1 << 1) | (1 << 11); // HOST_START | HOST_END | START_IMMEDIATELY
        te[34..36].copy_from_slice(&policy.to_le_bytes());
        let _ = self.send_host_cmd_sync(MVM_CMD_TIME_EVENT, 0, &te, 40);
    }

    /// Cấp 100% hạn ngạch thời gian vô tuyến (`IWM_MAX_QUOTA = 128`) cho Binding 0 sau khi Associated (`iwm_update_quotas`).
    fn send_active_time_quota(&mut self) {
        if self.has_api(IWL_API_QUOTA_LOW_LATENCY) {
            // struct iwm_time_quota_cmd (4 * 16 = 64 byte)
            let mut q = [0u8; 64];
            q[0..4].copy_from_slice(&0u32.to_le_bytes()); // binding 0
            q[4..8].copy_from_slice(&128u32.to_le_bytes()); // IWM_MAX_QUOTA = 128
            for i in 1..4usize {
                let off = i * 16;
                q[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            }
            let _ = self.send_host_cmd_sync(MVM_CMD_TIME_QUOTA, 0, &q, 40);
        } else {
            // struct iwm_time_quota_cmd_v1 (4 * 12 = 48 byte)
            let mut q = [0u8; 48];
            q[0..4].copy_from_slice(&0u32.to_le_bytes());
            q[4..8].copy_from_slice(&128u32.to_le_bytes());
            for i in 1..4usize {
                let off = i * 12;
                q[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            }
            let _ = self.send_host_cmd_sync(MVM_CMD_TIME_QUOTA, 0, &q, 40);
        }
    }

    fn send_allow_mcast(&mut self) {
        // struct iwm_mcast_filter_cmd (12 byte): [filter_own=1, port_id=0, count=0, pass_all=1, bssid[6], reserved[2]]
        let mut cmd = [0u8; 12];
        cmd[0] = 1;
        cmd[3] = 1;
        cmd[4..10].copy_from_slice(&self.active_bssid);
        let _ = self.send_host_cmd_sync(MVM_CMD_MCAST_FILTER, 0, &cmd, 40);
    }

    fn apply_parsed_capabilities(&mut self, parsed: &ParsedIwlFirmware) {
        let ver_bytes = parsed.version_str().as_bytes();
        let copy_ver = ver_bytes.len().min(self.fw_version.len());
        self.fw_version[..copy_ver].copy_from_slice(&ver_bytes[..copy_ver]);
        self.fw_version_len = copy_ver;
        self.phy_sku = parsed.phy_sku;
        self.dw_bc_table = (parsed.flags & TLV_FLAGS_DW_BC_TABLE) != 0;
        self.dqa_mode = parsed.dqa_supported;
        self.umac_scan_supported = parsed.has_capa(IWL_CAPA_UMAC_SCAN) && !FORCE_SOFT_SCAN;
        self.n_scan_channels = parsed.n_scan_channels;
        self.api_flags = parsed.api_flags;
        self.capa_flags = parsed.capa_flags;
        self.cmd_qid = if parsed.dqa_supported {
            DQA_CMD_QUEUE_ID
        } else {
            LEGACY_CMD_QUEUE_ID
        };
    }

    pub fn boot_ucode(&mut self, image: &[u8]) -> Result<(), &'static str> {
        let gp_cntrl = self.r32(CSR_GP_CNTRL);
        self.rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;
        if self.rf_kill_blocked {
            self.stage = IwlBringupStage::RfKillBlocked;
            return Err("Công tắc phần cứng RF-Kill (Chế độ máy bay) trên laptop đang khóa Wi-Fi.");
        }
        if self.family.dma_gen() != IntelDmaGen::Gen1Fh || self.ctrl_virt == 0 {
            self.stage = IwlBringupStage::Gen2TfhPending;
            return Err("Card Wi-Fi thuộc thế hệ Gen 2 TFH (chưa bật bộ nạp Gen 2).");
        }

        let parsed =
            parse_iwl_ucode(image).map_err(|_| "Tệp firmware .ucode không đúng định dạng IWL TLV.")?;
        self.apply_parsed_capabilities(&parsed);
        log_info!(
            "[IWL] CAL_TRIG if={} ie={} rf={} re={} rev={}",
            parsed.init_calib_flow,
            parsed.init_calib_event,
            parsed.rt_calib_flow,
            parsed.rt_calib_event,
            self.hw_rev
        );

        serial_println!(
            "[IWLWIFI] Booting {} ucode=\"{}\" cpus={} dqa={} umac_scan={} scan_ch={} cmd_qid={} rt_secs={} init_secs={}",
            self.family.label(),
            parsed.version_str(),
            parsed.num_cpus,
            self.dqa_mode,
            self.umac_scan_supported,
            self.n_scan_channels,
            self.cmd_qid,
            parsed.rt_img.count,
            parsed.init_img.count
        );

        // Pha 1: Nạp ảnh hiệu chuẩn INIT -> UMAC paging -> đọc NVM MAC -> thu bảng hiệu chuẩn PHY_DB
        if !parsed.init_img.is_empty() {
            serial_println!("[IWLWIFI] Pha1: stop_master_and_reset");
            self.stop_master_and_reset();
            serial_println!("[IWLWIFI] Pha1: apm_init");
            self.apm_init()?;
            serial_println!("[IWLWIFI] Pha1: apm_init OK");
            self.try_read_wfmp_mac();
            serial_println!("[IWLWIFI] Pha1: init_rx_and_tx_queues");
            self.init_rx_and_tx_queues()?;
            serial_println!("[IWLWIFI] Pha1: init_rx_and_tx_queues OK");
            serial_println!("[IWLWIFI] Pha1: upload_and_start_image INIT");
            if self.upload_and_start_image(image, &parsed.init_img).is_ok()
                && self.wait_for_alive(1200).is_ok()
                && self.post_alive_init_scheduler().is_ok()
            {
                serial_println!("[IWLWIFI] Pha1: INIT+ALIVE+scheduler OK");
                self.setup_umac_dram_paging(image, &parsed.init_img);
                self.read_nvm_mac_override();
                self.run_init_calibration(parsed.init_calib_flow, parsed.init_calib_event);
                serial_println!("[IWLWIFI] Pha1: calibration done");
            } else {
                serial_println!("[IWLWIFI] Pha1: INIT+ALIVE+scheduler FAIL");
            }
        }

        // Pha 2: Nạp ảnh vận hành chính Runtime (`RT`)
        serial_println!("[IWLWIFI] Pha2: stop_master_and_reset");
        self.stop_master_and_reset();
        serial_println!("[IWLWIFI] Pha2: apm_init");
        self.apm_init().map_err(|e| {
            self.stage = IwlBringupStage::FirmwareLoadFailed(e);
            serial_println!("[IWLWIFI] Pha2: apm_init FAIL: {}", e);
            e
        })?;
        serial_println!("[IWLWIFI] Pha2: apm_init OK");
        serial_println!("[IWLWIFI] Pha2: init_rx_and_tx_queues");
        self.init_rx_and_tx_queues().map_err(|e| {
            self.stage = IwlBringupStage::FirmwareLoadFailed(e);
            serial_println!("[IWLWIFI] Pha2: init_rx_and_tx_queues FAIL: {}", e);
            e
        })?;
        serial_println!("[IWLWIFI] Pha2: init_rx_and_tx_queues OK");
        serial_println!("[IWLWIFI] Pha2: upload_and_start_image RT");
        self.upload_and_start_image(image, &parsed.rt_img)
            .map_err(|e| {
                self.stage = IwlBringupStage::FirmwareLoadFailed(e);
                serial_println!("[IWLWIFI] Pha2: upload_and_start_image RT FAIL: {}", e);
                e
            })?;
        serial_println!("[IWLWIFI] Pha2: upload_and_start_image RT OK");
        serial_println!("[IWLWIFI] Pha2: wait_for_alive RT");
        self.wait_for_alive(1500).map_err(|e| {
            self.stage = IwlBringupStage::FirmwareLoadFailed(e);
            serial_println!("[IWLWIFI] Pha2: wait_for_alive RT FAIL: {}", e);
            e
        })?;
        serial_println!("[IWLWIFI] Pha2: wait_for_alive RT OK");
        serial_println!("[IWLWIFI] Pha2: post_alive_init_scheduler");
        self.post_alive_init_scheduler().map_err(|e| {
            self.stage = IwlBringupStage::FirmwareLoadFailed(e);
            serial_println!("[IWLWIFI] Pha2: post_alive_init_scheduler FAIL: {}", e);
            e
        })?;
        serial_println!("[IWLWIFI] Pha2: post_alive_init_scheduler OK");
        log_info!(
            "[IWL] SCH dqa={} qid={} scd=0x{:08x} umac_scan={} n_ch={}",
            self.dqa_mode as u32,
            self.cmd_qid,
            self.scd_base_addr,
            self.umac_scan_supported as u32,
            self.n_scan_channels
        );
        self.stage = IwlBringupStage::FirmwareAlive;
        self.setup_umac_dram_paging(image, &parsed.rt_img);
        self.init_runtime_mvm_pipeline(parsed.rt_calib_flow, parsed.rt_calib_event);
        serial_println!("[IWLWIFI] Pha2: FirmwareAlive reached");

        serial_println!(
            "[IWLWIFI] {} ALIVE! fw=\"{}\" MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.family.label(),
            self.fw_version_str(),
            self.mac[0],
            self.mac[1],
            self.mac[2],
            self.mac[3],
            self.mac[4],
            self.mac[5]
        );
        Ok(())
    }

    pub fn load_and_boot_from_vfs(
        &mut self,
        vfs: &mut crate::vfs::Vfs,
    ) -> Result<&'static str, &'static str> {
        if self.stage == IwlBringupStage::FirmwareAlive {
            return Ok(self.loaded_fw_name);
        }
        let gp_cntrl = self.r32(CSR_GP_CNTRL);
        self.rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;
        if self.rf_kill_blocked {
            self.stage = IwlBringupStage::RfKillBlocked;
            return Err("Công tắc phần cứng RF-Kill (Chế độ máy bay) đang khóa Wi-Fi.");
        }
        if self.family.dma_gen() != IntelDmaGen::Gen1Fh || self.ctrl_virt == 0 {
            self.stage = IwlBringupStage::Gen2TfhPending;
            return Err("Card Wi-Fi thuộc thế hệ Gen 2 TFH (chưa bật bộ nạp Gen 2).");
        }

        let candidates = self.family.firmware_candidates();

        if let Some((bundled_name, bundled_blob)) = lookup_bundled_firmware(candidates) {
            self.boot_ucode(bundled_blob)?;
            self.loaded_fw_name = bundled_name;
            return Ok(bundled_name);
        }

        if self.fw_virt == 0 {
            return Err("Chưa tìm thấy tệp firmware .ucode trong /firmware/wifi.");
        }

        let (loaded_len, matched_idx) = {
            let staging =
                unsafe { core::slice::from_raw_parts_mut(self.fw_virt as *mut u8, MAX_UCODE_BYTES) };
            crate::net::wifi::firmware::load_first_matching_firmware(vfs, candidates, staging)
                .map_err(|e| match e {
                    crate::net::wifi::firmware::FirmwareError::NotFound => {
                        "Chưa tìm thấy tệp firmware .ucode trong /firmware/wifi."
                    }
                    crate::net::wifi::firmware::FirmwareError::EmptyFile => {
                        "Tệp firmware .ucode bị rỗng."
                    }
                    crate::net::wifi::firmware::FirmwareError::TooLarge { .. } => {
                        "Tệp firmware .ucode vượt quá vùng đệm 1.5 MiB."
                    }
                    crate::net::wifi::firmware::FirmwareError::IoError(msg) => msg,
                })?
        };

        self.fw_raw_len = loaded_len;
        let matched_name = candidates[matched_idx];
        let image_copy_ptr = self.fw_virt as *const u8;
        let image_slice = unsafe { core::slice::from_raw_parts(image_copy_ptr, loaded_len) };
        self.boot_ucode(image_slice)?;
        self.loaded_fw_name = matched_name;
        Ok(matched_name)
    }

    /// Tự phục hồi firmware khi phát hiện SW_ERR / crash.
    /// Kích hoạt khi `self.fw_crashed || self.cmd_timeouts >= 3`. Giới hạn 1 lần thử
    /// mỗi lần gọi để tránh vòng lặp vô hạn. Thử boot từ firmware nhúng sẵn trước,
    /// rồi fallback nạp lại từ vùng `fw_virt` (blob .ucode đã đọc từ VFS).
    fn recover_if_crashed(&mut self) -> Result<(), NetError> {
        if !self.fw_crashed && self.cmd_timeouts < 3 {
            return Ok(());
        }
        if self.fw_crashed {
            log_warn!("[IWL] Bắt đầu recovery firmware sau SW_ERR / crash (fw_crashed=true)...");
        } else {
            log_warn!(
                "[IWL] Bắt đầu recovery firmware sau cmd_timeouts={} >= 3",
                self.cmd_timeouts
            );
        }

        self.fw_crashed = false;
        self.cmd_timeouts = 0;

        // Thử firmware nhúng sẵn.
        let candidates = self.family.firmware_candidates();
        if let Some((bundled_name, bundled_blob)) = lookup_bundled_firmware(candidates) {
            log_info!("[IWL] recovery: thử boot bundled ucode: {}", bundled_name);
            if self.boot_ucode(bundled_blob).is_ok() {
                self.loaded_fw_name = bundled_name;
                log_info!("[IWL] recovery firmware thành công: {}", bundled_name);
                return Ok(());
            }
        }

        // Fallback: nạp lại từ blob .ucode đã đọc từ VFS.
        if self.fw_virt != 0 && self.fw_raw_len > 0 {
            let image_slice = unsafe {
                core::slice::from_raw_parts(self.fw_virt as *const u8, self.fw_raw_len)
            };
            match self.boot_ucode(image_slice) {
                Ok(()) => {
                    self.loaded_fw_name = "gen1-fw-vfs";
                    log_info!("[IWL] recovery firmware thành công từ VFS blob");
                    return Ok(());
                }
                Err(e) => {
                    log_warn!("[IWL] recovery: boot từ VFS blob thất bại: {}", e);
                }
            }
        }

        Err(NetError::Hardware("Firmware Wi-Fi bị lỗi, không thể khôi phục"))
    }

    /// Xóa ngữ cảnh trạm cũ trước khi ngắt kết nối / chuyển SSID.
    /// Trước khi gỡ hàng đợi TX (SCD_QUEUE_CFG enable=0), chờ khung Deauth kịp phát xong
    /// rồi gửi TXPATH_FLUSH để tránh firmware assert khi queue vẫn còn gói.
    fn stop_station_context(&mut self) {
        if self.fw_crashed {
            return;
        }

        // Chờ ngắn (~30–50 ms) để khung Deauth kiché phát xong trong hàng đợi TX.
        let mut waited = 0u32;
        while waited < 48 && !self.fw_crashed {
            self.ack_csr_ints();
            while let Some((off, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes >= 8 {
                    let pkt = unsafe {
                        core::slice::from_raw_parts(
                            (self.ctrl_virt + off as u64) as *const u8,
                            total_bytes,
                        )
                    };
                    self.handle_common_notif(pkt);
                    // Cập nhật client_tx_write_idx từ TX_RESP nếu có.
                    if pkt.len() >= 8
                        && pkt[4] == MVM_REPLY_TX
                        && pkt[5] == 0
                        && (pkt[7] & 0x7F) == (self.cmd_qid as u8)
                    {
                        // Gen 1 TX_RESP: pkt[6] = idx, cập nhật con trỏ TX.
                        self.client_tx_write_idx = pkt[6].wrapping_add(1);
                    }
                }
            }
            if self.client_tx_write_idx == 0 {
                break; // không có gói nào đang bay
            }
            delay_ms(2);
            waited += 2;
        }

        // Gửi TXPATH_FLUSH trước khi tắt queue.
        if self.ap_sta_added || self.client_txq_enabled {
            let flush_payload: [u8; 8] = [
                AP_STA_ID, // sta_id = 0
                0xFF,      // tid_mask low (flush tất cả TID)
                0xFF,      // tid_mask high
                0, 0, 0, 0, 0,
            ];
            let _ = self.send_host_cmd_sync(MVM_CMD_TXPATH_FLUSH, 0, &flush_payload, 100);
        }

        // Gỡ hàng đợi TX (SCD_QUEUE_CFG enable=0) cho DQA_CLIENT_QUEUE_ID.
        if self.dqa_mode && self.client_txq_enabled {
            let remove_cfg: [u8; 12] = [
                0, // token
                AP_STA_ID,
                8, // tid = IWM_MGMT_TID = 8
                DQA_CLIENT_QUEUE_ID as u8,
                0, // enable = 0 (gỡ hàng đợi)
                0, // aggregate = 0
                TX_FIFO_BE,
                0, // window
                0, 0, 0, 0,
            ];
            let _ = self.send_host_cmd_sync(MVM_CMD_SCD_QUEUE_CFG, 0, &remove_cfg, 60);
            self.client_txq_enabled = false;
            self.client_tx_write_idx = 0;
        }

        // Gỡ STA (AP_STA_ID).
        if self.ap_sta_added {
            let remove_sta = [AP_STA_ID, 0, 0, 0];
            let _ = self.send_host_cmd_sync(MVM_CMD_REMOVE_STA, 0, &remove_sta, 40);
            self.ap_sta_added = false;
        }

        // Hạ trạng thái MAC_CONTEXT.
        if self.mac_ctxt_added && !self.fw_crashed {
            self.update_mac_context(false, 0);
        }

        // Reset sạch cờ trạng thái.
        self.ap_sta_added = false;
        self.client_txq_enabled = false;
        self.client_tx_write_idx = 0;
        self.active_bssid = [0; 6];
        if self.fw_crashed {
            log_warn!("[IWL] stop_station_context: firmware crash trong quá trình teardown");
        }
    }
}

impl IwlWifiCard {
    /// Đẩy một kết quả quét (Beacon/Probe Response) vào hàng đợi kết quả UMAC.
    /// Dedup theo BSSID: nếu BSSID đã có trong queue, cập nhật tại chỗ (RSSI / channel mới nhất);
    /// không push mới. Chỉ push mới khi BSSID chưa có.
    fn scan_queue_push(&mut self, net: ScannedNetwork) {
        // Dedup theo BSSID: cập nhật mục đã có thay vì push trùng.
        for i in 0..self.scan_q_count {
            let idx = (self.scan_q_head + i) % self.scan_results.len();
            if self.scan_results[idx].bssid == net.bssid {
                if net.rssi_dbm >= self.scan_results[idx].rssi_dbm {
                    self.scan_results[idx] = net;
                }
                return;
            }
        }

        if self.scan_q_count >= self.scan_results.len() {
            // Hàng đợi đầy: trả vớt mục cũ nhất.
            self.scan_q_head = (self.scan_q_head + 1) % self.scan_results.len();
        } else {
            self.scan_q_count += 1;
        }
        self.scan_results[self.scan_q_tail] = net;
        self.scan_q_tail = (self.scan_q_tail + 1) % self.scan_results.len();
    }

    /// Lấy một kết quả quét từ đầu hàng đợi UMAC.
    fn scan_queue_pop(&mut self) -> Option<ScannedNetwork> {
        if self.scan_q_count == 0 {
            return None;
        }
        let net = self.scan_results[self.scan_q_head];
        self.scan_q_head = (self.scan_q_head + 1) % self.scan_results.len();
        self.scan_q_count -= 1;
        Some(net)
    }

    /// Phân tích một khung RX MPDU (cmd=0xC1) từ firmware: parse Beacon/Probe Response
    /// và đẩy vào hàng đợi kết quả quét. Không phụ thuộc buffer của caller — parse trước,
    /// sau đó caller tự quyết định có copy vào buffer của mình hay không.
    /// Trả về `Some(mpdu_len)` nếu là khung dữ liệu hợp lệ có thể trả về cho caller,
    /// `None` nếu không phải MPDU hoặc không parse được.
    fn handle_rx_mpdu(&mut self, pkt: &[u8]) -> Option<usize> {
        // IWM_REPLY_RX_MPDU_CMD = 0xC1:
        // pkt[0..4]: len_n_flags, pkt[4..8]: cmd_header, pkt[8..10]: byte_count,
        // pkt[10..12]: reserved(0), pkt[12 .. 12 + mpdu_len]: khung 802.11,
        // pkt[12 + mpdu_len .. 16 + mpdu_len]: uint32_t rx_pkt_status!
        if pkt.len() < 12 + 10 + 4 {
            return None;
        }
        let cmd_id = pkt[4];
        let grp = pkt[5];
        if cmd_id != MVM_REPLY_RX_MPDU || grp != 0 {
            return None;
        }

        let mpdu_len = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
        if mpdu_len < 10 || 12 + mpdu_len + 4 > pkt.len() {
            return None;
        }

        let st_off = 12 + mpdu_len;
        let rx_pkt_status = u32::from_le_bytes([
            pkt[st_off],
            pkt[st_off + 1],
            pkt[st_off + 2],
            pkt[st_off + 3],
        ]);
        // Bit 0: IWM_RX_MPDU_RES_STATUS_CRC_OK. Chỉ yêu cầu CRC_OK; bit 1 (OVERRUN_OK)
        // không bắt buộc — Beacon CRC đúng nhưng bị tràn RX FIFO nhẹ vẫn phải được parse.
        if rx_pkt_status & 0x01 == 0 {
            return None;
        }

        let fb_chan = if self.last_rx_chan != 0 {
            self.last_rx_chan
        } else {
            self.active_channel
        };
        // Log khung Management nhận được (Auth, Assoc Resp, Deauth, Disassoc...)
        // trừ Beacon/ProbeResp để theo dõi chuỗi kết nối 802.11.
        let fc0 = pkt[12];
        if (fc0 & 0x0C) == 0x00 && fc0 != 0x80 && fc0 != 0x50 {
            log_info!(
                "[IWL] RX_MGMT sub=0x{:02x} ch={} len={}",
                fc0,
                fb_chan,
                mpdu_len
            );
        }

        crate::net::wifi::RX_MPDU_RECEIVED.fetch_add(1, Ordering::Relaxed);

        // Phân tích Beacon / Probe Response từ khung RX vào hàng đợi kết quả quét UMAC.
        // Parse TRƯỚC khi kiểm tra buf.len() của caller: dù caller buffer nhỏ, Beacon
        // vẫn được push vào scan_queue để không bị mất SSID.
        if let Some(net) =
            parse_beacon_or_probe_resp(&pkt[12..12 + mpdu_len], fb_chan, self.last_rssi_dbm)
        {
            self.scan_queue_push(net);
        }

        Some(mpdu_len)
    }
}

impl WifiPhy for IwlWifiCard {
    fn driver_name(&self) -> &'static str {
        self.family.label()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn needs_firmware(&self) -> bool {
        self.stage != IwlBringupStage::FirmwareAlive
    }

    fn firmware_candidates(&self) -> &'static [&'static str] {
        self.family.firmware_candidates()
    }

    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        self.boot_ucode(image).map_err(NetError::Hardware)
    }

    fn start_scan(&mut self) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlBringupStage::FirmwareAlive {
            return Err(NetError::Hardware("Firmware Wi-Fi chưa khởi động (ALIVE)."));
        }
        if self.umac_scan_supported {
            match self.trigger_umac_scan() {
                Ok(()) => Ok(()),
                Err(_err) => {
                    // Nếu firmware UMAC từ chối lệnh quét phần cứng, tự động chuyển mượt sang
                    // quét chủ động từng kênh bằng phần mềm (Probe Request + Beacon/Probe Response).
                    serial_println!("[IWLWIFI] Falling back to software channel-sweep scan");
                    self.umac_scan_supported = false;
                    self.umac_scan_active = false;
                    self.program_radio_channel(1)
                }
            }
        } else {
            self.program_radio_channel(1)
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        self.scan_queue_pop()
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlBringupStage::FirmwareAlive {
            return Err(NetError::Hardware("Firmware Wi-Fi chưa khởi động (ALIVE)."));
        }
        self.program_radio_channel(channel)
    }

    fn last_rx_rssi_dbm(&self) -> i8 {
        self.last_rssi_dbm
    }

    fn last_rx_channel(&self) -> u8 {
        self.last_rx_chan
    }

    fn uses_firmware_scan(&self) -> bool {
        self.umac_scan_supported
    }

    fn is_firmware_scan_active(&self) -> bool {
        self.umac_scan_active
    }

    fn disable_firmware_scan(&mut self) {
        self.umac_scan_supported = false;
        self.umac_scan_active = false;
        serial_println!("[IWLWIFI] Firmware UMAC scan disabled, falling back to software channel-sweep");
    }

    fn restart_umac_scan(&mut self) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlBringupStage::FirmwareAlive {
            return Err(NetError::Hardware("Firmware Wi-Fi chưa khởi động (ALIVE)."));
        }
        if !self.umac_scan_supported {
            return Err(NetError::Hardware("UMAC scan không được hỗ trợ."));
        }
        match self.trigger_umac_scan() {
            Ok(()) => {
                self.umac_scan_active = true;
                serial_println!("[IWLWIFI] UMAC scan restarted");
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn prepare_station_context(&mut self, bssid: [u8; 6], channel: u8) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        self.abort_umac_scan_if_active();
        // Hêche thay đổi hay giữ nguyên BSSID: hễ có ngữ cảnh trạm cũ còn cờ thì gỡ hết
        // trước khi cấu hình lại, tránh trùng trạng thái DQA queue/STA.
        if self.ap_sta_added || self.client_txq_enabled {
            self.stop_station_context();
        }
        self.active_bssid = bssid;

        // Intel MVM thứ tự khởi tạo bối cảnh cho firmware:
        // PHY_CONTEXT -> MAC_CONTEXT (active_bssid mới) -> BINDING_CONTEXT ->
        // ADD_STA (tfd_queue_msk = 0 nếu dqa_mode) -> SCD_QUEUE_CFG ->
        // ADD_STA (modify, tfd_queue_msk = 1 << qid) -> active time quota ->
        // session time event. PHY/MAC/BINDING context phải tồn tại trước khi
        // firmware nhận MVM_CMD_ADD_STA (0x18), ngược lại iwlwifi-8265-36.ucode
        // sẽ từ chối lệnh hoặc crash ("Không thể thêm AP station").
        self.program_radio_channel(channel)?;
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }

        let qid = if self.dqa_mode {
            DQA_CLIENT_QUEUE_ID
        } else {
            DQA_AUX_QUEUE_ID
        };
        // Chế độ DQA: ADD_STA lần đầu gửi với tfd_queue_msk = 0 (queue chưa cấu hình).
        let tfd_msk = if self.dqa_mode { 0 } else { 1u32 << qid };
        let ok_sta = self.send_add_sta_v10(
            AP_STA_ID,
            0,
            bssid,
            self.ap_sta_added,
            STA_TYPE_LINK,
            0,
            tfd_msk,
        );
        if !ok_sta || self.fw_crashed {
            log_warn!("[IWL] STEP ap_sta c=0x18 ok=0");
            return Err(NetError::Hardware("Không thể thêm AP station"));
        }
        self.ap_sta_added = true;
        self.ensure_client_txq_ready();
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }
        // Sau khi ensure_client_txq_ready() đã mở SCD queue qua SCD_QUEUE_CFG,
        // gửi ADD_STA (modify) với tfd_queue_msk = 1 << qid để firmware liên kết
        // hàng đợi với trạm — nếu không, khung Auth/Assoc sẽ không được truyền.
        if self.dqa_mode {
            let ok_mod = self.send_add_sta_v10(
                AP_STA_ID,
                0,
                bssid,
                true, // modify
                STA_TYPE_LINK,
                0,
                1u32 << qid,
            );
            if !ok_mod || self.fw_crashed {
                log_warn!("[IWL] STEP ap_sta_mod ok=0");
            }
        }
        self.send_active_time_quota(); // Binding 0 hạn ngạch vô tuyến trong suốt Auth/Assoc/WPA2
        self.send_session_time_event();
        Ok(())
    }

    fn on_associated(&mut self, bssid: [u8; 6], aid: u16) {
        self.active_bssid = bssid;
        let qid = if self.dqa_mode {
            DQA_CLIENT_QUEUE_ID
        } else {
            DQA_AUX_QUEUE_ID
        };
        self.send_add_sta_v10(
            AP_STA_ID,
            0,
            bssid,
            true,
            STA_TYPE_LINK,
            aid,
            1u32 << qid,
        );
        self.update_mac_context(true, aid);
        self.send_allow_mcast();
        self.send_active_time_quota();
        self.send_session_time_event();
    }

    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }
        if self.stage != IwlBringupStage::FirmwareAlive {
            return Err(NetError::LinkDown);
        }
        // 4 byte iwm_cmd_header + 56 byte iwm_tx_cmd = 60 byte trước payload 802.11!
        if dot11_frame.len() < 24 || 60 + dot11_frame.len() > 2048 {
            return Err(NetError::InvalidFrame);
        }

        let is_multicast = (dot11_frame[4] & 1) != 0;
        let is_data = (dot11_frame[0] & 0x0C) == 0x08;
        let use_ap_sta = !is_multicast && self.ap_sta_added && dot11_frame[4..10] == self.active_bssid;

        let (sta_id, tx_qid, idx, tfd_ring_off) = if use_ap_sta {
            self.ensure_client_txq_ready();
            if self.dqa_mode {
                let cur = self.client_tx_write_idx;
                self.client_tx_write_idx = self.client_tx_write_idx.wrapping_add(1);
                (AP_STA_ID, DQA_CLIENT_QUEUE_ID, cur, OFF_DATA_TFDS)
            } else {
                let cur = self.aux_tx_write_idx;
                self.aux_tx_write_idx = self.aux_tx_write_idx.wrapping_add(1);
                (AP_STA_ID, DQA_AUX_QUEUE_ID, cur, OFF_AUX_TFDS)
            }
        } else {
            self.ensure_aux_sta_ready();
            let cur = self.aux_tx_write_idx;
            self.aux_tx_write_idx = self.aux_tx_write_idx.wrapping_add(1);
            (AUX_BCAST_STA_ID, DQA_AUX_QUEUE_ID, cur, OFF_AUX_TFDS)
        };

        let slot = (idx as usize) % TX_POOL_COUNT;
        let buf_virt = (self.ctrl_virt + (OFF_TX_BUFS + slot * 2048) as u64) as *mut u8;
        let buf_phys = self.ctrl_phys + (OFF_TX_BUFS + slot * 2048) as u64;

        let mut tx_flags = TX_CMD_FLG_SEQ_CTL | TX_CMD_FLG_BT_DIS;
        if !is_multicast {
            tx_flags |= TX_CMD_FLG_ACK;
        }
        let ant_a_or_first: u32 = if (self.valid_tx_ant() & 1) != 0 {
            RATE_MCS_ANT_A_MSK
        } else {
            2 << 14 // IWM_RATE_MCS_ANT_B_MSK
        };
        let rate_n_flags = if self.active_channel <= 14 && (is_multicast || !is_data) {
            RATE_1M_PLCP | RATE_MCS_CCK_MSK | ant_a_or_first
        } else {
            RATE_6M_PLCP | ant_a_or_first
        };
        let tid_tspec: u8 = 8; // IWM_MGMT_TID = 8 (khớp SCD_QUEUE_CFG qid=5)
        let total_len = 60 + dot11_frame.len();
        if is_data {
            log_info!(
                "[IWL] TX_DATA ch={} qid={} sta={} len={} rate=0x{:08x} flags=0x{:08x}",
                self.active_channel,
                tx_qid,
                sta_id,
                dot11_frame.len(),
                rate_n_flags,
                tx_flags
            );
        } else {
            log_info!(
                "[IWL] TX_MGMT sub=0x{:02x} ch={} qid={} sta={} len={}",
                dot11_frame[0],
                self.active_channel,
                tx_qid,
                sta_id,
                dot11_frame.len()
            );
        }

        unsafe {
            write_bytes(buf_virt, 0, 60);
            // struct iwm_cmd_header (4 byte): [code=0x1C, flags=0, idx, qid]
            write_volatile(buf_virt, MVM_CMD_TX);
            write_volatile(buf_virt.add(1), 0);
            write_volatile(buf_virt.add(2), idx);
            write_volatile(buf_virt.add(3), tx_qid as u8);

            // struct iwm_tx_cmd (56 byte tại buf_virt + 4..60)
            let txc = buf_virt.add(4);
            let flen = dot11_frame.len() as u16;
            copy_nonoverlapping(flen.to_le_bytes().as_ptr(), txc, 2); // [0..2] len
            copy_nonoverlapping(tx_flags.to_le_bytes().as_ptr(), txc.add(4), 4); // [4..8] tx_flags
            copy_nonoverlapping(rate_n_flags.to_le_bytes().as_ptr(), txc.add(12), 4); // [12..16] rate_n_flags
            write_volatile(txc.add(16), sta_id); // [16] sta_id
            copy_nonoverlapping(0xFFFF_FFFFu32.to_le_bytes().as_ptr(), txc.add(40), 4); // [40..44] life_time
            write_volatile(txc.add(49), 3); // [49] rts_retry_limit = 3
            write_volatile(txc.add(50), 15); // [50] data_retry_limit = 15
            write_volatile(txc.add(51), tid_tspec); // [51] tid_tspec

            copy_nonoverlapping(dot11_frame.as_ptr(), buf_virt.add(60), dot11_frame.len());

            let tfd_ptr =
                ((self.ctrl_virt + tfd_ring_off as u64) as *mut IwlTfd).add(idx as usize);
            let mut tfd = IwlTfd::ZERO;
            tfd.num_tbs = 1;
            tfd.set_tb(0, buf_phys, total_len as u16);
            write_volatile(tfd_ptr, tfd);
        }
        self.update_scd_bc_tbl(tx_qid, idx, sta_id, total_len as u16);
        fence(Ordering::SeqCst);

        let next_wptr = if tx_qid == DQA_CLIENT_QUEUE_ID {
            self.client_tx_write_idx as u32
        } else {
            self.aux_tx_write_idx as u32
        };
        self.write_targ_wrptr(tx_qid, next_wptr);
        Ok(())
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }
        if self.stage != IwlBringupStage::FirmwareAlive {
            return Err(NetError::WouldBlock);
        }
        self.ack_csr_ints();
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Wi-Fi bị lỗi SW_ERR"));
        }

        while let Some((off, total_bytes)) = self.pop_next_rx_packet() {
            let pkt = unsafe {
                core::slice::from_raw_parts((self.ctrl_virt + off as u64) as *const u8, total_bytes)
            };
            self.handle_common_notif(pkt);

            // Sau khi kết nối (ap_sta_added == true), log tối đa 8 gói không phải
            // RX_PHY (0xC0) / RX_MPDU (0xC1) / TX_RESP (0x1C) để theo dõi chuỗi Auth/Assoc.
            if self.ap_sta_added && self.conn_rx_dbg < 8 {
                let c = pkt[4];
                let fl = pkt[5];
                if c != 0xC0 && c != 0xC1 && c != 0x1C {
                    self.conn_rx_dbg += 1;
                    log_info!(
                        "[IWL] RX_CONN c=0x{:02x} fl=0x{:02x} i={} q={} len={}",
                        c,
                        fl,
                        pkt[6],
                        pkt[7],
                        total_bytes
                    );
                }
            }

            // Gọi handle_rx_mpdu để parse Beacon/Probe Response vào scan_queue,
            // bất kể caller có truyền buffer lớn hay nhỏ.
            if let Some(mpdu_len) = self.handle_rx_mpdu(pkt) {
                // Chỉ copy vào buffer caller nếu buffer đủ lớn.
                if mpdu_len <= buf.len() {
                    buf[..mpdu_len].copy_from_slice(&pkt[12..12 + mpdu_len]);
                    return Ok(mpdu_len);
                }
                // Buffer caller quá nhỏ: vẫn đã push kết quả quét ở trên, chỉ không
                // trả về khung dữ liệu cho caller. Tiếp tục drain packet tiếp theo.
                continue;
            }

            serial_println!(
                "[IWLWIFI] RX pkt cmd=0x{:02x} grp=0x{:02x} len={}",
                pkt[4], pkt[5], total_bytes
            );
            crate::net::wifi::SWEEP_RX_PKTS.fetch_add(1, Ordering::Relaxed);
        }

        Err(NetError::WouldBlock)
    }

    fn clear_station_context(&mut self) {
        self.stop_station_context();
    }

    fn stop_hw(&mut self, dev: pci::Device) {
        self.stop_master_and_reset();
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !0x0004);
    }
}

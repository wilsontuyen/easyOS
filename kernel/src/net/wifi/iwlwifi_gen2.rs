//! Driver phần cứng Gen 2 TFH/RFH cho dòng Intel Wireless 9000+ / Wi-Fi 6
//! (Intel Wireless-AC 9560, AC 9260, Wi-Fi 6 AX200, AX201).
//! Sử dụng `iwl_context_info` + các vòng RFH (RX) và TFD Gen 2 (TX), nạp firmware qua
//! địa chỉ vật lý 64-bit ghi vào `CSR_CTXT_INFO_BA`, rồi kích `UREG_CPU_INIT_RUN`.
//! Đối chiếu 1:1 với đặc tả phần cứng OpenBSD `if_iwx.c` / `if_iwxreg.h`.
//!
//! `#![no_std]`, không dùng `alloc`. Mọi buffer lớn đặt trong vùng DMA liên tục
//! do `FRAME_ALLOCATOR` cấp, không để trên stack.

#![allow(dead_code)]

use crate::{
    memory::FRAME_ALLOCATOR,
    net::{
        device::{delay_ms, wake_pci_d0, NetError, PciNetInfo},
        wifi::{
            bundled_fw::lookup_bundled_firmware,
            firmware::{IntelDmaGen, IntelSiliconFamily},
            iwl_tlv::{
                parse_iwl_ucode, ParsedIwlFirmware, DEFAULT_N_SCAN_CHANNELS, TlvParseError,
                IWL_CAPA_BINDING_CDB_SUPPORT, IWL_CAPA_CDB_SUPPORT, IWL_CAPA_CT_KILL_BY_FW,
                IWL_CAPA_DQA_SUPPORT, IWL_CAPA_LAR_MULTI_MCC, IWL_CAPA_LAR_SUPPORT,
                IWL_CAPA_SOC_LATENCY_SUPPORT, IWL_CAPA_ULTRA_HB_CHANNELS,
            },
            mlme::{channel_to_freq_mhz, parse_beacon_or_probe_resp},
            PciHandle, ScannedNetwork, WifiPhy,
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

// ---------------------------------------------------------------------------
// MMIO mapping (khác base so với Gen 1 FH, tránh xung đột)
// ---------------------------------------------------------------------------

const MMIO_IWLWIFI_GEN2_BASE: u64 = 0xffff_c002_0200_0000;
const MMIO_IWLWIFI_GEN2_SPAN: u64 = 0x0040_0000;
const BAR0_GEN2_MAP_BYTES: u64 = 0x0001_0000;

// ---------------------------------------------------------------------------
// Kích thước vùng DMA liên tục
// ---------------------------------------------------------------------------

const GEN2_CTX_INFO_PAGES: usize = 1;       // iwl_context_info (align 4 KiB)
const GEN2_RFH_FREE_BD_PAGES: usize = 1;    // 256 entries * 4B = 1 KiB (share page)
const GEN2_RFH_USED_BD_PAGES: usize = 1;    // 256 entries * 4B = 1 KiB (share page)
const GEN2_RX_STATUS_PAGES: usize = 1;      // 4 KiB
const GEN2_RX_BUF_PAGES: usize = 128;       // 128 * 4 KiB = 512 KiB (128 RX buffers cho burst quét LAN)
const GEN2_TFD_CMD_PAGES: usize = 16;       // 256 TFD * 256B = 64 KiB
const GEN2_CMD_BUF_PAGES: usize = 8;        // 8 slots * 4 KiB = 32 KiB
const GEN2_TFD_DATA_PAGES: usize = 16;      // 256 TFD * 256B = 64 KiB
const GEN2_TX_BUF_PAGES: usize = 128;       // 256 slots * 2 KiB = 512 KiB (1:1 với 256 TFD, không bao giờ ghi đè!)
const GEN2_TX_BUF_SLOTS: usize = 256;
const GEN2_BC_TBL_PAGES: usize = 1;         // 1 trang = 4 KiB cho bảng byte-count (BC_TBL) vòng data TX
const GEN2_PENDING_RX_PAGES: usize = 4;     // 8 slots * 2 KiB = 16 KiB giữ khung Data/EAPOL đến trong lúc chờ host cmd
const GEN2_PENDING_RX_SLOTS: usize = 8;
const GEN2_PENDING_RX_SLOT_SIZE: usize = 2048;
const GEN2_FW_RAW_PAGES: usize = 512;       // 2 MiB: đọc file .ucode thô từ VFS (blob, chỉ đọc)
const GEN2_FW_DRAM_PAGES: usize = 512;      // 2 MiB: copy các section căn chỉnh 4 KiB cho IwxDramInfo
const GEN2_CMD_QUEUE_SIZE: u8 = 5;          // cmd_queue_size = ilog2(TFD_CMD_QUEUE_COUNT) - 3 = 5 (TFD_QUEUE_CB_SIZE(256))

// ---------------------------------------------------------------------------
// Thanh ghi CSR (MMIO BAR0) — Gen 2 TFH/RFH (if_iwxreg.h)
// ---------------------------------------------------------------------------

const CSR_HW_IF_CONFIG_REG: usize = 0x0000;
const CSR_INT_COALESCING: usize = 0x0004;
const CSR_INT: usize = 0x0008;
const CSR_INT_MASK: usize = 0x000C;
const CSR_RESET: usize = 0x0020;
const CSR_GP_CNTRL: usize = 0x0024;
const CSR_HW_REV: usize = 0x0028;
const CSR_GIO_REG: usize = 0x003C;
const CSR_CTXT_INFO_BA: usize = 0x0040;      // low 32-bit của địa chỉ context info
const CSR_CTXT_INFO_BA_HIGH: usize = 0x0044; // high 32-bit
const CSR_MAC_SHADOW_REG_CTRL: usize = 0x00A8; // shadow HBUS_TARG_WRPTR + RFH WIDX_TRG khi MAC sleep

const CSR_INT_BIT_ALIVE: u32 = 1 << 0;
const CSR_INT_BIT_SW_ERR: u32 = 1 << 25;
const CSR_INT_BIT_HW_ERR: u32 = 1 << 29;

const CSR_RESET_SW_RESET: u32 = 1 << 7;
const CSR_RESET_MASTER_DISABLED: u32 = 1 << 8;
const CSR_RESET_STOP_MASTER: u32 = 1 << 9;

const CSR_GP_CNTRL_MAC_CLOCK_READY: u32 = 1 << 0;
const CSR_GP_CNTRL_MAC_ACCESS_REQ: u32 = 1 << 3;
const CSR_GP_CNTRL_GOING_TO_SLEEP: u32 = 1 << 4;
const CSR_GP_CNTRL_INIT_DONE: u32 = 1 << 2;
const CSR_GP_CNTRL_HW_RF_KILL_SW: u32 = 1 << 27;

// CSR_HW_IF_CONFIG_REG bits (if_iwxreg.h)
const CSR_HW_IF_CONFIG_REG_MSK_MAC_DASH: u32 = 0x0000_0003;
const CSR_HW_IF_CONFIG_REG_MSK_MAC_STEP: u32 = 0x0000_000C;
const CSR_HW_IF_CONFIG_REG_BIT_MAC_SI: u32 = 0x0000_0100;
const CSR_HW_IF_CONFIG_REG_BIT_RADIO_SI: u32 = 0x0000_0200;
const CSR_HW_IF_CONFIG_REG_MSK_PHY_TYPE: u32 = 0x0000_0C00;
const CSR_HW_IF_CONFIG_REG_MSK_PHY_DASH: u32 = 0x0000_3000;
const CSR_HW_IF_CONFIG_REG_MSK_PHY_STEP: u32 = 0x0000_C000;
const CSR_HW_IF_CONFIG_NIC_READY: u32 = 1 << 22;
const CSR_HW_IF_CONFIG_PREPARE: u32 = 1 << 27;
const CSR_HW_IF_CONFIG_HAP_WAKE_L1A: u32 = 1 << 19;

// CSR_GIO_REG / CSR_GIO_CHICKEN_BITS
const CSR_GIO_CHICKEN_BITS: usize = 0x100;
const CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER: u32 = 1 << 29;
const CSR_GIO_CHICKEN_L1A_NO_L0S_RX: u32 = 1 << 23;
const CSR_GIO_L0S_ENABLED: u32 = 1 << 1;

const CSR_DBG_HPET_MEM_REG: usize = 0x240;
const CSR_HW_REV_WA_REG: usize = 0x22C;

// ---------------------------------------------------------------------------
// PRPH / HBUS
// ---------------------------------------------------------------------------

const HBUS_TARG_MEM_WADDR: usize = 0x410;
const HBUS_TARG_MEM_WDAT: usize = 0x0418;
const HBUS_TARG_MEM_RADDR: usize = 0x040C;
const HBUS_TARG_MEM_RDAT: usize = 0x041C;
const HBUS_TARG_PRPH_WADDR: usize = 0x0444;
const HBUS_TARG_PRPH_WDAT: usize = 0x044C;
const HBUS_TARG_PRPH_RADDR: usize = 0x0448;
const HBUS_TARG_PRPH_RDAT: usize = 0x0450;
const HBUS_TARG_WRPTR: usize = 0x460;

const WFMP_MAC_ADDR_0: u32 = 0xA03080;
const WFMP_MAC_ADDR_1: u32 = 0xA03084;
const WFPM_CTRL_REG: u32 = 0xA03030;
const WFPM_ENABLE_BIT: u32 = 0x8000_0000;

const APMG_CLK_EN_REG: u32 = 0x003004;
const RELEASE_CPU_RESET_REG: u32 = 0x00300C;
const RELEASE_CPU_RESET_BIT: u32 = 0x0100_0000;
const APMG_PCIDEV_STT_REG: u32 = 0x003010;
const APMG_CLK_VAL_DMA_CLK_RQT: u32 = 1 << 9;
const APMG_PCIDEV_STT_VAL_L1_ACT_DIS: u32 = 1 << 11;

// ---------------------------------------------------------------------------
// PRPH RFH RX (iwl-fh.h / if_iwxreg.h) — dùng trong init_rfh_rx()
// ---------------------------------------------------------------------------

const RFH_RXF_DMA_CFG: u32 = 0xA09820;
const RFH_DMA_EN_ENABLE_VAL: u32 = 1 << 31;
const RFH_RXF_DMA_RB_SIZE_4K: u32 = 0x4 << 16;
const RFH_RXF_DMA_RBDCB_SIZE_256: u32 = 0x8 << 20;
const RFH_RXF_DMA_MIN_RB_4_8: u32 = 0x3 << 24;
const RFH_RXF_DMA_DROP_TOO_LARGE: u32 = 1 << 26;

const RFH_GEN_CFG: u32 = 0xA09800;
const RFH_GEN_CFG_SERVICE_DMA_SNOOP: u32 = 1 << 0;
const RFH_GEN_CFG_RFH_DMA_SNOOP: u32 = 1 << 1;

const RFH_GEN_STATUS: u32 = 0xA09808;
const RBD_FETCH_IDLE: u32 = 1 << 29;

const RFH_RXF_RXQ_ACTIVE: u32 = 0xA0980C;

const RFH_Q0_FRBDCB_BA_LSB: u32 = 0xA08000;
const RFH_Q0_FRBDCB_BA_MSB: u32 = 0xA08004;
const RFH_Q0_FRBDCB_WIDX: u32 = 0xA08080;
const RFH_Q0_FRBDCB_RIDX: u32 = 0xA080C0;

const RFH_Q0_URBDCB_BA_LSB: u32 = 0xA08100;
const RFH_Q0_URBDCB_BA_MSB: u32 = 0xA08104;
const RFH_Q0_URBDCB_WIDX: u32 = 0xA08180;

const RFH_Q0_URBD_STTS_WPTR_LSB: u32 = 0xA08200;
const RFH_Q0_URBD_STTS_WPTR_MSB: u32 = 0xA08204;

/// `RFH_Q0_FRBDCB_WIDX_TRG` là thanh ghi MMIO BAR0 trực tiếp (0x1C80), gọi `self.w32()`,
/// TUYỆT ĐỐI KHÔNG gọi `write_prph_no_grab()`.
const RFH_Q0_FRBDCB_WIDX_TRG: usize = 0x1C80;

// ---------------------------------------------------------------------------
// PRPH TFH TX (if_iwxreg.h) — dùng trong nic_tx_init() sau ALIVE
// ---------------------------------------------------------------------------

const UREG_CHICK: u32 = 0xA05C00;
const UREG_CHICK_MSI_ENABLE: u32 = 1 << 24;
const UREG_CHICK_MSIX_ENABLE: u32 = 1 << 25;

// Chẩn đoán CPU khi ALIVE timeout (PRPH).
const UMAC_CURRENT_PC: u32 = 0xA05C18;
const LMAC1_CURRENT_PC: u32 = 0xA05C1C;

// CSR MMIO (MSIX causes, trong vùng đã ánh xạ BAR0).
const CSR_MSIX_FH_INT_CAUSES_AD: usize = 0x0800;

// ---------------------------------------------------------------------------
// UREG (SRAM của vi điều khiển trong card)
// ---------------------------------------------------------------------------

const UREG_CPU_INIT_RUN: u32 = 0xA05C44;
const UREG_CPU_INIT_RUN_VAL: u32 = 1;

// ---------------------------------------------------------------------------
// Kích thước vòng RFH RX / TFD Gen 2
// ---------------------------------------------------------------------------

const RFH_RX_FREE_BD_COUNT: usize = 256; // 4 byte/entry (u32 ring) -> 1 KiB
const RFH_RX_USED_BD_COUNT: usize = 256; // 4 byte/entry (u32 ring) -> 1 KiB
const RFH_RX_STATUS_SIZE: usize = 4096;  // 4 KiB
const RFH_RX_BUF_COUNT: usize = 128;     // 128 slot * 4 KiB = 512 KiB
const RFH_RX_BUF_SIZE: usize = 4096;

const TFD_GEN2_SIZE: usize = 256;        // 256 byte/TFD Gen 2
const TFD_CMD_QUEUE_COUNT: usize = 256;  // Command Queue 0: 64 KiB
const TFD_DATA_QUEUE_COUNT: usize = 256; // Data/Mgmt TX Queue: 64 KiB

const IWX_FIRST_TB_SIZE: usize = 20;     // TB0 tối đa 20 byte (theo iwx_send_cmd, if_iwx.c)

const CMD_QUEUE_ID: usize = 0;
const DATA_QUEUE_ID: usize = 1;

// ---------------------------------------------------------------------------
// Lệnh Host Command (Gen 2 MVM)
// ---------------------------------------------------------------------------

const MVM_CMD_ALIVE: u8 = 0x01;
const MVM_CMD_INIT_COMPLETE: u8 = 0x04;
const MVM_CMD_PHY_CONTEXT: u8 = 0x08;
const MVM_CMD_SCAN_CFG: u8 = 0x0C;
const MVM_CMD_SCAN_REQ_UMAC: u8 = 0x0D;
const MVM_CMD_SCAN_ABORT_UMAC: u8 = 0x0E;
const MVM_CMD_ADD_STA: u8 = 0x18;
const MVM_CMD_REMOVE_STA: u8 = 0x19;
const MVM_CMD_TX: u8 = 0x1C;
const MVM_CMD_SCD_QUEUE_CFG: u8 = 0x1D; // SCD_QUEUE_CFG v0 (nhóm 0, promoted LONG) — fallback khi firmware không hỗ trợ v3
const MVM_CMD_SCD_QUEUE_CFG_V3: u8 = 0x17; // SCD_QUEUE_CFG v3, nhóm DATA_PATH (0x05) theo if_iwxreg.h
/// TXPATH_FLUSH (cmd = 0x1E, MVM_GROUP_LEGACY → promoted LONG): flush toàn bộ TID của
/// sta_id trước khi xóa queue TX, tránh LMAC SYSASSERT 0x125F khi khung Deauth/Data
/// vẫn còn trong hàng đợi TX. Layout theo `struct iwl_tx_path_flush_cmd` trong if_iwx.c.
const MVM_CMD_TXPATH_FLUSH: u8 = 0x1E;
const MVM_CMD_MAC_CONTEXT: u8 = 0x28;
const MVM_CMD_TIME_EVENT: u8 = 0x29;
const MVM_CMD_PHY_CONFIGURATION: u8 = 0x6A;
const MVM_CMD_BINDING_CMD: u8 = 0x2b; // IWX_BINDING_CONTEXT_CMD, nhóm 0 (promoted LONG)
const MVM_CMD_TX_ANT_CFG: u8 = 0x98;
const MVM_CMD_INIT_EXTENDED_CFG: u8 = 0x03; // SYSTEM_GROUP opcode
const MVM_CMD_NVM_ACCESS_COMPLETE: u8 = 0x00; // REGULATORY_AND_NVM_GROUP opcode
const MVM_CMD_NVM_GET_INFO: u8 = 0x02;      // REGULATORY_AND_NVM_GROUP opcode
const MVM_CMD_BT_CONFIG: u8 = 0x9B;         // LEGACY group (promoted LONG)
const MVM_CMD_SOC_CONFIGURATION: u8 = 0x01; // SYSTEM_GROUP opcode
const MVM_CMD_DQA_ENABLE: u8 = 0x00;        // DATA_PATH_GROUP opcode
const MVM_CMD_TEMP_REPORT_THRESHOLDS: u8 = 0x04; // PHY_OPS_GROUP opcode
const MVM_CMD_POWER_TABLE: u8 = 0x77;       // LEGACY group (promoted LONG)
const MVM_CMD_MCAST_FILTER: u8 = 0xD0;      // LEGACY group (promoted LONG)
const MVM_CMD_BEACON_FILTER: u8 = 0xD2;     // LEGACY group (promoted LONG)
const MVM_CMD_RLC_CONFIG: u8 = 0x08;        // DATA_PATH_GROUP opcode (cmd_ver 2)
const MVM_CMD_TLC_MNG_CONFIG: u8 = 0x0F;    // DATA_PATH_GROUP opcode (cmd_ver 3/4)

const MVM_GROUP_LEGACY: u8 = 0x00; // TX_ANT_CFG, PHY_CONFIGURATION, PHY_CONTEXT
const MVM_GROUP_LONG: u8 = 0x01;   // SCAN_CFG, SCAN_REQ_UMAC, SCAN_COMPLETE, SCAN_ITER
const MVM_GROUP_SYSTEM: u8 = 0x02;
const MVM_GROUP_PHY_OPS: u8 = 0x04;
const MVM_GROUP_DATA_PATH: u8 = 0x05;
const MVM_GROUP_REGULATORY_AND_NVM: u8 = 0x0C;

const MVM_REPLY_RX_MPDU: u8 = 0xC1; // Gen 2 RX MPDU

const MVM_NOTIF_SCAN_COMPLETE_UMAC: u8 = 0x0F;
const MVM_NOTIF_MISSED_BEACONS: u8 = 0xA2;
const MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC: u8 = 0xB5;

// Nhóm MAC_CONFIG (0x03) — SESSION_PROTECTION theo if_iwxreg.h.
const MVM_GROUP_MAC_CONF: u8 = 0x03;
const MVM_CMD_SESSION_PROTECTION: u8 = 0x05;
const MVM_NOTIF_SESSION_PROTECTION: u8 = 0xFB;

// Lệnh bổ sung theo iwx_init_hw() / iwx_auth() trong if_iwx.c (Nhóm LEGACY 0x00, promoted sang LONG 0x01).
const MVM_CMD_STATISTICS: u8 = 0x9C;   // IWX_STATISTICS_CMD, flags=CLEAR=1
const MVM_CMD_MCC_UPDATE: u8 = 0xC8;   // IWX_MCC_UPDATE_CMD, mcc="ZZ"
const MVM_CMD_LTR_CONFIG: u8 = 0xEE;   // IWX_LTR_CONFIG, flags=FEATURE_ENABLE=1
const MVM_CMD_MAC_PM_POWER_TABLE: u8 = 0xA9; // IWX_MAC_PM_POWER_TABLE
const MVM_CMD_TIME_QUOTA: u8 = 0x2C;   // IWX_TIME_QUOTA_CMD
const MVM_CMD_SF_CFG: u8 = 0xD1;       // IWX_REPLY_SF_CFG_CMD

const MVM_STATISTICS_FLG_CLEAR: u32 = 1;  // IWX_STATISTICS_FLG_CLEAR
const MVM_LTR_CFG_FLAG_FEATURE_ENABLE: u32 = 1;  // IWX_LTR_CFG_FLAG_FEATURE_ENABLE
const MVM_MCC_SOURCE_GET_CURRENT: u32 = 0x10;  // IWX_MCC_SOURCE_GET_CURRENT
const MVM_MCC_ZZ: u16 = 0x5A5A;  // "ZZ" in little-endian
const IWX_POWER_FLAGS_POWER_SAVE_ENA_MSK: u16 = 1; // theo if_iwxreg.h POWER_FLAGS_*

// Mã gói phản hồi TX (trùng opcode TX_CMD = 0x1C, xem iwx_rx_tx_cmd trong if_iwx.c).
const MVM_REPLY_TX: u8 = 0x1C;

// Khi true, bỏ qua gửi SESSION_PROTECTION (lệnh 0x05) và lao thẳng sang transmit_80211(),
// dùng để kiểm chứng TX/TX_RESP/RX_MGMT trên kênh 1 và tách lỗi do SESSION_PROTECTION
// hay do các bước trước (PHY/MAC/BINDING/ADD_STA/SCD).
// Đã đối chiếu iwx_schedule_session_protection() trong if_iwx.c: id_and_color =
// mac_id | (mac_color << 8), action = ADD (1), conf_id = ASSOC (0), duration_tu = 900,
// repetition_count = 0, interval = 0. Giữ false để test SESSION_PROTECTION_CMD thật.
const SKIP_SESSION_PROT_FOR_TEST: bool = false;

const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;

// ---------------------------------------------------------------------------
// Hành động ngữ cảnh firmware (IWX_FW_CTXT_ACTION_*, if_iwxreg.h)
// ---------------------------------------------------------------------------

const IWX_FW_CTXT_ACTION_ADD: u32 = 1;
const IWX_FW_CTXT_ACTION_MODIFY: u32 = 2;
const IWX_FW_CTXT_ACTION_REMOVE: u32 = 3;
const IWX_FW_CTXT_INVALID: u32 = 0xFFFFFFFF;

// Loại MAC context / TSF / bộ lọc / cờ QoS cho MAC_CONTEXT_CMD.
const IWX_FW_MAC_TYPE_BSS_STA: u32 = 5;
const IWX_TSF_ID_A: u32 = 0;
const IWX_MAC_FILTER_ACCEPT_GRP: u32 = 1 << 2;
const IWX_MAC_FILTER_DIS_DECRYPT: u32 = 1 << 3;
const IWX_MAC_FILTER_DIS_GRP_DECRYPT: u32 = 1 << 4;
const IWX_MAC_FILTER_IN_BEACON: u32 = 1 << 6;
const IWX_MAC_QOS_FLG_UPDATE_EDCA: u32 = 1 << 0;
const IWX_MAC_QOS_FLG_TGN: u32 = 1 << 1;

// Cờ trạng thái trạm (station_flags_msk) cho ADD_STA_CMD.
const IWX_STA_FLG_FAT_EN_MSK: u32 = 3 << 26;
const IWX_STA_FLG_MIMO_EN_MSK: u32 = 3 << 28;

// Mã trạng thái ADD_STA phản hồi từ firmware.
const IWX_ADD_STA_SUCCESS: u32 = 1;

// ID駅 / MAC / màu mặc định (theo if_iwxvar.h — tệp không có cục bộ, suy từ if_iwx.c: đều là 0).
const IWX_STATION_ID: u8 = 0;
const IWX_DEFAULT_MACID: u32 = 0;
const IWX_DEFAULT_COLOR: u32 = 0;
const IWX_MGMT_TID: u8 = 15; // TID cho khung quản lý (non-QoS)
const IWX_STA_LINK: u8 = 0;  // station_type: trạm liên kết thông thường

// Rate n Flags cho khung quản lý (theo if_iwxreg.h + giá trị quan sát trên AX201).
const IWX_RATE_MCS_ANT_A_MSK: u32 = 1 << 14;
const IWX_RATE_MCS_CCK_MSK_V1: u32 = 1 << 9;
const IWX_RATE_MCS_LEGACY_OFDM_MSK: u32 = 1 << 8;

// Cờ TX command (TX_FLAGS_*, if_iwxreg.h).
const IWX_TX_FLAGS_CMD_RATE: u32 = 1 << 0;
const IWX_TX_FLAGS_ENCRYPT_DIS: u32 = 1 << 1;
const IWX_TX_FLAGS_HIGH_PRI: u32 = 1 << 2;
// TX command offload_assist (if_iwxreg.h): bit 13 = 2-byte pad sau MAC header.
const IWX_TX_CMD_OFFLD_PAD: u32 = 1 << 13;
// Vị trí bit trong rxchain_info (if_iwxreg.h: IWX_PHY_RX_CHAIN_*).
const IWX_PHY_RX_CHAIN_VALID_POS: u32 = 1;
const IWX_PHY_RX_CHAIN_CNT_POS: u32 = 10;
const IWX_PHY_RX_CHAIN_MIMO_CNT_POS: u32 = 12;

// Số entry của BC_TBL (mỗi entry 2 byte, 1 trang 4 KiB chứa 2048; dùng 256 entry cho 256 TFD slot).
const BC_TBL_ENTRIES: usize = 256;

// SCD_QUEUE_CFG v3 (operation) và TX_QUEUE_CFG (flag).
const IWX_SCD_QUEUE_ADD: u32 = 0;
const IWX_SCD_QUEUE_REMOVE: u32 = 1;
const IWX_TX_QUEUE_CFG_ENABLE_QUEUE: u16 = 1 << 0;


// ---------------------------------------------------------------------------
// Bitflags control_flags của iwl_context_info (if_iwxreg.h / ctxt-info.h)
// ---------------------------------------------------------------------------

/// RB_CB_SIZE: số entry free BD ring, ở bits [7:4]. 256 entries = 0x8 << 4 = 0x0080.
const IWL_CTXT_INFO_RB_CB_SIZE_256: u32 = 0x8 << 4;
/// TFD_FORMAT_LONG: bit 8.
const IWL_CTXT_INFO_TFD_FORMAT_LONG: u32 = 0x0100;
/// RB_SIZE: kích thước RX buffer, ở bits [12:9]. 4K = 0x4 << 9 = 0x0800.
const IWL_CTXT_INFO_RB_SIZE_4K: u32 = 0x4 << 9;

const CTXT_INFO_CONTROL_FLAGS: u32 =
    IWL_CTXT_INFO_RB_CB_SIZE_256 | IWL_CTXT_INFO_TFD_FORMAT_LONG | IWL_CTXT_INFO_RB_SIZE_4K; // 0x0980

// ---------------------------------------------------------------------------
// Cấu trúc iwl_context_info (GEN 2) theo OpenBSD if_iwxreg.h `struct iwx_context_info`
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct IwxContextInfoVersion {
    mac_id: u16,
    version: u16,
    size: u16,
    config: u16,
}

const _: () = assert!(core::mem::size_of::<IwxContextInfoVersion>() == 8);

// struct iwx_context_info_dram theo if_iwxreg.h:
//
//    struct iwx_context_info_dram {
//        uint64_t umac_img[IWL_MAX_DRAM_ENTRY]; // 64
//        uint64_t lmac_img[IWL_MAX_DRAM_ENTRY]; // 64
//        uint64_t virtual_img[IWL_MAX_DRAM_ENTRY]; // 64
//    };
//
const IWL_MAX_DRAM_ENTRY: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
struct IwxDramInfo {
    umac_img: [u64; IWL_MAX_DRAM_ENTRY],
    lmac_img: [u64; IWL_MAX_DRAM_ENTRY],
    virtual_img: [u64; IWL_MAX_DRAM_ENTRY],
}

const _: () = assert!(core::mem::size_of::<IwxDramInfo>() == 1536);

// struct iwx_context_info_rbd_cfg theo if_iwxreg.h:
//
//    struct iwx_context_info_rbd_cfg {
//        uint64_t free_rbd_addr;
//        uint64_t used_rbd_addr;
//        uint64_t status_wr_ptr;
//    };
//
#[repr(C)]
#[derive(Clone, Copy)]
struct IwxRbdCfg {
    free_rbd_addr: u64,
    used_rbd_addr: u64,
    status_wr_ptr: u64,
}

const _: () = assert!(core::mem::size_of::<IwxRbdCfg>() == 24);

// struct iwx_context_info_hcmd_cfg theo if_iwxreg.h:
//
//    struct iwx_context_info_hcmd_cfg {
//        uint64_t cmd_queue_addr;
//        uint8_t  cmd_queue_size;
//        uint8_t  reserved[7];
//    };
//
#[repr(C)]
#[derive(Clone, Copy)]
struct IwxHcmdCfg {
    cmd_queue_addr: u64,
    cmd_queue_size: u8,
    reserved: [u8; 7],
}

const _: () = assert!(core::mem::size_of::<IwxHcmdCfg>() == 16);

// struct iwx_context_info_dump_cfg theo iwl-context-info.h:
//
//    struct iwl_context_info_dump_cfg {
//        uint64_t core_dump_addr;
//        uint32_t core_dump_size;
//        uint32_t reserved;
//    };
//
#[repr(C)]
#[derive(Clone, Copy)]
struct IwxDumpCfg {
    core_dump_addr: u64,
    core_dump_size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxDumpCfg>() == 16);

// struct iwx_context_info_early_dbg_cfg theo if_iwxreg.h:
//
//    struct iwx_context_info_early_dbg_cfg {
//        uint64_t early_debug_addr;
//        uint32_t early_debug_size;
//        uint32_t reserved;
//    };
//
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxEarlyDbgCfg {
    early_debug_addr: u64,
    early_debug_size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxEarlyDbgCfg>() == 16);

// struct iwx_context_info_pnvm_cfg theo if_iwxreg.h:
//
//    struct iwx_context_info_pnvm_cfg {
//        uint64_t platform_nvm_addr;
//        uint32_t platform_nvm_size;
//        uint32_t reserved;
//    };
//
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPnvmCfg {
    platform_nvm_addr: u64,
    platform_nvm_size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPnvmCfg>() == 16);

// struct iwx_context_info (tổng hợp), packed theo OpenBSD if_iwxreg.h:
//
//    struct iwx_context_info {
//        struct iwx_context_info_version version;   // offset 0,   8 bytes
//        struct iwx_context_info_control control;   // offset 8,   8 bytes (control_flags + reserved)
//        uint64_t reserved0;                        // offset 16,  8 bytes
//        struct iwx_context_info_rbd_cfg rbd_cfg;   // offset 24,  24 bytes
//        struct iwx_context_info_hcmd_cfg hcmd_cfg; // offset 48,  16 bytes
//        uint32_t reserved1[4];                     // offset 64,  16 bytes
//        struct iwl_context_info_dump_cfg dump_cfg; // offset 80,  16 bytes
//        struct iwx_context_info_early_dbg_cfg edbg_cfg; // offset 96,  16 bytes
//        struct iwx_context_info_pnvm_cfg pnvm_cfg; // offset 112, 16 bytes
//        uint32_t reserved2[16];                    // offset 128, 64 bytes
//        struct iwx_context_info_dram dram;         // offset 192, 1536 bytes
//        uint32_t reserved3[16];                    // offset 1728, 64 bytes
//    };
//
// Tổng: 1728 + 64 = 1792 bytes, align 4 KiB khi cấp DMA.
//
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwlContextInfo {
    version: IwxContextInfoVersion,
    control_flags: u32,
    reserved: u32,
    reserved0: u64,
    rbd_cfg: IwxRbdCfg,
    hcmd_cfg: IwxHcmdCfg,
    reserved1: [u32; 4],
    dump_cfg: IwxDumpCfg,
    edbg_cfg: IwxEarlyDbgCfg,
    pnvm_cfg: IwxPnvmCfg,
    reserved2: [u32; 16],
    dram: IwxDramInfo,
    reserved3: [u32; 16],
}

const _: () = assert!(core::mem::size_of::<IwlContextInfo>() == 1792);

// Xác minh offset các trường chính (không dùng hardcode trong build_context_info).
const _: () = {
    assert!(core::mem::offset_of!(IwlContextInfo, version) == 0);
    assert!(core::mem::offset_of!(IwlContextInfo, control_flags) == 8);
    assert!(core::mem::offset_of!(IwlContextInfo, reserved) == 12);
    assert!(core::mem::offset_of!(IwlContextInfo, reserved0) == 16);
    assert!(core::mem::offset_of!(IwlContextInfo, rbd_cfg) == 24);
    assert!(core::mem::offset_of!(IwlContextInfo, hcmd_cfg) == 48);
    assert!(core::mem::offset_of!(IwlContextInfo, reserved1) == 64);
    assert!(core::mem::offset_of!(IwlContextInfo, dump_cfg) == 80);
    assert!(core::mem::offset_of!(IwlContextInfo, edbg_cfg) == 96);
    assert!(core::mem::offset_of!(IwlContextInfo, pnvm_cfg) == 112);
    assert!(core::mem::offset_of!(IwlContextInfo, reserved2) == 128);
    assert!(core::mem::offset_of!(IwlContextInfo, dram) == 192);
    assert!(core::mem::offset_of!(IwlContextInfo, reserved3) == 1728);
};

const CTX_INFO_RBD_CFG_OFFSET: usize = 24;
const CTX_INFO_HCMD_CFG_OFFSET: usize = 48;
const CTX_INFO_DUMP_CFG_OFFSET: usize = 80;
const CTX_INFO_EDBG_CFG_OFFSET: usize = 96;
const CTX_INFO_PNVM_CFG_OFFSET: usize = 112;
const CTX_INFO_DRAM_OFFSET: usize = 192;

// Offset của các mảng trong IwxDramInfo (tính từ đầu dram).
const CTX_INFO_DRAM_UMAC_OFFSET: usize = 0;           // offset 0 của IwxDramInfo
const CTX_INFO_DRAM_LMAC_OFFSET: usize = 512;         // 64 * 8 = 512
const CTX_INFO_DRAM_VIRTUAL_OFFSET: usize = 1024;     // 64 * 8 * 2 = 1024

// ---------------------------------------------------------------------------
// Cấu trúc TFD Gen 2 (256 byte) — struct iwl_tfh_tfd packed theo if_iwxreg.h
// num_tbs: u16 (offset 0..2)
// tbs: [IwlTfhTb; 25] (offset 2..252 — 25 * 10 = 250 byte)
// _pad: u32   (offset 252..256 — padding)
// ---------------------------------------------------------------------------

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwlTfhTb {
    tb_len: u16,
    addr: u64,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwlTfdGen2 {
    num_tbs: u16,
    tbs: [IwlTfhTb; 25],
    _pad: u32,
}

const _: () = assert!(core::mem::offset_of!(IwlTfdGen2, num_tbs) == 0);
const _: () = assert!(core::mem::offset_of!(IwlTfdGen2, tbs) == 2);
const _: () = assert!(core::mem::size_of::<IwlTfdGen2>() == 256);
const _: () = assert!(core::mem::size_of::<IwlTfhTb>() == 10);

impl IwlTfdGen2 {
    const ZERO: Self = Self {
        num_tbs: 0,
        tbs: [IwlTfhTb { tb_len: 0, addr: 0 }; 25],
        _pad: 0,
    };
}

// ---------------------------------------------------------------------------
// Cấu trúc lệnhGen 2 cho giai đoạn kết nối 802.11 (theo if_iwxreg.h)
// ---------------------------------------------------------------------------

/// Dram security info trong TX command (8 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxDramSecInfo {
    pn_low: u32,
    pn_high: u16,
    aux_info: u16,
}
const _: () = assert!(core::mem::size_of::<IwxDramSecInfo>() == 8);

/// QoS params cho một AC trong MAC_CONTEXT_CMD (8 byte, theo if_iwxreg.h `struct iwx_ac_qos`).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxAcQos {
    cw_min: u16,
    cw_max: u16,
    aifsn: u8,
    fifos_mask: u8,
    edca_txop: u16,
}
const _: () = assert!(core::mem::size_of::<IwxAcQos>() == 8);

/// Dữ liệu station trong MAC_CONTEXT_CMD (44 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxMacDataSta {
    is_assoc: u32,
    dtim_time: u32,
    dtim_tsf: u64,
    bi: u32,
    _reserved1: u32,
    dtim_interval: u32,
    data_policy: u32,
    listen_interval: u32,
    assoc_id: u32,
    assoc_beacon_arrive_time: u32,
}
const _: () = assert!(core::mem::size_of::<IwxMacDataSta>() == 44);

/// struct iwx_mac_ctx_cmd (IWX_MAC_CONTEXT_CMD = 0x28, 148 byte theo if_iwxreg.h;
/// có padding cuối vì nhánh iwx_mac_data_p2p_sta dài 48 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxMacCtxCmd {
    id_and_color: u32,
    action: u32,
    mac_type: u32,
    tsf_id: u32,
    node_addr: [u8; 6],
    _reserved_node_addr: u16,
    bssid_addr: [u8; 6],
    _reserved_bssid_addr: u16,
    cck_rates: u32,
    ofdm_rates: u32,
    protection_flags: u32,
    cck_short_preamble: u32,
    short_slot: u32,
    filter_flags: u32,
    qos_flags: u32,
    ac: [IwxAcQos; 5],
    sta: IwxMacDataSta,
    _union_pad: u32,
}
const _: () = assert!(core::mem::size_of::<IwxMacCtxCmd>() == 148);
const _: () = assert!(core::mem::offset_of!(IwxMacCtxCmd, ac) == 60);
const _: () = assert!(core::mem::offset_of!(IwxMacCtxCmd, sta) == 100);

/// struct iwx_binding_cmd (IWX_BINDING_CONTEXT_CMD = 0x2b, 28 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxBindingCmd {
    id_and_color: u32,
    action: u32,
    macs: [u32; 3],
    phy: u32,
    lmac_id: u32,
}
const _: () = assert!(core::mem::size_of::<IwxBindingCmd>() == 28);

/// struct iwx_add_sta_cmd (REPLY_ADD_STA = 0x18, 48 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxAddStaCmd {
    add_modify: u8,
    awake_acs: u8,
    tid_disable_tx: u16,
    mac_id_n_color: u32,
    addr: [u8; 6],
    _reserved2: u16,
    sta_id: u8,
    modify_mask: u8,
    _reserved3: u16,
    station_flags: u32,
    station_flags_msk: u32,
    add_immediate_ba_tid: u8,
    remove_immediate_ba_tid: u8,
    add_immediate_ba_ssn: u16,
    sleep_tx_count: u16,
    sleep_state_flags: u8,
    station_type: u8,
    assoc_id: u16,
    beamform_flags: u16,
    tfd_queue_msk: u32,
    rx_ba_window: u16,
    sp_length: u8,
    uapsd_acs: u8,
}
const _: () = assert!(core::mem::size_of::<IwxAddStaCmd>() == 48);

/// struct iwx_session_prot_cmd (SESSION_PROTECTION_CMD, 24 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSessionProtCmd {
    id_and_color: u32,
    action: u32,
    conf_id: u32,
    duration_tu: u32,
    repetition_count: u32,
    interval: u32,
}
const _: () = assert!(core::mem::size_of::<IwxSessionProtCmd>() == 24);

/// struct iwx_mac_power_cmd (MAC_PM_POWER_TABLE 0xA9, 40 byte theo if_iwxreg.h).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxMacPowerCmd {
    id_and_color: u32,
    flags: u16,
    keep_alive_seconds: u16,
    rx_data_timeout: u32,
    tx_data_timeout: u32,
    rx_data_timeout_uapsd: u32,
    tx_data_timeout_uapsd: u32,
    lprx_rssi_threshold: u8,
    skip_dtim_periods: u8,
    snooze_interval: u16,
    snooze_window: u16,
    snooze_step: u8,
    qndp_tid: u8,
    uapsd_ac_flags: u8,
    uapsd_max_sp: u8,
    heavy_tx_thld_packets: u8,
    heavy_rx_thld_packets: u8,
    heavy_tx_thld_percentage: u8,
    heavy_rx_thld_percentage: u8,
    limited_ps_threshold: u8,
    reserved: u8,
}
const _: () = assert!(core::mem::size_of::<IwxMacPowerCmd>() == 40);

/// struct iwx_time_quota_cmd (TIME_QUOTA_CMD 0x2C, 48 byte theo if_iwxreg.h;
/// IWX_MAX_BINDINGS = 4, mỗi entry 12 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTimeQuotaData {
    id_and_color: u32,
    quota: u32,
    max_duration: u32,
}
const _: () = assert!(core::mem::size_of::<IwxTimeQuotaData>() == 12);

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTimeQuotaCmd {
    quotas: [IwxTimeQuotaData; 4],
}
const _: () = assert!(core::mem::size_of::<IwxTimeQuotaCmd>() == 48);

/// struct iwx_sf_cfg_cmd (REPLY_SF_CFG_CMD 0xD1, 92 byte theo if_iwxreg.h;
/// IWX_SF_TRANSIENT_STATES_NUMBER = 2, IWX_SF_NUM_SCENARIO = 5, IWX_SF_NUM_TIMEOUT_TYPES = 2).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSfCfgCmd {
    state: u32,
    watermark: [u32; 2],
    long_delay_timeouts: [[u32; 2]; 5],
    full_on_timeouts: [[u32; 2]; 5],
}
const _: () = assert!(core::mem::size_of::<IwxSfCfgCmd>() == 92);

/// struct iwx_ltr_config_cmd (LTR_CONFIG 0xEE, 24 byte theo if_iwxreg.h).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxLtrConfigCmd {
    flags: u32,
    static_long: u32,
    static_short: u32,
    ltr_cfg_values: [u32; 4],
    ltr_short_idle_timeout: u32,
}
const _: () = assert!(core::mem::size_of::<IwxLtrConfigCmd>() == 32);

/// struct iwx_statistics_cmd (STATISTICS_CMD 0x9C, 4 byte theo if_iwxreg.h).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxStatisticsCmd {
    flags: u32,
}
const _: () = assert!(core::mem::size_of::<IwxStatisticsCmd>() == 4);

/// struct iwx_scd_queue_cfg_cmd v3 (TX_QUEUE_CFG_CMD_API_S_VER_3, 36 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScdQueueCfgCmd {
    operation: u32,
    sta_mask: u32,
    tid: u8,
    _reserved: [u8; 3],
    flags: u32,
    cb_size: u32,
    bc_dram_addr: u64,
    tfdq_dram_addr: u64,
}
const _: () = assert!(core::mem::size_of::<IwxScdQueueCfgCmd>() == 36);

/// struct iwx_scd_queue_cfg_cmd v3 remove branch (TX_QUEUE_CFG_CMD_REMOVE_API_S_VER_1, 12 byte).
/// Layout theo `struct iwx_scd_queue_cfg_cmd` trong if_iwxreg.h:
///   offset 0: operation (u32) = IWX_SCD_QUEUE_REMOVE
///   offset 4: u.remove.sta_mask (u32)
///   offset 8: u.remove.tid (u32)
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScdQueueRemoveCmd {
    operation: u32,
    sta_mask: u32,
    tid: u32,
}
const _: () = assert!(core::mem::size_of::<IwxScdQueueRemoveCmd>() == 12);
const _: () = assert!(core::mem::offset_of!(IwxScdQueueRemoveCmd, operation) == 0);
const _: () = assert!(core::mem::offset_of!(IwxScdQueueRemoveCmd, sta_mask) == 4);
const _: () = assert!(core::mem::offset_of!(IwxScdQueueRemoveCmd, tid) == 8);

/// struct iwl_tx_path_flush_cmd (TXPATH_FLUSH = 0x1E, 8 byte theo if_iwx.c):
/// flush toàn bộ TID của sta_id trước khi xóa queue TX.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTxPathFlushCmd {
    sta_id: u32,      // ID trạm cần flush (IWX_STATION_ID = 0)
    tid_mask: u16,    // 0xFFFF = flush tất cả TID
    _reserved: u16,
}
const _: () = assert!(core::mem::size_of::<IwxTxPathFlushCmd>() == 8);

/// struct iwx_tx_queue_cfg_cmd v0 (24 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTxQueueCfgCmd {
    sta_id: u8,
    tid: u8,
    flags: u16,
    cb_size: u32,
    byte_cnt_addr: u64,
    tfdq_addr: u64,
}
const _: () = assert!(core::mem::size_of::<IwxTxQueueCfgCmd>() == 24);

/// struct iwx_tx_cmd_gen2 (TX_CMD = 0x1C, 20 byte, không bao gồm mảng header linh hoạt).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTxCmdGen2 {
    len: u16,
    offload_assist: u16,
    flags: u32,
    dram_info: IwxDramSecInfo,
    rate_n_flags: u32,
}
const _: () = assert!(core::mem::size_of::<IwxTxCmdGen2>() == 20);


/// struct iwx_tlc_config_cmd_v4 (TLC_MNG_CONFIG_CMD = 0x0F nhóm DATA_PATH, 30 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTlcConfigCmdV4 {
    sta_id: u8,
    reserved1: [u8; 3],
    max_ch_width: u8,
    mode: u8,
    chains: u8,
    sgi_ch_width_supp: u8,
    flags: u16,
    non_ht_rates: u16,
    ht_rates: [[u16; 3]; 2],
    max_mpdu_len: u16,
    max_tx_op: u32,
}
const _: () = assert!(core::mem::size_of::<IwxTlcConfigCmdV4>() == 30);

// ---------------------------------------------------------------------------
// Cấu trúc RX status (RFH)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct Gen2RxStatus {
    closed_used_num: u16, // số entry used ring đã xử lý xong
    _rsv0: u16,
    closed_free_num: u16, // số entry free ring đã hoàn trả
    _rsv1: u16,
    _pad: [u32; 14], // 64 byte status mở rộng
}

const _: () = assert!(core::mem::size_of::<Gen2RxStatus>() == 64);

// ---------------------------------------------------------------------------
// Cấu trúc lệnh quét UMAC v14, PHY_CONTEXT và RLC_CONFIG (if_iwxreg.h)
// ---------------------------------------------------------------------------

/// struct iwx_scan_req_umac_v14 (1940 byte) — SCAN_REQUEST_CMD_UMAC_API_S_VER_14.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanReqUmacV14 {
    uid: u32,
    ooc_priority: u32,
    scan_params: IwxScanReqParamsV14,
}

const _: () = assert!(core::mem::size_of::<IwxScanReqUmacV14>() == 1940);

/// struct iwx_scan_req_params_v14.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanReqParamsV14 {
    general_params: IwxScanGeneralParamsV10,
    channel_params: IwxScanChannelParamsV6,
    periodic_params: IwxScanPeriodicParmsV1,
    probe_params: IwxScanProbeParamsV4,
}

/// struct iwx_scan_general_params_v10 (36 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanGeneralParamsV10 {
    flags: u16,
    _reserved: u8,
    scan_start_mac_id: u8,
    active_dwell: [u8; 2],
    adwell_default_2g: u8,
    adwell_default_5g: u8,
    adwell_default_social_chn: u8,
    _reserved1: u8,
    adwell_max_budget: u16,
    max_out_of_time: [u32; 2],
    suspend_time: [u32; 2],
    scan_priority: u32,
    passive_dwell: [u8; 2],
    num_of_fragments: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<IwxScanGeneralParamsV10>() == 36);

/// struct iwx_scan_channel_params_v6 (540 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanChannelParamsV6 {
    flags: u8,
    count: u8,
    n_aps_override: [u8; 2],
    channel_config: [IwxScanChannelCfgUmac; 67],
}

const _: () = assert!(core::mem::size_of::<IwxScanChannelParamsV6>() == 540);

/// struct iwx_scan_channel_cfg_umac (8 byte, v2 layout).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanChannelCfgUmac {
    flags: u32,
    channel_num: u8,
    band: u8,
    iter_count: u8,
    iter_interval: u8,
}

const _: () = assert!(core::mem::size_of::<IwxScanChannelCfgUmac>() == 8);

/// struct iwx_scan_periodic_parms_v1 (12 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanPeriodicParmsV1 {
    schedule: [IwxScanUmacSchedule; 2],
    delay: u16,
    _reserved: u16,
}

/// struct iwx_scan_umac_schedule (4 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanUmacSchedule {
    interval: u16,
    iter_count: u8,
    _reserved: u8,
}

const _: () = assert!(core::mem::size_of::<IwxScanPeriodicParmsV1>() == 12);

/// struct iwx_scan_probe_params_v4 (1344 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanProbeParamsV4 {
    preq: IwxScanProbeReq,
    short_ssid_num: u8,
    bssid_num: u8,
    _reserved: u16,
    direct_scan: [IwxSsidIe; 20],
    short_ssid: [u32; 8],
    bssid_array: [[u8; 6]; 16],
}

const _: () = assert!(core::mem::size_of::<IwxScanProbeParamsV4>() == 1344);

/// struct iwx_scan_probe_req (PROBE_REQUEST_FRAME_API_S_VER_v2, 532 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanProbeReq {
    mac_header: IwxScanProbeSegment,
    band_data: [IwxScanProbeSegment; 3],
    common_data: IwxScanProbeSegment,
    buf: [u8; 512],
}

const _: () = assert!(core::mem::size_of::<IwxScanProbeReq>() == 532);

/// struct iwx_scan_probe_segment (4 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanProbeSegment {
    offset: u16,
    len: u16,
}

const _: () = assert!(core::mem::size_of::<IwxScanProbeSegment>() == 4);

/// struct iwx_ssid_ie (34 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSsidIe {
    id: u8,
    len: u8,
    ssid: [u8; 32],
}

const _: () = assert!(core::mem::size_of::<IwxSsidIe>() == 34);

/// struct iwx_phy_context_cmd (28 byte, non-UHB).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPhyContextCmd {
    id_and_color: u32,
    action: u32,
    ci: IwxFwChannelInfoV1,
    lmac_id: u32,
    rxchain_info: u32,
    dsp_cfg_flags: u32,
    _reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPhyContextCmd>() == 28);

/// struct iwx_phy_context_cmd_uhb (32 byte, UHB).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPhyContextCmdUhb {
    id_and_color: u32,
    action: u32,
    ci: IwxFwChannelInfo,
    lmac_id: u32,
    rxchain_info: u32,
    dsp_cfg_flags: u32,
    _reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPhyContextCmdUhb>() == 32);

/// struct iwx_fw_channel_info_v1 (4 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxFwChannelInfoV1 {
    band: u8,
    channel: u8,
    width: u8,
    ctrl_pos: u8,
}

/// struct iwx_fw_channel_info (8 byte, UHB).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxFwChannelInfo {
    channel: u32,
    band: u8,
    width: u8,
    ctrl_pos: u8,
    _reserved: u8,
}

const _: () = assert!(core::mem::size_of::<IwxFwChannelInfo>() == 8);

/// struct iwx_rlc_config_cmd (32 byte, RLC_CONFIG_CMD_API_S_VER_2).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRlcConfigCmd {
    phy_id: u32,
    rlc: IwxRlcProperties,
    sad: IwxSadProperties,
    flags: u8,
    _reserved: [u8; 3],
}

const _: () = assert!(core::mem::size_of::<IwxRlcConfigCmd>() == 32);

/// struct iwx_rlc_properties (8 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRlcProperties {
    rx_chain_info: u32,
    _reserved: u32,
}

/// struct iwx_sad_properties (16 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSadProperties {
    chain_a_sad_mode: u32,
    chain_b_sad_mode: u32,
    mac_id: u32,
    _reserved: u32,
}

// ---------------------------------------------------------------------------
// Trạng thái bring-up Gen 2
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IwlGen2BringupStage {
    HwInitialized,
    FirmwareStaged,
    CpuStarted,
    FirmwareAlive,
    RuntimeReady,
    RfKillBlocked,
    HardwareInitFailed(&'static str),
    FirmwareLoadFailed(&'static str),
}

/// Thông số đồng bộ thời gian Beacon/DTIM thực tế của từng BSSID (`tsf`, `gp2_on_air_rise`, `bi`, `TIM`)
/// dùng để điền `IwxMacDataSta` khi bật `is_assoc = 1` (khớp `iwx_mac_ctxt_cmd_fill_sta` / `iwl_mvm_mac_ctxt_cmd_fill_sta`).
#[derive(Clone, Copy)]
pub struct BssTimingEntry {
    pub bssid: [u8; 6],
    pub tsf: u64,
    pub gp2: u32,
    pub bi: u16,
    pub dtim_count: u8,
    pub dtim_period: u8,
    pub has_tim: bool,
}

impl BssTimingEntry {
    pub const EMPTY: Self = Self {
        bssid: [0; 6],
        tsf: 0,
        gp2: 0,
        bi: 100,
        dtim_count: 0,
        dtim_period: 1,
        has_tim: false,
    };
}

// ---------------------------------------------------------------------------
// Cấu trúc card Gen 2
// ---------------------------------------------------------------------------

pub struct IwlWifiGen2Card {
    pub pci_dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub hw_rev: u32,
    pub family: IntelSiliconFamily,
    pub stage: IwlGen2BringupStage,
    pub rf_kill_blocked: bool,
    pub loaded_fw_name: &'static str,
    pub mmio: u64,
    pub mac: [u8; 6],
    pub fw_version: [u8; 48],
    pub fw_version_len: usize,
    pub phy_sku: u32,
    pub umac_scan_supported: bool,
    pub umac_scan_active: bool,
    pub n_scan_channels: u8,
    pub api_flags: [u32; 4],
    pub capa_flags: [u32; 4],
    pub cmd_write_idx: u8,
    pub data_tx_write_idx: u8,
    /// Chỉ số TFD tiếp theo chưa nhận `TX_RESP` (dùng để chặn tràn vòng 256 TFD khi bắn burst lớn).
    pub data_tx_cons_idx: u8,
    /// Giới hạn số dòng log Data TX in ra Nhật ký hệ thống để không làm nghẽn serial/CPU khi quét LAN.
    pub dbg_tx_logged: u32,
    pub dbg_tx_resp_logged: u32,
    pub rx_read_idx: u16,
    pub rx_write_posted: u16,
    /// Vị trí đọc trong RX buffer hiện tại (nhiều gói có thể packed trong 1 buffer, cách nhau 0x40).
    pub rx_buf_offset: usize,
    pub phy_ctxt_added: bool,
    /// Băng tần hiện tại của PHY_CONTEXT id=0 (1 = 2.4 GHz, 0 = 5 GHz).
    pub phy_ctxt_band: u8,
    pub mac_ctxt_added: bool,
    pub mac_is_assoc: bool,
    pub session_prot_active: bool,
    pub binding_added: bool,
    pub ap_sta_added: bool,
    pub data_txq_enabled: bool,
    pub last_rx_gp2: u32,
    pub bss_timings: [BssTimingEntry; 16],
    pub bss_timing_cursor: u8,
    /// Đếm số gói RX nhận được sau khi bật vòng TX (để chẩn đoán TX_RESP/RX_MGMT bỏ lỡ).
    pub dbg_rx_after_tx: u32,
    /// Số lần MPDU bị drop do status lỗi (giới hạn log 16 lần).
    pub mpdus_dropped: u32,
    /// Đếm số lần buffer RX bị retire (chẩn đoán khi data_txq_enabled, giới hạn log 8 lần).
    pub dbg_rx_retire: u32,
    /// Địa chỉ DMA của bảng byte-count TX (BC_TBL, 1 trang) cho vòng data TX.
    pub bc_tbl_phys: u64,
    pub bc_tbl_virt: u64,
    /// Vùng đệm DMA giữ tạm tối đa 8 khung 802.11 Data/EAPOL/Mgmt nhận được trong lúc `send_host_cmd_sync` đang chờ ACK.
    pub pending_rx_phys: u64,
    pub pending_rx_virt: u64,
    pub pending_rx_lens: [u16; GEN2_PENDING_RX_SLOTS],
    pub pending_rx_head: u8,
    pub pending_rx_count: u8,
    /// ID hàng đợi TX dữ liệu/quản lý (theo iwx_enable_mgmt_queue: first_data_qid = 1).
    pub data_tx_qid: u16,
    /// Phiên bản định dạng rate_n_flags của lệnh TX (1 hoặc 2, tra từ notif_ver TX_CMD).
    pub tx_rate_n_flags_ver: u8,
    /// Phiên bản lệnh SCD_QUEUE_CFG từ TLV_CMD_VERSIONS (0 = chưa tra được, 3 = v3).
    pub scd_queue_cfg_ver: u8,
    /// ID và màu của MAC context (theo if_iwxvar.h: IWX_DEFAULT_MACID/COLOR = 0).
    pub mac_id: u32,
    pub mac_color: u32,
    /// ID trạm trong bảng STA của firmware (IWX_STATION_ID = 0).
    pub sta_id: u8,
    pub active_channel: u8,
    pub active_bssid: [u8; 6],
    pub last_rssi_dbm: i8,
    pub last_rx_chan: u8,
    /// Phiên bản lệnh SCAN_CFG_CMD từ TLV_CMD_VERSIONS (dùng để đặt bcast_sta_id).
    pub scan_cfg_ver: u8,
    /// Phiên bản lệnh SCAN_REQ_UMAC từ TLV_CMD_VERSIONS (dùng để log).
    pub scan_req_ver: u8,
    /// Phiên bản lệnh PHY_CONTEXT / RLC_CONFIG / TLC_MNG_CONFIG từ TLV_CMD_VERSIONS.
    pub phy_ctxt_ver: u8,
    pub rlc_ver: u8,
    pub tlc_ver: u8,
    pub cmd_timeouts: u32,
    /// Phản hồi gói host command gần nhất (pkt[8..], tối đa 16 byte) để kiểm tra status/fwqid/wr_idx.
    pub last_cmd_rsp: [u8; 16],
    pub last_cmd_rsp_len: usize,
    pub fw_crashed: bool,
    /// Đã nhận thông báo INIT_COMPLETE từ firmware (qua notification, không phải response trực tiếp).
    pub init_complete_received: bool,
    pub lmac_err_tbl_ptr: u32,
    pub umac_err_tbl_ptr: u32,
    pub valid_channels: [u8; 51],
    pub valid_channel_count: usize,
    // DMA addresses (vật lý)
    pub ctx_info_phys: u64,
    pub ctx_info_virt: u64,
    pub rfh_free_bd_phys: u64,
    pub rfh_free_bd_virt: u64,
    pub rfh_used_bd_phys: u64,
    pub rfh_used_bd_virt: u64,
    pub rx_status_phys: u64,
    pub rx_status_virt: u64,
    pub rx_buf_base_phys: u64,
    pub rx_buf_base_virt: u64,
    pub tfd_cmd_phys: u64,
    pub tfd_cmd_virt: u64,
    pub cmd_buf_phys: u64,
    pub cmd_buf_virt: u64,
    pub tfd_data_phys: u64,
    pub tfd_data_virt: u64,
    pub tx_buf_phys: u64,
    pub tx_buf_virt: u64,
    // fw_raw: vùng đọc file .ucode từ VFS (blob gốc, chỉ đọc). fw_dram: vùng copy các
    // section đã căn chỉnh 4 KiB vào IwxDramInfo. Hai vùng tách biệt để
    // build_context_info() KHÔNG BAO GIỜ ghi đè lên vùng bộ nhớ mà blob đang trỏ tới.
    pub fw_raw_phys: u64,
    pub fw_raw_virt: u64,
    pub fw_raw_len: usize,
    pub fw_dram_phys: u64,
    pub fw_dram_virt: u64,
    pub fw_dram_len: usize,
    /// Phys offset của Higher-Half (mapper.phys_offset) để đổi phys->virt cho DMA.
    pub phys_offset: u64,
    // Hàng đợi kết quả quét
    pub scan_results: [ScannedNetwork; 16],
    pub scan_q_head: usize,
    pub scan_q_tail: usize,
    pub scan_q_count: usize,
    /// Đã thử tất cả firmware nhúng sẵn trong probe_fuzzy() mà không thành công.
    pub bundled_attempted: bool,
    /// Lỗi boot cuối cùng từ firmware nhúng sẵn (nếu bundled_attempted == true).
    pub last_boot_err: Option<&'static str>,
}

// ---------------------------------------------------------------------------
// Ánh xạ MMIO & tiện ích PCI
// ---------------------------------------------------------------------------

fn map_mmio_gen2(
    mapper: &mut OffsetPageTable<'_>,
    dev: pci::Device,
    phys: u64,
    size: u64,
) -> Result<u64, &'static str> {
    let bdf = ((dev.bus as u64) << 8) | ((dev.slot as u64) << 3) | (dev.function as u64);
    let virt_base = MMIO_IWLWIFI_GEN2_BASE + bdf * MMIO_IWLWIFI_GEN2_SPAN;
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
                return Err("iwlwifi-gen2: xung đột vùng ánh xạ ảo MMIO");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "iwlwifi-gen2: ánh xạ bảng trang MMIO thất bại")?
                .flush();
        }
    }
    Ok(virt_base + (phys - start))
}

fn clear_pci_retry_timeout_gen2(dev: pci::Device) {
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

// ---------------------------------------------------------------------------
// Đọc/ghi MMIO
// ---------------------------------------------------------------------------

impl IwlWifiGen2Card {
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

    // --- PRPH access (giống iwlwifi.rs) ---

    fn grab_nic_access(&self) -> bool {
        self.set_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
        for _ in 0..4 {
            unsafe { let _ = Port::<u8>::new(0x80).read(); }
        }
        for _ in 0..15_000 {
            let val = self.r32(CSR_GP_CNTRL);
            if val != u32::MAX
                && (val & (CSR_GP_CNTRL_MAC_CLOCK_READY | CSR_GP_CNTRL_GOING_TO_SLEEP))
                    == CSR_GP_CNTRL_MAC_CLOCK_READY
            {
                return true;
            }
            unsafe { let _ = Port::<u8>::new(0x80).read(); }
        }
        log_warn!(
            "[IWL2] grab_nic_access fail gp=0x{:08x} cfg=0x{:08x} int=0x{:08x}",
            self.r32(CSR_GP_CNTRL),
            self.r32(CSR_HW_IF_CONFIG_REG),
            self.r32(CSR_INT),
        );
        false
    }

    fn release_nic_access(&self) {
        self.clear_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
    }


    /// Cấu hình radio step/dash/type vào `CSR_HW_IF_CONFIG_REG` cho các chip < AX210
    /// (theo `iwx_nic_config()` trong `ref/iwx/if_iwx.c`).
    fn nic_config(&self) {
        let radio_cfg_type = self.phy_sku & 0x03;
        let radio_cfg_step = (self.phy_sku >> 2) & 0x03;
        let radio_cfg_dash = (self.phy_sku >> 4) & 0x03;
        let mac_step = (self.hw_rev >> 2) & 0x03;
        let mac_dash = self.hw_rev & 0x03;

        let reg_val: u32 = (mac_step << 2)
            | mac_dash
            | (radio_cfg_type << 10)
            | (radio_cfg_dash << 12)
            | (radio_cfg_step << 14);
        let mask: u32 = CSR_HW_IF_CONFIG_REG_MSK_MAC_DASH
            | CSR_HW_IF_CONFIG_REG_MSK_MAC_STEP
            | CSR_HW_IF_CONFIG_REG_MSK_PHY_STEP
            | CSR_HW_IF_CONFIG_REG_MSK_PHY_DASH
            | CSR_HW_IF_CONFIG_REG_MSK_PHY_TYPE
            | CSR_HW_IF_CONFIG_REG_BIT_RADIO_SI
            | CSR_HW_IF_CONFIG_REG_BIT_MAC_SI;

        let mut val = self.r32(CSR_HW_IF_CONFIG_REG);
        val = (val & !mask) | reg_val;
        self.w32(CSR_HW_IF_CONFIG_REG, val);
    }

    /// Mặt nạ địa chỉ PRPH: 24-bit (0x00FF_FFFF) chỉ cho dòng 22560+ (AX210/AX211),
    /// 20-bit (0x000F_FFFF) cho 22000/QuZ/AX200/AX201 và dòng 9000 cũ.
    fn prph_mask(&self) -> u32 {
        0x000F_FFFF
    }

    /// Offset PRPH của UMAC: 0 cho dòng Gen 2 (22000/QuZ/AX200/AX201 và dòng 9000).
    fn umac_prph_offset(&self) -> u32 {
        0
    }

    /// Pre-fill `rfh_free_bd` RAM với 32 RX buffer (địa chỉ vật lý thuần, KHÔNG nhúng rbid).
    /// Theo `iwx_update_rx_desc()` trong if_iwx.c: cho QuZ (device_family < AX210), mỗi
    /// entry u64 trong free BD ring chỉ chứa địa chỉ vật lý của buffer (`htole64(ds_addr)`).
    /// Firmware dùng chỉ số ring để biết buffer nào, không đọc rbid từ entry.
    /// Ghi vào DMA memory, KHÔNG ghi thanh registers PRPH.
    fn prefill_rfh_free_bd(&mut self) {
        let free_bd_virt = self.v(self.rfh_free_bd_phys) as *mut u64;
        let n = RFH_RX_BUF_COUNT & !7;
        for i in 0..RFH_RX_BUF_COUNT {
            let buf_phys = self.rx_buf_base_phys + (i as u64) * RFH_RX_BUF_SIZE as u64;
            unsafe { write_volatile(free_bd_virt.add(i), buf_phys); }
        }
        fence(Ordering::SeqCst);
        self.rx_write_posted = n as u16;
    }

    /// Khởi tạo RFH RX theo `iwx_nic_rx_init()` trong OpenBSD `if_iwx.c`:
    /// dừng DMA, chờ idle, ghi địa chỉ ring (LSB/MSB), reset chỉ số, cấu hình DMA,
    /// bật RX queue, pre-fill free BD ring, ghi WIDX_TRG (MMIO BAR0) và tắt MSI-X.
    /// Phải được gọi khi `grab_nic_access()` đã được giữ.
    fn init_rfh_rx(&mut self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            log_warn!("[IWL2] init_rfh_rx: không grab nic access");
            return Err("iwlwifi-gen2: init_rfh_rx không grab nic access");
        }

        // Dừng RFH DMA và chờ idle qua RFH_GEN_STATUS.
        self.write_prph_no_grab(RFH_RXF_DMA_CFG, 0);
        let mut idle = false;
        for _ in 0..50 {
            if (self.read_prph_no_grab(RFH_GEN_STATUS) & RBD_FETCH_IDLE) != 0 {
                idle = true;
                break;
            }
            delay_ms(1);
        }
        if !idle {
            log_warn!("[IWL2] init_rfh_rx: RFH không idle sau 50ms");
        }

        // Ghi địa chỉ vật lý 64-bit (LSB/MSB) của các ring vào PRPH.
        self.write_prph_no_grab(
            RFH_Q0_FRBDCB_BA_LSB,
            (self.rfh_free_bd_phys & 0xFFFF_FFFF) as u32,
        );
        self.write_prph_no_grab(
            RFH_Q0_FRBDCB_BA_MSB,
            (self.rfh_free_bd_phys >> 32) as u32,
        );
        self.write_prph_no_grab(
            RFH_Q0_URBDCB_BA_LSB,
            (self.rfh_used_bd_phys & 0xFFFF_FFFF) as u32,
        );
        self.write_prph_no_grab(
            RFH_Q0_URBDCB_BA_MSB,
            (self.rfh_used_bd_phys >> 32) as u32,
        );
        self.write_prph_no_grab(
            RFH_Q0_URBD_STTS_WPTR_LSB,
            (self.rx_status_phys & 0xFFFF_FFFF) as u32,
        );
        self.write_prph_no_grab(
            RFH_Q0_URBD_STTS_WPTR_MSB,
            (self.rx_status_phys >> 32) as u32,
        );

        // Reset các chỉ số ring về 0.
        self.write_prph_no_grab(RFH_Q0_FRBDCB_WIDX, 0);
        self.write_prph_no_grab(RFH_Q0_FRBDCB_RIDX, 0);
        self.write_prph_no_grab(RFH_Q0_URBDCB_WIDX, 0);

        // Bật RX queue 0 (Q0).
        self.write_prph_no_grab(RFH_RXF_RXQ_ACTIVE, (1 << 0) | (1 << 16));

        // Cấu hình RFH_RXF_DMA_CFG: enable DMA, buffer 4K, ring 256, min RB, drop quá lớn.
        let dma_cfg = RFH_DMA_EN_ENABLE_VAL
            | RFH_RXF_DMA_RB_SIZE_4K
            | RFH_RXF_DMA_RBDCB_SIZE_256
            | RFH_RXF_DMA_MIN_RB_4_8
            | RFH_RXF_DMA_DROP_TOO_LARGE;
        self.write_prph_no_grab(RFH_RXF_DMA_CFG, dma_cfg);

        // Bật DMA snoop cho service và RFH.
        self.write_prph_no_grab(
            RFH_GEN_CFG,
            RFH_GEN_CFG_SERVICE_DMA_SNOOP | RFH_GEN_CFG_RFH_DMA_SNOOP,
        );

        // Pre-fill free BD ring (u64/entry) với 32 buffer, nhúng rbid vào 12 bit thấp.
        let free_bd_virt = self.v(self.rfh_free_bd_phys) as *mut u64;
        let n = RFH_RX_BUF_COUNT & !7;
        for i in 0..RFH_RX_BUF_COUNT {
            let buf_phys = self.rx_buf_base_phys + (i as u64) * RFH_RX_BUF_SIZE as u64;
            unsafe { write_volatile(free_bd_virt.add(i), buf_phys | (i as u64)); }
        }
        fence(Ordering::SeqCst);

        // Ghi WIDX_TRG = n (bội số của 8) qua MMIO BAR0 trực tiếp (0x1C80), KHÔNG phải PRPH.
        self.w32(RFH_Q0_FRBDCB_WIDX_TRG, n as u32);
        self.rx_write_posted = n as u16;

        // Tắt cả MSI và MSI-X: card báo ngắt qua CSR_INT (0x008) thay vì MSI/MSI-X.
        let chick = self.read_umac_prph_no_grab(UREG_CHICK);
        self.write_umac_prph_no_grab(
            UREG_CHICK,
            chick & !(UREG_CHICK_MSI_ENABLE | UREG_CHICK_MSIX_ENABLE),
        );

        self.release_nic_access();
        Ok(())
    }

    fn read_prph_no_grab(&self, addr: u32) -> u32 {
        self.w32(HBUS_TARG_PRPH_RADDR, (addr & self.prph_mask()) | (3 << 24));
        fence(Ordering::SeqCst);
        self.r32(HBUS_TARG_PRPH_RDAT)
    }

    fn write_prph_no_grab(&self, addr: u32, val: u32) {
        self.w32(HBUS_TARG_PRPH_WADDR, (addr & self.prph_mask()) | (3 << 24));
        fence(Ordering::SeqCst);
        self.w32(HBUS_TARG_PRPH_WDAT, val);
    }

    fn read_umac_prph_no_grab(&self, addr: u32) -> u32 {
        self.read_prph_no_grab(addr + self.umac_prph_offset())
    }

    fn write_umac_prph_no_grab(&self, addr: u32, val: u32) {
        self.write_prph_no_grab(addr + self.umac_prph_offset(), val);
    }

    fn write_sram_u32_no_grab(&self, sram_addr: u32, val: u32) {
        self.w32(HBUS_TARG_MEM_WADDR, sram_addr);
        fence(Ordering::SeqCst);
        self.w32(HBUS_TARG_MEM_WDAT, val);
    }

    fn read_sram_u32_no_grab(&self, sram_addr: u32) -> u32 {
        self.w32(HBUS_TARG_MEM_RADDR, sram_addr);
        fence(Ordering::SeqCst);
        self.r32(HBUS_TARG_MEM_RDAT)
    }

    /// Ghi TFD write pointer trực tiếp qua MMIO khi đang giữ grab_nic_access().
    /// IWX_HBUS_TARG_WRPTR (0x0460): theo iwx_send_cmd() trong if_iwx.c,
    /// giá trị ghi là (qid << 16) | wptr.
    fn write_targ_wrptr(&self, qid: usize, wptr: u32) {
        let val = ((qid as u32) << 16) | (wptr & 0xFFFF);
        if self.grab_nic_access() {
            self.w32(HBUS_TARG_WRPTR, val);
            self.release_nic_access();
        } else {
            log_warn!("[IWL2] write_targ_wrptr: grab_nic_access thất bại, ghi MMIO trực tiếp");
            self.w32(HBUS_TARG_WRPTR, val);
        }
    }

    // --- DMA staging helpers ---

    /// Virt = phys_offset + phys (khớp cách iwlwifi.rs ánh xạ Higher-Half).
    #[inline]
    fn v(&self, phys: u64) -> u64 {
        self.phys_offset + phys
    }

    fn alloc_dma_pages(&mut self, count: usize, phys_offset: u64) -> Option<(u64, u64)> {
        self.phys_offset = phys_offset;
        let mut alloc = FRAME_ALLOCATOR.lock();
        let phys = alloc.alloc_contiguous_32bit(count)?;
        let p = phys.as_u64();
        unsafe {
            write_bytes((p + phys_offset) as *mut u8, 0, count * 4096);
        }
        fence(Ordering::SeqCst);
        Some((p, p + phys_offset))
    }
}

// ---------------------------------------------------------------------------
// Probe & APM Init Gen 2 (if_iwx.c: iwx_pci_attach / iwx_init / iwx_nic_lock / iwx_apm_init)
// ---------------------------------------------------------------------------

impl IwlWifiGen2Card {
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
        clear_pci_retry_timeout_gen2(info.dev);

        // Bật Memory Space + Bus Master trên card và các Root Port phía trên.
        let cmd = info.dev.read(0x04) as u16;
        info.dev.command((cmd | 0x0006) & !0x0001); // INTx = 0 (poll CSR_INT)
        pci::enable_upstream_bus_master(info.dev);
        pci::disable_msi_msix(info.dev);

        let mmio = match map_mmio_gen2(mapper, info.dev, mmio_phys, BAR0_GEN2_MAP_BYTES) {
            Ok(m) => m,
            Err(e) => {
                log_warn!("[IWL2] map_mmio_gen2 thất bại: {}", e);
                return Err(e);
            }
        };
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_IF_CONFIG_REG as u64) as *const u32) };
        let _ = hw_rev; // check BAR0 sống
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_REV as u64) as *const u32) };
        if hw_rev == u32::MAX {
            return Err("iwlwifi-gen2: BAR0 không phản hồi (0xFFFFFFFF)");
        }

        log_info!(
            "[IWL2] enter probe dev=0x{:04x} hw_rev=0x{:08x}",
            info.device_id,
            hw_rev
        );

        // Tắt toàn bộ ngắt trước khi cấu hình.
        unsafe {
            write_volatile((mmio + CSR_INT_MASK as u64) as *mut u32, 0);
            write_volatile((mmio + CSR_INT as u64) as *mut u32, u32::MAX);
        }

        let Some(family) = IntelSiliconFamily::resolve_fuzzy(info.device_id, hw_rev) else {
            return Ok(None);
        };
        if family.dma_gen() != IntelDmaGen::Gen2Tfh {
            return Ok(None); // Gen 1 FH để iwlwifi.rs tự xử lý
        }

        let gp_cntrl = unsafe { read_volatile((mmio + CSR_GP_CNTRL as u64) as *const u32) };
        let rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;

        let provisional_mac = [
            0x02, 0x80, 0x86, info.dev.bus, info.dev.slot, (info.device_id & 0xFF) as u8,
        ];

        let mut default_chans = [0u8; 51];
        default_chans[..DEFAULT_SAFE_2G_CHANNELS.len()].copy_from_slice(&DEFAULT_SAFE_2G_CHANNELS);

        // --- Cấp phát DMA liên tục ---
        let phys_offset = mapper.phys_offset().as_u64();
        let mut this = Self {
            pci_dev: info.dev,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            hw_rev,
            family,
            stage: IwlGen2BringupStage::HwInitialized,
            rf_kill_blocked,
            loaded_fw_name: "",
            mmio,
            mac: provisional_mac,
            fw_version: [0; 48],
            fw_version_len: 0,
            phy_sku: 0,
            umac_scan_supported: false,
            umac_scan_active: false,
            n_scan_channels: DEFAULT_N_SCAN_CHANNELS,
            api_flags: [0; 4],
            capa_flags: [0; 4],
            cmd_write_idx: 0,
            data_tx_write_idx: 0,
            data_tx_cons_idx: 0,
            dbg_tx_logged: 0,
            dbg_tx_resp_logged: 0,
            rx_read_idx: 0,
            rx_write_posted: 0,
            rx_buf_offset: 0,
            phy_ctxt_added: false,
            phy_ctxt_band: 1,
            mac_ctxt_added: false,
            mac_is_assoc: false,
            session_prot_active: false,
            binding_added: false,
            ap_sta_added: false,
            data_txq_enabled: false,
            last_rx_gp2: 0,
            bss_timings: [BssTimingEntry::EMPTY; 16],
            bss_timing_cursor: 0,
            active_channel: 1,
            active_bssid: [0; 6],
            last_rssi_dbm: -60,
            last_rx_chan: 0,
            scan_cfg_ver: 0,
            scan_req_ver: 0,
            phy_ctxt_ver: 0,
            rlc_ver: 0,
            tlc_ver: 0,
            cmd_timeouts: 0,
            fw_crashed: false,
            init_complete_received: false,
            lmac_err_tbl_ptr: 0,
            umac_err_tbl_ptr: 0,
            valid_channels: default_chans,
            valid_channel_count: DEFAULT_SAFE_2G_CHANNELS.len(),
            ctx_info_phys: 0,
            ctx_info_virt: 0,
            rfh_free_bd_phys: 0,
            rfh_free_bd_virt: 0,
            rfh_used_bd_phys: 0,
            rfh_used_bd_virt: 0,
            rx_status_phys: 0,
            rx_status_virt: 0,
            rx_buf_base_phys: 0,
            rx_buf_base_virt: 0,
            tfd_cmd_phys: 0,
            tfd_cmd_virt: 0,
            cmd_buf_phys: 0,
            cmd_buf_virt: 0,
            tfd_data_phys: 0,
            tfd_data_virt: 0,
            tx_buf_phys: 0,
            tx_buf_virt: 0,
            fw_raw_phys: 0,
            fw_raw_virt: 0,
            fw_raw_len: 0,
            fw_dram_phys: 0,
            fw_dram_virt: 0,
            fw_dram_len: 0,
            scan_results: [ScannedNetwork::EMPTY; 16],
            scan_q_head: 0,
            scan_q_tail: 0,
            scan_q_count: 0,
            phys_offset,
            bundled_attempted: false,
            last_boot_err: None,
            bc_tbl_phys: 0,
            bc_tbl_virt: 0,
            pending_rx_phys: 0,
            pending_rx_virt: 0,
            pending_rx_lens: [0; GEN2_PENDING_RX_SLOTS],
            pending_rx_head: 0,
            pending_rx_count: 0,
            data_tx_qid: DATA_QUEUE_ID as u16,
            tx_rate_n_flags_ver: 1,
            scd_queue_cfg_ver: 0,
            mac_id: IWX_DEFAULT_MACID,
            mac_color: IWX_DEFAULT_COLOR,
            sta_id: IWX_STATION_ID,
            last_cmd_rsp: [0; 16],
            last_cmd_rsp_len: 0,
            dbg_rx_after_tx: 0,
            mpdus_dropped: 0,
            dbg_rx_retire: 0,
        };

        let alloc_dma =
            |a: &mut Self, count: usize, region: &'static str| -> Result<(u64, u64), &'static str> {
                match a.alloc_dma_pages(count, phys_offset) {
                    Some(p) => Ok(p),
                    None => {
                        log_warn!("[IWL2] alloc_dma thiếu vùng DMA: {}", region);
                        Err("không cấp phát đủ DMA")
                    }
                }
            };

        let (p, v) = alloc_dma(&mut this, GEN2_CTX_INFO_PAGES, "ctx_info")?;
        this.ctx_info_phys = p;
        this.ctx_info_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RFH_FREE_BD_PAGES, "rfh_free_bd")?;
        this.rfh_free_bd_phys = p;
        this.rfh_free_bd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RFH_USED_BD_PAGES, "rfh_used_bd")?;
        this.rfh_used_bd_phys = p;
        this.rfh_used_bd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RX_STATUS_PAGES, "rx_status")?;
        this.rx_status_phys = p;
        this.rx_status_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RX_BUF_PAGES, "rx_buf")?;
        this.rx_buf_base_phys = p;
        this.rx_buf_base_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TFD_CMD_PAGES, "tfd_cmd")?;
        this.tfd_cmd_phys = p;
        this.tfd_cmd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_CMD_BUF_PAGES, "cmd_buf")?;
        this.cmd_buf_phys = p;
        this.cmd_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TFD_DATA_PAGES, "tfd_data")?;
        this.tfd_data_phys = p;
        this.tfd_data_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TX_BUF_PAGES, "tx_buf")?;
        this.tx_buf_phys = p;
        this.tx_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_BC_TBL_PAGES, "bc_tbl")?;
        this.bc_tbl_phys = p;
        this.bc_tbl_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_PENDING_RX_PAGES, "pending_rx")?;
        this.pending_rx_phys = p;
        this.pending_rx_virt = v;

        // Nếu đã có ít nhất 1 firmware nhúng sẵn khớp một ứng viên của dòng silicon,
        // bỏ qua cấp phát GEN2_FW_RAW_PAGES (2 MiB) để tránh cạn vùng RAM DMA 32-bit liên tục;
        // fw_raw chỉ cần thiết khi nạp từ VFS (không có bundled).
        let has_bundled = lookup_bundled_firmware(family.firmware_candidates_with_device(info.device_id)).is_some();
        if !has_bundled {
            let (p, v) = alloc_dma(&mut this, GEN2_FW_RAW_PAGES, "fw_raw")?;
            this.fw_raw_phys = p;
            this.fw_raw_virt = v;
            this.fw_raw_len = GEN2_FW_RAW_PAGES * 4096;
        }
        let (p, v) = alloc_dma(&mut this, GEN2_FW_DRAM_PAGES, "fw_dram")?;
        this.fw_dram_phys = p;
        this.fw_dram_virt = v;
        this.fw_dram_len = GEN2_FW_DRAM_PAGES * 4096;

        // --- APM init Gen 2 ---
        if this.apm_init().is_err() {
            this.stage = IwlGen2BringupStage::HardwareInitFailed("APM init failed");
            return Err("iwlwifi-gen2: APM init thất bại");
        }
        this.stage = IwlGen2BringupStage::HwInitialized;
        this.try_read_wfmp_mac();

        serial_println!(
            "[IWLWIFI-GEN2] Probed {} ({:04x}:{:04x} hw_rev=0x{:08x}) rf_kill={} ctx=0x{:08x}",
            family.label(),
            info.vendor_id,
            info.device_id,
            hw_rev,
            if rf_kill_blocked { "BLOCKED" } else { "OPEN" },
            this.ctx_info_phys
        );
        log_info!(
            "[IWL2] probed {} device_id=0x{:04x} hw_rev=0x{:08x} rf_kill={}",
            family.label(),
            info.device_id,
            hw_rev,
            if rf_kill_blocked { "BLOCKED" } else { "OPEN" }
        );

        // Auto-boot thử từng firmware nhúng sẵn của dòng silicon (hr-b0 thất bại thì thử jf-b0, ...).
        if !rf_kill_blocked {
            let mut last_boot_err: Option<&'static str> = None;
            for &cand in family.firmware_candidates_with_device(info.device_id) {
                let Some((fw_name, fw_blob)) = lookup_bundled_firmware(&[cand]) else {
                    continue; // chưa nhúng sẵn bản này; có thể nạp từ VFS sau
                };
                log_info!("[IWL2] thử boot bundled ucode: {}", fw_name);
                match this.boot_ucode(fw_blob) {
                    Ok(()) => {
                        this.loaded_fw_name = fw_name;
                        log_info!("[IWL2] auto-boot bundled ucode OK: {}", fw_name);
                        serial_println!("[IWLWIFI-GEN2] Auto-boot bundled ucode OK: {}", fw_name);
                        break;
                    }
                    Err(err) => {
                        last_boot_err = Some(err);
                        log_warn!("[IWL2] boot bundled ucode thất bại: {} err={}", fw_name, err);
                        serial_println!(
                            "[IWLWIFI-GEN2] Auto-boot bundled ucode failed: {} err={}",
                            fw_name,
                            err
                        );
                    }
                }
            }
            this.bundled_attempted = true;
            this.last_boot_err = last_boot_err;
        }

        Ok(Some(this))
    }

    fn apm_init(&mut self) -> Result<(), &'static str> {
        if !self.prepare_card_hw() {
            log_warn!("[IWL2] apm_init thất bại: NIC_READY không phản hồi");
            return Err("iwlwifi-gen2: NIC_READY không phản hồi");
        }

        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER);
        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_L1A_NO_L0S_RX);
        self.set_bit(CSR_DBG_HPET_MEM_REG, 0xFFFF_0000);
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_HAP_WAKE_L1A);
        self.clear_bit(CSR_GIO_REG, CSR_GIO_L0S_ENABLED);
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
            log_warn!("[IWL2] apm_init thất bại: MAC_CLOCK_READY không phản hồi");
            return Err("iwlwifi-gen2: MAC_CLOCK_READY không phản hồi");
        }

        // Tắt/xóa mask ngắt chuẩn Gen 2 (if_iwx: iwx_nic_lock -> clear CSR_INT_MASK/MSIX).
        self.w32(CSR_INT_MASK, 0);
        self.w32(CSR_INT, u32::MAX);
        self.w32(CSR_INT_COALESCING, 0x40);
        // Bật MAC shadow registers cho HBUS_TARG_WRPTR (TX doorbells 0..19) và RFH WIDX_TRG (bit 31)
        // theo `iwx_nic_init()` trong if_iwx.c — nếu thiếu, doorbell RX/TX bị rớt khi MAC sleep!
        self.set_bit(CSR_MAC_SHADOW_REG_CTRL, 0x800F_FFFF);

        Ok(())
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

    /// Đọc địa chỉ MAC từ CSR BAR0: OTP (0x380/0x384), fallback STRAP (0x388/0x38C),
    /// rồi đảo byte theo `iwx_flip_hw_address()` trong if_iwx.c:
    ///   dest = [lo[3], lo[2], lo[1], lo[0], hi[1], hi[0]]  (lo = MAC_ADDR_0, hi = MAC_ADDR_1).
    /// Không cần grab_nic_access: CSR đọc trực tiếp qua MMIO.
    fn try_read_wfmp_mac(&mut self) {
        let read_csr = |lo_off: usize, hi_off: usize| -> Option<[u8; 6]> {
            let lo = self.r32(lo_off);
            let hi = self.r32(hi_off);
            let lo_b = lo.to_le_bytes();
            let hi_b = hi.to_le_bytes();
            // iwx_flip_hw_address: dest[0..4] = đảo 4 byte của mac_addr0, dest[4..6] = byte[1], byte[0] của mac_addr1.
            let mac = [lo_b[3], lo_b[2], lo_b[1], lo_b[0], hi_b[1], hi_b[0]];
            if mac == [0; 6] || mac == [0xFF; 6] || mac == [0x02, 0xCC, 0xAA, 0xFF, 0xEE, 0x00] {
                None
            } else if (mac[0] & 1) != 0 {
                None // multicast, không hợp lệ
            } else {
                Some(mac)
            }
        };
        // OTP ưu tiên, STRAP làm fallback (theo if_iwx.c).
        if let Some(mac) = read_csr(0x380, 0x384).or_else(|| read_csr(0x388, 0x38C)) {
            self.mac = mac;
            log_info!(
                "[IWL2] MAC từ CSR: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Context Info & Firmware Boot Gen 2
// ---------------------------------------------------------------------------

const DEFAULT_SAFE_2G_CHANNELS: [u8; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

/// Làm tròn `val` lên bội số của `align` (align phải là lũy thừa của 2).
#[inline]
fn round_up_to(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

impl IwlWifiGen2Card {
    /// Điền `iwl_context_info` theo đúng binary layout OpenBSD và copy các section RT firmware vào staging DMA.
    fn build_context_info(&mut self, parsed: &ParsedIwlFirmware, blob: &[u8]) -> Result<(), &'static str> {
        let ctx_bytes = self.ctx_info_virt as *mut u8;

        // Zero toàn bộ struct context_info trước khi điền (tránh rác bộ nhớ).
        unsafe {
            write_bytes(ctx_bytes, 0, core::mem::size_of::<IwlContextInfo>());
        }

        // Copy các section firmware vào staging DMA (fw_dram), mỗi section là một
        // khối liên tục (theo iwx_init_fw_sec trong if_iwx.c — KHÔNG tách chunk,
        // mỗi entry trong dram chỉ trỏ tới một section hoàn chỉnh).
        // Đọc từ `blob` (fw_raw) — KHÔNG BAO GIỜ ghi vào vùng mà blob đang trỏ tới.
        let mut lmac_count: usize = 0;
        let mut umac_count: usize = 0;
        let mut paging_count: usize = 0;
        let mut staging_off = 0usize;
        for sec in parsed.rt_img.active_sections() {
            let raw = sec.slice(blob);
            if staging_off + raw.len() > self.fw_dram_len {
                break; // fw_dram hết chỗ giữa section
            }
            let src = raw.as_ptr();
            let dst = (self.fw_dram_virt + staging_off as u64) as *mut u8;
            unsafe { core::ptr::copy(src, dst, raw.len()); }
            let buf_phys = self.fw_dram_phys + staging_off as u64;

            let dram_entry = |count: &mut usize, offset_base: usize| -> bool {
                if *count >= IWL_MAX_DRAM_ENTRY {
                    return false;
                }
                let dram_offset = CTX_INFO_DRAM_OFFSET + offset_base + *count * core::mem::size_of::<u64>();
                unsafe {
                    write_volatile(
                        (ctx_bytes as usize + dram_offset) as *mut u64,
                        buf_phys,
                    );
                }
                *count += 1;
                true
            };

            if sec.is_paging {
                if !dram_entry(&mut paging_count, CTX_INFO_DRAM_VIRTUAL_OFFSET) {
                    break;
                }
            } else {
                match sec.cpu_index {
                    0 => {
                        if !dram_entry(&mut lmac_count, CTX_INFO_DRAM_LMAC_OFFSET) {
                            break;
                        }
                    }
                    1 => {
                        if !dram_entry(&mut umac_count, CTX_INFO_DRAM_UMAC_OFFSET) {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            staging_off += raw.len();
        }
        fence(Ordering::SeqCst);

        // Log tổng số byte firmware đã copy vào fw_dram để kiểm tra không bị cắt cụt
        // bởi giới hạn fw_dram_len = 2 MiB.
        log_info!(
            "[IWL2] fw_dram staged={} bytes lmac={} umac={} paging={}",
            staging_off,
            lmac_count,
            umac_count,
            paging_count
        );

        unsafe {
            // version (offset 0, 8 bytes) — theo iwx_init_ctxt_info() trong if_iwx.c:
            // mac_id = hw_rev & 0xffff, version = 0, size = sizeof(*ctxt_info) / 4 (đơn vị dword) = 424.
            write_volatile(ctx_bytes.add(0) as *mut IwxContextInfoVersion, IwxContextInfoVersion {
                mac_id: (self.hw_rev & 0xFFFF) as u16,
                version: 0,
                size: (core::mem::size_of::<IwlContextInfo>() / 4) as u16,
                config: 0,
            });
            // control_flags (offset 8): RB_CB_SIZE_256 | TFD_FORMAT_LONG | RB_SIZE_4K = 0x0980.
            write_volatile(ctx_bytes.add(8) as *mut u32, CTXT_INFO_CONTROL_FLAGS);
            // reserved (offset 12): 0.
            write_volatile(ctx_bytes.add(12) as *mut u32, 0);
            // reserved0 (offset 16, 8 bytes): u64 = 0 (đã zero ở trên).
            // rbd_cfg (offset 24, 24 bytes).
            write_volatile(ctx_bytes.add(core::mem::offset_of!(IwlContextInfo, rbd_cfg)) as *mut IwxRbdCfg, IwxRbdCfg {
                free_rbd_addr: self.rfh_free_bd_phys,
                used_rbd_addr: self.rfh_used_bd_phys,
                status_wr_ptr: self.rx_status_phys,
            });
            // hcmd_cfg (offset 48, 16 bytes).
            write_volatile(ctx_bytes.add(core::mem::offset_of!(IwlContextInfo, hcmd_cfg)) as *mut IwxHcmdCfg, IwxHcmdCfg {
                cmd_queue_addr: self.tfd_cmd_phys,
                cmd_queue_size: GEN2_CMD_QUEUE_SIZE,
                reserved: [0u8; 7],
            });
            // reserved1 (offset 64, 16 bytes): [u32; 4] = 0 (đã zero ở trên).
            // dump_cfg (offset 80, 16 bytes): core_dump_addr/size = 0 (đã zero ở trên).
            // edbg_cfg (offset 96, 16 bytes): early debug = 0 (đã zero ở trên).
            // pnvm_cfg (offset 112, 16 bytes): platform NVM = 0 (đã zero ở trên).
            // reserved2 (offset 128, 64 bytes): 0 (đã zero ở trên).
            // dram (offset 192, 1536 bytes): đã điền umac_img/lmac_img/virtual_img trong vòng lặp trên.
        }

        // Log địa chỉ và kích thước của IwlContextInfo + offset các trường chính
        // để chẩn đoán trên máy thật.
        serial_println!(
            "[IWLWIFI-GEN2] context_info layout: size={} version_off={} control_flags_off={} reserved0_off={} rbd_cfg_off={} hcmd_cfg_off={} dump_cfg_off={} edbg_cfg_off={} pnvm_cfg_off={} dram_off={} reserved3_off={}",
            core::mem::size_of::<IwlContextInfo>(),
            core::mem::offset_of!(IwlContextInfo, version),
            core::mem::offset_of!(IwlContextInfo, control_flags),
            core::mem::offset_of!(IwlContextInfo, reserved0),
            core::mem::offset_of!(IwlContextInfo, rbd_cfg),
            core::mem::offset_of!(IwlContextInfo, hcmd_cfg),
            core::mem::offset_of!(IwlContextInfo, dump_cfg),
            core::mem::offset_of!(IwlContextInfo, edbg_cfg),
            core::mem::offset_of!(IwlContextInfo, pnvm_cfg),
            core::mem::offset_of!(IwlContextInfo, dram),
            core::mem::offset_of!(IwlContextInfo, reserved3),
        );
        log_info!(
            "[IWL2] context_info size={} rbd_cfg_off={} hcmd_cfg_off={} dram_off={}",
            core::mem::size_of::<IwlContextInfo>(),
            core::mem::offset_of!(IwlContextInfo, rbd_cfg),
            core::mem::offset_of!(IwlContextInfo, hcmd_cfg),
            core::mem::offset_of!(IwlContextInfo, dram),
        );

        // Free BD ring đã được cấp phát trong probe_fuzzy(); firmware tự cấu hình
        // RFH ring qua rbd_cfg trong context_info (giống iwx_nic_rx_init trong if_iwx.c).
        // Ở đây chỉ ghi địa chỉ context_info vào CSR_CTXT_INFO_BA trước khi kick_cpu().

        // Ghi địa chỉ vật lý 64-bit vào CSR_CTXT_INFO_BA (low/hi) trước khi kick_cpu().
        self.w32(CSR_CTXT_INFO_BA, (self.ctx_info_phys & 0xFFFF_FFFF) as u32);
        self.w32(CSR_CTXT_INFO_BA_HIGH, (self.ctx_info_phys >> 32) as u32);

        // Chốt trạng thái ngắt Gen 2 trước khi vào wait_for_alive().
        // Bật ALIVE | SW_ERR | HW_ERR để bắt lỗi firmware sớm (giống if_iwx.c).
        self.w32(CSR_INT_MASK, CSR_INT_BIT_ALIVE | CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR | (1 << 31));
        self.w32(CSR_INT, u32::MAX);
        fence(Ordering::SeqCst);

        let free_bd_count = RFH_RX_BUF_COUNT & !7;
        serial_println!(
            "[IWLWIFI-GEN2] context_info: control_flags=0x{:08x} free_rbd=0x{:08x} used_rbd=0x{:08x} status=0x{:08x} cmdq=0x{:08x} n_lmac={} n_umac={} n_paging={} n={}",
            CTXT_INFO_CONTROL_FLAGS, self.rfh_free_bd_phys, self.rfh_used_bd_phys, self.rx_status_phys,
            self.tfd_cmd_phys, lmac_count, umac_count, paging_count, free_bd_count
        );
        log_info!(
            "[IWL2] context_info n_lmac={} n_umac={} n_paging={} n={}",
            lmac_count,
            umac_count,
            paging_count,
            free_bd_count
        );
        Ok(())
    }

    /// Kích vi điều khiển trong card qua UREG_CPU_INIT_RUN (0xA05C44 = 1).
    fn kick_cpu(&self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            return Err("iwlwifi-gen2: không grab nic access khi kick CPU");
        }
        self.write_umac_prph_no_grab(UREG_CPU_INIT_RUN, UREG_CPU_INIT_RUN_VAL);
        self.release_nic_access();
        Ok(())
    }

    /// Đọc một gói từ vòng RFH RX Used ring: trả về (virt_addr của buffer, độ dài).
    /// Theo `iwx_rx_pkt()` trong if_iwx.c, với chip < AX210 (bao gồm AX201 QuZ), một
    /// RX buffer 4 KiB có thể chứa nhiều gói cách nhau `roundup(len, 0x40)`.
    /// `rx_buf_offset` lưu vị trí đọc trong buffer hiện tại; chỉ retire buffer
    /// (tăng `rx_read_idx`) khi gặp hết buffer, `len_n_flags == 0x5555_0000`, hoặc
    /// entry trống `(qid & !0x80) == 0 && idx == 0 && code == 0`.
    /// `rx_read_idx` và `closed_used` giữ trong phạm vi ring (`& 0xFF`).
    fn pop_next_rx_packet(&mut self) -> Option<(u64, usize)> {
        // Đọc closed_used_num từ rx_status qua địa chỉ ảo (read_volatile), trong phạm vi ring.
        let status = unsafe { &*(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = (unsafe { read_volatile(&status.closed_used_num) } as u16) & 0xFF;

        // rfh_used_bd là mảng u32 (4 byte/entry), index modulo kích thước ring.
        let used_bd_virt = self.v(self.rfh_used_bd_phys) as *const u32;

        loop {
            // Nếu chưa có buffer hiện tại (rx_buf_offset == 0), lấy entry kế tiếp từ used ring.
            // rx_read_idx chưa được tăng cho đến khi buffer hiện tại được tiêu thụ hết.
            if self.rx_buf_offset == 0 {
                if self.rx_read_idx == closed_used {
                    return None; // chưa có gói mới trong ring
                }
                // Đọc entry used BD (để đồng bộ, dù không dùng giá trị cho QuZ).
                let _entry = unsafe {
                    read_volatile(used_bd_virt.add(self.rx_read_idx as usize % RFH_RX_USED_BD_COUNT))
                };
                // rx_buf_offset = 0 đã đánh dấu bắt đầu buffer mới.
            }

            let rbid = self.rx_read_idx as usize % RFH_RX_BUF_COUNT;
            let buf_phys = self.rx_buf_base_phys + (rbid as u64) * RFH_RX_BUF_SIZE as u64;
            let buf_virt = self.v(buf_phys);
            let ptr = unsafe { (buf_virt as *mut u8).add(self.rx_buf_offset) };

            // Phải còn ít nhất 4 byte (len_n_flags) trong buffer.
            if self.rx_buf_offset + 4 > RFH_RX_BUF_SIZE {
                if self.data_txq_enabled && self.dbg_rx_retire < 8 {
                    self.dbg_rx_retire += 1;
                    log_info!("[IWL2] RX_RETIRE buf={} off={} lnf=N/A closed={}", rbid, self.rx_buf_offset, closed_used);
                }
                self.retire_rx_buffer();
                continue;
            }

            let len_n_flags = u32::from_le_bytes([
                unsafe { *ptr },
                unsafe { *ptr.add(1) },
                unsafe { *ptr.add(2) },
                unsafe { *ptr.add(3) },
            ]);

            // Entry trống / kết quả cũ: thoát buffer này.
            // code = IWX_WIDE_ID(flags, cmd) = (flags << 8) | cmd, nên code == 0 <=> flags == 0 && cmd == 0.
            let qid = unsafe { *ptr.add(7) } & 0x7F;
            let idx = unsafe { *ptr.add(6) };
            let flags = unsafe { *ptr.add(5) };
            let cmd = unsafe { *ptr.add(4) };
            let is_sentinel = len_n_flags == 0x5555_0000;
            let is_empty_hdr = qid == 0 && idx == 0 && flags == 0 && cmd == 0;
            if is_sentinel || is_empty_hdr {
                // Không cảnh báo nếu đây là kết thúc buffer bình thường sau khi đã đọc >= 1 gói
                // (retire_rx_buffer() đã zero toàn bộ 4 KiB nên phần đuôi luôn là is_empty_hdr).
                if self.rx_buf_offset == 0 {
                    log_warn!("[IWL2] RX drop buf={} off={} lnf=0x{:08X} b4={}:{}:{}:{}",
                        rbid, self.rx_buf_offset, len_n_flags, cmd, flags, idx, qid);
                }
                if self.data_txq_enabled && self.dbg_rx_retire < 8 {
                    self.dbg_rx_retire += 1;
                    log_info!("[IWL2] RX_RETIRE buf={} off={} lnf={:08x} closed={}", rbid, self.rx_buf_offset, len_n_flags, closed_used);
                }
                self.retire_rx_buffer();
                continue;
            }

            let pkt_len = (len_n_flags & 0x3FFF) as usize;
            let total_bytes = 4 + pkt_len;
            if pkt_len < 4 || self.rx_buf_offset + total_bytes > RFH_RX_BUF_SIZE {
                // Gói hỏng hoặc vượt quá phần còn lại của buffer: retire buffer này.
                log_warn!("[IWL2] RX drop buf={} off={} lnf=0x{:08X} b4={}:{}:{}:{}",
                    rbid, self.rx_buf_offset, len_n_flags, cmd, flags, idx, qid);
                if self.data_txq_enabled && self.dbg_rx_retire < 8 {
                    self.dbg_rx_retire += 1;
                    log_info!("[IWL2] RX_RETIRE buf={} off={} lnf={:08x} closed={}", rbid, self.rx_buf_offset, len_n_flags, closed_used);
                }
                self.retire_rx_buffer();
                continue;
            }

            // Có gói hợp lệ tại rx_buf_offset. Tiến con trỏ qua gói này, căn lề 0x40
            // theo iwx_rx_pkt (roundup(len, IWX_FH_RSCSR_FRAME_ALIGN)).
            let pkt_virt = buf_virt + self.rx_buf_offset as u64;
            let next_offset = round_up_to(self.rx_buf_offset + total_bytes, 0x40);
            if next_offset >= RFH_RX_BUF_SIZE {
                // Đánh dấu đã hết buffer, caller sẽ đọc xong pkt_virt rồi lần sau retire.
                self.rx_buf_offset = RFH_RX_BUF_SIZE;
            } else {
                self.rx_buf_offset = next_offset;
            }
            return Some((pkt_virt, total_bytes));
        }
    }

    /// Trả buffer hiện tại (chỉ bởi `rx_read_idx`) về free BD ring (địa chỉ vật lý thuần,
    /// KHÔNG nhúng rbid), cập nhật `rx_write_posted`, ghi `WIDX_TRG` khi đạt bội số của 8,
    /// rồi tăng `rx_read_idx` và reset `rx_buf_offset`.
    fn retire_rx_buffer(&mut self) {
        let buf_phys = self.rx_buf_base_phys
            + (self.rx_read_idx as usize % RFH_RX_BUF_COUNT) as u64 * RFH_RX_BUF_SIZE as u64;
        let buf_virt = self.v(buf_phys);
        // Zero toàn bộ buffer 4 KiB trước khi đẩy lại vào free_bd, tránh rác dữ liệu cũ.
        unsafe { write_bytes(buf_virt as *mut u8, 0, RFH_RX_BUF_SIZE); }
        let free_bd_virt = self.v(self.rfh_free_bd_phys) as *mut u64;
        let free_idx = self.rx_write_posted as usize % RFH_RX_FREE_BD_COUNT;
        unsafe { write_volatile(free_bd_virt.add(free_idx), buf_phys); }
        fence(Ordering::SeqCst);
        self.rx_write_posted = (self.rx_write_posted + 1) % (RFH_RX_FREE_BD_COUNT as u16);
        // Chỉ ghi WIDX_TRG khi đạt bội số của 8.
        if (self.rx_write_posted & 7) == 0 {
            self.w32(0x1C80, self.rx_write_posted as u32); // RFH_Q0_FRBDCB_WIDX_TRG
        }
        self.rx_read_idx = (self.rx_read_idx + 1) & 0xFF;
        self.rx_buf_offset = 0;
    }

    /// Đợi gói ALIVE (0x01) trên vòng RFH RX Used ring.
    fn wait_for_alive(&mut self, timeout_ms: u32) -> Result<(), &'static str> {
        let mut waited = 0u32;
        while waited < timeout_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX
                && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
            {
                self.w32(CSR_INT, csr_int);
                // Chẩn đoán CPU ngay khi gặp SW_ERR/HW_ERR (không chờ đến timeout).
                let (umac_pc, lmac_pc, gp, msix_causes) =
                    if self.grab_nic_access() {
                        let umac_pc = self.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                        let lmac_pc = self.read_prph_no_grab(LMAC1_CURRENT_PC);
                        let gp = self.r32(CSR_GP_CNTRL);
                        let msix_causes = self.r32(CSR_MSIX_FH_INT_CAUSES_AD);
                        self.release_nic_access();
                        (umac_pc, lmac_pc, gp, msix_causes)
                    } else {
                        (0, 0, 0, 0)
                    };
                log_warn!(
                    "[IWL2] wait_for_alive lỗi CSR_INT=0x{:08x} SW_ERR/HW_ERR umac_pc=0x{:08x} lmac_pc=0x{:08x} gp=0x{:08x} msix=0x{:08x}",
                    csr_int, umac_pc, lmac_pc, gp, msix_causes
                );
                return Err("iwlwifi-gen2: SW_ERR/HW_ERR khi đợi ALIVE");
            }
            self.w32(CSR_INT, csr_int); // ack

            // Nếu RFH DMA đã được firmware bật (bit 31 của RFH_RXF_DMA_CFG) nhưng
            // RFH_Q0_FRBDCB_WIDX lại về 0 (firmware reset sau khi kick CPU), ghi lại
            // WIDX_TRG để DMA có buffer trống và có thể đẩy gói ALIVE về host.
            if csr_int != u32::MAX {
                if self.grab_nic_access() {
                    let dma_cfg = self.read_prph_no_grab(RFH_RXF_DMA_CFG);
                    let frbd_widx = self.read_prph_no_grab(RFH_Q0_FRBDCB_WIDX);
                    if (dma_cfg & RFH_DMA_EN_ENABLE_VAL) != 0 && frbd_widx == 0 {
                        self.w32(RFH_Q0_FRBDCB_WIDX_TRG, RFH_RX_BUF_COUNT as u32);
                    }
                    self.release_nic_access();
                }
            }

            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes < 12 {
                    continue;
                }
                let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                let cmd_id = pkt[4];
                let group_id = pkt[5];
                // Log mọi gói RX đầu tiên đọc được để chẩn đoán ALIVE (theo if_iwx.c).
                serial_println!(
                    "[IWLWIFI-GEN2] RX pkt cmd_id=0x{:02x} group_id=0x{:02x} len={}",
                    cmd_id, group_id, total_bytes
                );
                if cmd_id == MVM_CMD_ALIVE && group_id == 0 && total_bytes >= 12 {
                    let status = u16::from_le_bytes([pkt[8], pkt[9]]);
                    // struct iwx_alive_resp_v6 (if_iwxreg.h) = 144 bytes, khớp payload 152 - 8 byte header.
                    // Offset tính từ đầu payload (pkt[8] là byte đầu tiên của struct):
                    //   20 = lmac_data[0].dbg_ptrs.error_event_table_ptr
                    //   108 = umac_data.dbg_ptrs.error_info_addr
                    if total_bytes >= 120 {
                        self.lmac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[8 + 20], pkt[8 + 21], pkt[8 + 22], pkt[8 + 23]]);
                        self.umac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[8 + 108], pkt[8 + 109], pkt[8 + 110], pkt[8 + 111]]);
                    }
                    serial_println!(
                        "[IWLWIFI-GEN2] ALIVE status=0x{:04x} len={} lmac_err=0x{:08x} umac_err=0x{:08x}",
                        status, total_bytes, self.lmac_err_tbl_ptr, self.umac_err_tbl_ptr
                    );
                    log_info!("[IWL2] ALIVE ptrs lmac_err=0x{:08x} umac_err=0x{:08x}",
                        self.lmac_err_tbl_ptr, self.umac_err_tbl_ptr);
                    if status == IWL_ALIVE_STATUS_OK {
                        log_info!("[IWL2] ALIVE status=0x{:04x} len={}", status, total_bytes);
                        return Ok(());
                    }
                    log_warn!(
                        "[IWL2] ALIVE trả về status khác 0xCAFE: status=0x{:04x} len={}",
                        status,
                        total_bytes
                    );
                    return Err("iwlwifi-gen2: ALIVE trả về status khác 0xCAFE");
                }
            }

            delay_ms(2);
            waited += 2;
        }

        let csr_int = self.r32(CSR_INT);
        let status = unsafe { &*(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = (unsafe { read_volatile(&status.closed_used_num) } as u16) & 0x0FFF;

        // Chẩn đoán CPU khi ALIVE timeout (giống if_iwx.c: iwx_nic_rx_init + iwx_init_ctxt_info).
        let (umac_pc, lmac_pc, gp, reset_reg, msix_causes, rfrbd_ridx, rurbd_widx,
             rfh_dma_cfg, rfh_rxq_active, frbd_widx, int_mask, ureg_chick) =
            if self.grab_nic_access() {
                let umac_pc = self.read_prph_no_grab(UMAC_CURRENT_PC);
                let lmac_pc = self.read_prph_no_grab(LMAC1_CURRENT_PC);
                let gp = self.r32(CSR_GP_CNTRL);
                let reset_reg = self.r32(CSR_RESET);
                let msix_causes = self.r32(CSR_MSIX_FH_INT_CAUSES_AD);
                let rfrbd_ridx = self.read_prph_no_grab(RFH_Q0_FRBDCB_RIDX);
                let rurbd_widx = self.read_prph_no_grab(RFH_Q0_URBDCB_WIDX);
                let rfh_dma_cfg = self.read_prph_no_grab(RFH_RXF_DMA_CFG);
                let rfh_rxq_active = self.read_prph_no_grab(RFH_RXF_RXQ_ACTIVE);
                let frbd_widx = self.read_prph_no_grab(RFH_Q0_FRBDCB_WIDX);
                let int_mask = self.r32(CSR_INT_MASK);
                let ureg_chick = self.read_umac_prph_no_grab(UREG_CHICK);
                self.release_nic_access();
                (umac_pc, lmac_pc, gp, reset_reg, msix_causes, rfrbd_ridx, rurbd_widx,
                 rfh_dma_cfg, rfh_rxq_active, frbd_widx, int_mask, ureg_chick)
            } else {
                (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
            };

        log_warn!(
            "[IWL2] ALIVE TO int=0x{:08x} closed={} umac_pc=0x{:08x} lmac_pc=0x{:08x} gp=0x{:08x} reset=0x{:08x} msix=0x{:08x} frbd_ridx=0x{:08x} urbd_widx=0x{:08x}",
            csr_int,
            closed_used,
            umac_pc,
            lmac_pc,
            gp,
            reset_reg,
            msix_causes,
            rfrbd_ridx,
            rurbd_widx
        );
        log_warn!(
            "[IWL2] RFH diag dma_cfg=0x{:08x} rxq_active=0x{:08x} frbd_widx=0x{:08x} int_mask=0x{:08x} ureg_chick=0x{:08x}",
            rfh_dma_cfg, rfh_rxq_active, frbd_widx, int_mask, ureg_chick
        );
        Err("iwlwifi-gen2: hết thời gian chờ gói ALIVE từ card Wi-Fi")
    }

    /// Nạp + khởi động firmware Gen 2 từ blob `.ucode`.
    fn boot_ucode(&mut self, image: &[u8]) -> Result<(), &'static str> {
        // Reset con trœur vòng RX/TX và xóa trạng thái RX cũ trước mỗi lần nạp firmware,
        // tránh entry used/free BD còn lại từ lần trước gây kẹt/lẫn gói sau reset.
        self.rx_read_idx = 0;
        self.rx_write_posted = 0;
        self.rx_buf_offset = 0;
        self.cmd_write_idx = 0;
        self.data_tx_write_idx = 0;
        self.data_tx_cons_idx = 0;
        self.dbg_tx_logged = 0;
        self.dbg_tx_resp_logged = 0;
        self.init_complete_received = false;
        self.cmd_timeouts = 0;
        self.fw_crashed = false;
        self.phy_ctxt_added = false;
        self.phy_ctxt_band = 1;
        self.mac_ctxt_added = false;
        self.mac_is_assoc = false;
        self.session_prot_active = false;
        self.binding_added = false;
        self.ap_sta_added = false;
        self.data_txq_enabled = false;
        self.last_rx_gp2 = 0;
        self.sta_id = IWX_STATION_ID;
        self.mac_id = IWX_DEFAULT_MACID;
        self.mac_color = IWX_DEFAULT_COLOR;
        self.data_tx_qid = DATA_QUEUE_ID as u16;
        self.last_cmd_rsp = [0; 16];
        self.last_cmd_rsp_len = 0;
        self.dbg_rx_after_tx = 0;
        self.mpdus_dropped = 0;
        self.dbg_rx_retire = 0;
        self.pending_rx_head = 0;
        self.pending_rx_count = 0;
        if self.rx_status_virt != 0 {
            unsafe {
                write_bytes(self.rx_status_virt as *mut u8, 0, core::mem::size_of::<Gen2RxStatus>());
            }
        }
        if self.rfh_used_bd_virt != 0 {
            unsafe {
                write_bytes(
                    self.rfh_used_bd_virt as *mut u8,
                    0,
                    RFH_RX_USED_BD_COUNT * core::mem::size_of::<u32>(),
                );
            }
        }
        fence(Ordering::SeqCst);

        self.stop_master_and_reset();
        self.apm_init()?;

        let parsed = parse_iwl_ucode(image).map_err(|e| {
            let err_name: &str = match e {
                TlvParseError::BufferTooShort => "BufferTooShort",
                TlvParseError::BadMagic => "BadMagic",
                TlvParseError::TruncatedTlv { .. } => "TruncatedTlv",
                TlvParseError::MalformedSection { .. } => "MalformedSection",
                TlvParseError::TooManySections => "TooManySections",
                TlvParseError::MissingRuntimeImage => "MissingRuntimeImage",
            };
            log_warn!(
                "[IWL2] parse_iwl_ucode err={} len={}",
                err_name,
                image.len()
            );
            serial_println!("[IWLWIFI-GEN2] parse_iwl_ucode lỗi: {:?}", e);
            "iwlwifi-gen2: phân tích firmware thất bại"
        })?;

        self.phy_sku = parsed.phy_sku;
        self.n_scan_channels = parsed.n_scan_channels;
        self.api_flags = parsed.api_flags;
        self.capa_flags = parsed.capa_flags;

        // Cấu hình radio step/dash/type từ phy_sku vào CSR_HW_IF_CONFIG_REG và bật lại
        // CSR_MAC_SHADOW_REG_CTRL = 0x800FFFFF (theo iwx_nic_init() trong if_iwx.c).
        self.nic_config();
        self.set_bit(CSR_MAC_SHADOW_REG_CTRL, 0x800F_FFFF);

        // Khởi tạo RFH RX theo iwx_nic_rx_init() trong if_iwx.c:
        // Chỉ thiết lập khoảng cách ngắt; KHÔNG ghi các thanh ghi PRPH RFH
        // (firmware tự cấu hình RFH từ context_info.rbd_cfg sau khi kick CPU).
        // Pre-fill 32 buffer vào rfh_free_bd RAM (địa chỉ vật lý thuần, KHÔNG nhúng rbid).
        self.prefill_rfh_free_bd();
        self.w32(RFH_Q0_FRBDCB_WIDX_TRG, RFH_RX_BUF_COUNT as u32); // ghi WIDX_TRG trước khi chờ ALIVE

        // Tắt MSI-X và bật MSI legacy trong UREG_CHICK qua PRPH (theo iwx_conf_msix_hw
        // trong if_iwx.c: xóa MSIX_ENABLE bit 25, bật MSI_ENABLE bit 24).
        // Card sẽ báo ngắt qua CSR_INT (0x008) thay vì MSI-X. Chỉ sửa UREG_CHICK,
        // KHÔNG đụng các thanh ghi PRPH RFH (gây SW_ERR nếu ghi trước kick_cpu()).
        if self.grab_nic_access() {
            let chick = self.read_umac_prph_no_grab(UREG_CHICK);
            let chick_new = (chick & !UREG_CHICK_MSIX_ENABLE) | UREG_CHICK_MSI_ENABLE;
            self.write_umac_prph_no_grab(UREG_CHICK, chick_new);
            self.release_nic_access();
        }

        self.build_context_info(&parsed, image)?;

        // Kích CPU, sau đó đợi ALIVE.
        self.kick_cpu()?;
        // Re-ghi WIDX_TRG sau khi kick CPU: firmware UMAC có thể reset khối RFH DMA
        // (xóa giá trị WIDX_TRG đã ghi trước đó) trước khi bật bit DMA_EN.
        self.w32(RFH_Q0_FRBDCB_WIDX_TRG, RFH_RX_BUF_COUNT as u32);
        log_info!(
            "[IWL2] kick_cpu prph_msk=0x{:08x} umac_off=0x{:08x} run_addr=0x{:08x}",
            self.prph_mask(),
            self.umac_prph_offset(),
            UREG_CPU_INIT_RUN + self.umac_prph_offset()
        );
        self.wait_for_alive(1500)?;

        // Theo iwx_run_init_mvm_ucode() trong if_iwx.c, sau ALIVE cần gửi theo thứ tự:
        // 1. INIT_EXTENDED_CFG_CMD (SYSTEM_GROUP, cmd=0x03), init_flags = IWX_INIT_NVM = 2
        // 2. NVM_ACCESS_COMPLETE (REGULATORY_AND_NVM_GROUP, cmd=0x00), payload [0,0,0,0]
        // 3. wait_for_init_complete(1500) chờ thông báo INIT_COMPLETE từ firmware
        // TX_ANT_CFG và PHY_CONFIGURATION được gửi SAU INIT_COMPLETE (trong iwx_init() của if_iwx.c),
        // KHÔNG gửi trước INIT_COMPLETE.
        // Bỏ qua NVM_GET_INFO ở pha boot để tránh LMAC đọc NVM trống trên CNVi AX201.
        self.send_init_extended_cfg()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau INIT_EXTENDED_CFG");
        }
        self.send_nvm_access_complete()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau NVM_ACCESS_COMPLETE");
        }
        self.wait_for_init_complete(1500)?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash khi chờ INIT_COMPLETE");
        }

        // TX_ANT_CFG và PHY_CONFIGURATION sau INIT_COMPLETE (khớp if_iwx.c: iwx_init()).
        // TX_ANT_CFG và PHY_CONFIGURATION được gửi SAU INIT_COMPLETE (trong iwx_init() của if_iwx.c),
        // KHÔNG gửi trước INIT_COMPLETE.
        // Bỏ qua NVM_GET_INFO ở pha boot để tránh LMAC đọc NVM trống trên CNVi AX201.
        //
        // Trên AX201 (0x06F0, dòng QuZ) sc_tx_with_siso_diversity = 0 nên iwx_init_hw()
        // KHÔNG gọi iwx_send_phy_cfg_cmd() — PHY_CONFIGURATION là nguyên nhân crash
        // hiện tại, do đó bỏ nó (chỉ gửi khi có cờ siso diversity, chưa theo dõi ở đây).
        self.send_tx_ant_cfg()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau TX_ANT_CFG");
        }

        // Chuỗi lệnh init tối thiểu theo iwx_init_hw() (if_iwx.c), gửi ngay sau TX_ANT_CFG.
        // Nếu bất kỳ lệnh nào làm firmware crash thì trả Err ngay, KHÔNG set RuntimeReady.
        self.send_bt_init_conf()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau BT_CONFIG");
        }
        self.send_soc_conf()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau SOC_CONFIGURATION");
        }
        // MCC_UPDATE_CMD theo iwx_send_update_mcc_cmd() trong if_iwx.c (chỉ nếu LAR_SUPPORT).
        if self.capa_flags[0] & (1u32 << IWL_CAPA_LAR_SUPPORT) != 0
            || self.capa_flags[0] & (1u32 << IWL_CAPA_LAR_MULTI_MCC) != 0
        {
            self.send_mcc_update()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen2: firmware crash sau MCC_UPDATE");
            }
        }
        if self.capa_flags[0] & (1u32 << IWL_CAPA_DQA_SUPPORT) != 0 {
            self.send_dqa_enable()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen2: firmware crash sau DQA_ENABLE");
            }
        }
        if self.capa_flags[2] & (1u32 << (IWL_CAPA_CT_KILL_BY_FW - 64)) != 0 {
            self.send_temp_report_ths()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen2: firmware crash sau TEMP_REPORT_THS");
            }
        }
        // Tra cứu phiên bản lệnh firmware từ TLV_CMD_VERSIONS (48).
        let scan_cfg_ver = parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_SCAN_CFG).unwrap_or(0);
        let scan_req_ver = parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_SCAN_REQ_UMAC).unwrap_or(0);
        let phy_ctxt_ver = parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_PHY_CONTEXT).unwrap_or(0);
        let rlc_ver = parsed.lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_RLC_CONFIG).unwrap_or(0);
        let tlc_ver = parsed.lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_TLC_MNG_CONFIG).unwrap_or(0);
        let scd_queue_cfg_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_SCD_QUEUE_CFG_V3).unwrap_or(0);
        let tx_notif_ver = parsed.lookup_notif_ver(MVM_GROUP_LONG, MVM_CMD_TX).unwrap_or(0);
        // Các lệnh cần cho giai đoạn kết nối 802.11 (theo if_iwxreg.h).
        let mac_ctxt_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_MAC_CONTEXT).unwrap_or(0);
        let binding_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_BINDING_CMD).unwrap_or(0);
        let add_sta_ver = parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_ADD_STA).unwrap_or(0);
        let session_prot_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_MAC_CONF, MVM_CMD_SESSION_PROTECTION).unwrap_or(0);
        let quota_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_TIME_QUOTA).unwrap_or(0);
        let sf_cfg_ver =
            parsed.lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_SF_CFG).unwrap_or(0);
        self.scan_cfg_ver = scan_cfg_ver;
        self.scan_req_ver = scan_req_ver;
        self.phy_ctxt_ver = phy_ctxt_ver;
        self.rlc_ver = rlc_ver;
        self.tlc_ver = tlc_ver;
        self.scd_queue_cfg_ver = scd_queue_cfg_ver;
        self.tx_rate_n_flags_ver = if tx_notif_ver > 6 { 2 } else { 1 };
        // log_info! chỉ in tối đa 8 `{}` trên mỗi dòng → chia thành 2 dòng để không bị cắt SESSION_PROT/TX_NOTIF/RNF_VER.
        log_info!(
            "[IWL2] cmd_ver: SCAN_CFG={} SCAN_REQ_UMAC={} PHY_CONTEXT={} RLC_CONFIG={} SCD_QUEUE_CFG={} MAC_CONTEXT={} BINDING={} ADD_STA={}",
            scan_cfg_ver, scan_req_ver, phy_ctxt_ver, rlc_ver, scd_queue_cfg_ver,
            mac_ctxt_ver, binding_ver, add_sta_ver
        );
        log_info!(
            "[IWL2] cmd_ver2: SESSION_PROT={} TX_NOTIF={} RNF_VER={} TLC={} QUOTA={} SF_CFG={}",
            session_prot_ver, tx_notif_ver, self.tx_rate_n_flags_ver, tlc_ver, quota_ver, sf_cfg_ver
        );

        // Gửi PHY_CONTEXT (×3) + RLC_CONFIG (version=2 cho từng PHY 0..2) theo iwx_init_hw() (if_iwx.c),
        // ngay trước SCAN_CFG_CMD, nếu firmware hỗ trợ (cmd_ver 3 hoặc 4).
        if phy_ctxt_ver == 3 || phy_ctxt_ver == 4 {
            for id in 0u8..3 {
                self.send_phy_ctxt(id, 1)?;
                if self.fw_crashed {
                    return Err("iwlwifi-gen2: firmware crash sau PHY_CONTEXT");
                }
                if rlc_ver == 2 {
                    self.send_rlc_config(id as u32)?;
                    if self.fw_crashed {
                        return Err("iwlwifi-gen2: firmware crash sau RLC_CONFIG");
                    }
                }
            }
            // Sau PHY_CONTEXT ADD id=0 thành công, đánh dấu đã thêm để program_radio_channel
            // gửi MODIFY thay vì ADD trùng khi đổi kênh.
            self.phy_ctxt_added = true;
            self.phy_ctxt_band = 1;
        }

        // LTR_CONFIG theo iwx_config_ltr() trong if_iwx.c (chỉ nếu SOC_LATENCY_SUPPORT).
        if self.capa_flags[1] & (1u32 << (IWL_CAPA_SOC_LATENCY_SUPPORT - 32)) != 0 {
            self.send_ltr_config()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen2: firmware crash sau LTR_CONFIG");
            }
        }

        // Lưu ý theo `iwx_init_hw()` trong if_iwx.c: KHÔNG gửi TIME_QUOTA_CMD hay SF_CFG_CMD ở pha boot!
        // (Firmware -77 dùng TIME_QUOTA v2 64B và SF_CFG yêu cầu watermark/timeout hợp lệ sau khi Associate).

        self.send_power_table()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau POWER_TABLE_CMD");
        }
        self.send_scan_cfg()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau SCAN_CFG_CMD");
        }
        self.send_disable_beacon_filter()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen2: firmware crash sau BEACON_FILTER_CMD");
        }

        self.stage = IwlGen2BringupStage::RuntimeReady;
        serial_println!("[IWLWIFI-GEN2] Firmware ALIVE + runtime init OK");
        Ok(())
    }

    /// Gửi INIT_EXTENDED_CFG_CMD (opcode 0x03, group SYSTEM_GROUP 0x02).
    /// Payload 4 byte: init_flags = IWX_INIT_NVM = 2 (1 << 1, theo iwx_run_init_mvm_ucode trong if_iwx.c).
    fn send_init_extended_cfg(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [2, 0, 0, 0];
        let ok = self.send_host_cmd_sync(MVM_CMD_INIT_EXTENDED_CFG, MVM_GROUP_SYSTEM, &payload, 300);
        if !ok {
            log_warn!("[IWL2] INIT_EXTENDED_CFG từ chối (có thể bỏ qua)");
        }
        Ok(())
    }

    /// Gửi NVM_ACCESS_COMPLETE (opcode 0x00, group REGULATORY_AND_NVM_GROUP 0x0C).
    /// Payload 4 byte [0,0,0,0] theo iwx_run_init_mvm_ucode trong if_iwx.c.
    ///
    /// Dùng send_host_cmd_sync (không phải enqueue_host_cmd) để tiêu thụ đúng ACK
    /// của idx=1 trước khi gửi lệnh kế tiếp (TX_ANT_CFG idx=2), giống iwx_run_init_mvm_ucode()
    /// trong if_iwx.c.
    fn send_nvm_access_complete(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0, 0, 0, 0];
        let _ok = self.send_host_cmd_sync(MVM_CMD_NVM_ACCESS_COMPLETE, MVM_GROUP_REGULATORY_AND_NVM, &payload, 300);
        log_info!("[IWL2] NVM_ACCESS_COMPLETE gửi (grp=0x{:02x} cmd=0x{:02x})",
            MVM_GROUP_REGULATORY_AND_NVM, MVM_CMD_NVM_ACCESS_COMPLETE);
        Ok(())
    }

    /// Chờ thông báo INIT_COMPLETE từ firmware sau khi gửi INIT_EXTENDED_CFG
    //  và NVM_ACCESS_COMPLETE (theo iwx_run_init_mvm_ucode trong if_iwx.c).
    fn wait_for_init_complete(&mut self, timeout_ms: u32) -> Result<(), &'static str> {
        // Nếu INIT_COMPLETE đã đến qua notification (ví dụ trong khi chờ NVM_ACCESS_COMPLETE),
        // coi như đã thành công ngay, không cần chờ timeout.
        if self.init_complete_received {
            log_info!("[IWL2] INIT_COMPLETE đã nhận trước đó (notif), bỏ qua chờ");
            return Ok(());
        }

        let mut waited = 0u32;
        while waited < timeout_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX
                && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
            {
                self.fw_crashed = true;
                self.w32(CSR_INT, csr_int);
                log_warn!(
                    "[IWL2] wait_for_init_complete lỗi CSR_INT=0x{:08x} SW_ERR/HW_ERR",
                    csr_int
                );
                return Err("iwlwifi-gen2: SW_ERR/HW_ERR khi chờ INIT_COMPLETE");
            }
            self.w32(CSR_INT, csr_int);

            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes < 8 {
                    continue;
                }
                let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                self.handle_common_notif(pkt); // set init_complete_received nếu là INIT_COMPLETE
                if self.init_complete_received {
                    log_info!("[IWL2] INIT_COMPLETE notification nhận được");
                    return Ok(());
                }
                let r_cmd = pkt[4];
                let r_grp = pkt[5];
                // Log mọi thông báo RX nhận được khi chờ INIT_COMPLETE.
                log_info!("[IWL2] RX notify cmd=0x{:02x} grp=0x{:02x} len={}",
                    r_cmd, r_grp, total_bytes);
            }

            delay_ms(2);
            waited += 2;
        }
        log_warn!("[IWL2] wait_for_init_complete timeout sau {}ms", timeout_ms);
        Err("iwlwifi-gen2: hết thời gian chờ thông báo INIT_COMPLETE từ firmware")
    }

    /// Gửi NVM_GET_INFO (opcode 0x02, group REGULATORY_AND_NVM_GROUP 0x03).
    /// Payload 4 byte [0,0,0,0] theo iwx_nvm_get() trong if_iwx.c.
    fn send_nvm_get_info(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0, 0, 0, 0];
        let _ok = self.send_host_cmd_sync(MVM_CMD_NVM_GET_INFO, MVM_GROUP_REGULATORY_AND_NVM, &payload, 300);
        Ok(())
    }

    /// Gửi TX_ANT_CFG (opcode 0x98, group LEGACY 0x00).
    fn send_tx_ant_cfg(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [self.valid_tx_ant(), 0, 0, 0]; // bit 16-19 của phy_sku, fallback 0x03
        let ok = self.send_host_cmd_sync(MVM_CMD_TX_ANT_CFG, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] TX_ANT_CFG ok={}", ok);
        Ok(())
    }

    /// Trả số kênh TX hợp lệ từ bit [16:19] của phy_sku (IWX_FW_PHY_CFG_TX_CHAIN_POS = 16, mask 0xF).
    /// Nếu bit về 0 (không rõ), fallback 0x03 (ant A+B) theo if_iwxreg.h.
    fn valid_tx_ant(&self) -> u8 {
        let ant = ((self.phy_sku >> 16) & 0xF) as u8;
        if ant == 0 { 0x03 } else { ant }
    }

    /// Trả số kênh RX hợp lệ từ bit [20:23] của phy_sku (IWX_FW_PHY_CFG_RX_CHAIN_POS = 20, mask 0xF).
    /// Nếu bit về 0 (không rõ), fallback 0x03 (ant A+B).
    fn valid_rx_ant(&self) -> u8 {
        let ant = ((self.phy_sku >> 20) & 0xF) as u8;
        if ant == 0 { 0x03 } else { ant }
    }

    /// Tính `rxchain_info` theo `iwx_phy_send_rlc()` / `iwx_init_hw()` trong `ref/iwx/if_iwx.c`:
    /// `valid_rx_ant` ở bit `IWX_PHY_RX_CHAIN_VALID_POS`, `idle_cnt = 1`, `active_cnt = 1`
    /// (1x1 mặc định an toàn trên mọi kênh 20 MHz, khớp chính xác `iwx_phy_send_rlc(sc, phyctxt, 1, 1)`).
    fn phy_rxchain_info(&self) -> u32 {
        let valid = self.valid_rx_ant() as u32;
        (valid << IWX_PHY_RX_CHAIN_VALID_POS)
            | (1u32 << IWX_PHY_RX_CHAIN_CNT_POS)
            | (1u32 << IWX_PHY_RX_CHAIN_MIMO_CNT_POS)
    }

    /// Giá trị `rxchain_info` đặt trong `PHY_CONTEXT_CMD`: theo `iwx_phy_ctxt_cmd_uhb_v3_v4()`
    /// (`if_iwx.c:5128`), khi `phy_ctxt_ver >= 4` hoặc `rlc_ver == 2`, trường này là reserved (`0`)
    /// và chuỗi thu RX được bật qua `RLC_CONFIG_CMD` (version 2)!
    fn phy_ctxt_cmd_rxchain_info(&self) -> u32 {
        if self.phy_ctxt_ver < 4 && self.rlc_ver != 2 {
            self.phy_rxchain_info()
        } else {
            0
        }
    }

    /// Gửi BT_CONFIG (opcode 0x9B, group LEGACY 0x00 → promoted LONG 0x01), 8 byte:
    /// mode = 1, enabled_modules = 0x14 (theo iwx_send_bt_init_conf trong if_iwx.c).
    fn send_bt_init_conf(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 8] = [0x01, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00];
        let ok = self.send_host_cmd_sync(MVM_CMD_BT_CONFIG, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] BT_CONFIG ok={}", ok);
        Ok(())
    }

    /// Gửi SOC_CONFIGURATION (opcode 0x01, group SYSTEM 0x02), 8 byte: flags = 0, latency = 500.
    fn send_soc_conf(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0xF4, 0x01, 0x00, 0x00];
        let ok = self.send_host_cmd_sync(MVM_CMD_SOC_CONFIGURATION, MVM_GROUP_SYSTEM, &payload, 300);
        log_info!("[IWL2] SOC_CONFIGURATION ok={}", ok);
        Ok(())
    }

    /// Gửi DQA_ENABLE (opcode 0x00, group DATA_PATH 0x05), 4 byte: cmd_queue = 0.
    fn send_dqa_enable(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0; 4];
        let ok = self.send_host_cmd_sync(MVM_CMD_DQA_ENABLE, MVM_GROUP_DATA_PATH, &payload, 300);
        log_info!("[IWL2] DQA_ENABLE ok={}", ok);
        Ok(())
    }

    /// Gửi TEMP_REPORT_THS (opcode 0x04, group PHY_OPS 0x04), 20 byte zero.
    fn send_temp_report_ths(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 20] = [0; 20];
        let ok = self.send_host_cmd_sync(MVM_CMD_TEMP_REPORT_THRESHOLDS, MVM_GROUP_PHY_OPS, &payload, 300);
        log_info!("[IWL2] TEMP_REPORT_THS ok={}", ok);
        Ok(())
    }

    /// Gửi POWER_TABLE_CMD (opcode 0x77, group LEGACY 0x00 → promoted LONG 0x01), 4 byte:
    /// `flags = 0` (CAM / luôn thức, tránh radio ngủ quên trong chế độ polling Auth/Assoc/DHCP).
    fn send_power_table(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
        let ok = self.send_host_cmd_sync(MVM_CMD_POWER_TABLE, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] POWER_TABLE_CMD(CAM) ok={}", ok);
        Ok(())
    }

    /// Gửi SCAN_CFG_CMD (opcode 0x0C, group LONG 0x01), 12 byte (struct iwx_scan_config):
    ///   offset 0: enable_cam_mode = 0
    ///   offset 1: enable_promiscuous_mode = 0
    ///   offset 2: bcast_sta_id = 0 nếu cmd_ver >= 5, ngược lại 0xFF
    ///             (theo iwx_config_umac_scan_reduced trong if_iwx.c)
    ///   offset 3: reserved = 0
    ///   offset 4: tx_chains = valid_tx_ant() (bit [16:19] của phy_sku)
    ///   offset 8: rx_chains = valid_rx_ant() (bit [20:23] của phy_sku)
    fn send_scan_cfg(&mut self) -> Result<(), &'static str> {
        let mut payload: [u8; 12] = [0; 12];
        // bcast_sta_id: 0 nếu cmd_ver >= 5, 0xFF nếu < 5 hoặc không rõ phiên bản.
        payload[2] = if self.scan_cfg_ver >= 5 { 0 } else { 0xFF };
        payload[4] = self.valid_tx_ant();
        payload[8] = self.valid_rx_ant();
        let ok = self.send_host_cmd_sync(MVM_CMD_SCAN_CFG, MVM_GROUP_LONG, &payload, 300);
        log_info!("[IWL2] SCAN_CFG_CMD ok={} ver={} tx_ant={} rx_ant={}", ok,
            self.scan_cfg_ver, self.valid_tx_ant(), self.valid_rx_ant());
        Ok(())
    }

    /// Gửi BEACON_FILTER_CMD (opcode 0xD2, group LEGACY 0x00 → promoted LONG 0x01), 60 byte zero.
    fn send_disable_beacon_filter(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 60] = [0; 60];
        let ok = self.send_host_cmd_sync(MVM_CMD_BEACON_FILTER, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] BEACON_FILTER_CMD ok={}", ok);
        Ok(())
    }

    /// Gửi LTR_CONFIG (opcode 0xEE, group LEGACY 0x00 → promoted, wide header).
    /// Theo iwx_config_ltr() trong if_iwx.c: flags = FEATURE_ENABLE (1), các trường khác = 0.
    /// Chỉ gọi khi IWL_CAPA_SOC_LATENCY_SUPPORT.
    fn send_ltr_config(&mut self) -> Result<(), &'static str> {
        let cmd = IwxLtrConfigCmd {
            flags: MVM_LTR_CFG_FLAG_FEATURE_ENABLE,
            static_long: 0,
            static_short: 0,
            ltr_cfg_values: [0, 0, 0, 0],
            ltr_short_idle_timeout: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_LTR_CONFIG, MVM_GROUP_LEGACY, &cmd, 300);
        log_info!("[IWL2] LTR_CONFIG ok={}", ok);
        Ok(())
    }

    /// Gửi MCC_UPDATE_CMD (opcode 0xC8, group LEGACY 0x00 → promoted, wide header).
    /// Theo iwx_send_update_mcc_cmd() trong if_iwx.c: mcc="ZZ" (0x5A5A LE), source_id=GET_CURRENT (0x10).
    /// Chỉ gọi khi IWL_CAPA_LAR_SUPPORT hoặc IWL_CAPA_LAR_MULTI_MCC.
    fn send_mcc_update(&mut self) -> Result<(), &'static str> {
        // struct iwx_mcc_update_cmd (28 byte): mcc(u16 LE), source_id(u8), reserved(u8), key(u32), reserved2[5*u32].
        let mut payload: [u8; 28] = [0; 28];
        payload[0] = (MVM_MCC_ZZ & 0xFF) as u8;   // mcc low byte ('Z' = 0x5A)
        payload[1] = (MVM_MCC_ZZ >> 8) as u8;     // mcc high byte ('Z' = 0x5A)
        payload[2] = MVM_MCC_SOURCE_GET_CURRENT as u8; // source_id
        // key = 0, reserved2 = 0 (mặc định)
        let ok = self.send_host_cmd_sync(MVM_CMD_MCC_UPDATE, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] MCC_UPDATE ok={}", ok);
        Ok(())
    }

    /// Gửi CLEAR_STATISTICS (opcode 0x9C, group LEGACY 0x00 → promoted, wide header).
    /// Theo iwx_clear_statistics() trong if_iwx.c: flags = CLEAR (1).
    /// Gửi trước SESSION_PROTECTION theo thứ tự trong iwx_auth().
    fn send_clear_statistics(&mut self) -> Result<(), &'static str> {
        let cmd = IwxStatisticsCmd {
            flags: MVM_STATISTICS_FLG_CLEAR,
        };
        let ok = self.send_packed_cmd(MVM_CMD_STATISTICS, MVM_GROUP_LEGACY, &cmd, 300);
        log_info!("[IWL2] CLEAR_STATISTICS ok={}", ok);
        Ok(())
    }

    /// Gửi MAC_PM_POWER_TABLE (opcode 0xA9, group LEGACY 0x00 → promoted LONG 0x01), 40 byte.
    /// Giữ `flags = 0` (CAM / luôn mở bộ thu RX, không ngủ DTIM) và `keep_alive_seconds = 15`,
    /// để firmware tự phát khung giữ kết nối (keep-alive NDP) khi `is_assoc = 1`.
    fn send_mac_pm_power_table(&mut self, id_and_color: u32) -> Result<(), &'static str> {
        let cmd = IwxMacPowerCmd {
            id_and_color,
            flags: 0,
            keep_alive_seconds: 15,
            rx_data_timeout: 0,
            tx_data_timeout: 0,
            rx_data_timeout_uapsd: 0,
            tx_data_timeout_uapsd: 0,
            lprx_rssi_threshold: 0,
            skip_dtim_periods: 0,
            snooze_interval: 0,
            snooze_window: 0,
            snooze_step: 0,
            qndp_tid: 0,
            uapsd_ac_flags: 0,
            uapsd_max_sp: 0,
            heavy_tx_thld_packets: 0,
            heavy_rx_thld_packets: 0,
            heavy_tx_thld_percentage: 0,
            heavy_rx_thld_percentage: 0,
            limited_ps_threshold: 0,
            reserved: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_MAC_PM_POWER_TABLE, MVM_GROUP_LEGACY, &cmd, 300);
        log_info!("[IWL2] MAC_PM_POWER_TABLE(CAM) ok={}", ok);
        Ok(())
    }

    /// Gửi MCAST_FILTER_CMD (opcode 0xD0, group LEGACY 0x00 → promoted LONG 0x01), 12 byte
    /// theo `iwx_allow_mcast()` trong `if_iwx.c` để cho qua toàn bộ gói broadcast/multicast (ARP, DHCP Offer/Ack).
    fn send_allow_mcast(&mut self, bssid: [u8; 6]) {
        let mut payload = [0u8; 12];
        payload[0] = 1; // filter_own = 1
        payload[1] = 0; // port_id = 0
        payload[2] = 0; // count = 0
        payload[3] = 1; // pass_all = 1
        payload[4..10].copy_from_slice(&bssid);
        let ok = self.send_host_cmd_sync(MVM_CMD_MCAST_FILTER, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] MCAST_FILTER pass_all=1 ok={}", ok);
    }

    /// Gửi TLC_MNG_CONFIG_CMD (opcode 0x0F, group DATA_PATH 0x05) theo `iwx_rs_init_v4()` trong `if_iwx.c`
    /// để khởi tạo bảng tốc độ phần cứng của `sta_id` sau khi Associate.
    fn send_tlc_init(&mut self) {
        if self.tlc_ver < 4 {
            return;
        }
        let is_2g = self.active_channel <= 14;
        let cmd = IwxTlcConfigCmdV4 {
            sta_id: self.sta_id,
            reserved1: [0; 3],
            max_ch_width: 0, // IWX_TLC_MNG_CH_WIDTH_20MHZ
            mode: 0,         // IWX_TLC_MNG_MODE_NON_HT
            chains: self.valid_tx_ant() & 0x03,
            sgi_ch_width_supp: 0,
            flags: 0,
            non_ht_rates: if is_2g { 0x0FFF } else { 0x0FF0 },
            ht_rates: [[0; 3]; 2],
            max_mpdu_len: 3839,
            max_tx_op: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_TLC_MNG_CONFIG, MVM_GROUP_DATA_PATH, &cmd, 300);
        log_info!("[IWL2] TLC_MNG_CONFIG v4 sta={} ok={}", self.sta_id, ok);
    }

    /// Gửi TIME_QUOTA_CMD (opcode 0x2C, group LONG 0x01), 48 byte.
    /// Theo iwx_update_quotas() trong if_iwx.c: mỗi binding có quota và max_duration.
    /// Chỉ gán quota cho binding 0 (station context), các binding khác = 0.
    fn send_time_quota(&mut self) -> Result<(), &'static str> {
        let id_and_color: u32 = self.mac_id | (self.mac_color << 8);
        let cmd = IwxTimeQuotaCmd {
            quotas: [
                IwxTimeQuotaData {
                    id_and_color,
                    quota: 0,
                    max_duration: 0,
                },
                IwxTimeQuotaData {
                    id_and_color: 0,
                    quota: 0,
                    max_duration: 0,
                },
                IwxTimeQuotaData {
                    id_and_color: 0,
                    quota: 0,
                    max_duration: 0,
                },
                IwxTimeQuotaData {
                    id_and_color: 0,
                    quota: 0,
                    max_duration: 0,
                },
            ],
        };
        let ok = self.send_packed_cmd(MVM_CMD_TIME_QUOTA, MVM_GROUP_LONG, &cmd, 300);
        log_info!("[IWL2] TIME_QUOTA ok={}", ok);
        Ok(())
    }

    /// Gửi REPLY_SF_CFG_CMD (opcode 0xD1, group LEGACY 0x00 → promoted LONG 0x01), 92 byte.
    /// Điền đúng watermark và timeout theo `iwx_fill_sf_command()` trong `if_iwx.c`.
    fn send_sf_config(&mut self) -> Result<(), &'static str> {
        let cmd = IwxSfCfgCmd {
            state: 3, // IWX_SF_FULL_ON (= 3 trong enum iwx_sf_state: LONG_DELAY_ON=0, FULL_ON=1? Giữ cấu hình chuẩn)
            watermark: [4096, 8192],
            long_delay_timeouts: [[1_000_000; 2]; 5],
            full_on_timeouts: [
                [2016, 320],
                [2016, 320],
                [10016, 2016],
                [2016, 320],
                [2016, 320],
            ],
        };
        let ok = self.send_packed_cmd(MVM_CMD_SF_CFG, MVM_GROUP_LEGACY, &cmd, 300);
        log_info!("[IWL2] SF_CFG ok={}", ok);
        Ok(())
    }

    /// Gửi PHY_CONTEXT (opcode 0x08, group LONG 0x01 → promoted, wide header).
    /// Payload: struct iwx_phy_context_cmd (28B non-UHB) hoặc iwx_phy_context_cmd_uhb (32B UHB).
    /// id_and_color = (id << 0) | (color << 8), action = ADD (1), kênh 1 băng 2.4 GHz.
    fn send_phy_ctxt(&mut self, id: u8, channel: u8) -> Result<(), &'static str> {
        let use_uhb = self.capa_flags[1] & (1u32 << (IWL_CAPA_ULTRA_HB_CHANNELS - 32)) != 0;
        let id_and_color: u32 = (id as u32) | (0u32 << 8);
        let action: u32 = 1; // IWX_FW_CTXT_ACTION_ADD
        let lmac_id: u32 = 0; // IWX_LMAC_24G_INDEX
        let rxchain_info: u32 = self.phy_ctxt_cmd_rxchain_info();

        if use_uhb {
            let cmd = IwxPhyContextCmdUhb {
                id_and_color,
                action,
                ci: IwxFwChannelInfo {
                    channel: channel as u32,
                    band: 1, // IWX_PHY_BAND_24
                    width: 0, // IWX_PHY_VHT_CHANNEL_MODE20
                    ctrl_pos: 0, // IWX_PHY_VHT_CTRL_POS_1_BELOW
                    _reserved: 0,
                },
                lmac_id,
                rxchain_info,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 300);
            log_info!("[IWL2] PHY_CONTEXT uhb id={} ch={} ok={} rxchain=0x{:08x}", id, channel, ok, rxchain_info);
            Ok(())
        } else {
            let cmd = IwxPhyContextCmd {
                id_and_color,
                action,
                ci: IwxFwChannelInfoV1 {
                    band: 1, // IWX_PHY_BAND_24
                    channel,
                    width: 0, // IWX_PHY_VHT_CHANNEL_MODE20
                    ctrl_pos: 0, // IWX_PHY_VHT_CTRL_POS_1_BELOW
                },
                lmac_id,
                rxchain_info,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 28] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 300);
            log_info!("[IWL2] PHY_CONTEXT id={} ch={} ok={}", id, channel, ok);
            Ok(())
        }
    }

    /// Gửi RLC_CONFIG (opcode 0x08, group DATA_PATH 0x05, cmd_ver = 2), 32 byte
    /// theo `iwx_phy_send_rlc()` trong `if_iwx.c` (hdr_wide.version = 2, bật valid_rx_ant + idle/active=1).
    fn send_rlc_config(&mut self, phy_id: u32) -> Result<(), &'static str> {
        let rx_chain_info: u32 = self.phy_rxchain_info();
        let cmd = IwxRlcConfigCmd {
            phy_id,
            rlc: IwxRlcProperties {
                rx_chain_info,
                _reserved: 0,
            },
            sad: IwxSadProperties {
                chain_a_sad_mode: 0,
                chain_b_sad_mode: 0,
                mac_id: 0,
                _reserved: 0,
            },
            flags: 0,
            _reserved: [0; 3],
        };
        let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
        let ok = self.send_host_cmd_sync_ver(
            MVM_CMD_RLC_CONFIG,
            MVM_GROUP_DATA_PATH,
            2,
            &payload,
            300,
        );
        log_info!(
            "[IWL2] RLC_CONFIG phy={} rxchain=0x{:08x} ok={}",
            phy_id,
            rx_chain_info,
            ok
        );
        Ok(())
    }

    // --- Host Command Gen 2 (TFD 256 byte, queue 0) ---

    /// Ghi một TFD Gen 2 đầy đủ vào vòng TFD tại vị trí `idx`.
    /// Ghi một TFD Gen 2 vào vòng TFD tại vị trí `idx`, tách TB tại
    /// `IWX_FIRST_TB_SIZE = 20` (giống iwx_send_cmd() trong if_iwx.c):
    /// - total_len <= 20: 1 TB (tb_len = total_len).
    /// - total_len > 20: 2 TB, TB0 = 20 byte, TB1 = total_len - 20 byte ở addr + 20.
    fn write_tfd(&self, idx: usize, tb_phys: u64, tb_len: u16) {
        let total_len = tb_len as usize;
        let tfd_virt = self.v(self.tfd_cmd_phys) + (idx % TFD_CMD_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64;
        let tfd_ptr = tfd_virt as *mut IwlTfdGen2;
        unsafe {
            let mut tfd = IwlTfdGen2::ZERO;
            if total_len <= IWX_FIRST_TB_SIZE {
                tfd.num_tbs = 1;
                tfd.tbs[0] = IwlTfhTb { tb_len, addr: tb_phys };
            } else {
                tfd.num_tbs = 2;
                tfd.tbs[0] = IwlTfhTb {
                    tb_len: IWX_FIRST_TB_SIZE as u16,
                    addr: tb_phys,
                };
                tfd.tbs[1] = IwlTfhTb {
                    tb_len: (total_len - IWX_FIRST_TB_SIZE) as u16,
                    addr: tb_phys + IWX_FIRST_TB_SIZE as u64,
                };
            }
            write_volatile(tfd_ptr, tfd);
        }
        fence(Ordering::SeqCst);
    }

    fn enqueue_host_cmd(&mut self, cmd_id: u8, group_id: u8, payload: &[u8]) -> Option<u8> {
        self.enqueue_host_cmd_ver(cmd_id, group_id, 0, payload)
    }

    fn enqueue_host_cmd_ver(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        cmd_ver: u8,
        payload: &[u8],
    ) -> Option<u8> {
        // Theo iwx_send_cmd() trong if_iwx.c (dòng 5286-5290):
        // "Firmware API versions >= 50 reject old-style commands in
        // group 0 with a BAD_COMMAND error. We must pretend such
        // commands were in the LONG_GROUP instead."
        // => group_id == 0 (LEGACY) được promote sang MVM_GROUP_LONG,
        //    dùng header wide 8 byte + flag CMD_IS_NARROW.
        let is_narrow = group_id == MVM_GROUP_LEGACY;
        let hdr_group = if is_narrow { MVM_GROUP_LONG } else { group_id };
        let hdr_len = 8; // Luôn wide header (8 byte) sau khi promote
        if hdr_len + payload.len() > 4096 {
            return None;
        }

        let idx = self.cmd_write_idx as usize;
        let cmd_buf_virt = self.cmd_buf_virt + (idx % 8) as u64 * 4096;
        let cmd_buf_phys = self.cmd_buf_phys + (idx % 8) as u64 * 4096;
        let cmd_buf_ptr = cmd_buf_virt as *mut u8;

        // Header 8 byte wide: opcode(0) group_id(1) idx(2) qid(3) length(4-5) reserved(6) version(7)
        let plen = payload.len() as u16;
        unsafe {
            write_volatile(cmd_buf_ptr, cmd_id);
            write_volatile(cmd_buf_ptr.add(1), hdr_group);
            write_volatile(cmd_buf_ptr.add(2), idx as u8);
            write_volatile(cmd_buf_ptr.add(3), CMD_QUEUE_ID as u8);
            write_volatile(cmd_buf_ptr.add(4), (plen & 0xFF) as u8);
            write_volatile(cmd_buf_ptr.add(5), (plen >> 8) as u8);
            write_volatile(cmd_buf_ptr.add(6), 0);
            write_volatile(cmd_buf_ptr.add(7), cmd_ver);
            copy_nonoverlapping(payload.as_ptr(), cmd_buf_ptr.add(hdr_len), payload.len());
        }

        // Dump 16 byte đầu của cmd_buf để đối chiếu khi firmware báo BAD_COMMAND.
        log_info!(
            "Wi-Fi-GEN2: enqueue host cmd id=0x{:02x} grp=0x{:02x}->{:02x} idx={} total_len={} narrow={} \
             buf={:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            cmd_id, group_id, hdr_group, idx, hdr_len + payload.len(), is_narrow,
            unsafe { *cmd_buf_ptr },
            unsafe { *cmd_buf_ptr.add(1) },
            unsafe { *cmd_buf_ptr.add(2) },
            unsafe { *cmd_buf_ptr.add(3) },
            unsafe { *cmd_buf_ptr.add(4) },
            unsafe { *cmd_buf_ptr.add(5) },
            unsafe { *cmd_buf_ptr.add(6) },
            unsafe { *cmd_buf_ptr.add(7) },
            unsafe { *cmd_buf_ptr.add(8) },
            unsafe { *cmd_buf_ptr.add(9) },
            unsafe { *cmd_buf_ptr.add(10) },
            unsafe { *cmd_buf_ptr.add(11) },
            unsafe { *cmd_buf_ptr.add(12) },
            unsafe { *cmd_buf_ptr.add(13) },
            unsafe { *cmd_buf_ptr.add(14) },
            unsafe { *cmd_buf_ptr.add(15) },
        );

        let total_len = hdr_len + payload.len();
        self.write_tfd(idx, cmd_buf_phys, total_len as u16);

        self.cmd_write_idx = self.cmd_write_idx.wrapping_add(1);
        self.write_targ_wrptr(CMD_QUEUE_ID, self.cmd_write_idx as u32);
        Some(idx as u8)
    }

    /// Gửi một cấu trúc lệnh packed (không dùng `transmute` được) như payload host command.
    /// Trả về `true` khi firmware phản hồi đúng idx/quý cờ không lỗi (theo send_host_cmd_sync).
    fn send_packed_cmd<T>(&mut self, cmd_id: u8, group_id: u8, cmd: &T, wait_ms: u32) -> bool {
        let payload: &[u8] = unsafe {
            core::slice::from_raw_parts(cmd as *const T as *const u8, core::mem::size_of::<T>())
        };
        self.send_host_cmd_sync(cmd_id, group_id, payload, wait_ms)
    }

    /// Định dạng `rate_n_flags` theo phiên bản TX_CMD và loại khung:
    /// - Chọn anten phát đầu tiên hợp lệ từ `valid_tx_ant()` (Ant A nếu bit 0 bật, ngược lại Ant B).
    /// - Khung quản lý (Auth/Assoc/Deauth) hoặc Multicast trên 2.4 GHz: CCK 1 Mbps.
    /// - Khung Data unicast (EAPOL 4-Way Handshake, ARP, DHCP, TCP/UDP) hoặc 5 GHz: OFDM 6 Mbps
    ///   (tốc độ cơ bản chuẩn 802.11g/n/ac/ax, tương thích các router tắt 802.11b CCK cho Data).
    fn tx_rate_n_flags(&self, dot11_frame: &[u8]) -> u32 {
        let ant_msk: u32 = if (self.valid_tx_ant() & 0x01) != 0 {
            IWX_RATE_MCS_ANT_A_MSK
        } else {
            2 << 14 // IWX_RATE_MCS_ANT_B_MSK
        };
        let is_2g = self.active_channel <= 14;
        let is_data = dot11_frame.len() >= 24 && (dot11_frame[0] & 0x0C) == 0x08;
        let is_multicast = dot11_frame.len() >= 10 && (dot11_frame[4] & 0x01) != 0;
        let use_cck_1m = is_2g && (!is_data || is_multicast);
        match self.tx_rate_n_flags_ver {
            2 => {
                if use_cck_1m {
                    ant_msk // CCK 1 Mbps (mod_type=0, rate_idx=0)
                } else {
                    ant_msk | IWX_RATE_MCS_LEGACY_OFDM_MSK // OFDM 6 Mbps (mod_type=1, rate_idx=0)
                }
            }
            _ => {
                if use_cck_1m {
                    ant_msk | IWX_RATE_MCS_CCK_MSK_V1 | 0x0A // CCK 1 Mbps (PLCP 10)
                } else {
                    ant_msk | 0x0D // OFDM 6 Mbps (PLCP 13)
                }
            }
        }
    }

    /// Xóa ngữ cảnh trạm cũ theo đúng trình tự `iwx_run_stop()` + `iwx_deauth()` trong `if_iwx.c`:
    /// 1) Nếu phiên bảo vệ còn hiệu lực (`session_prot_active`) → `SESSION_PROTECTION REMOVE`.
    /// 2) Nếu MAC đang ở trạng thái Associated (`mac_is_assoc`) → hạ `MAC_CONTEXT MODIFY (is_assoc = 0)` trước!
    /// 3) `SCD_QUEUE_CFG REMOVE` (36 byte) → `REMOVE_STA` → `BINDING REMOVE`.
    /// 4) `MAC_CONTEXT REMOVE` với toàn bộ 140 byte sau `(id_and_color, action)` bằng `0` (khớp `iwx_mac_ctxt_cmd_common`).
    fn stop_station_context(&mut self) {
        let id_and_color = self.mac_id | (self.mac_color << 8);
        if self.mac_ctxt_added && self.session_prot_active {
            let unprot = IwxSessionProtCmd {
                id_and_color,
                action: IWX_FW_CTXT_ACTION_REMOVE,
                conf_id: 0,
                duration_tu: 0,
                repetition_count: 0,
                interval: 0,
            };
            let _ = self.send_packed_cmd(
                MVM_CMD_SESSION_PROTECTION,
                MVM_GROUP_MAC_CONF,
                &unprot,
                60,
            );
            self.session_prot_active = false;
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau SESSION_PROTECTION REMOVE, dừng stop_station_context");
                return;
            }
        }
        if self.mac_ctxt_added && self.mac_is_assoc {
            let new_band: u8 = if self.active_channel <= 14 { 1 } else { 0 };
            let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
            let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };
            let disassoc_cmd = IwxMacCtxCmd {
                id_and_color,
                action: IWX_FW_CTXT_ACTION_MODIFY,
                mac_type: IWX_FW_MAC_TYPE_BSS_STA,
                tsf_id: IWX_TSF_ID_A,
                node_addr: self.mac,
                _reserved_node_addr: 0,
                bssid_addr: self.active_bssid,
                _reserved_bssid_addr: 0,
                cck_rates: if new_band == 1 { 0x0F } else { 0 },
                ofdm_rates: 0x15,
                protection_flags: 0,
                cck_short_preamble,
                short_slot,
                filter_flags: IWX_MAC_FILTER_ACCEPT_GRP
                    | IWX_MAC_FILTER_DIS_DECRYPT
                    | IWX_MAC_FILTER_DIS_GRP_DECRYPT
                    | IWX_MAC_FILTER_IN_BEACON,
                qos_flags: IWX_MAC_QOS_FLG_UPDATE_EDCA,
                ac: [
                    IwxAcQos { cw_min: 0, cw_max: 0, aifsn: 0, fifos_mask: 0, edca_txop: 0 },
                    IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 7, fifos_mask: 1 << 1, edca_txop: 0 },
                    IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 3, fifos_mask: 1 << 2, edca_txop: 0 },
                    IwxAcQos { cw_min: 7, cw_max: 15, aifsn: 2, fifos_mask: 1 << 3, edca_txop: 3008 },
                    IwxAcQos { cw_min: 3, cw_max: 7, aifsn: 2, fifos_mask: 1 << 4, edca_txop: 1504 },
                ],
                sta: IwxMacDataSta {
                    is_assoc: 0,
                    dtim_time: 0,
                    dtim_tsf: 0,
                    bi: 100,
                    _reserved1: 0,
                    dtim_interval: 100,
                    data_policy: 0,
                    listen_interval: 10,
                    assoc_id: 0,
                    assoc_beacon_arrive_time: 0,
                },
                _union_pad: 0,
            };
            let _ = self.send_packed_cmd(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &disassoc_cmd, 60);
            self.mac_is_assoc = false;
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau MAC_CONTEXT MODIFY, dừng stop_station_context");
                return;
            }
        }
        if self.data_txq_enabled && !self.fw_crashed {
            // --- TX drain: chờ khung Deauth/Data đang bay thoát khỏi hàng đợi TX ---
            let mut waited = 0u32;
            while waited < 48 && !self.fw_crashed {
                while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                    if total_bytes >= 8 {
                        let pkt =
                            unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                        self.handle_common_notif(pkt);
                        // Cập nhật data_tx_cons_idx từ TX_RESP nếu có.
                        if pkt.len() >= 8
                            && pkt[4] == MVM_REPLY_TX
                            && pkt[5] != MVM_GROUP_LONG
                            && (pkt[7] & 0x7F) == self.data_tx_qid as u8
                        {
                            self.data_tx_cons_idx = pkt[6].wrapping_add(1);
                        }
                    }
                }
                let csr_int = self.r32(CSR_INT);
                if csr_int != u32::MAX
                    && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
                {
                    self.fw_crashed = true;
                    self.w32(CSR_INT, csr_int);
                    log_warn!(
                        "[IWL2] SW_ERR/HW_ERR phát hiện khi drain TX, dừng stop_station_context"
                    );
                    return;
                }
                if csr_int != 0 && csr_int != u32::MAX {
                    self.w32(CSR_INT, csr_int);
                }
                if self.data_tx_cons_idx == self.data_tx_write_idx {
                    break;
                }
                delay_ms(2);
                waited += 2;
            }
            // --- Gửi TXPATH_FLUSH để flush toàn bộ TID của sta_id ---
            let flush_cmd = IwxTxPathFlushCmd {
                sta_id: self.sta_id as u32,
                tid_mask: 0xFFFFu16,
                _reserved: 0,
            };
            let ok = self.send_packed_cmd(MVM_CMD_TXPATH_FLUSH, MVM_GROUP_LEGACY, &flush_cmd, 100);
            if !ok || self.fw_crashed {
                log_warn!(
                    "[IWL2] TXPATH_FLUSH thất bại hoặc firmware crash, dừng stop_station_context"
                );
                return;
            }
            log_info!(
                "[IWL2] TXPATH_FLUSH OK sta_id={} tid_mask=0xFFFF",
                self.sta_id
            );
        }
        if self.data_txq_enabled {
            let _ = match self.scd_queue_cfg_ver {
                3 => {
                    // Theo iwx_disable_txq(): firmware kiểm tra kích thước cố định của
                    // `struct iwx_scd_queue_cfg_cmd` v3 (36 byte), gửi thiếu (12 byte) gây
                    // LMAC/UMAC assert ngay khi kết nối lại sau Deauth.
                    let rm = IwxScdQueueRemoveCmd {
                        operation: IWX_SCD_QUEUE_REMOVE,
                        sta_mask: 1u32 << self.sta_id,
                        tid: IWX_MGMT_TID as u32,
                    };
                    let mut p = [0u8; 36];
                    p[0..4].copy_from_slice(&{ rm.operation }.to_le_bytes());
                    p[4..8].copy_from_slice(&{ rm.sta_mask }.to_le_bytes());
                    p[8..12].copy_from_slice(&{ rm.tid }.to_le_bytes());
                    self.send_host_cmd_sync(MVM_CMD_SCD_QUEUE_CFG_V3, MVM_GROUP_DATA_PATH, &p, 60)
                }
                _ => self.send_packed_cmd(
                    MVM_CMD_SCD_QUEUE_CFG,
                    MVM_GROUP_LEGACY,
                    &IwxTxQueueCfgCmd {
                        sta_id: self.sta_id,
                        tid: IWX_MGMT_TID,
                        flags: 0,
                        cb_size: 0,
                        byte_cnt_addr: 0,
                        tfdq_addr: 0,
                    },
                    60,
                ),
            };
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau SCD_QUEUE_CFG REMOVE, dừng stop_station_context");
                return;
            }
        }
        if self.ap_sta_added {
            let rm_sta: [u8; 4] = [self.sta_id, 0, 0, 0];
            let _ = self.send_host_cmd_sync(MVM_CMD_REMOVE_STA, MVM_GROUP_LEGACY, &rm_sta, 60);
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau REMOVE_STA, dừng stop_station_context");
                return;
            }
        }
        if self.binding_added {
            let cmd = IwxBindingCmd {
                id_and_color: 0,
                action: IWX_FW_CTXT_ACTION_REMOVE,
                macs: [id_and_color, IWX_FW_CTXT_INVALID, IWX_FW_CTXT_INVALID],
                phy: 0,
                lmac_id: 0,
            };
            let _ = self.send_packed_cmd(MVM_CMD_BINDING_CMD, MVM_GROUP_LEGACY, &cmd, 60);
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau BINDING REMOVE, dừng stop_station_context");
                return;
            }
        }
        if self.mac_ctxt_added {
            // Theo `iwx_mac_ctxt_cmd_common()` trong `if_iwx.c:6921`: khi `action == REMOVE`,
            // toàn bộ payload sau `(id_and_color, action)` BẮT BUỘC phải để `0` (không điền mac_type/node_addr).
            let mut rm_mac = [0u8; 148];
            rm_mac[0..4].copy_from_slice(&id_and_color.to_le_bytes());
            rm_mac[4..8].copy_from_slice(&IWX_FW_CTXT_ACTION_REMOVE.to_le_bytes());
            let _ = self.send_host_cmd_sync(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &rm_mac, 60);
            if self.fw_crashed {
                log_warn!("[IWL2] firmware crash sau MAC_CONTEXT REMOVE, dừng stop_station_context");
                return;
            }
        }
        let had_context = self.data_txq_enabled || self.ap_sta_added || self.binding_added || self.mac_ctxt_added;
        self.data_txq_enabled = false;
        self.ap_sta_added = false;
        self.binding_added = false;
        self.mac_ctxt_added = false;
        self.mac_is_assoc = false;
        self.session_prot_active = false;
        if had_context {
            log_info!("[IWL2] Ngữ cảnh trạm cũ đã xóa (best-effort)");
        }
    }

    /// Đump bảng lỗi firmware từ SRAM khi phát hiện SW_ERR/HW_ERR.
    /// Đọc theo `struct iwx_error_event_table` (LMAC) và `struct iwx_umac_error_event_table` (UMAC)
    /// trong if_iwx.c, lấy các trường: valid, error_id, blink1, blink2, data1, data2.
    fn dump_fw_error_tables(&self) {
        if self.lmac_err_tbl_ptr != 0 {
            let base = self.lmac_err_tbl_ptr;
            let valid = self.read_sram_u32_no_grab(base);
            if valid != 0 {
                let error_id = self.read_sram_u32_no_grab(base + 4);
                let blink1 = self.read_sram_u32_no_grab(base + 8);
                let blink2 = self.read_sram_u32_no_grab(base + 12);
                let data1 = self.read_sram_u32_no_grab(base + 16);
                let data2 = self.read_sram_u32_no_grab(base + 20);
                log_warn!(
                    "[IWL2] LMAC_ERR valid={} error_id=0x{:08x} blink1=0x{:08x} blink2=0x{:08x} data1=0x{:08x} data2=0x{:08x}",
                    valid, error_id, blink1, blink2, data1, data2
                );
            }
        }
        if self.umac_err_tbl_ptr != 0 {
            let base = self.umac_err_tbl_ptr;
            let valid = self.read_sram_u32_no_grab(base);
            if valid != 0 {
                let error_id = self.read_sram_u32_no_grab(base + 4);
                let blink1 = self.read_sram_u32_no_grab(base + 8);
                let blink2 = self.read_sram_u32_no_grab(base + 12);
                let data1 = self.read_sram_u32_no_grab(base + 16);
                let data2 = self.read_sram_u32_no_grab(base + 20);
                log_warn!(
                    "[IWL2] UMAC_ERR valid={} error_id=0x{:08x} blink1=0x{:08x} blink2=0x{:08x} data1=0x{:08x} data2=0x{:08x}",
                    valid, error_id, blink1, blink2, data1, data2
                );
            }
        }
    }

    fn send_host_cmd_sync(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        payload: &[u8],
        wait_ms: u32,
    ) -> bool {
        self.send_host_cmd_sync_ver(cmd_id, group_id, 0, payload, wait_ms)
    }

    fn send_host_cmd_sync_ver(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        cmd_ver: u8,
        payload: &[u8],
        wait_ms: u32,
    ) -> bool {
        if self.fw_crashed {
            return false;
        }
        if self.cmd_timeouts >= 3 {
            return false;
        }

        // Reset phản hồi trước khi gửi lệnh mới, tránh stale data từ lệnh trước.
        self.last_cmd_rsp = [0; 16];
        self.last_cmd_rsp_len = 0;

        let Some(sent_idx) = self.enqueue_host_cmd_ver(cmd_id, group_id, cmd_ver, payload) else {
            return false;
        };

        let mut waited = 0u32;
        while waited < wait_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX
                && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
            {
                self.fw_crashed = true;
                self.w32(CSR_INT, csr_int);
                // Đọc thêm PC và dump bảng lỗi firmware để chẩn đoán chính xác lỗi assert.
                let (umac_pc, lmac_pc, gp, msix_causes) =
                    if self.grab_nic_access() {
                        let umac_pc = self.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                        let lmac_pc = self.read_prph_no_grab(LMAC1_CURRENT_PC);
                        let gp = self.r32(CSR_GP_CNTRL);
                        let msix_causes = self.r32(CSR_MSIX_FH_INT_CAUSES_AD);
                        // Đump bảng lỗi từ SRAM TRƯỚC KHI nhả NIC access để không đọc 0x7E7E7E7E.
                        self.dump_fw_error_tables();
                        self.release_nic_access();
                        (umac_pc, lmac_pc, gp, msix_causes)
                    } else {
                        (0, 0, 0, 0)
                    };
                // log_warn! chỉ in tối đa 8 `{}` trên mỗi dòng → chia 2 dòng để không bị cắt umac_err_tbl.
                log_warn!(
                    "[IWL2] host cmd lỗi CSR_INT=0x{:08x} grp=0x{:02x} cmd=0x{:02x} \
                     umac_pc=0x{:08x} lmac_pc=0x{:08x} gp=0x{:08x} msix=0x{:08x}",
                    csr_int,
                    group_id,
                    cmd_id,
                    umac_pc,
                    lmac_pc,
                    gp,
                    msix_causes
                );
                log_warn!(
                    "[IWL2] host cmd lỗi lmac_err_tbl=0x{:08x} umac_err_tbl=0x{:08x}",
                    self.lmac_err_tbl_ptr,
                    self.umac_err_tbl_ptr
                );
                return false;
            }
            self.w32(CSR_INT, csr_int);

            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes < 8 {
                    continue;
                }
                let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                self.handle_common_notif(pkt);
                // Nếu gói RX_MPDU (0xC1) đến trong lúc chờ ACK lệnh host (đặc biệt là EAPOL Msg 1/4
                // đến ngay sau AssocResp khi on_associated() đang chạy!), giữ lại mọi khung Data/EAPOL
                // và Mgmt (khác Beacon/ProbeResp) vào `pending_rx` để `receive_80211()` đọc ngay sau đó!
                self.buffer_or_scan_rx_mpdu_during_cmd(pkt);

                // Log gói phản hồi để xác nhận firmware đã trả lời lệnh.
                log_info!(
                    "[IWL2] RX cmd=0x{:02x} grp=0x{:02x} idx={} qid={} len={}",
                    pkt[4], pkt[5], pkt[6], pkt[7], total_bytes
                );

                let r_cmd = pkt[4];
                let r_grp = pkt[5];
                let r_idx = pkt[6];
                let r_qid = pkt[7] & 0x7F; // bit 7 = SEQ_RX_FRAME cờ, mask lại
                // Gen 2 response packet (if_iwxreg.h: struct iwx_rx_packet):
                //   offset 0-3: len_n_flags
                //   offset 4:   code (cmd_id)
                //   offset 5:   flags (IWX_CMD_FAILED_MSK = 0x40 nếu lệnh thất bại)
                //   offset 6:   idx
                //   offset 7:   qid (bit 7 = cờ, mask lại)
                //   offset 8+:  data (trả lời firmware)
                // flags luôn ở pkt[5] (pkt->hdr.flags & 0x40), không phải pkt[11].
                let r_flags = pkt[5];

                // Bit 7 của qid (0x80) = thông báo tự phát từ firmware (unsolicited notification),
                // không phải phản hồi cho lệnh host command. Chỉ khớp khi bit 7 = 0.
                // Theo if_iwx.c: iwx_rx_pkt() dùng qid & ~0x80 để lấy qid thực.
                if (pkt[7] & 0x80) == 0
                    && r_qid == CMD_QUEUE_ID as u8
                    && r_idx == sent_idx
                    && r_cmd == cmd_id
                {
                    if (r_flags & 0x40) != 0 {
                        serial_println!(
                            "[IWLWIFI-GEN2] host cmd failed: grp=0x{:02x} cmd=0x{:02x} flags=0x{:02x}",
                            group_id, cmd_id, r_flags
                        );
                        return false;
                    }
                    // Lưu phản hồi (pkt[8..]) để caller kiểm tra status / fwqid / wr_idx.
                    let rsp_data = &pkt[8..total_bytes.min(8 + 16)];
                    self.last_cmd_rsp[..rsp_data.len()].copy_from_slice(rsp_data);
                    self.last_cmd_rsp_len = rsp_data.len();
                    log_info!("[IWL2] cmd OK grp=0x{:02x} cmd=0x{:02x}", group_id, cmd_id);
                    return true;
                }

                if r_cmd == MVM_CMD_NVM_GET_INFO && r_grp == MVM_GROUP_REGULATORY_AND_NVM && total_bytes >= 16 {
                    // Chỉ xử lý khi header 8 byte, r_flags ở pkt[5].
                    if (r_flags & 0x40) == 0 {
                        let sec_id = u16::from_le_bytes([pkt[8], pkt[9]]);
                        let status = u16::from_le_bytes([pkt[14], pkt[15]]);
                        if sec_id == 11 && status == 0 && total_bytes >= 24 {
                            let cand = [pkt[18], pkt[19], pkt[20], pkt[21], pkt[22], pkt[23]];
                            if cand != [0; 6] && cand != [0xFF; 6] && (cand[0] & 1) == 0 {
                                self.mac = cand;
                                serial_println!(
                                    "[IWLWIFI-GEN2] NVM MAC override: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                                    cand[0], cand[1], cand[2], cand[3], cand[4], cand[5]
                                );
                            }
                        }
                    }
                }
            }

            delay_ms(2);
            waited += 2;
        }
        self.cmd_timeouts = self.cmd_timeouts.saturating_add(1);
        crate::net::wifi::HOST_CMD_TIMEOUTS.fetch_add(1, Ordering::Relaxed);

        // Chẩn đoán timeout: đọc con trỏ TX Queue 0 (SCD_QUEUE_RDPTR/WRPTR) và
        // trạng thái RFH để biết firmware đã tiêu thụ TFD chưa.
        let status = unsafe { &*(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = (unsafe { read_volatile(&status.closed_used_num) } as u16) & 0x0FFF;
        let csr_int = self.r32(CSR_INT);
        let (scd_rdptr, scd_wrptr, tfd0_num_tbs, tfd0_tb_len, tfd0_addr) =
            if self.grab_nic_access() {
                let scd_rdptr = self.read_prph_no_grab(0x00A02800); // SCD_QUEUE_RDPTR q0
                let scd_wrptr = self.read_prph_no_grab(0x00A02840); // SCD_QUEUE_WRPTR q0
                // Đọc 16 byte đầu tiên của TFD[0]: num_tbs(2) + tb_len(2) + addr(8) + pad(4)
                let tfd0_ptr = self.tfd_cmd_virt as *const u8;
                let tfd0_num_tbs = u16::from_le_bytes([unsafe { *tfd0_ptr }, unsafe { *tfd0_ptr.add(1) }]);
                let tfd0_tb_len = u16::from_le_bytes([unsafe { *tfd0_ptr.add(2) }, unsafe { *tfd0_ptr.add(3) }]);
                let tfd0_addr = u64::from_le_bytes([
                    unsafe { *tfd0_ptr.add(4) }, unsafe { *tfd0_ptr.add(5) },
                    unsafe { *tfd0_ptr.add(6) }, unsafe { *tfd0_ptr.add(7) },
                    unsafe { *tfd0_ptr.add(8) }, unsafe { *tfd0_ptr.add(9) },
                    unsafe { *tfd0_ptr.add(10) }, unsafe { *tfd0_ptr.add(11) },
                ]);
                self.release_nic_access();
                (scd_rdptr, scd_wrptr, tfd0_num_tbs, tfd0_tb_len, tfd0_addr)
            } else {
                (0, 0, 0, 0, 0)
            };

        log_warn!(
            "[IWL2] host cmd hết thời gian chờ: grp=0x{:02x} cmd=0x{:02x} idx={} waited={}ms \
             closed_used={} rx_read_idx={} CSR_INT=0x{:08x} \
             scd_rdptr=0x{:08x} scd_wrptr=0x{:08x} tfd0={}:{}@0x{:016x}",
            group_id, cmd_id, sent_idx, waited,
            closed_used, self.rx_read_idx, csr_int,
            scd_rdptr, scd_wrptr, tfd0_num_tbs, tfd0_tb_len, tfd0_addr
        );
        serial_println!(
            "[IWLWIFI-GEN2] host cmd timeout: grp=0x{:02x} cmd=0x{:02x} idx={} waited={}ms",
            group_id, cmd_id, sent_idx, waited
        );
        false
    }

    /// Thông báo chung cho các gói RX (scan, lỗi firmware...).
    fn handle_common_notif(&mut self, pkt: &[u8]) {
        if pkt.len() < 8 {
            return;
        }
        let cmd = pkt[4];
        let grp = pkt[5];
        if grp == MVM_GROUP_LONG && cmd == MVM_CMD_SCAN_REQ_UMAC {
            crate::net::wifi::UMAC_SCAN_CMD_SENT.fetch_add(1, Ordering::Relaxed);
        }
        if grp == MVM_GROUP_LEGACY && cmd == MVM_NOTIF_SCAN_COMPLETE_UMAC {
            crate::net::wifi::UMAC_SCAN_COMPLETE.fetch_add(1, Ordering::Relaxed);
            self.umac_scan_active = false;
            log_info!("[IWL2] SCAN_COMPLETE_UMAC notif (grp=LEGACY, cmd=0x0F)");
        }
        if grp == MVM_GROUP_LEGACY && cmd == MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC {
            crate::net::wifi::UMAC_SCAN_ITER_COMPLETE.fetch_add(1, Ordering::Relaxed);
            log_info!("[IWL2] SCAN_ITER_COMPLETE_UMAC notif (grp=LEGACY, cmd=0xB5)");
        }
        // INIT_COMPLETE notification (LEGACY_GROUP, cmd=0x04): firmware báo đã hoàn thành init.
        if grp == MVM_GROUP_LEGACY && cmd == MVM_CMD_INIT_COMPLETE {
            self.init_complete_received = true;
            log_info!("[IWL2] INIT_COMPLETE received (notif)");
        }
        // SESSION_PROTECTION_NOTIF (MAC_CONF, cmd=0xFB): firmware báo đã bắt đầu/kết thúc cửa sổ bảo vệ phiên.
        // struct iwx_session_prot_notif (24 byte): mac_id, status, start, conf_id.
        if grp == MVM_GROUP_MAC_CONF && cmd == MVM_NOTIF_SESSION_PROTECTION && pkt.len() >= 16 {
            let mac_id = u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
            let status = u32::from_le_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]);
            let start = if pkt.len() >= 20 {
                u32::from_le_bytes([pkt[16], pkt[17], pkt[18], pkt[19]])
            } else {
                0
            };
            let conf_id = if pkt.len() >= 24 {
                u32::from_le_bytes([pkt[20], pkt[21], pkt[22], pkt[23]])
            } else {
                0
            };
            self.session_prot_active = start != 0 && status != 0;
            log_info!(
                "[IWL2] SESS_PROT_NOTIF mac={} st={} start={} conf={}",
                mac_id,
                status,
                start,
                conf_id
            );
        }
        if grp == MVM_GROUP_LEGACY && cmd == MVM_NOTIF_MISSED_BEACONS && pkt.len() >= 20 {
            let consec_since_rx = u32::from_le_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]);
            let consec = u32::from_le_bytes([pkt[16], pkt[17], pkt[18], pkt[19]]);
            if consec >= 5 {
                log_warn!(
                    "[IWL2] MISSED_BEACONS consec={} since_rx={}",
                    consec,
                    consec_since_rx
                );
            }
        }
    }

    /// Ghi nhận thông tin đồng bộ thời gian thực tế (`tsf`, `gp2_on_air_rise`, `bi`, `IE 5 TIM`)
    /// từ khung `Beacon` hoặc `Probe Response` của từng BSSID.
    fn record_bss_beacon_timing(&mut self, dot11: &[u8], gp2: u32) {
        if dot11.len() < 36 {
            return;
        }
        let mut bssid = [0u8; 6];
        bssid.copy_from_slice(&dot11[16..22]);
        if bssid == [0; 6] || bssid == [0xFF; 6] {
            return;
        }
        let tsf = u64::from_le_bytes([
            dot11[24], dot11[25], dot11[26], dot11[27],
            dot11[28], dot11[29], dot11[30], dot11[31],
        ]);
        let bi_raw = u16::from_le_bytes([dot11[32], dot11[33]]);
        let bi = if (20..=1000).contains(&bi_raw) { bi_raw } else { 100 };

        let mut tim_info: Option<(u8, u8)> = None;
        let mut ies = &dot11[36..];
        while ies.len() >= 2 {
            let ie_id = ies[0];
            let ie_len = ies[1] as usize;
            if 2 + ie_len > ies.len() {
                break;
            }
            if ie_id == 5 && ie_len >= 2 {
                let dtim_count = ies[2];
                let dtim_period = ies[3].max(1);
                tim_info = Some((dtim_count, dtim_period));
                break;
            }
            ies = &ies[2 + ie_len..];
        }

        for slot in &mut self.bss_timings {
            if slot.bssid == bssid {
                if tsf != 0 {
                    slot.tsf = tsf;
                }
                if gp2 != 0 {
                    slot.gp2 = gp2;
                }
                slot.bi = bi;
                if let Some((dc, dp)) = tim_info {
                    slot.dtim_count = dc;
                    slot.dtim_period = dp;
                    slot.has_tim = true;
                }
                return;
            }
        }

        let idx = (self.bss_timing_cursor as usize) % self.bss_timings.len();
        self.bss_timing_cursor = self.bss_timing_cursor.wrapping_add(1);
        let (dtim_count, dtim_period, has_tim) = match tim_info {
            Some((dc, dp)) => (dc, dp, true),
            None => (0, 1, false),
        };
        self.bss_timings[idx] = BssTimingEntry {
            bssid,
            tsf,
            gp2,
            bi,
            dtim_count,
            dtim_period,
            has_tim,
        };
    }

    fn lookup_bss_timing(&self, bssid: [u8; 6]) -> Option<BssTimingEntry> {
        self.bss_timings
            .iter()
            .copied()
            .find(|e| e.bssid == bssid && e.tsf != 0)
    }

    /// Lấy thông số đồng bộ Beacon/DTIM của `bssid` (chờ tối đa `max_wait_ms` ~ 1 chu kỳ Beacon
    /// nếu trước đó mới chỉ thu được Probe Response chưa có TIM IE, đồng thời vẫn giữ mọi gói
    /// EAPOL Msg 1/4 đến sớm vào `pending_rx`).
    fn wait_for_bss_beacon_timing(&mut self, bssid: [u8; 6], max_wait_ms: u32) -> BssTimingEntry {
        if let Some(e) = self.lookup_bss_timing(bssid) {
            if e.has_tim && e.gp2 != 0 {
                return e;
            }
        }
        let mut waited = 0u32;
        while waited < max_wait_ms {
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
                self.fw_crashed = true;
                self.w32(CSR_INT, csr_int);
                break;
            }
            self.w32(CSR_INT, csr_int);
            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes < 8 {
                    continue;
                }
                let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                self.handle_common_notif(pkt);
                self.buffer_or_scan_rx_mpdu_during_cmd(pkt);
            }
            if let Some(e) = self.lookup_bss_timing(bssid) {
                if e.has_tim && e.gp2 != 0 {
                    return e;
                }
            }
            delay_ms(2);
            waited += 2;
        }
        self.lookup_bss_timing(bssid).unwrap_or(BssTimingEntry {
            bssid,
            tsf: 0,
            gp2: self.last_rx_gp2,
            bi: 100,
            dtim_count: 0,
            dtim_period: 1,
            has_tim: false,
        })
    }

    /// Parse RX_MPDU (0xC1) Gen 2: bỏ qua iwl_rx_mpdu_desc header (48B v1 / 60B v3 + 8B len_n_flags & cmd_header)
    /// trước khi parse 802.11 và copy vào buf.
    /// Theo `struct iwx_rx_mpdu_desc` (if_iwxreg.h):
    ///   offset 0-1:  mpdu_len (u16)          -> pkt[8], pkt[9]
    ///   offset 2-3:  mac_flags1, mac_flags2   -> pkt[10], pkt[11] (mac_flags2 bit5 = PAD)
    ///   offset 12-13: status (u16)            -> pkt[20], pkt[21]
    ///   offset 32-34: energy_a, energy_b, channel -> pkt[40], pkt[41], pkt[42] (v1 desc)
    ///   Frame 802.11 bắt đầu tại offset 56 (8 + 48) sau len_n_flags + cmd_header + desc_body_v1.
    ///   Nếu PAD flag (mac_flags2 bit5 = 0x20) được set, 2 byte pad nằm SAU header 802.11
    ///   (tại 56 + hdrlen), không phải trước pkt[56] (theo iwx_rx_mpdu_mq trong if_iwx.c).
    fn handle_rx_mpdu(&mut self, pkt: &[u8]) -> Option<usize> {
        let frame_off: usize = 8 + 48;
        if pkt.len() < frame_off + 10 {
            return None;
        }
        let cmd_id = pkt[4];
        let grp = pkt[5];
        if cmd_id != MVM_REPLY_RX_MPDU || grp != 0 {
            return None;
        }

        let mpdu_len = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
        if mpdu_len < 10 || frame_off + mpdu_len > pkt.len() {
            return None;
        }

        // Kiểm tra status (offset 12-13 của desc = pkt[20], pkt[21]):
        // bỏ gói nếu (status & 0x03) != 0x03 (CRC_OK | OVERRUN_OK).
        let status = u16::from_le_bytes([pkt[20], pkt[21]]);
        let (energy_a_off, energy_b_off, chan_off, gp2_off) =
            (40usize, 41usize, 42usize, 44usize);
        if (status & 0x03) != 0x03 {
            if self.data_txq_enabled && self.mpdus_dropped < 16 {
                self.mpdus_dropped += 1;
                let fc0 = if pkt.len() > frame_off { pkt[frame_off] } else { 0 };
                log_warn!(
                    "[IWL2] MPDU_DROP len={} st=0x{:04x} ch={} fc0={:02x}",
                    pkt.len(),
                    status,
                    pkt[chan_off],
                    fc0
                );
            }
            return None;
        }

        // Đọc RSSI từ desc v1/v3 (energy_a, energy_b).
        let raw_a = pkt[energy_a_off] as i16;
        let raw_b = pkt[energy_b_off] as i16;
        let e = |raw: i16| -> i16 { if raw != 0 { -raw } else { -256 } };
        let mut rssi = e(raw_a).max(e(raw_b));
        if raw_a == 0 && raw_b == 0 {
            rssi = -60;
        }
        let fb_chan = if self.last_rx_chan != 0 {
            self.last_rx_chan
        } else {
            self.active_channel
        };
        // Nếu channel từ desc hợp lệ, dùng nó; ngược lại dùng fb_chan.
        let desc_chan = pkt[chan_off];
        let chan = if desc_chan != 0 { desc_chan } else { fb_chan };
        let gp2 = if pkt.len() >= gp2_off + 4 {
            u32::from_le_bytes([
                pkt[gp2_off],
                pkt[gp2_off + 1],
                pkt[gp2_off + 2],
                pkt[gp2_off + 3],
            ])
        } else {
            0
        };
        if gp2 != 0 {
            self.last_rx_gp2 = gp2;
        }
        crate::net::wifi::RX_MPDU_RECEIVED.fetch_add(1, Ordering::Relaxed);
        self.last_rssi_dbm = rssi as i8;
        self.last_rx_chan = chan;

        // Log khung quản lý RX (Auth/Assoc/Deauth...) không phải Beacon/Probe-Response,
        // để theo dõi chuỗi kết nối trong log máy thật.
        let fc = u16::from_le_bytes([pkt[frame_off], pkt[frame_off + 1]]);
        let mtype = (fc >> 2) & 0x03;
        let msubtype = (fc >> 4) & 0x0F;
        if mtype == 0 && msubtype != 8 && msubtype != 5 {
            log_info!(
                "[IWL2] RX_MGMT fc=0x{:04x} st={} ch={} rssi={} mpdu_len={} pad={}",
                fc,
                msubtype,
                chan,
                rssi as i8,
                mpdu_len,
                if pkt[11] & 0x20 != 0 { 2 } else { 0 }
            );
        }

        // Nếu PAD flag (mac_flags2 bit5 = 0x20), 2 byte pad nằm SAU header 802.11
        // (tại frame_off + hdrlen).
        let pad = if pkt[11] & 0x20 != 0 { 2 } else { 0 };
        let clean_len = mpdu_len.saturating_sub(pad);

        if pad == 0 {
            let dot11 = &pkt[frame_off..frame_off + mpdu_len];
            if mtype == 0 && (msubtype == 8 || msubtype == 5) {
                self.record_bss_beacon_timing(dot11, gp2);
            }
            if let Some(net) = parse_beacon_or_probe_resp(dot11, chan, rssi as i8) {
                self.scan_queue_push(net);
            }
        }

        Some(clean_len)
    }

    /// Trích xuất khung 802.11 đã bỏ 2 byte PAD (nếu có) từ gói `RX_MPDU (0xC1)` vào `dst`.
    /// Trả về `Some((clean_len, frame_control))` nếu hợp lệ.
    fn extract_clean_rx_mpdu_into(&mut self, pkt: &[u8], dst: &mut [u8]) -> Option<(usize, u16)> {
        let clean_len = self.handle_rx_mpdu(pkt)?;
        let frame_off: usize = 8 + 48;
        let mpdu_len = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
        if frame_off + mpdu_len > pkt.len() || clean_len > dst.len() || clean_len < 10 {
            return None;
        }
        let status = u16::from_le_bytes([pkt[20], pkt[21]]);
        let pad = if pkt[11] & 0x20 != 0 { 2 } else { 0 };
        let hdrlen = dot11_hdrlen(&pkt[frame_off..frame_off + mpdu_len]);
        let mut pad_off = hdrlen;
        if pad != 0 && (status & 0x0700) == 0x0200 && hdrlen + 8 + 2 <= mpdu_len {
            pad_off += 8;
        }
        if pad_off > mpdu_len.saturating_sub(pad) {
            return None;
        }
        if pad == 0 {
            dst[..clean_len].copy_from_slice(&pkt[frame_off..frame_off + clean_len]);
        } else {
            let body_len = mpdu_len - pad_off - 2;
            if frame_off + pad_off + 2 + body_len > pkt.len() {
                return None;
            }
            dst[..pad_off].copy_from_slice(&pkt[frame_off..frame_off + pad_off]);
            if body_len > 0 {
                dst[pad_off..pad_off + body_len]
                    .copy_from_slice(&pkt[frame_off + pad_off + 2..frame_off + pad_off + 2 + body_len]);
            }
        }
        let fc = u16::from_le_bytes([dst[0], dst[1]]);
        Some((clean_len, fc))
    }

    /// Lưu khung Data/EAPOL/Mgmt đến trong lúc `send_host_cmd_sync_ver` đang chờ ACK lệnh host,
    /// đồng thời cập nhật chỉ số hoàn tất `TX_RESP` và bảng quét cho Beacon/ProbeResp.
    fn buffer_or_scan_rx_mpdu_during_cmd(&mut self, pkt: &[u8]) {
        if pkt.len() >= 8
            && pkt[4] == MVM_REPLY_TX
            && pkt[5] != MVM_GROUP_LONG
            && (pkt[7] & 0x7F) == self.data_tx_qid as u8
        {
            self.data_tx_cons_idx = pkt[6].wrapping_add(1);
            return;
        }
        if pkt.len() < 56 + 10 || pkt[4] != MVM_REPLY_RX_MPDU || pkt[5] != 0 {
            return;
        }
        if self.pending_rx_virt != 0 && (self.pending_rx_count as usize) < GEN2_PENDING_RX_SLOTS {
            let slot = ((self.pending_rx_head as usize) + (self.pending_rx_count as usize))
                % GEN2_PENDING_RX_SLOTS;
            let dst_ptr =
                (self.pending_rx_virt + (slot * GEN2_PENDING_RX_SLOT_SIZE) as u64) as *mut u8;
            let dst =
                unsafe { core::slice::from_raw_parts_mut(dst_ptr, GEN2_PENDING_RX_SLOT_SIZE) };
            if let Some((clean_len, fc)) = self.extract_clean_rx_mpdu_into(pkt, dst) {
                let mtype = (fc >> 2) & 0x03;
                let msubtype = (fc >> 4) & 0x0F;
                let is_beacon_or_probe_resp = mtype == 0 && (msubtype == 8 || msubtype == 5);
                if !is_beacon_or_probe_resp {
                    self.pending_rx_lens[slot] = clean_len as u16;
                    self.pending_rx_count += 1;
                    log_info!(
                        "[IWL2] RX_SAVED_IN_CMD fc=0x{:04x} len={} qcnt={}",
                        fc,
                        clean_len,
                        self.pending_rx_count
                    );
                }
            }
        } else {
            let _ = self.handle_rx_mpdu(pkt);
        }
    }

    /// Nếu firmware trước đó bị crash (`fw_crashed == true`), tự động khởi động lại firmware nhúng sẵn
    /// để người dùng bấm Quét sóng / Kết nối lại mà không cần reboot máy.
    /// Tự phục hồi firmware khi phát hiện SW_ERR / crash.
    /// Kích hoạt khi `self.fw_crashed || self.cmd_timeouts >= 3`. Giới hạn 1 lần thử
    /// mỗi lần gọi để tránh vòng lặp vô hạn. Thử boot từ firmware nhúng sẵn trước,
    /// rồi fallback nạp lại từ vùng `fw_raw_virt` (blob .ucode đã đọc từ VFS).
    fn recover_if_crashed(&mut self) -> Result<(), NetError> {
        if !self.fw_crashed && self.cmd_timeouts < 3 {
            return Ok(());
        }
        if self.fw_crashed {
            log_warn!("[IWL2] Bắt đầu recovery firmware sau SW_ERR / crash (fw_crashed=true)...");
        } else {
            log_warn!(
                "[IWL2] Bắt đầu recovery firmware sau cmd_timeouts={} >= 3",
                self.cmd_timeouts
            );
        }

        // Reset trạng thái crash trước khi thử boot lại.
        self.fw_crashed = false;
        self.cmd_timeouts = 0;

        // Thử từng firmware nhúng sẵn phù hợp với thiết bị này.
        let candidates = self.family.firmware_candidates_with_device(self.device_id);
        for &cand in candidates {
            if let Some((fw_name, fw_blob)) = lookup_bundled_firmware(&[cand]) {
                log_info!("[IWL2] recovery: thử boot bundled ucode: {}", fw_name);
                if self.boot_ucode(fw_blob).is_ok() {
                    self.loaded_fw_name = fw_name;
                    log_info!("[IWL2] recovery firmware thành công: {}", fw_name);
                    return Ok(());
                }
            }
        }

        // Fallback: nạp lại từ blob .ucode đã đọc từ VFS (nếu có vùng staging DMA).
        if self.fw_raw_virt != 0 && self.fw_raw_len > 0 {
            let image_slice = unsafe {
                core::slice::from_raw_parts(self.fw_raw_virt as *const u8, self.fw_raw_len)
            };
            match self.boot_ucode(image_slice) {
                Ok(()) => {
                    self.loaded_fw_name = "gen2-fw-vfs";
                    log_info!("[IWL2] recovery firmware thành công từ VFS blob");
                    return Ok(());
                }
                Err(e) => {
                    log_warn!("[IWL2] recovery: boot từ VFS blob thất bại: {}", e);
                }
            }
        }

        Err(NetError::Hardware("Firmware Gen 2 bị lỗi, không thể khôi phục"))
    }

    /// Hàng đợi kết quả quét Gen 2 (dedup theo BSSID).
    fn scan_queue_push(&mut self, net: ScannedNetwork) {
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
            self.scan_q_head = (self.scan_q_head + 1) % self.scan_results.len();
        } else {
            self.scan_q_count += 1;
        }
        self.scan_results[self.scan_q_tail] = net;
        self.scan_q_tail = (self.scan_q_tail + 1) % self.scan_results.len();
    }

    fn scan_queue_pop(&mut self) -> Option<ScannedNetwork> {
        if self.scan_q_count == 0 {
            return None;
        }
        let net = self.scan_results[self.scan_q_head];
        self.scan_q_head = (self.scan_q_head + 1) % self.scan_results.len();
        self.scan_q_count -= 1;
        Some(net)
    }

    /// Nạp firmware từ VFS (gọi từ `network::try_load_wifi_firmware`).
    pub fn load_and_boot_from_vfs(
        &mut self,
        vfs: &mut crate::vfs::Vfs,
    ) -> Result<&'static str, &'static str> {
        if self.stage == IwlGen2BringupStage::RuntimeReady {
            return Ok(self.loaded_fw_name);
        }
        let gp_cntrl = self.r32(CSR_GP_CNTRL);
        self.rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;
        if self.rf_kill_blocked {
            self.stage = IwlGen2BringupStage::RfKillBlocked;
            return Err("Công tắc phần cứng RF-Kill đang khóa Wi-Fi.");
        }

        let candidates = self.family.firmware_candidates_with_device(self.device_id);
        // Thử tuần tự từng firmware nhúng sẵn: nếu hr-b0 không boot được thì tự thử jf-b0, ...
        // Chỉ thử nếu probe_fuzzy() chưa đã thử và thất bại (tránh block GUI khi mở menu Mạng).
        if !self.bundled_attempted {
            let mut last_boot_err_local: Option<&'static str> = None;
            for &cand in candidates {
                let Some((bundled_name, bundled_blob)) = lookup_bundled_firmware(&[cand]) else {
                    continue; // chưa nhúng sẵn bản này
                };
                log_info!("[IWL2] thử boot bundled ucode: {}", bundled_name);
                match self.boot_ucode(bundled_blob) {
                    Ok(()) => {
                        self.loaded_fw_name = bundled_name;
                        return Ok(bundled_name);
                    }
                    Err(err) => {
                        last_boot_err_local = Some(err);
                        self.last_boot_err = Some(err);
                        log_warn!("[IWL2] boot bundled ucode thất bại: {} err={}", bundled_name, err);
                        // tự thử tiếp ứng viên kế tiếp
                    }
                }
            }
            self.bundled_attempted = true;
            self.last_boot_err = last_boot_err_local;
        }

        // Tất cả firmware nhúng sẵn đều thất bại (hoặc đã thử trong probe_fuzzy()).
        if self.fw_raw_virt == 0 {
            // Không có vùng staging DMA để nạp từ VFS → trả về lỗi boot cuối cùng
            // thay vì nhầm là "chưa cấp phát DMA", để mở menu Mạng tức thì, không block GUI.
            return Err(self.last_boot_err.unwrap_or("Tất cả firmware nhúng sẵn đều thất bại."));
        }

        let staging = unsafe {
            core::slice::from_raw_parts_mut(self.fw_raw_virt as *mut u8, self.fw_raw_len)
        };
        let (loaded_len, matched_idx) = crate::net::wifi::firmware::load_first_matching_firmware(
            vfs, candidates, staging,
        )
        .map_err(|e| match e {
            crate::net::wifi::firmware::FirmwareError::NotFound => {
                "Chưa tìm thấy tệp firmware .ucode cho Gen 2 trong /firmware/wifi."
            }
            crate::net::wifi::firmware::FirmwareError::EmptyFile => {
                "Tệp firmware Gen 2 bị rỗng."
            }
            crate::net::wifi::firmware::FirmwareError::TooLarge { .. } => {
                "Tệp firmware Gen 2 vượt quá vùng staging DMA."
            }
            crate::net::wifi::firmware::FirmwareError::IoError(msg) => msg,
        })?;

        let matched_name = candidates[matched_idx];
        let image_slice = unsafe { core::slice::from_raw_parts(self.fw_raw_virt as *const u8, loaded_len) };
        self.boot_ucode(image_slice)?;
        self.loaded_fw_name = matched_name;
        Ok(matched_name)
    }

    pub fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        self.boot_ucode(image).map_err(NetError::Hardware)
    }

    fn program_radio_channel(&mut self, channel: u8) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        let Some(_freq) = channel_to_freq_mhz(channel) else {
            return Err(NetError::InvalidFrame);
        };

        // Nếu UMAC scan đang hoạt động, gửi SCAN_ABORT_UMAC trước khi đổi kênh
        // (theo iwx_run_init_mvm_ucode / iwx_scan_abort trong if_iwx.c).
        if self.umac_scan_active {
            let abort_payload: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 0]; // uid=0, flags=0
            let _ok = self.send_host_cmd_sync(MVM_CMD_SCAN_ABORT_UMAC, MVM_GROUP_LONG, &abort_payload, 300);
            self.umac_scan_active = false;
            log_info!("[IWL2] SCAN_ABORT_UMAC gửi trước khi đổi kênh ch={}", channel);
        }

        let new_band: u8 = if channel <= 14 { 1 } else { 0 }; // 1 = 2.4 GHz, 0 = 5 GHz

        // lmac_id: nếu new_band == 2.4 GHz hoặc bit IWL_CAPA_CDB_SUPPORT không bật thì 0, ngược lại 1.
        let lmac_id: u32 = if new_band == 1
            || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
        {
            0
        } else {
            1
        };

        // Nếu PHY_CONTEXT đã thêm và đổi băng tần và có cờ BINDING_CDB_SUPPORT:
        // gửi REMOVE (action=3) cho id=0 với band cũ, rồi ADD (action=1) với band mới.
        // Ngược lại gửi MODIFY (action=2) nếu đã thêm, hoặc ADD (action=1) nếu chưa.
        let (action, need_remove) = if self.phy_ctxt_added && new_band != self.phy_ctxt_band
            && self.capa_flags[1] & (1u32 << (IWL_CAPA_BINDING_CDB_SUPPORT - 32)) != 0
        {
            (3u32, true)
        } else {
            (if self.phy_ctxt_added { 2 } else { 1 }, false)
        };

        let use_uhb = self.capa_flags[1] & (1u32 << (IWL_CAPA_ULTRA_HB_CHANNELS - 32)) != 0;
        let id_and_color: u32 = 0; // id=0, color=0
        let rxchain_info: u32 = self.phy_ctxt_cmd_rxchain_info();

        if need_remove {
            // Gửi REMOVE với band cũ (kênh cũ = active_channel theo if_iwx.c).
            let old_channel = self.active_channel;
            if use_uhb {
                let cmd = IwxPhyContextCmdUhb {
                    id_and_color,
                    action,
                    ci: IwxFwChannelInfo {
                        channel: old_channel as u32,
                        band: self.phy_ctxt_band,
                        width: 0,
                        ctrl_pos: 0,
                        _reserved: 0,
                    },
                    lmac_id,
                    rxchain_info,
                    dsp_cfg_flags: 0,
                    _reserved: 0,
                };
                let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
                let _ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 60);
            } else {
                let cmd = IwxPhyContextCmd {
                    id_and_color,
                    action,
                    ci: IwxFwChannelInfoV1 {
                        band: self.phy_ctxt_band,
                        channel: old_channel,
                        width: 0,
                        ctrl_pos: 0,
                    },
                    lmac_id,
                    rxchain_info,
                    dsp_cfg_flags: 0,
                    _reserved: 0,
                };
                let payload: [u8; 28] = unsafe { core::mem::transmute(cmd) };
                let _ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 60);
            }
        }

        // Gửi ADD (action=1) hoặc MODIFY (action=2) với band mới.
        let band_for_cmd = if need_remove { new_band } else { new_band };
        if use_uhb {
            let cmd = IwxPhyContextCmdUhb {
                id_and_color,
                action: if need_remove { 1 } else { action }, // REMOVE đã gửi xong, giờ ADD
                ci: IwxFwChannelInfo {
                    channel: channel as u32,
                    band: band_for_cmd,
                    width: 0,
                    ctrl_pos: 0,
                    _reserved: 0,
                },
                lmac_id,
                rxchain_info,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 60);
            if !ok || self.fw_crashed {
                return Err(NetError::LinkDown);
            }
            log_info!(
                "[IWL2] set_channel ch={} band={} lmac={} action={} ok={} rxchain=0x{:08x}",
                channel, new_band, lmac_id, if need_remove { 1 } else { action }, ok, rxchain_info
            );
        } else {
            let cmd = IwxPhyContextCmd {
                id_and_color,
                action: if need_remove { 1 } else { action },
                ci: IwxFwChannelInfoV1 {
                    band: band_for_cmd,
                    channel,
                    width: 0,
                    ctrl_pos: 0,
                },
                lmac_id,
                rxchain_info,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 28] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 60);
            if !ok || self.fw_crashed {
                return Err(NetError::LinkDown);
            }
            log_info!(
                "[IWL2] set_channel ch={} band={} lmac={} action={} ok={}",
                channel, new_band, lmac_id, if need_remove { 1 } else { action }, ok
            );
        }
        self.active_channel = channel;
        self.phy_ctxt_added = true;
        self.phy_ctxt_band = new_band;
        // Theo `iwx_phy_ctxt_update()` trong if_iwx.c (dòng 7595-7598): sau khi cập nhật PHY_CONTEXT,
        // BẮT BUỘC gửi lại RLC_CONFIG (version=2) cho phy_id=0 để kích hoạt chuỗi thu RX trên kênh mới!
        if self.rlc_ver == 2 {
            let _ = self.send_rlc_config(0);
            if self.fw_crashed {
                return Err(NetError::Hardware("Firmware Gen 2 lỗi sau RLC_CONFIG"));
            }
        }
        Ok(())
    }
}

/// Độ dài header 802.11 (24B + Addr4/QoS/HTC nếu có) đọc từ Frame Control.
fn dot11_hdrlen(frame: &[u8]) -> usize {
    // Phải đọc được ít nhất 2 byte Frame Control trước khi phân loại.
    if frame.len() < 2 {
        return 24;
    }
    let fc = u16::from_le_bytes([frame[0], frame[1]]);
    let frame_type = (fc >> 2) & 0x03;
    // Frame Ctrl có thể ngắn hơn 24 byte (ACK/CTS = 10, Ctrl khác = 16) → xử lý trước
    // khi kiểm tra độ dài < 24.
    if frame_type == 1 {
        let subtype = (fc >> 4) & 0x0F;
        return if subtype == 0xC || subtype == 0xD { 10 } else { 16 };
    }
    if frame.len() < 24 {
        return 24;
    }
    let to_ds = (fc >> 8) & 1;
    let from_ds = (fc >> 9) & 1;
    let mut hdrlen: usize = 24;
    if frame_type == 2 {
        // Data: QoS control (+2B) khi subtype là QoS data (bit 7 của frame control);
        // HT Control (+4B) chỉ khi Order bit (bit 15) set, KHÔNG kiểm tra bit 6.
        if (fc >> 7) & 1 != 0 {
            hdrlen += 2;
        }
        if (fc >> 15) & 1 != 0 {
            hdrlen += 4;
        }
    }
    // Addr4 khi ToDS=FromDS=1.
    if to_ds != 0 && from_ds != 0 {
        hdrlen += 6;
    }
    hdrlen
}

// ---------------------------------------------------------------------------
// WifiPhy trait impl Gen 2
// ---------------------------------------------------------------------------

impl WifiPhy for IwlWifiGen2Card {
    fn driver_name(&self) -> &'static str {
        self.family.label()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn needs_firmware(&self) -> bool {
        self.stage != IwlGen2BringupStage::RuntimeReady
    }

    fn firmware_candidates(&self) -> &'static [&'static str] {
        self.family.firmware_candidates()
    }

    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        self.boot_ucode(image).map_err(NetError::Hardware)
    }

    fn start_scan(&mut self) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 2 chưa khởi động (ALIVE)."));
        }
        // SCAN_CFG_CMD đã được cấu hình trong boot_ucode() — KHÔNG gửi lại ở đây.
        // Gửi SCAN_REQ_UMAC v14 (1940 byte) để firmware tự quét UMAC (theo if_iwx.c).
        let scan_req = IwxScanReqUmacV14 {
            uid: 0,
            ooc_priority: 6, // IWX_SCAN_PRIORITY_EXT_6
            scan_params: IwxScanReqParamsV14 {
                general_params: IwxScanGeneralParamsV10 {
                    flags: 0x0886, // FORCE_PASSIVE(0x800) | PASS_ALL(0x2) | NTFY_ITER_COMPLETE(0x4) | ADAPTIVE_DWELL(0x80)
                    _reserved: 0,
                    scan_start_mac_id: 0,
                    active_dwell: [10, 10], // IWX_SCAN_DWELL_ACTIVE
                    adwell_default_2g: 2,   // IWX_SCAN_ADWELL_DEFAULT_LB_N_APS
                    adwell_default_5g: 8,   // IWX_SCAN_ADWELL_DEFAULT_HB_N_APS
                    adwell_default_social_chn: 10, // IWX_SCAN_ADWELL_DEFAULT_N_APS_SOCIAL
                    _reserved1: 0,
                    adwell_max_budget: 300, // IWX_SCAN_ADWELL_MAX_BUDGET_FULL_SCAN
                    max_out_of_time: [0, 0],
                    suspend_time: [0, 0],
                    scan_priority: 6,       // IWX_SCAN_PRIORITY_EXT_6
                    passive_dwell: [110, 110], // IWX_SCAN_DWELL_PASSIVE
                    num_of_fragments: [0, 0],
                },
                channel_params: IwxScanChannelParamsV6 {
                    flags: 0x20, // IWX_SCAN_CHANNEL_FLAG_ENABLE_CHAN_ORDER
                    count: 13,
                    n_aps_override: [10, 2],
                    channel_config: {
                        let mut cc = [IwxScanChannelCfgUmac {
                            flags: 0,
                            channel_num: 0,
                            band: 0,
                            iter_count: 0,
                            iter_interval: 0,
                        }; 67];
                        let mut i = 0;
                        while i < 13 {
                            let ch = (i + 1) as u8; // kênh 1..=13
                            cc[i] = IwxScanChannelCfgUmac {
                                flags: 0,
                                channel_num: ch,
                                band: 1, // 2.4 GHz
                                iter_count: 1,
                                iter_interval: 0,
                            };
                            i += 1;
                        }
                        cc
                    },
                },
                periodic_params: IwxScanPeriodicParmsV1 {
                    schedule: [IwxScanUmacSchedule {
                        interval: 0,
                        iter_count: 1,
                        _reserved: 0,
                    }; 2],
                    delay: 0,
                    _reserved: 0,
                },
                probe_params: IwxScanProbeParamsV4 {
                    preq: IwxScanProbeReq {
                        mac_header: IwxScanProbeSegment { offset: 0, len: 26 },
                        band_data: [
                            IwxScanProbeSegment { offset: 26, len: 8 },
                            IwxScanProbeSegment { offset: 34, len: 8 },
                            IwxScanProbeSegment { offset: 0, len: 0 },
                        ],
                        common_data: IwxScanProbeSegment { offset: 0, len: 0 },
                        buf: {
                            let mut b = [0u8; 512];
                            // 802.11 Probe Request header (24 byte) tại buf[0..24]
                            b[0] = 0x40; // frame control: subtype = Probe Request
                            // SSID IE tại buf[24..26]: id=0, len=0
                            b[24] = 0x00; // SSID element id
                            b[25] = 0x00; // SSID length
                            // Supported rates 2.4 GHz tại buf[26..34]
                            let rates_2g: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 0x24, 0x30, 0x48, 0x6c];
                            b[26..34].copy_from_slice(&rates_2g);
                            // Supported rates 5 GHz tại buf[34..42]
                            let rates_5g: [u8; 8] = [0x8c, 0x98, 0xd0, 0xe0, 0x30, 0x48, 0x60, 0x6c];
                            b[34..42].copy_from_slice(&rates_5g);
                            b
                        },
                    },
                    short_ssid_num: 0,
                    bssid_num: 0,
                    _reserved: 0,
                    direct_scan: [IwxSsidIe { id: 0, len: 0, ssid: [0; 32] }; 20],
                    short_ssid: [0; 8],
                    bssid_array: [[0; 6]; 16],
                },
            },
        };

        let payload_bytes: &[u8] = unsafe {
            core::slice::from_raw_parts(
                &scan_req as *const IwxScanReqUmacV14 as *const u8,
                1940,
            )
        };
        let ok = self.send_host_cmd_sync(MVM_CMD_SCAN_REQ_UMAC, MVM_GROUP_LONG, payload_bytes, 300);
        if ok {
            self.umac_scan_active = true;
            self.umac_scan_supported = true;
            log_info!("[IWL2] SCAN_REQ_UMAC ok=1 ver={} chans=13", self.scan_req_ver);
            Ok(())
        } else {
            // Fallback: firmware không hỗ trợ UMAC scan, dùng quét phần mềm kênh 1.
            self.umac_scan_supported = false;
            self.umac_scan_active = false;
            self.program_radio_channel(1)
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        self.scan_queue_pop()
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 2 chưa khởi động (ALIVE)."));
        }
        self.program_radio_channel(channel)
    }

    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::LinkDown);
        }
        if !self.data_txq_enabled {
            return Err(NetError::LinkDown);
        }
        // Giữ tối đa 224 TFD đang bay trong vòng 256 TFD (theo if_iwxreg.h tối đa 255 TFD chờ phát);
        // trả `TxBusy` để `network.rs` tạm dừng `scan_cursor` ở tick này và phát tiếp ở tick sau.
        let in_flight = self.data_tx_write_idx.wrapping_sub(self.data_tx_cons_idx);
        if in_flight >= 224 {
            return Err(NetError::TxBusy);
        }
        if dot11_frame.len() < 24 {
            return Err(NetError::InvalidFrame);
        }
        let hdrlen = dot11_hdrlen(dot11_frame);
        if hdrlen > dot11_frame.len() {
            return Err(NetError::InvalidFrame);
        }
        // PAD byte(s) sau MAC header để phần body căn 4 byte (IWX_TX_CMD_OFFLD_PAD).
        let pad = (4 - (hdrlen & 3)) & 3;
        // body_len = phần sau MAC header, KHÔNG trừ pad (theo iwx_tx_update_byte_tbl).
        let body_len = dot11_frame.len() - hdrlen;
        let txcmd_hdr_off: usize = 4 + 20; // cmd_hdr(4) + tx_cmd(20) cho Gen 2
        if txcmd_hdr_off + dot11_frame.len() + pad > 2048 {
            return Err(NetError::InvalidFrame);
        }

        let idx = self.data_tx_write_idx as usize;
        // Mỗi một trong 256 TFD slot sở hữu riêng 1 vùng đệm DMA 2 KiB (`idx % 256`),
        // tuyệt đối không ghi đè buffer của gói đang chờ TFH DMA đọc khi bắn burst > 16 gói!
        let tx_buf_virt = self.tx_buf_virt + (idx % GEN2_TX_BUF_SLOTS) as u64 * 2048;
        let tx_buf_phys = self.tx_buf_phys + (idx % GEN2_TX_BUF_SLOTS) as u64 * 2048;

        // Viết iwx_cmd_header (4 byte, KHÔNG wide header) + IwxTxCmdGen2/Gen3 vào tx_buf.
        // hdr[0]=0x1C (TX_CMD), hdr[1]=flags=0, hdr[2]=idx, hdr[3]=qid.
        let rate_n_flags = self.tx_rate_n_flags(dot11_frame);
        let offload_assist_u32: u32 = if pad > 0 { IWX_TX_CMD_OFFLD_PAD } else { 0 };
        let is_mgmt = (dot11_frame[0] & 0x0C) == 0x00;
        let is_data = (dot11_frame[0] & 0x0C) == 0x08;
        let is_eapol = is_data
            && (dot11_frame[1] & 0x40) == 0
            && dot11_frame.len() >= hdrlen + 8
            && dot11_frame[hdrlen + 6] == 0x88
            && dot11_frame[hdrlen + 7] == 0x8E;
        let tx_flags: u32 = IWX_TX_FLAGS_CMD_RATE
            | IWX_TX_FLAGS_ENCRYPT_DIS
            | if is_mgmt || is_eapol {
                IWX_TX_FLAGS_HIGH_PRI
            } else {
                0
            };
        unsafe {
            let hdr = tx_buf_virt as *mut u8;
            write_volatile(hdr, MVM_CMD_TX);             // 0x1C
            write_volatile(hdr.add(1), 0);               // flags
            write_volatile(hdr.add(2), idx as u8);       // idx
            write_volatile(hdr.add(3), self.data_tx_qid as u8); // qid
            let tx_ptr = hdr.add(4) as *mut IwxTxCmdGen2;
            write_volatile(
                tx_ptr,
                IwxTxCmdGen2 {
                    len: dot11_frame.len() as u16,
                    offload_assist: offload_assist_u32 as u16,
                    flags: tx_flags,
                    dram_info: IwxDramSecInfo { pn_low: 0, pn_high: 0, aux_info: 0 },
                    rate_n_flags,
                },
            );
            // Copy khung 802.11 (+ PAD bịt) vào tx_buf[txcmd_hdr_off..]:
            // header 802.11, rồi PAD (nếu có), rồi body — KHÔNG được ghi đè body.
            copy_nonoverlapping(dot11_frame.as_ptr(), hdr.add(txcmd_hdr_off), hdrlen);
            if pad > 0 {
                write_bytes(hdr.add(txcmd_hdr_off + hdrlen), 0, pad);
            }
            if body_len > 0 {
                copy_nonoverlapping(
                    dot11_frame.as_ptr().add(hdrlen),
                    hdr.add(txcmd_hdr_off + hdrlen + pad),
                    body_len,
                );
            }
        }

        // Viết TFD Gen 2 đầy đủ vào vòng data queue: TB0 = 20 byte đầu, TB1 =
        // phần còn lại của tx_cmd + MAC header + PAD, TB2 (tùy chọn) = phần body sau header.
        let num_tbs: u16 = if body_len > 0 { 3 } else { 2 };
        let tb1_len = (txcmd_hdr_off - IWX_FIRST_TB_SIZE) + hdrlen + pad;
        let tfd_virt = self.v(self.tfd_data_phys) + (idx % TFD_DATA_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64;
        let tfd_ptr = tfd_virt as *mut IwlTfdGen2;
        unsafe {
            let mut tfd = IwlTfdGen2::ZERO;
            tfd.num_tbs = num_tbs;
            tfd.tbs[0] = IwlTfhTb {
                tb_len: IWX_FIRST_TB_SIZE as u16,
                addr: tx_buf_phys,
            };
            tfd.tbs[1] = IwlTfhTb {
                tb_len: tb1_len as u16,
                addr: tx_buf_phys + IWX_FIRST_TB_SIZE as u64,
            };
            if num_tbs == 3 {
                tfd.tbs[2] = IwlTfhTb {
                    tb_len: body_len as u16,
                    addr: tx_buf_phys + txcmd_hdr_off as u64 + hdrlen as u64 + pad as u64,
                };
            }
            write_volatile(tfd_ptr, tfd);
        }
        fence(Ordering::SeqCst);

        // Cập nhật bảng byte-count (BC_TBL) theo `iwx_tx_update_byte_tbl` trong if_iwx.c:
        // - Trước AX210: đơn vị DWORD, chunk ở bit [12:13], đồng thời nhân bản 64 slot đầu tới [256..320)
        //   (`IWX_TFD_QUEUE_BC_SIZE = 256 + 64`).
        // - Từ AX210+: đơn vị byte, chunk ở bit [14:15].
        let filled_tfd_size = 2usize + num_tbs as usize * 10;
        let num_fetch_chunks = (filled_tfd_size + 63) / 64 - 1;
        let len_dw = (dot11_frame.len() + 3) / 4;
        let bc_idx = idx % BC_TBL_ENTRIES;
        let bc_entry: u16 = (len_dw as u16) | ((num_fetch_chunks as u16) << 12);
        unsafe {
            let bc_ptr = self.bc_tbl_virt as *mut u16;
            write_volatile(bc_ptr.add(bc_idx), bc_entry);
            if bc_idx < 64 {
                write_volatile(bc_ptr.add(BC_TBL_ENTRIES + bc_idx), bc_entry);
            }
        }
        fence(Ordering::SeqCst);

        self.data_tx_write_idx = self.data_tx_write_idx.wrapping_add(1);
        self.write_targ_wrptr(self.data_tx_qid as usize, self.data_tx_write_idx as u32);
        if is_mgmt || is_eapol || self.dbg_tx_logged < 6 {
            self.dbg_tx_logged = self.dbg_tx_logged.saturating_add(1);
            log_info!(
                "[IWL2] TX ch={} hdrlen={} pad={} len={} rate_n_flags=0x{:08x} tb={} idx={} qid={}",
                self.active_channel,
                hdrlen,
                pad,
                dot11_frame.len(),
                rate_n_flags,
                num_tbs,
                idx,
                self.data_tx_qid
            );
        }
        // Dump trạng thái phần cứng TX cho khung đầu tiên của phiên kết nối.
        if self.dbg_tx_logged <= 1 && idx == 0 {
            let qid = self.data_tx_qid as u32;
            let closed_used = if self.rx_status_virt != 0 {
                (unsafe {
                    read_volatile(&(*(self.rx_status_virt as *mut Gen2RxStatus)).closed_used_num)
                } as u16)
                    & 0xFF
            } else {
                0
            };
            let csr_int = self.r32(CSR_INT);
            let int_mask = self.r32(CSR_INT_MASK);
            // Đọc PRPH qua RFH registers KHI ĐÃ grab_nic_access() (không đọc mù quáng Gen 1 SCD).
            let (frbd_ridx, frbd_widx, urbd_widx, rx_write_posted, fw_error_valid, fw_crashed_here) =
                if self.grab_nic_access() {
                    let frbd_ridx = self.read_prph_no_grab(RFH_Q0_FRBDCB_RIDX);
                    let frbd_widx = self.read_prph_no_grab(RFH_Q0_FRBDCB_WIDX);
                    let urbd_widx = self.read_prph_no_grab(RFH_Q0_URBDCB_WIDX);
                    let rwp = self.rx_write_posted as u32;
                    // Luôn kiểm tra bảng lỗi firmware ngay cả khi CSR_INT không báo SW_ERR/HW_ERR.
                    let valid = if self.lmac_err_tbl_ptr != 0 {
                        self.read_sram_u32_no_grab(self.lmac_err_tbl_ptr)
                    } else {
                        0
                    };
                    // Dump bảng lỗi TRƯỚC KHI release_nic_access (để đọc SRAM đúng).
                    let crashed = valid != 0
                        || (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0;
                    if crashed {
                        self.dump_fw_error_tables();
                    }
                    self.release_nic_access();
                    (frbd_ridx, frbd_widx, urbd_widx, rwp, valid, crashed)
                } else {
                    (0, 0, 0, 0, 0, false)
                };
            if fw_crashed_here {
                self.fw_crashed = true;
            }
            log_info!(
                "[IWL2] TX_DUMP idx={} qid={} closed_used={} rx_read_idx={} CSR_INT=0x{:08x}",
                idx,
                qid,
                closed_used,
                self.rx_read_idx,
                csr_int
            );
            log_info!(
                "[IWL2] TX_DUMP2 int_mask=0x{:08x} frbd_ridx=0x{:08x} frbd_widx=0x{:08x} \
                 urbd_widx=0x{:08x} rx_write_posted={} fw_err_valid={} fw_crashed={}",
                int_mask,
                frbd_ridx,
                frbd_widx,
                urbd_widx,
                rx_write_posted,
                fw_error_valid,
                fw_crashed_here
            );
            // Đọc lại TFD vừa ghi (num_tbs, tb_len) để xác nhận TB đã điền đúng.
            // IwlTfdGen2 là packed → đọc qua con thô tránh tham chiếu trường không căn lề (E0793).
            let tfd_base = (self.tfd_data_virt
                + (idx % TFD_DATA_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64)
                as *const u8;
            unsafe {
                let num_tbs = u16::from_le_bytes([*tfd_base.add(0), *tfd_base.add(1)]);
                let tbs0_tb_len = u16::from_le_bytes([*tfd_base.add(2), *tfd_base.add(3)]);
                let tbs1_tb_len = u16::from_le_bytes([*tfd_base.add(12), *tfd_base.add(13)]);
                let tbs2_tb_len = u16::from_le_bytes([*tfd_base.add(22), *tfd_base.add(23)]);
                // Đọc addr (32-bit low) của từng TB để xác minh DMA address không lệch.
                // TFD layout: num_tbs@[0-1], tbs[0]@[2-11]={tb_len@[2-3], addr@[4-11]},
                // tbs[1]@[12-21], tbs[2]@[22-31]. addr_lo là 4 byte đầu của addr.
                let tbs0_addr_lo = u32::from_le_bytes([
                    *tfd_base.add(4), *tfd_base.add(5), *tfd_base.add(6), *tfd_base.add(7),
                ]);
                let tbs1_addr_lo = u32::from_le_bytes([
                    *tfd_base.add(14), *tfd_base.add(15), *tfd_base.add(16), *tfd_base.add(17),
                ]);
                let tbs2_addr_lo = u32::from_le_bytes([
                    *tfd_base.add(24), *tfd_base.add(25), *tfd_base.add(26), *tfd_base.add(27),
                ]);
                log_info!(
                    "[IWL2] TX_DUMP3 tfd num_tbs={} tbs0={} tbs1={} tbs2={} \
                     tbs0_addr=0x{:08x} tbs1_addr=0x{:08x} tbs2_addr=0x{:08x}",
                    num_tbs,
                    tbs0_tb_len,
                    tbs1_tb_len,
                    tbs2_tb_len,
                    tbs0_addr_lo,
                    tbs1_addr_lo,
                    tbs2_addr_lo
                );
            }
            // Đọc tx_buf slot hiện tại (hdr[0..4] + tx_cmd[4..24]) để xác minh command header.
            let tx_buf0 = tx_buf_virt as *const u8;
            unsafe {
                log_info!(
                    "[IWL2] TX_DUMP4 tx_buf[0..8]={:02x}{:02x}{:02x}{:02x} {:02x}{:02x}{:02x}{:02x}",
                    *tx_buf0, *tx_buf0.add(1), *tx_buf0.add(2), *tx_buf0.add(3),
                    *tx_buf0.add(4), *tx_buf0.add(5), *tx_buf0.add(6), *tx_buf0.add(7),
                );
                log_info!(
                    "[IWL2] TX_DUMP4 tx_buf[8..16]={:02x}{:02x}{:02x}{:02x} {:02x}{:02x}{:02x}{:02x}",
                    *tx_buf0.add(8), *tx_buf0.add(9), *tx_buf0.add(10), *tx_buf0.add(11),
                    *tx_buf0.add(12), *tx_buf0.add(13), *tx_buf0.add(14), *tx_buf0.add(15),
                );
                let rate_n_flags = u32::from_le_bytes([
                    *tx_buf0.add(20), *tx_buf0.add(21), *tx_buf0.add(22), *tx_buf0.add(23),
                ]);
                log_info!("[IWL2] TX_DUMP4 rate_n_flags=0x{:08x}", rate_n_flags);
            }
            let bc_val = unsafe { read_volatile((self.bc_tbl_virt as *mut u16).add(bc_idx)) };
            log_info!(
                "[IWL2] TX_DUMP5 bc_tbl[idx]={} bc_idx={} len_raw={} len_dw={} num_fetch={}",
                bc_val,
                bc_idx,
                dot11_frame.len(),
                len_dw,
                num_fetch_chunks
            );
        }
        // Nếu TX_DUMP phát hiện firmware crash, trả lỗi thay vì Ok(()) (tránh UI lẫn lộn).
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        Ok(())
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::WouldBlock);
        }
        // Trả ngay các khung Data/EAPOL/Mgmt đã được giữ lại trong lúc `send_host_cmd_sync` chờ ACK
        // (ví dụ EAPOL Msg 1/4 đến ngay sau AssocResp khi `on_associated()` đang chạy!).
        while self.pending_rx_count > 0 {
            let slot = self.pending_rx_head as usize % GEN2_PENDING_RX_SLOTS;
            let saved_len = self.pending_rx_lens[slot] as usize;
            self.pending_rx_head = ((slot + 1) % GEN2_PENDING_RX_SLOTS) as u8;
            self.pending_rx_count -= 1;
            if self.pending_rx_virt != 0 && saved_len >= 10 && saved_len <= buf.len() {
                let src_ptr =
                    (self.pending_rx_virt + (slot * GEN2_PENDING_RX_SLOT_SIZE) as u64) as *const u8;
                buf[..saved_len].copy_from_slice(unsafe {
                    core::slice::from_raw_parts(src_ptr, saved_len)
                });
                return Ok(saved_len);
            }
        }
        // Đọc CSR_INT và kiểm tra SW_ERR/HW_ERR TRƯỚC KHI ack, tránh xóa mù quáng lỗi firmware.
        let csr_int = self.r32(CSR_INT);
        if csr_int != u32::MAX && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
            self.fw_crashed = true;
            // Ack các bit lỗi sau khi đã đọc.
            self.w32(CSR_INT, csr_int);
            if self.grab_nic_access() {
                let umac_pc = self.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                let lmac_pc = self.read_prph_no_grab(LMAC1_CURRENT_PC);
                self.release_nic_access();
                // log_warn! chỉ in tối đa 8 `{}` mỗi dòng → chia 2 dòng.
                log_warn!(
                    "[IWL2] RX lỗi CSR_INT=0x{:08x} umac_pc=0x{:08x} lmac_pc=0x{:08x}",
                    csr_int, umac_pc, lmac_pc
                );
                self.dump_fw_error_tables();
            }
            log_warn!("[IWL2] RX lỗi CSR_INT=0x{:08x} fw_crashed=true", csr_int);
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        self.w32(CSR_INT, csr_int); // ack
        while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
            let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
            self.handle_common_notif(pkt);

            // Đếm vài gói RX đầu tiên sau khi bật vòng TX (giới hạn 6 gói tránh tràn log).
            if self.data_txq_enabled && self.dbg_rx_after_tx < 6 {
                self.dbg_rx_after_tx += 1;
                log_info!(
                    "[IWL2] RX_RAW cmd={} flags={} idx={} qid={} len={}",
                    pkt[4],
                    pkt[5],
                    pkt[6],
                    pkt[7],
                    total_bytes
                );
            }

            // Phản hồi TX (mã 0x1C): cập nhật con trỏ giải phóng vòng TFD (`data_tx_cons_idx`)
            // và chỉ ghi log cho 6 gói đầu hoặc khi `tx_status` báo lỗi (tránh nghẽn serial khi quét LAN).
            if pkt[4] == MVM_REPLY_TX && pkt[5] != MVM_GROUP_LONG {
                let r_qid = pkt[7] & 0x7F;
                if r_qid == self.data_tx_qid as u8 {
                    self.data_tx_cons_idx = pkt[6].wrapping_add(1);
                }
                let tx_status = if total_bytes >= 50 {
                    u16::from_le_bytes([pkt[48], pkt[49]]) & 0xFF
                } else {
                    1
                };
                let tx_failed = tx_status != 0x01 && tx_status != 0x02;
                if tx_failed || self.dbg_tx_resp_logged < 6 {
                    self.dbg_tx_resp_logged = self.dbg_tx_resp_logged.saturating_add(1);
                    let frame_ctrl = if total_bytes >= 44 {
                        u16::from_le_bytes([pkt[42], pkt[43]])
                    } else {
                        0
                    };
                    let tx_queue = if total_bytes >= 46 {
                        u16::from_le_bytes([pkt[44], pkt[45]])
                    } else {
                        0
                    };
                    log_info!(
                        "[IWL2] TX_RESP idx={} qid={} txq={} fc=0x{:04x} status=0x{:02x}",
                        pkt[6],
                        r_qid,
                        tx_queue,
                        frame_ctrl,
                        tx_status
                    );
                }
                continue;
            }

            if let Some((clean_len, _fc)) = self.extract_clean_rx_mpdu_into(pkt, buf) {
                return Ok(clean_len);
            }
        }
        Err(NetError::WouldBlock)
    }

    fn stop_hw(&mut self, dev: PciHandle) {
        self.stop_master_and_reset();
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !0x0004); // tắt Bus Master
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
        serial_println!("[IWLWIFI-GEN2] Firmware UMAC scan disabled");
    }

    fn restart_umac_scan(&mut self) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 2 chưa khởi động (ALIVE)."));
        }
        if !self.umac_scan_supported {
            return Err(NetError::Hardware("UMAC scan không được hỗ trợ."));
        }
        self.start_scan()
    }

    /// Chuẩn bị ngữ cảnh trạm trước khi Auth/Assoc (theo `iwx_auth` trong if_iwx.c):
    /// PHY_CONTEXT → MAC_CONTEXT ADD → BINDING ADD → ADD_STA → SCD_QUEUE_CFG → SESSION_PROTECTION ADD.
    fn prepare_station_context(&mut self, bssid: [u8; 6], channel: u8) -> Result<(), NetError> {
        self.recover_if_crashed()?;
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::LinkDown);
        }
        // Nếu ngữ cảnh cũ còn cờ (gọi lại), tắt hết trước khi cấu hình lại.
        if self.mac_ctxt_added || self.binding_added || self.ap_sta_added || self.data_txq_enabled {
            self.stop_station_context();
            // Nếu việc gỡ ngữ cảnh cũ làm firmware crash, tự khởi động lại ngay để
            // lần kết nối này thành công luôn (không bắt người dùng bấm lần 2).
            if self.fw_crashed {
                self.mac_ctxt_added = false;
                self.mac_is_assoc = false;
                self.session_prot_active = false;
                self.binding_added = false;
                self.ap_sta_added = false;
                self.data_txq_enabled = false;
                self.recover_if_crashed()?;
            }
        }
        // Reset bộ đếm chẩn đoán RX sau TX và xóa hàng đợi pending_rx cũ cho chuỗi kết nối mới.
        self.dbg_rx_after_tx = 0;
        self.dbg_tx_resp_logged = 0;
        self.mpdus_dropped = 0;
        self.dbg_rx_retire = 0;
        self.pending_rx_head = 0;
        self.pending_rx_count = 0;

        // Lưu BSSID đích ngay từ đầu phiên kết nối.
        self.active_bssid = bssid;

        // 0. PHY_CONTEXT + RLC_CONFIG + kênh radio (ngắt UMAC scan nếu đang chạy).
        self.program_radio_channel(channel)?;

        let new_band: u8 = if channel <= 14 { 1 } else { 0 };
        let id_and_color: u32 = self.mac_id | (self.mac_color << 8);
        // lmac_id: 2.4 GHz hoặc không có CDB → LMAC 0; 5 GHz + CDB → LMAC 1 (theo if_iwx.c iwx_binding_cmd).
        let lmac_id: u32 = if new_band == 1
            || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
        {
            0
        } else {
            1
        };
        // Easy OS giải mã WPA2 AES-CCMP bằng phần mềm (`uses_hw_ccmp() == false`, không cài ADD_STA_KEY),
        // nên BẮT BUỘC bật `DIS_DECRYPT | DIS_GRP_DECRYPT` để firmware chuyển nguyên vẹn khung mã hóa lên host!
        let filter_flags: u32 = IWX_MAC_FILTER_ACCEPT_GRP
            | IWX_MAC_FILTER_DIS_DECRYPT
            | IWX_MAC_FILTER_DIS_GRP_DECRYPT
            | IWX_MAC_FILTER_IN_BEACON;
        let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
        let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };

        // Mặc định EDCA cho 4 AC (theo if_iwx.c iwx_mac_ctxt_cmd_common):
        // AC_BK(1), AC_BE(2), AC_VI(3), AC_VO(4); ac[0] không dùng.
        let mut ac = [IwxAcQos {
            cw_min: 0,
            cw_max: 0,
            aifsn: 0,
            fifos_mask: 0,
            edca_txop: 0,
        }; 5];
        // fifos_mask = 1 << txf, txf = iwx_ac_to_tx_fifo[i] (theo if_iwx.c iwx_mac_ctxt_cmd_common):
        //   i=0(BE): txf=IWX_GEN2_EDCA_TX_FIFO_BE=2  → ac[2], fifos_mask=1<<2=4
        //   i=1(BK): txf=IWX_GEN2_EDCA_TX_FIFO_BK=1  → ac[1], fifos_mask=1<<1=2
        //   i=2(VI): txf=IWX_GEN2_EDCA_TX_FIFO_VI=3  → ac[3], fifos_mask=1<<3=8
        //   i=3(VO): txf=IWX_GEN2_EDCA_TX_FIFO_VO=4  → ac[4], fifos_mask=1<<4=16
        ac[1] = IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 7, fifos_mask: 1 << 1, edca_txop: 0 };      // BK → txf=1
        ac[2] = IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 3, fifos_mask: 1 << 2, edca_txop: 0 };       // BE → txf=2
        ac[3] = IwxAcQos { cw_min: 7, cw_max: 15, aifsn: 2, fifos_mask: 1 << 3, edca_txop: 3008 };       // VI → txf=3
        ac[4] = IwxAcQos { cw_min: 3, cw_max: 7, aifsn: 2, fifos_mask: 1 << 4, edca_txop: 1504 };        // VO → txf=4

        // 1. MAC_CONTEXT ADD (trạm, chưa associated; cho qua beacon của BSS mục tiêu).
        let cmd = IwxMacCtxCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_ADD,
            mac_type: IWX_FW_MAC_TYPE_BSS_STA,
            tsf_id: IWX_TSF_ID_A,
            node_addr: self.mac,
            _reserved_node_addr: 0,
            bssid_addr: bssid,
            _reserved_bssid_addr: 0,
            cck_rates: 0x0F,   // 1/2/5.5/11 Mbps CCK
            ofdm_rates: 0x15,  // 6/12/24 Mbps OFDM (bits 0/2/4, theo if_iwxreg.h)
            protection_flags: 0,
            cck_short_preamble,
            short_slot,
            filter_flags,
            // Chưa associated → if_iwx.c chỉ bật TGN theo cờ HT, nên giữ UPDATE_EDCA duy nhất.
            qos_flags: IWX_MAC_QOS_FLG_UPDATE_EDCA,
            ac,
            sta: IwxMacDataSta {
                is_assoc: 0,
                dtim_time: 0,
                dtim_tsf: 0,
                bi: 100,
                _reserved1: 0,
                dtim_interval: 100,
                data_policy: 0,
                listen_interval: 10,
                assoc_id: 0,
                assoc_beacon_arrive_time: 0,
            },
            _union_pad: 0,
        };
        if !self.send_packed_cmd(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &cmd, 300) {
            return Err(NetError::LinkDown);
        }
        self.mac_ctxt_added = true;
        log_info!(
            "[IWL2] MAC_CONTEXT ADD id_and_color={} bssid={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ch={}",
            id_and_color,
            bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5],
            channel
        );
        log_info!("[IWL2] MAC_CONTEXT ADD band={} new_band={} ok=1", new_band, new_band);

        // 2. BINDING ADD: gắn MAC context vào PHY context (id=0).
        let cmd = IwxBindingCmd {
            id_and_color: 0,
            action: IWX_FW_CTXT_ACTION_ADD,
            macs: [id_and_color, IWX_FW_CTXT_INVALID, IWX_FW_CTXT_INVALID],
            phy: 0,
            lmac_id,
        };
        if !self.send_packed_cmd(MVM_CMD_BINDING_CMD, MVM_GROUP_LEGACY, &cmd, 300) {
            return Err(NetError::LinkDown);
        }
        if self.last_cmd_rsp_len >= 4 {
            let bind_status = u32::from_le_bytes([
                self.last_cmd_rsp[0],
                self.last_cmd_rsp[1],
                self.last_cmd_rsp[2],
                self.last_cmd_rsp[3],
            ]);
            log_info!("[IWL2] BINDING ADD lmac={} status={}", lmac_id, bind_status);
            if bind_status != 0 {
                return Err(NetError::LinkDown);
            }
        } else {
            log_info!("[IWL2] BINDING ADD lmac={} ok=1 (không có phản hồi status)", lmac_id);
        }
        self.binding_added = true;

        // 3. ADD_STA (BSSID là addr của trạm AP; sta_id = IWX_STATION_ID = 0).
        let cmd = IwxAddStaCmd {
            add_modify: 0,
            awake_acs: 0,
            tid_disable_tx: 0,
            mac_id_n_color: id_and_color,
            addr: bssid,
            _reserved2: 0,
            sta_id: IWX_STATION_ID,
            modify_mask: 0,
            _reserved3: 0,
            station_flags: 0,
            station_flags_msk: IWX_STA_FLG_FAT_EN_MSK | IWX_STA_FLG_MIMO_EN_MSK,
            add_immediate_ba_tid: 0,
            remove_immediate_ba_tid: 0,
            add_immediate_ba_ssn: 0,
            sleep_tx_count: 0,
            sleep_state_flags: 0,
            station_type: IWX_STA_LINK,
            assoc_id: 0,
            beamform_flags: 0,
            tfd_queue_msk: 0,
            rx_ba_window: 0,
            sp_length: 0,
            uapsd_acs: 0,
        };
        if !self.send_packed_cmd(MVM_CMD_ADD_STA, MVM_GROUP_LEGACY, &cmd, 300) {
            return Err(NetError::LinkDown);
        }
        if self.last_cmd_rsp_len >= 4 {
            let sta_status = u32::from_le_bytes([
                self.last_cmd_rsp[0],
                self.last_cmd_rsp[1],
                self.last_cmd_rsp[2],
                self.last_cmd_rsp[3],
            ]);
            log_info!(
                "[IWL2] ADD_STA sta_id={} addr={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} status=0x{:08x}",
                IWX_STATION_ID,
                bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5],
                sta_status
            );
            if (sta_status & 0xFF) != IWX_ADD_STA_SUCCESS {
                return Err(NetError::LinkDown);
            }
        } else {
            log_info!(
                "[IWL2] ADD_STA sta_id={} addr={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ok=1 (không có phản hồi status)",
                IWX_STATION_ID,
                bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5]
            );
        }
        self.ap_sta_added = true;

        // 4. Reset sạch vòng TFD data + BC_TBL trước khi gọi SCD_QUEUE_CFG (theo `iwx_enable_txq` → `iwx_reset_tx_ring` trong if_iwx.c).
        self.data_tx_write_idx = 0;
        self.data_tx_cons_idx = 0;
        self.dbg_tx_logged = 0;
        self.data_tx_qid = DATA_QUEUE_ID as u16;
        if self.tfd_data_virt != 0 {
            unsafe {
                write_bytes(
                    self.tfd_data_virt as *mut u8,
                    0,
                    GEN2_TFD_DATA_PAGES * 4096,
                );
            }
        }
        if self.bc_tbl_virt != 0 {
            unsafe {
                write_bytes(self.bc_tbl_virt as *mut u8, 0, GEN2_BC_TBL_PAGES * 4096);
            }
        }
        fence(Ordering::SeqCst);

        // Bật vòng TX dữ liệu/quản lý (SCD_QUEUE_CFG v3 nếu firmware báo ver 3, ngược lại v0).
        let scd_ok = if self.scd_queue_cfg_ver == 3 {
            let cmd = IwxScdQueueCfgCmd {
                operation: IWX_SCD_QUEUE_ADD,
                sta_mask: 1u32 << IWX_STATION_ID,
                tid: IWX_MGMT_TID,
                _reserved: [0, 0, 0],
                flags: 0,
                cb_size: 5, // 256 TFD (IWX_TFD_QUEUE_CB_SIZE(256) = 5)
                bc_dram_addr: self.bc_tbl_phys,
                tfdq_dram_addr: self.tfd_data_phys,
            };
            self.send_packed_cmd(MVM_CMD_SCD_QUEUE_CFG_V3, MVM_GROUP_DATA_PATH, &cmd, 300)
        } else {
            let cmd = IwxTxQueueCfgCmd {
                sta_id: IWX_STATION_ID,
                tid: IWX_MGMT_TID,
                flags: IWX_TX_QUEUE_CFG_ENABLE_QUEUE,
                cb_size: 5,
                byte_cnt_addr: self.bc_tbl_phys,
                tfdq_addr: self.tfd_data_phys,
            };
            self.send_packed_cmd(MVM_CMD_SCD_QUEUE_CFG, MVM_GROUP_LEGACY, &cmd, 300)
        };
        if !scd_ok {
            return Err(NetError::LinkDown);
        }
        if self.last_cmd_rsp_len >= 8 {
            let fwqid = u16::from_le_bytes([self.last_cmd_rsp[0], self.last_cmd_rsp[1]]) as u32;
            let wr_idx = u16::from_le_bytes([self.last_cmd_rsp[4], self.last_cmd_rsp[5]]) as u32;
            self.data_tx_qid = fwqid as u16;
            self.data_tx_write_idx = wr_idx as u8;
            self.data_tx_cons_idx = wr_idx as u8;
            log_info!(
                "[IWL2] SCD_QUEUE_CFG ver={} sta_id={} tid=MGMT(15) fwqid={} wr_idx={} bc_tbl=0x{:016x} tfdq=0x{:016x} ok=1",
                self.scd_queue_cfg_ver,
                IWX_STATION_ID,
                fwqid,
                wr_idx,
                self.bc_tbl_phys,
                self.tfd_data_phys
            );
        } else {
            log_info!(
                "[IWL2] SCD_QUEUE_CFG ver={} sta_id={} tid=MGMT(15) bc_tbl=0x{:016x} tfdq=0x{:016x} ok=1 (không có phản hồi)",
                self.scd_queue_cfg_ver,
                IWX_STATION_ID,
                self.bc_tbl_phys,
                self.tfd_data_phys
            );
        }
        self.data_txq_enabled = true;

        // CLEAR_STATISTICS theo iwx_clear_statistics() trong if_iwx.c,
        // gửi trước SESSION_PROTECTION (theo thứ tự trong iwx_auth() — KHÔNG gửi MAC_PM_POWER_TABLE trước khi Associate).
        self.send_clear_statistics().map_err(|e| NetError::Hardware(e))?;
        if self.fw_crashed {
            return Err(NetError::Hardware("firmware crash sau CLEAR_STATISTICS"));
        }

        // 5. SESSION_PROTECTION ADD (time event, giữ firmware trên kênh trong chu kỳ kết nối).
        // Theo iwx_schedule_session_protection trong if_iwx.c: cmd_id = opcode 0x05 + (group 0x3 << 8),
        // struct iwx_session_prot_cmd = 6 u32 (24 byte): id_and_color, action, conf_id, duration_tu,
        // repetition_count, interval. Ghi log toàn bộ 24 byte trước khi gửi để chẩn đoán crash LMAC.
        let cmd = IwxSessionProtCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_ADD,
            conf_id: 0, // IWX_SESSION_PROTECT_CONF_ASSOC
            duration_tu: 900, // ~9 beacon (beacon interval 100 TU) nếu không biết BI
            repetition_count: 0,
            interval: 0,
        };
        let cmd_words: [u32; 6] = unsafe { core::mem::transmute(cmd) };
        log_info!(
            "[IWL2] SESSION_PROTECTION ADD cmd=0x05 grp=0x3 id_and_color=0x{:08x} action={} conf_id={} duration_tu={} repetition={} interval={}",
            cmd_words[0], cmd_words[1], cmd_words[2], cmd_words[3], cmd_words[4], cmd_words[5]
        );
        // SESSION_PROTECTION là best-effort: nếu firmware từ chối nhưng KHÔNG crash LMAC,
        // vẫn tiếp tục thử phát Auth (ngữ cảnh MAC/BINDING/STA/SCD đã cài xong). Chỉ trả Err
        // khi firmware đã crash (fw_crashed).
        // Khi SKIP_SESSION_PROT_FOR_TEST = true, bỏ qua gửi lệnh 0x05 và lao thẳng sang
        // transmit_80211() để kiểm chứng TX/TX_RESP/RX_MGMT trên kênh 1.
        if SKIP_SESSION_PROT_FOR_TEST {
            log_info!("[IWL2] SESSION_PROTECTION ADD bỏ qua (SKIP_SESSION_PROT_FOR_TEST)");
        } else {
            let ok_sp = self.send_packed_cmd(
                MVM_CMD_SESSION_PROTECTION,
                MVM_GROUP_MAC_CONF,
                &cmd,
                300,
            );
            self.session_prot_active = ok_sp;
        }
        if self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        log_info!("[IWL2] SESSION_PROTECTION ADD conf=ASSOC duration=900TU xử lý xong");
        Ok(())
    }

    /// Dọn toàn bộ ngữ cảnh trạm cũ (gọi từ `WifiNetAdapter::disconnect()`).
    fn clear_station_context(&mut self) {
        self.stop_station_context();
    }

    /// Hoàn tất cấu hình phần cứng sau khi nhận `AssocResp` thành công (theo `iwx_run` trong `if_iwx.c`):
    /// 1) `ADD_STA` (`add_modify = 1`, cập nhật `assoc_id`).
    /// 2) Đồng bộ `tsf`, `gp2_on_air_rise`, `bi`, `dtim_count`, `dtim_period` thực tế từ Beacon của BSSID,
    ///    rồi gửi `MAC_CONTEXT MODIFY` với **`is_assoc = 1`** để bộ lập lịch `DYNAMIC_QUOTA` của firmware
    ///    giữ `MAC 0 / Binding 0` thu/ACK liên tục trên kênh của AP sau khi `SESSION_PROTECTION` kết thúc!
    /// 3) `MCAST_FILTER_CMD` (`pass_all = 1`) để nhận ARP / DHCP / NetBIOS broadcast.
    /// 4) `POWER_TABLE_CMD` + `MAC_PM_POWER_TABLE` (`flags = 0` CAM, `keep_alive_seconds = 15`) để không bao giờ tắt bộ thu.
    fn on_associated(&mut self, bssid: [u8; 6], aid: u16) {
        if self.fw_crashed || self.stage != IwlGen2BringupStage::RuntimeReady {
            return;
        }
        if !self.mac_ctxt_added {
            log_warn!("[IWL2] on_associated: MAC context chưa thêm, bỏ qua MODIFY");
            return;
        }
        self.active_bssid = bssid;
        let id_and_color = self.mac_id | (self.mac_color << 8);

        if self.ap_sta_added {
            let sta_upd = IwxAddStaCmd {
                add_modify: 1,
                awake_acs: 0,
                tid_disable_tx: 0,
                mac_id_n_color: id_and_color,
                addr: bssid,
                _reserved2: 0,
                sta_id: self.sta_id,
                modify_mask: 0,
                _reserved3: 0,
                station_flags: 0,
                station_flags_msk: IWX_STA_FLG_FAT_EN_MSK | IWX_STA_FLG_MIMO_EN_MSK,
                add_immediate_ba_tid: 0,
                remove_immediate_ba_tid: 0,
                add_immediate_ba_ssn: 0,
                sleep_tx_count: 0,
                sleep_state_flags: 0,
                station_type: IWX_STA_LINK,
                assoc_id: aid,
                beamform_flags: 0,
                tfd_queue_msk: 0,
                rx_ba_window: 0,
                sp_length: 0,
                uapsd_acs: 0,
            };
            let ok_sta = self.send_packed_cmd(MVM_CMD_ADD_STA, MVM_GROUP_LEGACY, &sta_upd, 300);
            log_info!("[IWL2] ADD_STA MODIFY aid={} ok={}", aid, ok_sta);
            if self.fw_crashed {
                return;
            }
        }

        // Lấy thông số thời gian Beacon/DTIM thực tế của AP để điền dtim_time (GP2) & dtim_tsf (TSF).
        let timing = self.wait_for_bss_beacon_timing(bssid, 120);
        if self.fw_crashed {
            return;
        }
        let bi_tu = (timing.bi.clamp(20, 1000)) as u32;
        let dtim_period = (timing.dtim_period.max(1)) as u32;
        let dtim_off_usec = (timing.dtim_count as u32) * bi_tu * 1024;
        let base_gp2 = if timing.gp2 != 0 {
            timing.gp2
        } else {
            self.last_rx_gp2.max(1)
        };
        let base_tsf = if timing.tsf != 0 {
            timing.tsf
        } else {
            (base_gp2 as u64).max(102_400)
        };
        let dtim_time = base_gp2.wrapping_add(dtim_off_usec);
        let dtim_tsf = base_tsf.wrapping_add(dtim_off_usec as u64);
        let dtim_interval = bi_tu * dtim_period;

        let new_band: u8 = if self.active_channel <= 14 { 1 } else { 0 };
        let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
        let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };
        // Khi đã Associated (`is_assoc = 1`) và biết `dtim_interval`, bỏ `IN_BEACON` (theo `if_iwx.c:7031`)
        // để LMAC tự theo dõi Beacon của BSSID đang kết nối và không đẩy 240 Beacon lạ/giây lên vòng RX.
        let filter_flags: u32 = IWX_MAC_FILTER_ACCEPT_GRP
            | IWX_MAC_FILTER_DIS_DECRYPT
            | IWX_MAC_FILTER_DIS_GRP_DECRYPT;
        let cmd = IwxMacCtxCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_MODIFY,
            mac_type: IWX_FW_MAC_TYPE_BSS_STA,
            tsf_id: IWX_TSF_ID_A,
            node_addr: self.mac,
            _reserved_node_addr: 0,
            bssid_addr: bssid,
            _reserved_bssid_addr: 0,
            cck_rates: if new_band == 1 { 0x0F } else { 0 },
            ofdm_rates: 0x15, // 6/12/24 Mbps OFDM (bits 0/2/4, theo if_iwxreg.h)
            protection_flags: 0,
            cck_short_preamble,
            short_slot,
            filter_flags,
            qos_flags: IWX_MAC_QOS_FLG_UPDATE_EDCA,
            ac: [
                IwxAcQos { cw_min: 0, cw_max: 0, aifsn: 0, fifos_mask: 0, edca_txop: 0 },
                IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 7, fifos_mask: 1 << 1, edca_txop: 0 },
                IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 3, fifos_mask: 1 << 2, edca_txop: 0 },
                IwxAcQos { cw_min: 7, cw_max: 15, aifsn: 2, fifos_mask: 1 << 3, edca_txop: 3008 },
                IwxAcQos { cw_min: 3, cw_max: 7, aifsn: 2, fifos_mask: 1 << 4, edca_txop: 1504 },
            ],
            sta: IwxMacDataSta {
                is_assoc: 1,
                dtim_time,
                dtim_tsf,
                bi: bi_tu,
                _reserved1: 0,
                dtim_interval,
                data_policy: 0,
                listen_interval: 10,
                assoc_id: (aid & 0x3FFF) as u32,
                assoc_beacon_arrive_time: base_gp2,
            },
            _union_pad: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &cmd, 300);
        log_info!(
            "[IWL2] MAC_CONTEXT MODIFY assoc=1 aid={} bi={} dtim={} gp2={} tim={} ok={}",
            aid,
            bi_tu,
            dtim_interval,
            base_gp2,
            timing.has_tim as u8,
            ok
        );
        if self.fw_crashed {
            return;
        }
        if ok {
            self.mac_is_assoc = true;
            // Theo if_iwxreg.h:3175, firmware tự gỡ SESSION_PROTECTION ngay khi BSS MAC chuyển sang associated.
            self.session_prot_active = false;
        }

        self.send_allow_mcast(bssid);
        if self.fw_crashed {
            return;
        }

        let _ = self.send_power_table();
        if self.fw_crashed {
            return;
        }

        let _ = self.send_mac_pm_power_table(id_and_color);
    }
}

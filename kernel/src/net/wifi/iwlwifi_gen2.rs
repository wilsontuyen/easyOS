//! Driver phần cứng Gen 2 TFH/RFH cho dòng Intel Wireless 9000+ / Wi-Fi 6
//! (Intel Wireless-AC 9560, AC 9260, Wi-Fi 6 AX200, AX201, AX210, AX211).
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
                IWL_API_ADAPTIVE_DWELL, IWL_API_ADAPTIVE_DWELL_V2, IWL_API_QUOTA_LOW_LATENCY,
                IWL_API_SCAN_EXT_CHAN_VER, IWL_API_STA_TYPE, IWL_API_WIFI_MCC_UPDATE,
                IWL_CAPA_BINDING_CDB_SUPPORT, IWL_CAPA_CDB_SUPPORT, IWL_CAPA_CT_KILL_BY_FW,
                IWL_CAPA_DQA_SUPPORT, IWL_CAPA_DS_PARAM_SET_IE, IWL_CAPA_LAR_MULTI_MCC, IWL_CAPA_LAR_SUPPORT,
                IWL_CAPA_LAR_SUPPORT_V3, IWL_CAPA_SOC_LATENCY_SUPPORT, IWL_CAPA_ULTRA_HB_CHANNELS, IWL_CAPA_UMAC_SCAN,
                IWL_CAPA_WFA_TPC_REP_IE,
            },
            mlme::{channel_to_freq_mhz, parse_beacon_or_probe_resp},
            PciHandle, ScannedNetwork, WifiPhy,
        },
    },
    pci, serial_println,
};
use crate::{log_info, log_warn};
use core::{
    ptr::{addr_of_mut, copy_nonoverlapping, read_volatile, write_bytes, write_volatile},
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
const GEN2_RX_BUF_PAGES: usize = 32;        // 32 * 4 KiB = 128 KiB (32 buffers)
const GEN2_TFD_CMD_PAGES: usize = 16;       // 256 TFD * 256B = 64 KiB
const GEN2_CMD_BUF_PAGES: usize = 8;        // 8 slots * 4 KiB = 32 KiB
const GEN2_TFD_DATA_PAGES: usize = 16;      // 256 TFD * 256B = 64 KiB
const GEN2_TX_BUF_PAGES: usize = 8;         // 16 slots * 2 KiB = 32 KiB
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
const RFH_RX_BUF_COUNT: usize = 32;      // 32 slot * 4 KiB = 128 KiB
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
const MVM_CMD_SCD_QUEUE_CFG: u8 = 0x1D;
const MVM_CMD_MAC_CONTEXT: u8 = 0x28;
const MVM_CMD_TIME_EVENT: u8 = 0x29;
const MVM_CMD_PHY_CONFIGURATION: u8 = 0x6A;
const MVM_CMD_TX_ANT_CFG: u8 = 0x98;
const MVM_CMD_INIT_EXTENDED_CFG: u8 = 0x03; // SYSTEM_GROUP opcode
const MVM_CMD_NVM_ACCESS_COMPLETE: u8 = 0x00; // REGULATORY_AND_NVM_GROUP opcode
const MVM_CMD_NVM_GET_INFO: u8 = 0x02;      // REGULATORY_AND_NVM_GROUP opcode
const MVM_CMD_BT_CONFIG: u8 = 0x9B;         // LEGACY group (promoted LONG)
const MVM_CMD_SOC_CONFIGURATION: u8 = 0x01; // SYSTEM_GROUP opcode
const MVM_CMD_DQA_ENABLE: u8 = 0x00;        // DATA_PATH_GROUP opcode
const MVM_CMD_TEMP_REPORT_THRESHOLDS: u8 = 0x04; // PHY_OPS_GROUP opcode
const MVM_CMD_POWER_TABLE: u8 = 0x77;       // LEGACY group (promoted LONG)
const MVM_CMD_BEACON_FILTER: u8 = 0xD2;     // LEGACY group (promoted LONG)
const MVM_CMD_RLC_CONFIG: u8 = 0x08;        // DATA_PATH_GROUP opcode (cmd_ver 2)

const MVM_GROUP_LEGACY: u8 = 0x00; // TX_ANT_CFG, PHY_CONFIGURATION, PHY_CONTEXT
const MVM_GROUP_LONG: u8 = 0x01;   // SCAN_CFG, SCAN_REQ_UMAC, SCAN_COMPLETE, SCAN_ITER
const MVM_GROUP_SYSTEM: u8 = 0x02;
const MVM_GROUP_PHY_OPS: u8 = 0x04;
const MVM_GROUP_DATA_PATH: u8 = 0x05;
const MVM_GROUP_REGULATORY_AND_NVM: u8 = 0x0C;

const MVM_REPLY_RX_MPDU: u8 = 0xC1; // Gen 2 RX MPDU

const MVM_NOTIF_SCAN_COMPLETE_UMAC: u8 = 0x0F;
const MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC: u8 = 0xB5;

const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;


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
    pub rx_read_idx: u16,
    pub rx_write_posted: u16,
    /// Vị trí đọc trong RX buffer hiện tại (nhiều gói có thể packed trong 1 buffer, cách nhau 0x40).
    pub rx_buf_offset: usize,
    pub phy_ctxt_added: bool,
    /// Băng tần hiện tại của PHY_CONTEXT id=0 (1 = 2.4 GHz, 0 = 5 GHz).
    pub phy_ctxt_band: u8,
    pub mac_ctxt_added: bool,
    pub binding_added: bool,
    pub ap_sta_added: bool,
    pub data_txq_enabled: bool,
    pub active_channel: u8,
    pub active_bssid: [u8; 6],
    pub last_rssi_dbm: i8,
    pub last_rx_chan: u8,
    /// Phiên bản lệnh SCAN_CFG_CMD từ TLV_CMD_VERSIONS (dùng để đặt bcast_sta_id).
    pub scan_cfg_ver: u8,
    /// Phiên bản lệnh SCAN_REQ_UMAC từ TLV_CMD_VERSIONS (dùng để log).
    pub scan_req_ver: u8,
    pub cmd_timeouts: u32,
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

    /// Mặt nạ địa chỉ PRPH: 24-bit (0x00FF_FFFF) chỉ cho dòng 22560+ (AX210/AX211),
    /// 20-bit (0x000F_FFFF) cho 22000/QuZ/AX200/AX201 và dòng 9000 cũ.
    fn prph_mask(&self) -> u32 {
        match self.family {
            IntelSiliconFamily::IwlAx210Ty | IntelSiliconFamily::IwlAx211So => 0x00FF_FFFF,
            _ => 0x000F_FFFF,
        }
    }

    /// Offset PRPH của UMAC (`umac_prph_offset = 0x300000`) chỉ cho dòng 22560+ (AX210/AX211),
    /// 0 cho 22000/QuZ/AX200/AX201 và dòng 9000 cũ.
    fn umac_prph_offset(&self) -> u32 {
        match self.family {
            IntelSiliconFamily::IwlAx210Ty | IntelSiliconFamily::IwlAx211So => 0x0030_0000,
            _ => 0,
        }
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
            rx_read_idx: 0,
            rx_write_posted: 0,
            rx_buf_offset: 0,
            phy_ctxt_added: false,
            phy_ctxt_band: 1,
            mac_ctxt_added: false,
            binding_added: false,
            ap_sta_added: false,
            data_txq_enabled: false,
            active_channel: 1,
            active_bssid: [0; 6],
            last_rssi_dbm: -60,
            last_rx_chan: 0,
            scan_cfg_ver: 0,
            scan_req_ver: 0,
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
                // Không cảnh báo nếu đây là sentinel kết thúc buffer bình thường (rx_buf_offset > 0).
                if !(is_sentinel && self.rx_buf_offset > 0) {
                    log_warn!("[IWL2] RX drop buf={} off={} lnf=0x{:08X} b4={}:{}:{}:{}",
                        rbid, self.rx_buf_offset, len_n_flags, cmd, flags, idx, qid);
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
        self.init_complete_received = false;
        self.cmd_timeouts = 0;
        self.fw_crashed = false;
        self.phy_ctxt_added = false;
        self.phy_ctxt_band = 1;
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
        self.scan_cfg_ver = scan_cfg_ver;
        self.scan_req_ver = scan_req_ver;
        log_info!(
            "[IWL2] cmd_ver: SCAN_CFG={} SCAN_REQ_UMAC={} PHY_CONTEXT={} RLC_CONFIG={}",
            scan_cfg_ver, scan_req_ver, phy_ctxt_ver, rlc_ver
        );

        // Gửi PHY_CONTEXT (×3) + RLC_CONFIG theo iwx_init_hw() (if_iwx.c),
        // ngay trước SCAN_CFG_CMD, nếu firmware hỗ trợ (cmd_ver 3 hoặc 4).
        if phy_ctxt_ver == 3 || phy_ctxt_ver == 4 {
            for id in 0u8..3 {
                self.send_phy_ctxt(id, 1)?;
                if self.fw_crashed {
                    return Err("iwlwifi-gen2: firmware crash sau PHY_CONTEXT");
                }
            }
            // Sau PHY_CONTEXT ADD id=0 thành công, đánh dấu đã thêm để program_radio_channel
            // gửi MODIFY thay vì ADD trùng khi đổi kênh.
            self.phy_ctxt_added = true;
            self.phy_ctxt_band = 1;
            if rlc_ver == 2 {
                self.send_rlc_config()?;
                if self.fw_crashed {
                    return Err("iwlwifi-gen2: firmware crash sau RLC_CONFIG");
                }
            }
        }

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

    /// Gửi POWER_TABLE_CMD (opcode 0x77, group LEGACY 0x00 → promoted LONG 0x01), 4 byte: flags = 1.
    fn send_power_table(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0x01, 0x00, 0x00, 0x00];
        let ok = self.send_host_cmd_sync(MVM_CMD_POWER_TABLE, MVM_GROUP_LEGACY, &payload, 300);
        log_info!("[IWL2] POWER_TABLE_CMD ok={}", ok);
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

    /// Gửi PHY_CONTEXT (opcode 0x08, group LONG 0x01 → promoted, wide header).
    /// Payload: struct iwx_phy_context_cmd (28B non-UHB) hoặc iwx_phy_context_cmd_uhb (32B UHB).
    /// id_and_color = (id << 0) | (color << 8), action = ADD (1), kênh 1 băng 2.4 GHz.
    fn send_phy_ctxt(&mut self, id: u8, channel: u8) -> Result<(), &'static str> {
        let use_uhb = self.capa_flags[1] & (1u32 << (IWL_CAPA_ULTRA_HB_CHANNELS - 32)) != 0;
        let id_and_color: u32 = (id as u32) | (0u32 << 8);
        let action: u32 = 1; // IWX_FW_CTXT_ACTION_ADD
        let lmac_id: u32 = 0; // IWX_LMAC_24G_INDEX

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
                rxchain_info: 0,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 300);
            log_info!("[IWL2] PHY_CONTEXT uhb id={} ch={} ok={}", id, channel, ok);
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
                rxchain_info: 0,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 28] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 300);
            log_info!("[IWL2] PHY_CONTEXT id={} ch={} ok={}", id, channel, ok);
            Ok(())
        }
    }

    /// Gửi RLC_CONFIG (opcode 0x08, group DATA_PATH 0x05, cmd_ver 2), 32 byte.
    fn send_rlc_config(&mut self) -> Result<(), &'static str> {
        let rx_chain_info: u32 = (self.valid_rx_ant() as u32) << 1;
        let cmd = IwxRlcConfigCmd {
            phy_id: 0,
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
        let ok = self.send_host_cmd_sync(MVM_CMD_RLC_CONFIG, MVM_GROUP_DATA_PATH, &payload, 300);
        log_info!("[IWL2] RLC_CONFIG ok={}", ok);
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
            write_volatile(cmd_buf_ptr.add(7), 0);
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
        if self.fw_crashed {
            return false;
        }
        if self.cmd_timeouts >= 3 {
            return false;
        }

        let Some(sent_idx) = self.enqueue_host_cmd(cmd_id, group_id, payload) else {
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
                log_warn!(
                    "[IWL2] host cmd lỗi CSR_INT=0x{:08x} grp=0x{:02x} cmd=0x{:02x} \
                     umac_pc=0x{:08x} lmac_pc=0x{:08x} gp=0x{:08x} msix=0x{:08x} \
                     lmac_err_tbl=0x{:08x} umac_err_tbl=0x{:08x}",
                    csr_int,
                    group_id,
                    cmd_id,
                    umac_pc,
                    lmac_pc,
                    gp,
                    msix_causes,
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
                let _ = self.handle_rx_mpdu(pkt);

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
        if pkt.len() < 56 + 10 {
            return None;
        }
        let cmd_id = pkt[4];
        let grp = pkt[5];
        if cmd_id != MVM_REPLY_RX_MPDU || grp != 0 {
            return None;
        }

        let mpdu_len = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
        if mpdu_len < 10 || 56 + mpdu_len > pkt.len() {
            return None;
        }

        // Kiểm tra status (offset 12-13 của desc = pkt[20], pkt[21]):
        // bỏ gói nếu (status & 0x03) != 0x03 (CRC_OK | OVERRUN_OK).
        let status = u16::from_le_bytes([pkt[20], pkt[21]]);
        if (status & 0x03) != 0x03 {
            return None;
        }

        // Đọc RSSI từ desc v1 (energy_a, energy_b tại offset 32-33 của desc = pkt[40], pkt[41]).
        let raw_a = pkt[40] as i16;
        let raw_b = pkt[41] as i16;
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
        let desc_chan = pkt[42];
        let chan = if desc_chan != 0 { desc_chan } else { fb_chan };
        crate::net::wifi::RX_MPDU_RECEIVED.fetch_add(1, Ordering::Relaxed);
        self.last_rssi_dbm = rssi as i8;
        self.last_rx_chan = chan;

        // Nếu PAD flag (mac_flags2 bit5 = 0x20), 2 byte pad nằm SAU header 802.11
        // (tại 56 + hdrlen). Gói padded không thể parse trực tiếp vì PAD làm hỏng Frame Control
        // ở giữa khung → bỏ qua parse_beacon_or_probe_resp cho gói này.
        let pad = if pkt[11] & 0x20 != 0 { 2 } else { 0 };
        let clean_len = mpdu_len.saturating_sub(pad);

        if pad == 0 {
            // Không có PAD: parse trực tiếp từ pkt[56].
            if let Some(net) = parse_beacon_or_probe_resp(&pkt[56..56 + mpdu_len], chan, rssi as i8) {
                self.scan_queue_push(net);
            }
        }
        // Nếu có PAD: bỏ qua parse_beacon_or_probe_resp (PAD bytes làm hỏng header giữa khung).

        Some(clean_len)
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

        if need_remove {
            // Gửi REMOVE với band cũ.
            if use_uhb {
                let cmd = IwxPhyContextCmdUhb {
                    id_and_color,
                    action,
                    ci: IwxFwChannelInfo {
                        channel: self.phy_ctxt_band as u32, // channel cũ (dùng làm band placeholder)
                        band: self.phy_ctxt_band,
                        width: 0,
                        ctrl_pos: 0,
                        _reserved: 0,
                    },
                    lmac_id,
                    rxchain_info: 0,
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
                        channel: self.phy_ctxt_band,
                        width: 0,
                        ctrl_pos: 0,
                    },
                    lmac_id,
                    rxchain_info: 0,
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
                rxchain_info: 0,
                dsp_cfg_flags: 0,
                _reserved: 0,
            };
            let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
            let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 60);
            if !ok || self.fw_crashed {
                return Err(NetError::LinkDown);
            }
            log_info!(
                "[IWL2] set_channel ch={} band={} lmac={} action={} ok={}",
                channel, new_band, lmac_id, if need_remove { 1 } else { action }, ok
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
                rxchain_info: 0,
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
        Ok(())
    }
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
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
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
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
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
        if dot11_frame.len() < 24 {
            return Err(NetError::InvalidFrame);
        }
        // Đưa khung vào TX buffer region của TFD data queue, rồi viết TFD Gen 2 đầy đủ.
        let idx = self.data_tx_write_idx as usize;
        let tx_buf_virt = self.tx_buf_virt + (idx % 16) as u64 * 2048;
        let tx_buf_phys = self.tx_buf_phys + (idx % 16) as u64 * 2048;
        unsafe {
            write_bytes(tx_buf_virt as *mut u8, 0, dot11_frame.len());
            copy_nonoverlapping(dot11_frame.as_ptr(), tx_buf_virt as *mut u8, dot11_frame.len());
        }
        // Viết TFD Gen 2 đầy đủ vào vòng data queue.
        let tfd_virt = self.v(self.tfd_data_phys) + (idx % TFD_DATA_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64;
        let tfd_ptr = tfd_virt as *mut IwlTfdGen2;
        unsafe {
            let mut tfd = IwlTfdGen2::ZERO;
            tfd.num_tbs = 1;
            tfd.tbs[0] = IwlTfhTb { tb_len: dot11_frame.len() as u16, addr: tx_buf_phys };
            write_volatile(tfd_ptr, tfd);
        }
        fence(Ordering::SeqCst);
        self.data_tx_write_idx = self.data_tx_write_idx.wrapping_add(1);
        self.write_targ_wrptr(DATA_QUEUE_ID, self.data_tx_write_idx as u32);
        Ok(())
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::WouldBlock);
        }
        self.w32(CSR_INT, self.r32(CSR_INT)); // ack
        while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
            let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
            self.handle_common_notif(pkt);
            if let Some(clean_len) = self.handle_rx_mpdu(pkt) {
                // Copy khung 802.11 đã sạch (không có PAD) vào buf.
                // Nếu PAD flag (pkt[11] & 0x20), 2 byte pad nằm SAW header 802.11 (tại 56 + hdrlen).
                // Header 802.11 quản lý là 36 byte (24B Mgmt Header + 12B Fixed Params).
                let pad = if pkt[11] & 0x20 != 0 { 2 } else { 0 };
                if pad == 0 {
                    // Không PAD: copy trực tiếp pkt[56..56+clean_len].
                    if clean_len <= buf.len() && 56 + clean_len <= total_bytes {
                        buf[..clean_len].copy_from_slice(&unsafe {
                            core::slice::from_raw_parts((buf_virt as *const u8).add(56), clean_len)
                        });
                        return Ok(clean_len);
                    }
                } else {
                    // Có PAD: copy header (56..56+36) + body (56+36+2..56+mpdu_len) vào buf sạch.
                    // clean_len = mpdu_len - 2, hdrlen = 36.
                    let hdrlen: usize = 36;
                    let mpdu_len = clean_len + 2;
                    if clean_len <= buf.len()
                        && mpdu_len >= hdrlen + 2
                        && 56 + mpdu_len <= total_bytes
                    {
                        let mut copied = 0usize;
                        // Header phần.
                        let hdr_end = 56 + hdrlen;
                        buf[..hdrlen].copy_from_slice(&unsafe {
                            core::slice::from_raw_parts((buf_virt as *const u8).add(56), hdrlen)
                        });
                        copied += hdrlen;
                        // Body phần (bỏ qua 2 byte PAD).
                        let body_start = 56 + hdrlen + 2;
                        let body_len = mpdu_len - hdrlen - 2;
                        buf[hdrlen..hdrlen + body_len].copy_from_slice(&unsafe {
                            core::slice::from_raw_parts((buf_virt as *const u8).add(body_start), body_len)
                        });
                        copied += body_len;
                        debug_assert_eq!(copied, clean_len);
                        return Ok(clean_len);
                    }
                }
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
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 2 bị lỗi"));
        }
        if self.stage != IwlGen2BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 2 chưa khởi động (ALIVE)."));
        }
        if !self.umac_scan_supported {
            return Err(NetError::Hardware("UMAC scan không được hỗ trợ."));
        }
        self.start_scan()
    }

    fn prepare_station_context(&mut self, _bssid: [u8; 6], _channel: u8) -> Result<(), NetError> {
        Ok(())
    }

    fn on_associated(&mut self, _bssid: [u8; 6], _aid: u16) {}
}

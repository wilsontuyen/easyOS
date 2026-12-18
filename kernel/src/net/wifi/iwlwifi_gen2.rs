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
                IWL_CAPA_DS_PARAM_SET_IE, IWL_CAPA_LAR_MULTI_MCC, IWL_CAPA_LAR_SUPPORT,
                IWL_CAPA_LAR_SUPPORT_V3, IWL_CAPA_SOC_LATENCY_SUPPORT, IWL_CAPA_UMAC_SCAN,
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
const MVM_CMD_NVM_GET_INFO: u8 = 0x02;      // REGULATORY_AND_NVM_GROUP opcode

const MVM_GROUP_LEGACY: u8 = 0x00; // TX_ANT_CFG, PHY_CONFIGURATION, PHY_CONTEXT
const MVM_GROUP_LONG: u8 = 0x01;   // SCAN_CFG, SCAN_REQ_UMAC, SCAN_COMPLETE, SCAN_ITER
const MVM_GROUP_SYSTEM: u8 = 0x02;
const MVM_GROUP_REGULATORY_AND_NVM: u8 = 0x03;

const MVM_REPLY_RX_MPDU: u8 = 0xC1; // Gen 2 RX MPDU

const MVM_NOTIF_SCAN_COMPLETE_UMAC: u8 = 0x0F;
const MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC: u8 = 0xB5;

const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;

const FW_CTXT_ACTION_ADD: u32 = 1;
const FW_CTXT_ACTION_MODIFY: u32 = 2;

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
    pub phy_ctxt_added: bool,
    pub mac_ctxt_added: bool,
    pub binding_added: bool,
    pub ap_sta_added: bool,
    pub data_txq_enabled: bool,
    pub active_channel: u8,
    pub active_bssid: [u8; 6],
    pub last_rssi_dbm: i8,
    pub last_rx_chan: u8,
    pub cmd_timeouts: u32,
    pub fw_crashed: bool,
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
            phy_ctxt_added: false,
            mac_ctxt_added: false,
            binding_added: false,
            ap_sta_added: false,
            data_txq_enabled: false,
            active_channel: 1,
            active_bssid: [0; 6],
            last_rssi_dbm: -60,
            last_rx_chan: 0,
            cmd_timeouts: 0,
            fw_crashed: false,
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

    /// Đọc MAC từ PRPH `WFMP_MAC_ADDR_0/1` (0xA03080/0xA03084), giống iwlwifi.rs `try_read_wfmp_mac`.
    fn try_read_wfmp_mac(&mut self) {
        if !self.grab_nic_access() {
            return;
        }
        let lo = self.read_prph_no_grab(WFMP_MAC_ADDR_0);
        let hi = self.read_prph_no_grab(WFMP_MAC_ADDR_1);
        self.release_nic_access();
        let m_lo = lo.to_le_bytes();
        let m_hi = hi.to_le_bytes();
        if m_lo != [0; 4] && m_lo != [0xFF; 4] && (m_lo[0] & 1) == 0 {
            self.mac = [m_lo[0], m_lo[1], m_lo[2], m_lo[3], m_hi[0], m_hi[1]];
        }
    }
}

// ---------------------------------------------------------------------------
// Context Info & Firmware Boot Gen 2
// ---------------------------------------------------------------------------

const DEFAULT_SAFE_2G_CHANNELS: [u8; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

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
    fn pop_next_rx_packet(&mut self) -> Option<(u64, usize)> {
        // Đọc closed_used_num từ rx_status qua địa chỉ ảo (read_volatile), chỉ 12 bit thấp.
        let status = unsafe { &*(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = (unsafe { read_volatile(&status.closed_used_num) } as u16) & 0x0FFF;

        // rfh_used_bd là mảng u32 (4 byte/entry), index modulo kích thước ring.
        let used_bd_virt = self.v(self.rfh_used_bd_phys) as *const u32;

        loop {
            if self.rx_read_idx == closed_used {
                return None;
            }
            // Đọc entry used BD (để đồng bộ, dù không dùng giá trị cho QuZ).
            let _entry = unsafe {
                read_volatile(used_bd_virt.add(self.rx_read_idx as usize % RFH_RX_USED_BD_COUNT))
            };
            // Cho QuZ, firmware không nhúng rbid vào entry used BD (theo iwx_update_rx_desc:
            // ghi địa chỉ vật lý thuần). Dùng chỉ số ring (rx_read_idx) làm rbid vì buffer i
            // được pre-fill vào entry i của free BD ring.
            let rbid = self.rx_read_idx as usize % RFH_RX_BUF_COUNT;
            let buf_phys = self.rx_buf_base_phys + (rbid as u64) * RFH_RX_BUF_SIZE as u64;
            let buf_virt = self.v(buf_phys);
            let hdr_ptr = buf_virt as *const u8;

            // Luôn nạp lại buffer vào free BD ring (địa chỉ vật lý thuần, KHÔNG nhúng rbid),
            // cập nhật rx_write_posted và TĂNG rx_read_idx TRƯỚC khi kiểm tra độ dài.
            let free_bd_virt = self.v(self.rfh_free_bd_phys) as *mut u64;
            let free_idx = self.rx_write_posted as usize % RFH_RX_FREE_BD_COUNT;
            unsafe { write_volatile(free_bd_virt.add(free_idx), buf_phys); }
            fence(Ordering::SeqCst);
            self.rx_write_posted = (self.rx_write_posted + 1) % (RFH_RX_FREE_BD_COUNT as u16);
            // Chỉ ghi WIDX_TRG khi đạt bội số của 8.
            if (self.rx_write_posted & 7) == 0 {
                self.w32(0x1C80, self.rx_write_posted as u32); // RFH_Q0_FRBDCB_WIDX_TRG
            }
            self.rx_read_idx = (self.rx_read_idx + 1) & 0x0FFF;

            // Mỗi buffer bắt đầu bằng len_n_flags (4 byte) như Gen 1.
            unsafe {
                let len_n_flags =
                    u32::from_le_bytes([*hdr_ptr, *hdr_ptr.add(1), *hdr_ptr.add(2), *hdr_ptr.add(3)]);
                let pkt_len = (len_n_flags & 0x3FFF) as usize;
                let total_bytes = 4 + pkt_len;
                if pkt_len >= 4 && total_bytes <= RFH_RX_BUF_SIZE {
                    return Some((buf_virt, total_bytes));
                }
                // Gói lỗi: đã trả buffer về free ring, rx_read_idx đã tiến → lấy gói tiếp theo.
            }
        }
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
                    if total_bytes >= 80 {
                        self.lmac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[20], pkt[21], pkt[22], pkt[23]]);
                        self.umac_err_tbl_ptr =
                            u32::from_le_bytes([pkt[60], pkt[61], pkt[62], pkt[63]]);
                    }
                    serial_println!(
                        "[IWLWIFI-GEN2] ALIVE status=0x{:04x} len={} lmac_err=0x{:08x} umac_err=0x{:08x}",
                        status, total_bytes, self.lmac_err_tbl_ptr, self.umac_err_tbl_ptr
                    );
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
        self.cmd_write_idx = 0;
        self.data_tx_write_idx = 0;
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

        // Runtime MVM cơ bản theo thứ tự trong iwx_run_init_mvm_ucode (if_iwx.c):
        // 1. TX_ANT_CFG, 2. PHY_CONFIGURATION, 3. INIT_COMPLETE.
        // Bỏ qua NVM_GET_INFO ở pha boot để tránh LMAC đọc NVM trống trên CNVi AX201.
        self.send_tx_ant_cfg()?;
        self.send_phy_cfg()?;
        self.send_init_complete()?;

        self.stage = IwlGen2BringupStage::RuntimeReady;
        serial_println!("[IWLWIFI-GEN2] Firmware ALIVE + runtime init OK");
        Ok(())
    }

    /// Gửi INIT_COMPLETE_CMD (opcode 0x04, group LEGACY 0x00) — thông báo firmware
    /// hoàn tất pha khởi tạo và sẵn sàng nhận lệnh quét (SCAN_REQ_UMAC).
    /// Payload rỗng (theo iwx_run_init_mvm_ucode trong if_iwx.c).
    fn send_init_complete(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 0] = [];
        let ok = self.send_host_cmd_sync(MVM_CMD_INIT_COMPLETE, MVM_GROUP_LEGACY, &payload, 300);
        if ok {
            log_info!("[IWL2] cmd OK grp=0x{:02x} cmd=0x{:02x}", MVM_GROUP_LEGACY, MVM_CMD_INIT_COMPLETE);
        } else {
            log_warn!("[IWL2] INIT_COMPLETE từ chối (có thể bỏ qua)");
        }
        Ok(())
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
        let payload: [u8; 4] = [0x03, 0x00, 0x00, 0x00]; // ant A+B
        let _ok = self.send_host_cmd_sync(MVM_CMD_TX_ANT_CFG, MVM_GROUP_LEGACY, &payload, 300);
        Ok(())
    }

    /// Gửi PHY_CONFIGURATION (opcode 0x6A, group LEGACY 0x00).
    /// struct iwl_phy_cfg_cmd = 12 byte: u32 phy_cfg + iwx_calib_ctrl (8 byte).
    /// Ghi self.phy_sku (đọc từ TLV firmware) vào 4 byte đầu.
    fn send_phy_cfg(&mut self) -> Result<(), &'static str> {
        let mut payload: [u8; 12] = [0; 12];
        payload[0..4].copy_from_slice(&self.phy_sku.to_le_bytes());
        let _ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONFIGURATION, MVM_GROUP_LEGACY, &payload, 300);
        Ok(())
    }

    // --- Host Command Gen 2 (TFD 256 byte, queue 0) ---

    /// Ghi một TFD Gen 2 đầy đủ vào vòng TFD tại vị trí `idx`.
    fn write_tfd(&self, idx: usize, tb_phys: u64, tb_len: u16) {
        let tfd_virt = self.v(self.tfd_cmd_phys) + (idx % TFD_CMD_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64;
        let tfd_ptr = tfd_virt as *mut IwlTfdGen2;
        unsafe {
            let mut tfd = IwlTfdGen2::ZERO;
            tfd.num_tbs = 1;
            tfd.tbs[0] = IwlTfhTb { tb_len, addr: tb_phys };
            write_volatile(tfd_ptr, tfd);
        }
        fence(Ordering::SeqCst);
    }

    fn enqueue_host_cmd(&mut self, cmd_id: u8, group_id: u8, payload: &[u8]) -> Option<u8> {
        let hdr_len = if group_id == 0 { 4 } else { 8 };
        if hdr_len + payload.len() > 4096 {
            return None;
        }

        let idx = self.cmd_write_idx as usize;
        let cmd_buf_virt = self.cmd_buf_virt + (idx % 8) as u64 * 4096;
        let cmd_buf_phys = self.cmd_buf_phys + (idx % 8) as u64 * 4096;
        let cmd_buf_ptr = cmd_buf_virt as *mut u8;

        unsafe {
            if group_id == 0 {
                write_volatile(cmd_buf_ptr, cmd_id);
                write_volatile(cmd_buf_ptr.add(1), 0);
                write_volatile(cmd_buf_ptr.add(2), idx as u8);
                write_volatile(cmd_buf_ptr.add(3), CMD_QUEUE_ID as u8);
            } else {
                let plen = payload.len() as u16;
                write_volatile(cmd_buf_ptr, cmd_id);
                write_volatile(cmd_buf_ptr.add(1), group_id);
                write_volatile(cmd_buf_ptr.add(2), idx as u8);
                write_volatile(cmd_buf_ptr.add(3), CMD_QUEUE_ID as u8);
                write_volatile(cmd_buf_ptr.add(4), (plen & 0xFF) as u8);
                write_volatile(cmd_buf_ptr.add(5), (plen >> 8) as u8);
                write_volatile(cmd_buf_ptr.add(6), 0);
                write_volatile(cmd_buf_ptr.add(7), 0);
            }
            copy_nonoverlapping(payload.as_ptr(), cmd_buf_ptr.add(hdr_len), payload.len());
        }

        let total_len = hdr_len + payload.len();
        self.write_tfd(idx, cmd_buf_phys, total_len as u16);

        self.cmd_write_idx = self.cmd_write_idx.wrapping_add(1);
        self.write_targ_wrptr(CMD_QUEUE_ID, self.cmd_write_idx as u32);
        log_info!(
            "Wi-Fi-GEN2: enqueue host cmd id=0x{:02x} grp=0x{:02x} idx={} total_len={}",
            cmd_id, group_id, idx, total_len
        );
        Some(idx as u8)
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
                // Đọc thêm PC bảng lỗi firmware để chẩn đoán chính xác lỗi assert.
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
                if total_bytes < 12 {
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
                let r_idx = pkt[6];
                let r_qid = pkt[7] & 0x7F; // bit 7 = SEQ_RX_FRAME cờ, mask lại
                // Gen 2 response header:
                // - group_id == 0 (LEGACY): 4-byte header cmd(4) flags(5) idx(6) qid(7)
                // - group_id != 0:           8-byte header cmd(4) group_id(5) seq_idx(6) qid(7)
                //   len_lo(8) len_hi(9) status(10) flags(11)
                let (r_grp, r_flags) = if group_id == 0 {
                    (pkt[5], pkt[5]) // pkt[5] = flags for LEGACY group
                } else {
                    (pkt[5], pkt[11]) // pkt[5] = group_id, pkt[11] = flags for extended group
                };

                // Khớp gói phản hồi host command gửi đi.
                if r_qid == CMD_QUEUE_ID as u8 && r_idx == sent_idx && r_cmd == cmd_id {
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
                    // Chỉ xử lý khi group_id != 0 (header 8 byte, r_flags ở pkt[11]).
                    if group_id != 0 && total_bytes >= 12 {
                        let r_flags = pkt[11];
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
        if grp == MVM_GROUP_LONG && cmd == MVM_NOTIF_SCAN_COMPLETE_UMAC {
            crate::net::wifi::UMAC_SCAN_COMPLETE.fetch_add(1, Ordering::Relaxed);
            self.umac_scan_active = false;
        }
        if grp == MVM_GROUP_LONG && cmd == MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC {
            crate::net::wifi::UMAC_SCAN_ITER_COMPLETE.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Parse RX_MPDU (0xC1) Gen 2: bỏ qua iwl_rx_mpdu_desc header (48B v1 / 60B v3 + 8B len_n_flags & cmd_header)
    /// trước khi parse 802.11 và copy vào buf.
    fn handle_rx_mpdu(&mut self, pkt: &[u8]) -> Option<usize> {
        if pkt.len() < 12 + 10 + 4 {
            return None;
        }
        let cmd_id = pkt[4];
        let grp = pkt[5];
        if cmd_id != MVM_REPLY_RX_MPDU || grp != 0 {
            return None;
        }

        // Gen2 iwl_rx_mpdu_desc: len_n_flags + cmd_header (8 byte) ở offset 0-7, rồi desc body.
        // v1: desc body 48 byte, v3: desc body 60 byte. Tổng header = 8 + 48 = 56 (v1) hoặc 8 + 60 = 68 (v3).
        // Đơn giản hóa: bỏ qua 8 byte len_n_flags/cmd_header + 48 byte desc body = 56 byte trước payload.
        let desc_header = 8usize;
        let desc_body_v1 = 48usize;
        let mpdu_offset = desc_header + desc_body_v1;

        if pkt.len() < mpdu_offset + 10 + 4 {
            return None;
        }

        let mpdu_len = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
        if mpdu_len < 10 || mpdu_offset + mpdu_len + 4 > pkt.len() {
            return None;
        }

        let st_off = mpdu_offset + mpdu_len;
        let _rx_status = u32::from_le_bytes([
            pkt[st_off], pkt[st_off + 1], pkt[st_off + 2], pkt[st_off + 3],
        ]);

        let fb_chan = if self.last_rx_chan != 0 {
            self.last_rx_chan
        } else {
            self.active_channel
        };
        crate::net::wifi::RX_MPDU_RECEIVED.fetch_add(1, Ordering::Relaxed);

        // Lấy RSSI từ desc (heuristic v1/v3).
        let rssi = if pkt.len() > mpdu_offset + 2 {
            let raw = i8::from_le_bytes([pkt[mpdu_offset + 2]]);
            if raw != 0 { raw } else { -60 }
        } else {
            -60
        };
        self.last_rssi_dbm = rssi;
        self.last_rx_chan = fb_chan;

        if let Some(net) = parse_beacon_or_probe_resp(&pkt[mpdu_offset..mpdu_offset + mpdu_len], fb_chan, rssi) {
            self.scan_queue_push(net);
        }
        Some(mpdu_len)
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
        self.active_channel = channel;

        // struct iwl_phy_context_cmd (Gen 2): id_and_color(4) action(4) ...
        let mut phy_ctxt = [0u8; 36];
        phy_ctxt[0..4].copy_from_slice(&0u32.to_le_bytes());
        phy_ctxt[4..8].copy_from_slice(&(
            if self.phy_ctxt_added { FW_CTXT_ACTION_MODIFY } else { FW_CTXT_ACTION_ADD }
        ).to_le_bytes());
        phy_ctxt[16] = if channel <= 14 { 1 } else { 0 };
        phy_ctxt[17] = channel;
        let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LEGACY, &phy_ctxt, 60);
        if !ok || self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        self.phy_ctxt_added = true;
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
        // Gửi SCAN_CFG_CMD minimal + SCAN_REQ_UMAC để firmware tự quét UMAC.
        let scan_cfg: [u8; 12] = [0; 12];
        let _ = self.send_host_cmd_sync(MVM_CMD_SCAN_CFG, MVM_GROUP_LONG, &scan_cfg, 100);
        let scan_req: [u8; 16] = [0; 16];
        if self.send_host_cmd_sync(MVM_CMD_SCAN_REQ_UMAC, MVM_GROUP_LONG, &scan_req, 100) {
            self.umac_scan_active = true;
            self.umac_scan_supported = true;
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
            if let Some(mpdu_len) = self.handle_rx_mpdu(pkt) {
                // Copy khung 802.11 bắt đầu từ mpdu_offset (sau iwl_rx_mpdu_desc header).
                let desc_header = 8usize;
                let desc_body_v1 = 48usize;
                let mpdu_offset = desc_header + desc_body_v1;
                if mpdu_len <= buf.len() && mpdu_offset + mpdu_len <= total_bytes {
                    buf[..mpdu_len].copy_from_slice(&unsafe {
                        core::slice::from_raw_parts((buf_virt as *const u8).add(mpdu_offset), mpdu_len)
                    });
                    return Ok(mpdu_len);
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

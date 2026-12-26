//! Driver phần cứng Gen 3 (Context Info Gen 3 / IML + PNVM + PRPH scratch)
//! cho dòng Intel AX210 / AX211 / 22560+.
//! Sử dụng `iwl_context_info_gen3` + vòng RFH (RX) 32B completion desc + TFD Gen 2 (TX),
//! nạp firmware qua Image Loader (IML) vào `CSR_IML_DATA_ADDR`, rồi kích `UREG_CPU_INIT_RUN`.
//! Đối chiếu 1:1 với ref/iwx/ctxt-info-gen3.c và ref/iwx/iwl-context-info-gen3.h.
//!
//! `#![no_std]`, không dùng `alloc`. Mọi buffer lớn đặt trong vùng DMA liên tục
//! do `FRAME_ALLOCATOR` cấp, không để trên stack (tránh tràn stack 16 KiB).

#![allow(dead_code)]

use crate::{
    memory::FRAME_ALLOCATOR,
    net::{
        device::{delay_ms, wake_pci_d0, NetError, PciNetInfo},
        wifi::{
            bundled_fw::{lookup_bundled_firmware, lookup_bundled_pnvm},
            firmware::{IntelDmaGen, IntelSiliconFamily, FirmwareError, load_first_matching_firmware},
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
    ptr::{copy_nonoverlapping, read_unaligned, read_volatile, write_bytes, write_volatile},
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;
use x86_64::{
    instructions::port::Port,
    structures::paging::{
        Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate,
    },
    PhysAddr, VirtAddr,
};

// ---------------------------------------------------------------------------
// MMIO mapping (khác base so với Gen 1 / Gen 2, tránh xung đột)
// ---------------------------------------------------------------------------

const MMIO_IWLWIFI_GEN3_BASE: u64 = 0xffff_c002_0600_0000;
const MMIO_IWLWIFI_GEN3_SPAN: u64 = 0x0040_0000;
const BAR0_GEN3_MAP_BYTES: u64 = 0x0001_0000;

// ---------------------------------------------------------------------------
// Kích thước vùng DMA liên tục Gen 3
// ---------------------------------------------------------------------------

const GEN3_CTX_INFO_PAGES: usize = 1;       // IwlContextInfoGen3 (104 byte, align 4 KiB)
const GEN3_RFH_FREE_BD_PAGES: usize = 1;    // 256 entries * 16B (Gen 3 transfer desc) = 4 KiB
const GEN3_RFH_USED_BD_PAGES: usize = 2;    // 256 entries * 32B (Gen 3 completion desc) = 8 KiB
const GEN3_RX_STATUS_PAGES: usize = 1;      // 4 KiB (chứa closed_used_num tại offset 0)
const GEN3_RX_BUF_PAGES: usize = 128;       // 128 * 4 KiB = 512 KiB
const GEN3_TFD_CMD_PAGES: usize = 16;       // 256 TFD * 256B = 64 KiB
const GEN3_CMD_BUF_PAGES: usize = 8;        // 8 slots * 4 KiB = 32 KiB
const GEN3_TFD_DATA_PAGES: usize = 16;      // 256 TFD * 256B = 64 KiB
const GEN3_TX_BUF_PAGES: usize = 128;       // 128 * 2 KiB = 256 KiB
const GEN3_TX_BUF_SLOTS: usize = 256;
const GEN3_BC_TBL_PAGES: usize = 1;         // 1 trang = 4 KiB cho BC_TBL
const GEN3_PENDING_RX_PAGES: usize = 4;     // 8 slots * 2 KiB = 16 KiB
const GEN3_PENDING_RX_SLOTS: usize = 8;
const GEN3_PENDING_RX_SLOT_SIZE: usize = 2048;
const GEN3_FW_RAW_PAGES: usize = 512;       // 2 MiB: fw_raw
const GEN3_FW_DRAM_PAGES: usize = 512;      // 2 MiB: fw_dram
const GEN3_IML_PAGES: usize = 64;           // 256 KiB: ảnh IML
const GEN3_PNVM_PAGES: usize = 16;          // 64 KiB: PNVM
const GEN3_PRPH_SCRATCH_PAGES: usize = 1;   // 4 KiB: PRPH scratch (1660 byte)
const GEN3_PRPH_INFO_PAGES: usize = 1;      // 4 KiB: PRPH info (16 byte)
const GEN3_CMD_QUEUE_SIZE: u8 = 5;          // ilog2(256) - 3 = 5

// ---------------------------------------------------------------------------
// Thanh ghi CSR (MMIO BAR0) — Gen 3 (if_iwxreg.h)
// ---------------------------------------------------------------------------

pub(crate) const CSR_HW_IF_CONFIG_REG: usize = 0x0000;
const CSR_INT_COALESCING: usize = 0x0004;
pub(crate) const CSR_INT: usize = 0x0008;
pub(crate) const CSR_INT_MASK: usize = 0x000C;
const CSR_RESET: usize = 0x0020;
pub(crate) const CSR_GP_CNTRL: usize = 0x0024;
const CSR_HW_REV: usize = 0x0028;
pub(crate) const CSR_CTXT_INFO_ADDR: usize = 0x0118;      // low 32-bit của địa chỉ context_info_gen3
pub(crate) const CSR_CTXT_INFO_ADDR_HIGH: usize = 0x011C; // high 32-bit
pub(crate) const CSR_MAC_SHADOW_REG_CTRL: usize = 0x00A8;
pub(crate) const CSR_CTXT_INFO_BOOT_CTRL: usize = 0x0000;  // trùng CSR_HW_IF_CONFIG_REG
pub(crate) const CSR_CTXT_INFO_BOOT_CTRL_AUTO_FUNC_BOOT_ENA: u32 = 1 << 1;
pub(crate) const CSR_IML_DATA_ADDR: usize = 0x0120;
pub(crate) const CSR_IML_SIZE_ADDR: usize = 0x0128;
pub(crate) const CSR_IML_RESP_ADDR: usize = 0x012C;

// CSR_MBOX_SET_REG (if_iwxreg.h:557): mailbox set register.
pub(crate) const CSR_MBOX_SET_REG: usize = 0x0088;
pub(crate) const CSR_MBOX_SET_REG_OS_ALIVE: u32 = 0x20;

// CSR_HW_RF_ID (if_iwxreg.h:543): hardware RFID (used for PNVM HW_TYPE matching).
pub(crate) const CSR_HW_RF_ID: usize = 0x009C;

// UCODE TLV types (if_iwxreg.h:1547-1580).
pub(crate) const IWX_UCODE_TLV_SEC_RT: u32 = 19;
pub(crate) const IWX_UCODE_TLV_HW_TYPE: u32 = 58;
pub(crate) const IWX_UCODE_TLV_PNVM_VERSION: u32 = 62;
pub(crate) const IWX_UCODE_TLV_PNVM_SKU: u32 = 64;

// UCODE TLV header (8 bytes: type + length, both little-endian u32).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxUcodeTlv {
    tlv_type: u32,
    tlv_length: u32,
}

const _: () = assert!(core::mem::size_of::<IwxUcodeTlv>() == 8);

// ALIVE status values (if_iwxreg.h:2290-2291).
pub(crate) const IWX_ALIVE_STATUS_OK: u16 = 0xCAFE;
pub(crate) const IWX_ALIVE_STATUS_ERR: u16 = 0xDEAD;

// TLV_CMD_VERSIONS (48): firmware báo phiên bản của mỗi lệnh (group, cmd) -> cmd_ver.
// Dùng để biết firmware yêu cầu SCAN_REQ_UMAC v14 (1940 byte) hay v15/v16.
pub(crate) const TLV_CMD_VERSIONS: u32 = 48;

// Static buffer cho SCAN_REQ_UMAC (~1940 byte v14). TUYỆT ĐỐI KHÔNG đặt lên stack
// 16 KiB (tránh tràn stack) — dùng static Mutex<[u8; 2048]>.
static SCAN_REQ_UMAC_BUF: Mutex<[u8; 2048]> = Mutex::new([0; 2048]);

// struct iwx_lmac_debug_addrs (UCODE_DEBUG_ADDRS_API_S_VER_2, if_iwxreg.h:2293-2302).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxLmacDebugAddrs {
    error_event_table_ptr: u32,
    log_event_table_ptr: u32,
    cpu_register_ptr: u32,
    dbgm_config_ptr: u32,
    alive_counter_ptr: u32,
    scd_base_ptr: u32,
    st_fwrd_addr: u32,
    st_fwrd_size: u32,
}
const _: () = assert!(core::mem::size_of::<IwxLmacDebugAddrs>() == 32);

// struct iwx_lmac_alive (UCODE_ALIVE_NTFY_API_S_VER_3, if_iwxreg.h:2304-2313).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxLmacAlive {
    ucode_major: u32,
    ucode_minor: u32,
    ver_subtype: u8,
    ver_type: u8,
    mac: u8,
    opt: u8,
    timestamp: u32,
    dbg_ptrs: IwxLmacDebugAddrs,
}
const _: () = assert!(core::mem::size_of::<IwxLmacAlive>() == 48);

// struct iwx_umac_debug_addrs (UMAC_DEBUG_ADDRS_API_S_VER_1, if_iwxreg.h:2315-2318).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxUmacDebugAddrs {
    error_info_addr: u32,
    dbg_print_buff_addr: u32,
}
const _: () = assert!(core::mem::size_of::<IwxUmacDebugAddrs>() == 8);

// struct iwx_umac_alive (UMAC_ALIVE_DATA_API_S_VER_2, if_iwxreg.h:2320-2324).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxUmacAlive {
    umac_major: u32,
    umac_minor: u32,
    dbg_ptrs: IwxUmacDebugAddrs,
}
const _: () = assert!(core::mem::size_of::<IwxUmacAlive>() == 16);

// struct iwx_sku_id (SKU_ID_API_S_VER_1, if_iwxreg.h:2333-2335).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSkuId {
    data: [u32; 3],
}
const _: () = assert!(core::mem::size_of::<IwxSkuId>() == 12);

// struct iwx_imr_alive_info (IMR_ALIVE_INFO_API_S_VER_1, if_iwxreg.h:2345-2349).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxImrAliveInfo {
    base_addr: u64,
    size: u32,
    enabled: u32,
}
const _: () = assert!(core::mem::size_of::<IwxImrAliveInfo>() == 16);

// struct iwx_alive_resp_v5 (UCODE_ALIVE_NTFY_API_S_VER_5, if_iwxreg.h:2337-2343).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxAliveRespV5 {
    status: u16,
    flags: u16,
    lmac_data: [IwxLmacAlive; 2],
    umac_data: IwxUmacAlive,
    sku_id: IwxSkuId,
}
const _: () = assert!(core::mem::size_of::<IwxAliveRespV5>() == 128);

// struct iwx_alive_resp_v6 (UCODE_ALIVE_NTFY_API_S_VER_6, if_iwxreg.h:2351-2358).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxAliveRespV6 {
    status: u16,
    flags: u16,
    lmac_data: [IwxLmacAlive; 2],
    umac_data: IwxUmacAlive,
    sku_id: IwxSkuId,
    imr: IwxImrAliveInfo,
}
const _: () = assert!(core::mem::size_of::<IwxAliveRespV6>() == 144);

// struct iwx_fw_channel_info (CHANNEL_CONFIG_API_S_VER_2, if_iwxreg.h:3347-3353).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxFwChannelInfo {
    channel: u32,
    band: u8,
    width: u8,
    ctrl_pos: u8,
    reserved: u8,
}
const _: () = assert!(core::mem::size_of::<IwxFwChannelInfo>() == 8);

// struct iwx_phy_context_cmd_uhb (PHY_CONTEXT_CMD_API_VER_3, if_iwxreg.h:3391-3401).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPhyContextCmdUhb {
    id_and_color: u32,
    action: u32,
    ci: IwxFwChannelInfo,
    lmac_id: u32,
    rxchain_info: u32,
    dsp_cfg_flags: u32,
    reserved: u32,
}
const _: () = assert!(core::mem::size_of::<IwxPhyContextCmdUhb>() == 32);

// struct iwx_rlc_properties (RLC_PROPERTIES_S_VER_1, if_iwxreg.h:5318-5321).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRlcProperties {
    rx_chain_info: u32,
    reserved: u32,
}
const _: () = assert!(core::mem::size_of::<IwxRlcProperties>() == 8);

// struct iwx_sad_properties (if_iwxreg.h:5336-5341).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSadProperties {
    chain_a_sad_mode: u32,
    chain_b_sad_mode: u32,
    mac_id: u32,
    reserved: u32,
}
const _: () = assert!(core::mem::size_of::<IwxSadProperties>() == 16);

// struct iwx_rlc_config_cmd (RLC_CONFIG_CMD_API_S_VER_2, if_iwxreg.h:5351-3557).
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

// struct iwx_scd_queue_cfg_cmd v3 (TX_QUEUE_CFG_CMD_API_S_VER_3, 36 byte, if_iwxreg.h:5468-5490).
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

// struct iwx_statistics_cmd (4 byte, CLEAR_STATISTICS flags = 1).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxStatisticsCmd {
    flags: u32,
}
const _: () = assert!(core::mem::size_of::<IwxStatisticsCmd>() == 4);

// struct iwx_scan_config (SCAN_CONFIG_DB_CMD_API_S_5, 12 byte, if_iwxreg.h:6660-6667).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanConfig {
    enable_cam_mode: u8,
    enable_promiscuous_mode: u8,
    bcast_sta_id: u8,
    _reserved: u8,
    tx_chains: u32,
    rx_chains: u32,
}
const _: () = assert!(core::mem::size_of::<IwxScanConfig>() == 12);

// struct iwx_rx_mpdu_desc_v3 (RX_MPDU_RES_START_API_S_VER_3/5, if_iwxreg.h:3637-3674).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRxMpduDescV3 {
    filter_match: u32,
    rss_hash: u32,
    partial_hash: u32,
    raw_xsum: u16,
    reserved_xsum: u16,
    rate_n_flags: u32,
    energy_a: u8,
    energy_b: u8,
    channel: u8,
    mac_context: u8,
    gp2_on_air_rise: u32,
    tsf_on_air_rise0: u32,
    tsf_on_air_rise1: u32,
    reserved: [u32; 2],
}
const _: () = assert!(core::mem::size_of::<IwxRxMpduDescV3>() == 44);

// struct iwx_rx_mpdu_desc (RX_MPDU_RES_START_API_S_VER_3/4/5, if_iwxreg.h:3712-3734).
// Total size = 20-byte header + max(v1=28, v3=44) = 64 bytes for Gen 3 (v3 desc).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRxMpduDesc {
    mpdu_len: u16,
    mac_flags1: u8,
    mac_flags2: u8,
    amsdu_info: u8,
    phy_info: u16,
    mac_phy_idx: u8,
    raw_csum: u16,
    l3l4_flags: u16,
    status: u16,
    hash_filter: u8,
    sta_id_flags: u8,
    reorder_data: u32,
    _v3: IwxRxMpduDescV3,
}
const _: () = assert!(core::mem::size_of::<IwxRxMpduDesc>() == 64);

/// Kich thuc bo descriptors cho Gen 3 (AX210): 8 (cmd_hdr) + 64 (desc_v3) = 72 byte.
const RX_MPDU_DESC_V3_SIZE: usize = 64;

// ============================================================================
// Struct SCAN_REQ_UMAC v14/v15 (1940 byte) — đối chiếu ref/iwx/if_iwxreg.h
//
// Layout khong thay doi giua v14 va v15 (v15 them them 6ghz_params co the bo
// qua cho quet 2.4/5 GHz dau tien). Kich thucu cua iwx_scan_req_umac_v14:
//
//   uid(4) + ooc_priority(4) + scan_params(1932) = 1940
//     scan_params = general_params_v10(36) + channel_params_v6(540)
//                 + periodic_params_v1(12) + probe_params_v4(1344)
//       channel_params_v6 = 1+1+2 + 67*8 = 540
//       probe_params_v4 = preq(532) + 1+1+2 + 20*34(680) + 32 + 96 = 1344
//       preq = 4 + 3*4 + 4 + 512 = 532
// ============================================================================

/// struct iwx_scan_probe_segment (PROBE_SEGMENT_API_S_VER_1, 4 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanProbeSegment {
    offset: u16,
    len: u16,
}
const _: () = assert!(core::mem::size_of::<IwxScanProbeSegment>() == 4);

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

/// struct iwx_scan_general_params_v10 (SCAN_GENERAL_PARAMS_API_S_VER_10, 36 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanGeneralParamsV10 {
    flags: u16,
    reserved: u8,
    scan_start_mac_id: u8,
    active_dwell: [u8; 2],
    adwell_default_2g: u8,
    adwell_default_5g: u8,
    adwell_default_social_chn: u8,
    reserved1: u8,
    adwell_max_budget: u16,
    max_out_of_time: [u32; 2],
    suspend_time: [u32; 2],
    scan_priority: u32,
    passive_dwell: [u8; 2],
    num_of_fragments: [u8; 2],
}
const _: () = assert!(core::mem::size_of::<IwxScanGeneralParamsV10>() == 36);

/// struct iwx_scan_channel_cfg_umac v2 (SCAN_CHANNEL_CFG_S_VER{2,3,4}, 8 byte).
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

/// struct iwx_scan_channel_params_v6 (SCAN_CHANNEL_PARAMS_API_S_VER_6, 540 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanChannelParamsV6 {
    flags: u8,
    count: u8,
    n_aps_override: [u8; 2],
    channel_config: [IwxScanChannelCfgUmac; 67],
}
const _: () = assert!(core::mem::size_of::<IwxScanChannelParamsV6>() == 540);

/// struct iwx_scan_umac_schedule (SCAN_SCHED_PARAM_API_S_VER_1, 4 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanUmacSchedule {
    interval: u16,
    iter_count: u8,
    reserved: u8,
}
const _: () = assert!(core::mem::size_of::<IwxScanUmacSchedule>() == 4);

/// struct iwx_scan_periodic_parms_v1 (SCAN_PERIODIC_PARAMS_API_S_VER_1, 12 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanPeriodicParmsV1 {
    schedule: [IwxScanUmacSchedule; 2],
    delay: u16,
    _reserved: u16,
}
const _: () = assert!(core::mem::size_of::<IwxScanPeriodicParmsV1>() == 12);

/// struct iwx_ssid_ie (IWX_SCAN_DIRECT_SSID_IE_API_S_VER_1, 34 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxSsidIe {
    id: u8,
    len: u8,
    ssid: [u8; 32],
}
const _: () = assert!(core::mem::size_of::<IwxSsidIe>() == 34);

/// struct iwx_scan_probe_params_v4 (SCAN_PROBE_PARAMS_API_S_VER_4, 1344 byte).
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

/// struct iwx_scan_req_params_v14 (SCAN_REQUEST_PARAMS_API_S_VER_14, 1932 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxScanReqParamsV14 {
    general_params: IwxScanGeneralParamsV10,
    channel_params: IwxScanChannelParamsV6,
    periodic_params: IwxScanPeriodicParmsV1,
    probe_params: IwxScanProbeParamsV4,
}
const _: () = assert!(core::mem::size_of::<IwxScanReqParamsV14>() == 1932);

/// struct iwx_scan_req_umac_v14 (SCAN_REQUEST_CMD_UMAC_API_S_VER_14, 1940 byte).
/// Ten `IwlScanReqUmacV15` theo yeu cau firmware ty-a0-gf-a0-78 (SCAN_REQ_UMAC=15
/// trong TLV_CMD_VERSIONS) nhung layout chinh xac cua v14 (1940 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwlScanReqUmacV15 {
    uid: u32,
    ooc_priority: u32,
    scan_params: IwxScanReqParamsV14,
}
const _: () = assert!(core::mem::size_of::<IwlScanReqUmacV15>() == 1940);

// HW REV / RFID macros (if_iwxreg.h:738-751).
fn iwx_csr_hw_rev_type(val: u32) -> u32 {
    (val & 0x000FFF0) >> 4
}
fn iwx_csr_hw_rfid_type(val: u32) -> u32 {
    (val & 0x0FFF000) >> 12
}

// CSR_LTR_LONG_VAL_AD (if_iwxreg.h:564): Latency Tolerance Reporting.
pub(crate) const CSR_LTR_LONG_VAL_AD: usize = 0x00D4;
// Giá trị LTR 250us cho card rời AX210, tính theo iwx_set_ltr() (if_iwx.c:1018-1036):
// NO_SNOOP_REQ | scale=2us | val=250us | SNOOP_REQ | scale=2us | val=250us
pub(crate) const CSR_LTR_LONG_VAL_AD_250US: u32 = 0x82FA_82FA;

// CSR_UCODE_DRV_GP1_CLR (if_iwxreg.h:554): uCode driver GP1 clear.
pub(crate) const CSR_UCODE_DRV_GP1_CLR: usize = 0x005C;
pub(crate) const CSR_UCODE_SW_BIT_RFKILL: u32 = 0x0000_0002;
pub(crate) const CSR_UCODE_DRV_GP1_BIT_CMD_BLOCKED: u32 = 0x0000_0004;

// UREG_DOORBELL_TO_ISR6 (if_iwxreg.h:1060): doorbell từ UMAC đến ISR6.
pub(crate) const UREG_DOORBELL_TO_ISR6: u32 = 0xA05C04;
pub(crate) const UREG_DOORBELL_TO_ISR6_PNVM: u32 = 1 << 20;

// MVM_NOTIF_PNVM_INIT_COMPLETE: notification PNVM init hoàn tất (group REGULATORY_AND_NVM, opcode 0xFE).
pub(crate) const MVM_NOTIF_PNVM_INIT_COMPLETE: u8 = 0xFE;

pub(crate) const CSR_INT_BIT_ALIVE: u32 = 1 << 0;
pub(crate) const CSR_INT_BIT_SW_ERR: u32 = 1 << 25;
pub(crate) const CSR_INT_BIT_HW_ERR: u32 = 1 << 29;
pub(crate) const CSR_INT_BIT_FH_RX: u32 = 1 << 31;
pub(crate) const CSR_FH_INT_STATUS: usize = 0x0010;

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

// CSR_GIO_REG
const CSR_GIO_CHICKEN_BITS: usize = 0x100;
const CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER: u32 = 1 << 29;
const CSR_GIO_CHICKEN_L1A_NO_L0S_RX: u32 = 1 << 23;
const CSR_GIO_L0S_ENABLED: u32 = 1 << 1;
const CSR_GIO_REG: usize = 0x003C;

// CSR_DBG_HPET_MEM_REG (if_iwxreg.h): FH wait threshold, set trong apm_init
// (theo iwx_apm_init trong ref/iwx/if_iwx.c).
const CSR_DBG_HPET_MEM_REG: usize = 0x0240;
const CSR_DBG_HPET_MEM_REG_VAL: u32 = 0xFFFF_0000;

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
// PRPH RFH RX (if_iwxreg.h) — Gen 3: transfer desc 16B, completion desc 32B
// ---------------------------------------------------------------------------

pub(crate) const RFH_RXF_DMA_CFG: u32 = 0xA09820;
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

pub(crate) const RFH_RXF_RXQ_ACTIVE: u32 = 0xA0980C;

const RFH_Q0_FRBDCB_BA_LSB: u32 = 0xA08000;
const RFH_Q0_FRBDCB_BA_MSB: u32 = 0xA08004;
pub(crate) const RFH_Q0_FRBDCB_WIDX: u32 = 0xA08080;
pub(crate) const RFH_Q0_FRBDCB_RIDX: u32 = 0xA080C0;

const RFH_Q0_URBDCB_BA_LSB: u32 = 0xA08100;
const RFH_Q0_URBDCB_BA_MSB: u32 = 0xA08104;
pub(crate) const RFH_Q0_URBDCB_WIDX: u32 = 0xA08180;

const RFH_Q0_URBD_STTS_WPTR_LSB: u32 = 0xA08200;
const RFH_Q0_URBD_STTS_WPTR_MSB: u32 = 0xA08204;

/// `RFH_Q0_FRBDCB_WIDX_TRG` là thanh ghi MMIO BAR0 trực tiếp (0x1C80), gọi `self.w32()`.
pub(crate) const RFH_Q0_FRBDCB_WIDX_TRG: usize = 0x1C80;

// ---------------------------------------------------------------------------
// UREG (SRAM của vi điều khiển trong card)
// ---------------------------------------------------------------------------

pub(crate) const UREG_CHICK: u32 = 0xA05C00;
pub(crate) const UREG_CHICK_MSI_ENABLE: u32 = 1 << 24;
pub(crate) const UREG_CHICK_MSIX_ENABLE: u32 = 1 << 25;
pub(crate) const UREG_UCODE_LOAD_STATUS: u32 = 0xA05C40;

pub(crate) const UMAC_CURRENT_PC: u32 = 0xA05C18;
pub(crate) const LMAC1_CURRENT_PC: u32 = 0xA05C1C;

// CSR MMIO (MSIX causes, trong vùng đã ánh xạ BAR0).
pub(crate) const CSR_MSIX_FH_INT_CAUSES_AD: usize = 0x0800;

pub(crate) const UREG_CPU_INIT_RUN: u32 = 0xA05C44;
pub(crate) const UREG_CPU_INIT_RUN_VAL: u32 = 1;

// ---------------------------------------------------------------------------
// Kích thước vòng RFH RX / TFD Gen 3
// ---------------------------------------------------------------------------

pub(crate) const RFH_RX_FREE_BD_COUNT: usize = 256; // 16 byte/entry (Gen 3 transfer desc)
pub(crate) const RFH_RX_USED_BD_COUNT: usize = 256; // 32 byte/entry (Gen 3 completion desc)
const RFH_RX_STATUS_SIZE: usize = 4096;  // 4 KiB
pub(crate) const RFH_RX_BUF_COUNT: usize = 128;     // 128 slot * 4 KiB = 512 KiB
const RFH_RX_BUF_SIZE: usize = 4096;

const TFD_GEN2_SIZE: usize = 256;        // 256 byte/TFD
pub(crate) const TFD_CMD_QUEUE_COUNT: usize = 256;  // Command Queue 0: 64 KiB
const TFD_DATA_QUEUE_COUNT: usize = 256; // Data/Mgmt TX Queue: 64 KiB

const IWX_FIRST_TB_SIZE: usize = 20;     // TB0 tối đa 20 byte (theo iwx_send_cmd, if_iwx.c)

const CMD_QUEUE_ID: usize = 0;
const DATA_QUEUE_ID: usize = 1;

// ---------------------------------------------------------------------------
// Bitflags control_flags của iwl_context_info (if_iwxreg.h / ctxt-info.h)
// ---------------------------------------------------------------------------

/// RB_CB_SIZE: số entry free BD ring, ở bits [7:4]. 256 entries = 0x8 << 4 = 0x0080.
const IWL_CTXT_INFO_RB_CB_SIZE_256: u32 = 0x8 << 4;
/// TFD_FORMAT_LONG: bit 8.
const IWL_CTXT_INFO_TFD_FORMAT_LONG: u32 = 0x0100;
/// RB_SIZE: kích thước RX buffer, ở bits [12:9]. 4K = 0x4 << 9 = 0x0800.
const IWL_CTXT_INFO_RB_SIZE_4K: u32 = 0x4 << 9;

pub(crate) const CTXT_INFO_CONTROL_FLAGS: u32 =
    IWL_CTXT_INFO_RB_CB_SIZE_256 | IWL_CTXT_INFO_TFD_FORMAT_LONG | IWL_CTXT_INFO_RB_SIZE_4K; // 0x0980

// ---------------------------------------------------------------------------
// Cấu trúc iwl_context_info_dram (if_iwxreg.h)
// ---------------------------------------------------------------------------

const IWL_MAX_DRAM_ENTRY: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
struct IwxDramInfo {
    umac_img: [u64; IWL_MAX_DRAM_ENTRY],
    lmac_img: [u64; IWL_MAX_DRAM_ENTRY],
    virtual_img: [u64; IWL_MAX_DRAM_ENTRY],
}

const _: () = assert!(core::mem::size_of::<IwxDramInfo>() == 1536);

// ---------------------------------------------------------------------------
// Struct Gen 3 (AX210 / 22560+) — đối chiếu 1:1 với ref/iwx/iwl-context-info-gen3.h
// ---------------------------------------------------------------------------

// struct iwl_prph_scratch_version (PERIPH_SCRATCH_VERSION_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchVersion {
    mac_id: u16,
    version: u16,
    size: u16,
    reserved: u16,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchVersion>() == 8);

// struct iwl_prph_scratch_control (PERIPH_SCRATCH_CONTROL_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchControl {
    control_flags: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchControl>() == 8);

// struct iwl_prph_scratch_pnvm_cfg (PERIPH_SCRATCH_PNVM_CFG_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchPnvmCfg {
    pnvm_base_addr: u64,
    pnvm_size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchPnvmCfg>() == 16);

// struct iwl_prph_scratch_hwm_cfg (PERIPH_SCRATCH_HWM_CFG_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchHwmCfg {
    hwm_base_addr: u64,
    hwm_size: u32,
    debug_token_config: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchHwmCfg>() == 16);

// struct iwl_prph_scratch_rbd_cfg (PERIPH_SCRATCH_RBD_CFG_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchRbdCfg {
    free_rbd_addr: u64,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchRbdCfg>() == 12);

// struct iwl_prph_scratch_uefi_cfg (PERIPH_SCRATCH_UEFI_CFG_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchUefiCfg {
    base_addr: u64,
    size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchUefiCfg>() == 16);

// struct iwl_prph_scratch_step_cfg (PERIPH_SCRATCH_STEP_CFG_S):
// size = 8 byte (mbx_addr_0 + mbx_addr_1)
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchStepCfg {
    mbx_addr_0: u32,
    mbx_addr_1: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchStepCfg>() == 8);

// struct iwl_prph_scratch_ctrl_cfg (PERIPH_SCRATCH_CTRL_CFG_S):
// size = 8 + 8 + 16 + 16 + 12 + 16 + 8 = 84 bytes
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratchCtrlCfg {
    version: IwxPrphScratchVersion,
    control: IwxPrphScratchControl,
    pnvm_cfg: IwxPrphScratchPnvmCfg,
    hwm_cfg: IwxPrphScratchHwmCfg,
    rbd_cfg: IwxPrphScratchRbdCfg,
    reduce_power_cfg: IwxPrphScratchUefiCfg,
    step_cfg: IwxPrphScratchStepCfg,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratchCtrlCfg>() == 84);

// struct iwl_prph_scratch (PERIPH_SCRATCH_S):
// size = 84 (ctrl_cfg) + 4 (fseq_override) + 4 (step_analog_params) + 32 (reserved[8]) + 1536 (dram) = 1660 bytes
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphScratch {
    ctrl_cfg: IwxPrphScratchCtrlCfg,
    fseq_override: u32,
    step_analog_params: u32,
    reserved: [u32; 8],
    dram: IwxDramInfo,
}

const _: () = assert!(core::mem::size_of::<IwxPrphScratch>() == 1660);

// struct iwl_prph_info (PERIPH_INFO_S):
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxPrphInfo {
    boot_stage_mirror: u32,
    ipc_status_mirror: u32,
    sleep_notif: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwxPrphInfo>() == 16);

// struct Gen2RxStatus (64 byte, packed) — chứa closed_used_num tại offset 0.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Gen2RxStatus {
    closed_used_num: u16,
    _reserved: [u8; 62],
}

const _: () = assert!(core::mem::size_of::<Gen2RxStatus>() == 64);
const _: () = assert!(core::mem::offset_of!(Gen2RxStatus, closed_used_num) == 0);

// struct iwx_tx_cmd_gen3 (TX_CMD = 0x1C cho AX210/AX211+, 28 byte).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTxCmdGen3 {
    len: u16,
    flags: u16,
    offload_assist: u32,
    dram_info: IwxDramSecInfo,
    rate_n_flags: u32,
    reserved: [u8; 8],
}

const _: () = assert!(core::mem::size_of::<IwxTxCmdGen3>() == 28);

// struct iwl_context_info_gen3 (IPC_CONTEXT_INFO_S):
// size = 104 bytes (packed)
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct IwlContextInfoGen3 {
    version: u16,
    size: u16,
    config: u32,
    prph_info_base_addr: u64,
    cr_head_idx_arr_base_addr: u64,
    tr_tail_idx_arr_base_addr: u64,
    cr_tail_idx_arr_base_addr: u64,
    tr_head_idx_arr_base_addr: u64,
    cr_idx_arr_size: u16,
    tr_idx_arr_size: u16,
    mtr_base_addr: u64,
    mcr_base_addr: u64,
    mtr_size: u16,
    mcr_size: u16,
    mtr_doorbell_vec: u16,
    mcr_doorbell_vec: u16,
    mtr_msi_vec: u16,
    mcr_msi_vec: u16,
    mtr_opt_header_size: u8,
    mtr_opt_footer_size: u8,
    mcr_opt_header_size: u8,
    mcr_opt_footer_size: u8,
    msg_rings_ctrl_flags: u16,
    prph_info_msi_vec: u16,
    prph_scratch_base_addr: u64,
    prph_scratch_size: u32,
    reserved: u32,
}

const _: () = assert!(core::mem::size_of::<IwlContextInfoGen3>() == 104);

// Cờ control_flags của iwx_prph_scratch_control (theo if_iwxreg.h).
pub(crate) const PRPH_SCRATCH_RB_SIZE_4K: u32 = 1 << 16;
pub(crate) const PRPH_SCRATCH_MTR_MODE: u32 = 1 << 17;
pub(crate) const PRPH_SCRATCH_MTR_FORMAT: u32 = (1 << 18) | (1 << 19);
pub(crate) const PRPH_MTR_FORMAT_256B: u32 = 0xC0000;

// ---------------------------------------------------------------------------
// RX transfer descriptor (AX210): rbid(u16) + reserved[3](u16[3]) + addr(u64) = 16 byte
// ---------------------------------------------------------------------------

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRxTransferDesc {
    rbid: u16,
    reserved: [u16; 3],
    addr: u64,
}

const _: () = assert!(core::mem::size_of::<IwxRxTransferDesc>() == 16);

// RX completion descriptor (AX210): reserved1(u32) + rbid(u16) + flags(u8) + reserved2[25] = 32 bytes
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxRxCompletionDesc {
    reserved1: u32,
    rbid: u16,
    flags: u8,
    reserved2: [u8; 25],
}

const _: () = assert!(core::mem::size_of::<IwxRxCompletionDesc>() == 32);

// ---------------------------------------------------------------------------
// TFD Gen 2 (256 byte) — struct iwl_tfh_tfd packed theo if_iwxreg.h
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
// Các cấu trúc lệnh Gen 2 cho giai đoạn kết nối 802.11 (theo if_iwxreg.h)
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

/// struct iwx_mac_ctx_cmd (IWX_MAC_CONTEXT_CMD = 0x28, 148 byte theo if_iwxreg.h).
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

/// struct iwx_mcast_filter_cmd (MVM_CMD_MCAST_FILTER = 0xD0, MVM_GROUP_LEGACY, 12 byte).
/// Khớp 1:1 với `struct iwx_mcast_filter_cmd` trong ref/iwx/if_iwxreg.h (IWX_MCAST_FILTERING_CMD_API_S_VER_1).
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxMcastFilterCmd {
    filter_own: u8,
    port_id: u8,
    count: u8,
    pass_all: u8,
    bssid: [u8; 6],
    _pad: [u8; 2],
}
const _: () = assert!(core::mem::size_of::<IwxMcastFilterCmd>() == 12);

/// struct iwl_txpath_flush_cmd (TXPATH_FLUSH = 0x1E, grp=0x0): flush toàn bộ TID của
/// sta_id trước khi xóa queue TX. Layout tương ứng với firmware AX210 API 78.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IwxTxpathFlushCmd {
    queues: u32,      // bitmask queue cần flush (0xFFFF_FFFF = flush tất cả)
    sta_id: u8,       // ID trạm (IWX_STATION_ID = 0)
    tid: u8,          // TID cần flush (0xFF = tất cả TID)
    _reserved: [u8; 2],
}
const _: () = assert!(core::mem::size_of::<IwxTxpathFlushCmd>() == 8);

/// struct iwx_mac_power_cmd (MVM_CMD_MAC_PM_POWER_TABLE = 0xA9, MVM_GROUP_LEGACY, 40 byte).
/// Khớp 1:1 với `struct iwx_mac_power_cmd` trong ref/iwx/if_iwxreg.h (CLIENT_PM_POWER_TABLE_S_VER_1).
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

// ---------------------------------------------------------------------------
// Lệnh Host Command (Gen 2 MVM) — dùng chung Gen 3
// ---------------------------------------------------------------------------

pub(crate) const MVM_CMD_ALIVE: u8 = 0x01;
const MVM_CMD_INIT_COMPLETE: u8 = 0x04;
const MVM_CMD_PHY_CONTEXT: u8 = 0x08;
const MVM_CMD_SCAN_CFG: u8 = 0x0C;
const MVM_CMD_SCAN_REQ_UMAC: u8 = 0x0D;
const MVM_CMD_SCAN_ABORT_UMAC: u8 = 0x0E;
const MVM_CMD_ADD_STA: u8 = 0x18;
const MVM_CMD_REMOVE_STA: u8 = 0x19;
const MVM_CMD_TX: u8 = 0x1C;
const MVM_CMD_SCD_QUEUE_CFG: u8 = 0x1D;
const MVM_CMD_SCD_QUEUE_CFG_V3: u8 = 0x17;
/// TXPATH_FLUSH (grp=0x0 = MVM_GROUP_LEGACY, cmd=0x1E): flush toàn bộ TID của STA/queue
/// đang dùng trước khi xóa queue, tránh firmware SYSASSERT 0x125F khi queue vẫn còn gói.
const MVM_CMD_TXPATH_FLUSH: u8 = 0x1E;
const MVM_CMD_MAC_CONTEXT: u8 = 0x28;
const MVM_CMD_TIME_EVENT: u8 = 0x29;
const MVM_CMD_PHY_CONFIGURATION: u8 = 0x6A;
const MVM_CMD_BINDING_CMD: u8 = 0x2b;
const MVM_CMD_TX_ANT_CFG: u8 = 0x98;
const MVM_CMD_INIT_EXTENDED_CFG: u8 = 0x03;
const MVM_CMD_NVM_ACCESS_COMPLETE: u8 = 0x00;
const MVM_CMD_NVM_GET_INFO: u8 = 0x02;
const MVM_CMD_BT_CONFIG: u8 = 0x9B;
const MVM_CMD_SOC_CONFIGURATION: u8 = 0x01;
const MVM_CMD_DQA_ENABLE: u8 = 0x00;
const MVM_CMD_TEMP_REPORT_THRESHOLDS: u8 = 0x04;
const MVM_CMD_POWER_TABLE: u8 = 0x77;
const MVM_CMD_MCAST_FILTER: u8 = 0xD0;
const MVM_CMD_BEACON_FILTER: u8 = 0xD2;
const MVM_CMD_RLC_CONFIG: u8 = 0x08;
const MVM_CMD_TLC_MNG_CONFIG: u8 = 0x0F;

const MVM_GROUP_LEGACY: u8 = 0x00;
const MVM_GROUP_LONG: u8 = 0x01;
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
const MVM_CMD_STATISTICS: u8 = 0x9C;
const MVM_CMD_MCC_UPDATE: u8 = 0xC8;
const MVM_CMD_LTR_CONFIG: u8 = 0xEE;
const MVM_CMD_MAC_PM_POWER_TABLE: u8 = 0xA9;
const MVM_CMD_TIME_QUOTA: u8 = 0x2C;
const MVM_CMD_SF_CFG: u8 = 0xD1;

const MVM_STATISTICS_FLG_CLEAR: u32 = 1;
const MVM_LTR_CFG_FLAG_FEATURE_ENABLE: u32 = 1;
const MVM_MCC_SOURCE_GET_CURRENT: u32 = 0x10;
const MVM_MCC_ZZ: u16 = 0x5A5A;
const IWX_POWER_FLAGS_POWER_SAVE_ENA_MSK: u16 = 1;

// Mã gói phản hồi TX (trùng opcode TX_CMD = 0x1C, xem iwx_rx_tx_cmd trong if_iwx.c).
const MVM_REPLY_TX: u8 = 0x1C;

const SKIP_SESSION_PROT_FOR_TEST: bool = false;

pub(crate) const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;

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

// ---------------------------------------------------------------------------
// Bringup stage Gen 3
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IwlGen3BringupStage {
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
/// dùng để điền `IwxMacDataSta` khi bật `is_assoc = 1`.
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
// Cấu trúc card Gen 3
// ---------------------------------------------------------------------------

pub struct IwlWifiGen3Card {
    pub pci_dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub hw_rev: u32,
    pub family: IntelSiliconFamily,
    pub stage: IwlGen3BringupStage,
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
    /// Đếm số khung quản lý RX nhận được (Disassoc/Deauth/Action/Auth/Assoc), giới hạn log.
    pub rx_mgmt_count: u32,
    /// Đếm số lần TX_RESP báo lỗi (ack_fail), giới hạn log.
    pub tx_ack_fail_count: u32,
    /// Đếm số lần firmware báo miss beacon (beacon_miss), giới hạn log.
    pub beacon_miss_count: u32,
    /// Địa chỉ DMA của bảng byte-count TX (BC_TBL, 1 trang) cho vòng data TX.
    pub bc_tbl_phys: u64,
    pub bc_tbl_virt: u64,
    /// Vùng đệm DMA giữ tạm tối đa 8 khung 802.11 Data/EAPOL/Mgmt nhận được trong lúc `send_host_cmd_sync` đang chờ ACK.
    pub pending_rx_phys: u64,
    pub pending_rx_virt: u64,
    pub pending_rx_lens: [u16; GEN3_PENDING_RX_SLOTS],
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
    /// SKU ID từ gói ALIVE (3 u32, dùng để chọn section PNVM phù hợp).
    pub sku_id: [u32; 3],
    /// HW RFID (dùng để khớp HW_TYPE trong PNVM).
    pub hw_rf_id: u32,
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
    // build_context_info_gen3() KHÔNG BAO GIỜ ghi đè lên vùng bộ nhớ mà blob đang trỏ tới.
    pub fw_raw_phys: u64,
    pub fw_raw_virt: u64,
    pub fw_raw_len: usize,
    pub fw_dram_phys: u64,
    pub fw_dram_virt: u64,
    pub fw_dram_len: usize,
    /// Gen 3 (AX210+): vùng DMA chứa ảnh Image Loader (IML).
    pub iml_phys: u64,
    pub iml_virt: u64,
    pub iml_len: usize,
    /// Gen 3 (AX210+): vùng DMA chứa Platform NVM (PNVM).
    pub pnvm_phys: u64,
    pub pnvm_virt: u64,
    pub pnvm_len: usize,
    /// Độ dài thực tế của dữ liệu PNVM đã copy vào DMA (không được nhầm với pnvm_len
    /// — dung lượng vùng DMA đã cấp phát).
    pub pnvm_data_len: usize,
    /// Gen 3 (AX210+): vùng DMA PRPH scratch.
    pub prph_scratch_phys: u64,
    pub prph_scratch_virt: u64,
    /// Gen 3 (AX210+): vùng DMA PRPH info.
    pub prph_info_phys: u64,
    pub prph_info_virt: u64,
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
    /// Chẩn đoán: tổng bytes đã copy vào fw_dram trong build_context_info_gen3().
    pub staged_bytes: usize,
    /// Chẩn đoán: số section LMAC đã staging vào fw_dram.
    pub staged_lmac: usize,
    /// Chẩn đoán: số section UMAC đã staging vào fw_dram.
    pub staged_umac: usize,
    /// Chẩn đoán: số section paging đã staging vào fw_dram.
    pub staged_paging: usize,
    /// Chẩn đoán: fw_dram đã bị truncate (hết chỗ) trong vòng staging hay không.
    pub staged_truncated: bool,
    /// Đã thử recovery firmware 1 lần cho vận hành kết nối/quét hiện tại (giới hạn tránh vòng lặp).
    pub recovery_attempted: bool,
}

// ---------------------------------------------------------------------------
// Ánh xạ MMIO & tiện ích PCI Gen 3
// ---------------------------------------------------------------------------

fn map_mmio_gen3(
    mapper: &mut OffsetPageTable<'_>,
    dev: pci::Device,
    phys: u64,
    size: u64,
) -> Result<u64, &'static str> {
    let bdf = ((dev.bus as u64) << 8) | ((dev.slot as u64) << 3) | (dev.function as u64);
    let virt_base = MMIO_IWLWIFI_GEN3_BASE + bdf * MMIO_IWLWIFI_GEN3_SPAN;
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
                return Err("iwlwifi-gen3: xung đột vùng ánh xạ ảo MMIO");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "iwlwifi-gen3: ánh xạ bảng trang MMIO thất bại")?
                .flush();
        }
    }
    Ok(virt_base + (phys - start))
}

fn clear_pci_retry_timeout_gen3(dev: pci::Device) {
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
// Implement IwlWifiGen3Card
// ---------------------------------------------------------------------------


/// Kênh 2.4 GHz an toàn mặc định (1-13) cho Gen 3 (AX210/AX211/22560+).
pub const DEFAULT_SAFE_2G_CHANNELS: [u8; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];

/// Làm tròn  lên bội số của  (align phải là lũy thừa của 2).
#[inline]
pub fn round_up_to(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

/// Tính độ dài header Dot11: 24 byte cho khung thường, 26 byte cho khung QoS Data
/// (bit QoS trong Frame Control set, loại Data) cần 2 byte QC sau MAC header.
#[inline]
pub fn dot11_hdrlen(frame: &[u8]) -> usize {
    if frame.len() >= 2 && (frame[0] & 0x8C) == 0x88 {
        // 0x8C = QoS bit (0x80) | Data type bit (0x08) trong byte 0 của Frame Control.
        return 26;
    }
    24
}

impl IwlWifiGen3Card {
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
        clear_pci_retry_timeout_gen3(info.dev);

        // Bật Memory Space + Bus Master trên card và các Root Port phía trên.
        let cmd = info.dev.read(0x04) as u16;
        info.dev.command((cmd | 0x0006) & !0x0001); // INTx = 0 (poll CSR_INT)
        pci::enable_upstream_bus_master(info.dev);
        pci::disable_msi_msix(info.dev);

        let mmio = match map_mmio_gen3(mapper, info.dev, mmio_phys, BAR0_GEN3_MAP_BYTES) {
            Ok(m) => m,
            Err(e) => {
                log_warn!("[IWL3] map_mmio_gen3 thất bại: {}", e);
                return Err(e);
            }
        };
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_IF_CONFIG_REG as u64) as *const u32) };
        let _ = hw_rev; // check BAR0 sống
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_REV as u64) as *const u32) };
        if hw_rev == u32::MAX {
            return Err("iwlwifi-gen3: BAR0 không phản hồi (0xFFFFFFFF)");
        }
        // Đọc HW RFID (if_iwxreg.h:543) để khớp HW_TYPE trong PNVM.
        let hw_rf_id = unsafe { read_volatile((mmio + CSR_HW_RF_ID as u64) as *const u32) };

        log_info!(
            "[IWL3] enter probe dev=0x{:04x} hw_rev=0x{:08x}",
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
        if family.dma_gen() != IntelDmaGen::Gen3 {
            return Ok(None); // Gen 1 / Gen2 để iwlwifi.rs / iwlwifi_gen2.rs tự xử lý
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
            stage: IwlGen3BringupStage::HwInitialized,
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
            sku_id: [0; 3],
            hw_rf_id,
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
            iml_phys: 0,
            iml_virt: 0,
            iml_len: 0,
            pnvm_phys: 0,
            pnvm_virt: 0,
            pnvm_len: 0,
            pnvm_data_len: 0,
            prph_scratch_phys: 0,
            prph_scratch_virt: 0,
            prph_info_phys: 0,
            prph_info_virt: 0,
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
            pending_rx_lens: [0; GEN3_PENDING_RX_SLOTS],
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
            rx_mgmt_count: 0,
            tx_ack_fail_count: 0,
            beacon_miss_count: 0,
            staged_bytes: 0,
            staged_lmac: 0,
            staged_umac: 0,
            staged_paging: 0,
            staged_truncated: false,
            recovery_attempted: false,
        };

        let alloc_dma =
            |a: &mut Self, count: usize, region: &'static str, above_1m: bool| -> Result<(u64, u64), &'static str> {
                let res = if above_1m {
                    a.alloc_dma_pages_above_1m(count, phys_offset)
                } else {
                    a.alloc_dma_pages(count, phys_offset)
                };
                match res {
                    Some(p) => Ok(p),
                    None => {
                        log_warn!("[IWL3] alloc_dma thiếu vùng DMA: {}", region);
                        Err("không cấp phát đủ DMA")
                    }
                }
            };

        // Tất cả vùng DMA Gen 3 (AX210+) KHÔNG được đặt dưới 1 MiB (tránh vùng EBDA 0x9E000/0x9F000).
        let gen3_above_1m = true;
        let (p, v) = alloc_dma(&mut this, GEN3_CTX_INFO_PAGES, "ctx_info", gen3_above_1m)?;
        this.ctx_info_phys = p;
        this.ctx_info_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_RFH_FREE_BD_PAGES, "rfh_free_bd", gen3_above_1m)?;
        this.rfh_free_bd_phys = p;
        this.rfh_free_bd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_RFH_USED_BD_PAGES, "rfh_used_bd", gen3_above_1m)?;
        this.rfh_used_bd_phys = p;
        this.rfh_used_bd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_RX_STATUS_PAGES, "rx_status", gen3_above_1m)?;
        this.rx_status_phys = p;
        this.rx_status_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_RX_BUF_PAGES, "rx_buf", gen3_above_1m)?;
        this.rx_buf_base_phys = p;
        this.rx_buf_base_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_TFD_CMD_PAGES, "tfd_cmd", gen3_above_1m)?;
        this.tfd_cmd_phys = p;
        this.tfd_cmd_virt = v;
        // cmd_buf dành cho host commands Gen 3 — cấp phát trên 1 MiB cho an toàn.
        let (p, v) = alloc_dma(&mut this, GEN3_CMD_BUF_PAGES, "cmd_buf", gen3_above_1m)?;
        this.cmd_buf_phys = p;
        this.cmd_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_TFD_DATA_PAGES, "tfd_data", gen3_above_1m)?;
        this.tfd_data_phys = p;
        this.tfd_data_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_TX_BUF_PAGES, "tx_buf", gen3_above_1m)?;
        this.tx_buf_phys = p;
        this.tx_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_BC_TBL_PAGES, "bc_tbl", gen3_above_1m)?;
        this.bc_tbl_phys = p;
        this.bc_tbl_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_PENDING_RX_PAGES, "pending_rx", gen3_above_1m)?;
        this.pending_rx_phys = p;
        this.pending_rx_virt = v;

        // Nếu đã có ít nhất 1 firmware nhúng sẵn khớp một ứng viên của dòng silicon,
        // bỏ qua cấp phát GEN3_FW_RAW_PAGES (2 MiB) để tránh cạn vùng RAM DMA 32-bit liên tục;
        // fw_raw chỉ cần thiết khi nạp từ VFS (không có bundled).
        let has_bundled = lookup_bundled_firmware(family.firmware_candidates_with_device(info.device_id)).is_some();
        if !has_bundled {
            let (p, v) = alloc_dma(&mut this, GEN3_FW_RAW_PAGES, "fw_raw", false)?;
            this.fw_raw_phys = p;
            this.fw_raw_virt = v;
            this.fw_raw_len = GEN3_FW_RAW_PAGES * 4096;
        }
        let (p, v) = alloc_dma(&mut this, GEN3_FW_DRAM_PAGES, "fw_dram", gen3_above_1m)?;
        this.fw_dram_phys = p;
        this.fw_dram_virt = v;
        this.fw_dram_len = GEN3_FW_DRAM_PAGES * 4096;

        // Cấp phát DMA bổ sung cho Gen 3 (AX210 / 22560+): IML, PNVM, PRPH scratch.
        let (p, v) = alloc_dma(&mut this, GEN3_IML_PAGES, "gen3_iml", true)?;
        this.iml_phys = p;
        this.iml_virt = v;
        this.iml_len = GEN3_IML_PAGES * 4096;
        let (p, v) = alloc_dma(&mut this, GEN3_PNVM_PAGES, "gen3_pnvm", true)?;
        this.pnvm_phys = p;
        this.pnvm_virt = v;
        this.pnvm_len = GEN3_PNVM_PAGES * 4096;
        let (p, v) = alloc_dma(&mut this, GEN3_PRPH_SCRATCH_PAGES, "gen3_prph_scratch", true)?;
        this.prph_scratch_phys = p;
        this.prph_scratch_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN3_PRPH_INFO_PAGES, "gen3_prph_info", true)?;
        this.prph_info_phys = p;
        this.prph_info_virt = v;

        // --- APM init Gen 3 ---
        if this.apm_init().is_err() {
            this.stage = IwlGen3BringupStage::HardwareInitFailed("APM init failed");
            return Err("iwlwifi-gen3: APM init thất bại");
        }
        this.stage = IwlGen3BringupStage::HwInitialized;
        this.try_read_wfmp_mac();

        serial_println!(
            "[IWLWIFI-GEN3] Probed {} ({:04x}:{:04x} hw_rev=0x{:08x}) rf_kill={} ctx=0x{:08x}",
            family.label(),
            info.vendor_id,
            info.device_id,
            hw_rev,
            if rf_kill_blocked { "BLOCKED" } else { "OPEN" },
            this.ctx_info_phys
        );
        log_info!(
            "[IWL3] probed {} device_id=0x{:04x} hw_rev=0x{:08x} rf_kill={}",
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
                log_info!("[IWL3] thử boot bundled ucode: {}", fw_name);
                match this.boot_ucode(fw_blob) {
                    Ok(()) => {
                        this.loaded_fw_name = fw_name;
                        log_info!("[IWL3] auto-boot bundled ucode OK: {}", fw_name);
                        serial_println!("[IWLWIFI-GEN3] Auto-boot bundled ucode OK: {}", fw_name);
                        break;
                    }
                    Err(err) => {
                        last_boot_err = Some(err);
                        log_warn!("[IWL3] boot bundled ucode thất bại: {} err={}", fw_name, err);
                        serial_println!(
                            "[IWLWIFI-GEN3] Auto-boot bundled ucode failed: {} err={}",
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

    pub(crate) fn apm_init(&mut self) -> Result<(), &'static str> {
        if !self.prepare_card_hw() {
            log_warn!("[IWL3] apm_init thất bại: NIC_READY không phản hồi");
            return Err("iwlwifi-gen3: NIC_READY không phản hồi");
        }

        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER);
        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_L1A_NO_L0S_RX);
        // Set FH wait threshold to maximum (HW error during stress W/A) — theo iwx_apm_init trong ref/iwx/if_iwx.c.
        self.set_bit(CSR_DBG_HPET_MEM_REG, CSR_DBG_HPET_MEM_REG_VAL);
        /* Enable HAP INTA to wake device's PCIe link L1a -> L0s — theo iwx_apm_init trong ref/iwx/if_iwx.c. */
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_HAP_WAKE_L1A);
        // L0S_DISABLED (bit 1) theo iwx_apm_config() trong if_iwx.c — tắt L0s để tránh mất gói ALIVE.
        self.set_bit(CSR_GIO_REG, 1 << 1);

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
            log_warn!("[IWL3] apm_init thất bại: MAC_CLOCK_READY không phản hồi");
            return Err("iwlwifi-gen3: MAC_CLOCK_READY không phản hồi");
        }

        // Tắt/xóa mask ngắt chuẩn Gen 3 (if_iwx: iwx_nic_lock -> clear CSR_INT_MASK/MSIX).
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
                // Thông báo OS đang sống cho firmware (theo iwx_set_hw_ready trong if_iwx.c:2442).
                self.set_bit(CSR_MBOX_SET_REG, CSR_MBOX_SET_REG_OS_ALIVE);
                return true;
            }
            delay_ms(1);
        }
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_PREPARE);
        for _ in 0..150 {
            self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_NIC_READY);
            if (self.r32(CSR_HW_IF_CONFIG_REG) & CSR_HW_IF_CONFIG_NIC_READY) != 0 {
                // Thông báo OS đang sống cho firmware (theo iwx_set_hw_ready trong if_iwx.c:2442).
                self.set_bit(CSR_MBOX_SET_REG, CSR_MBOX_SET_REG_OS_ALIVE);
                return true;
            }
            delay_ms(1);
        }
        false
    }

    pub(crate) fn stop_master_and_reset(&self) {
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
                "[IWL3] MAC từ CSR: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Context Info & Firmware Boot Gen 3
    // ---------------------------------------------------------------------------



    /// Điền `iwl_context_info_gen3` theo đúng binary layout ref/iwx/ctxt-info-gen3.c và
    /// copy các section RT firmware vào staging DMA (fw_dram).
    pub(crate) fn build_context_info_gen3(
        &mut self,
        parsed: &ParsedIwlFirmware,
        blob: &[u8],
    ) -> Result<(), &'static str> {
        // Firmware Gen 3 phải chứa ảnh IML.
        let iml_data = match parsed.iml_slice(blob) {
            Some(d) if d.len() > 0 => d,
            _ => return Err("iwlwifi-gen3: firmware không chứa ảnh IML (iml_len=0)"),
        };
        if iml_data.len() > self.iml_len {
            return Err("iwlwifi-gen3: ảnh IML vượt quá vùng DMA IML");
        }

        // --- Copy các section RT vào fw_dram (2 MiB DMA), ghi địa chỉ vào prph_scratch.dram ---
        let mut staging_off = 0usize;
        let mut lmac_count = 0usize;
        let mut umac_count = 0usize;
        let mut paging_count = 0usize;
        let mut first_lmac_len: u32 = 0;
        let mut first_umac_len: u32 = 0;
        let mut first_paging_len: u32 = 0;
        let rt_count = parsed.rt_img.active_sections().len();
        let mut dram_entries = IwxDramInfo {
            umac_img: [0; 64],
            lmac_img: [0; 64],
            virtual_img: [0; 64],
        };
        let mut truncated = false;
        for sec in parsed.rt_img.active_sections() {
            let raw = sec.slice(blob);
            if raw.len() == 0 {
                continue; // bỏ qua section rỗng
            }
            // Căn chỉnh staging_off lên bội số 4 KiB trước mỗi section (theo if_iwx.c).
            staging_off = round_up_to(staging_off, 4096);
            if staging_off + raw.len() > self.fw_dram_len {
                truncated = true; // fw_dram hết chỗ (2 MiB)
                break;
            }
            let src = raw.as_ptr();
            let dst = unsafe { (self.fw_dram_virt as *mut u8).add(staging_off) };
            unsafe { core::ptr::copy(src, dst, raw.len()); }
            let buf_phys = self.fw_dram_phys + staging_off as u64;

            // Phân loại paging TRƯỚC (giống build_context_info Gen 2), sau đó mới qua cpu_index.
            if sec.is_paging {
                if paging_count < 64 {
                    if paging_count == 0 {
                        first_paging_len = raw.len() as u32;
                    }
                    dram_entries.virtual_img[paging_count] = buf_phys;
                    paging_count += 1;
                }
            } else {
                match sec.cpu_index {
                    0 if lmac_count < 64 => {
                        if lmac_count == 0 {
                            first_lmac_len = raw.len() as u32;
                        }
                        dram_entries.lmac_img[lmac_count] = buf_phys;
                        lmac_count += 1;
                    }
                    1 if umac_count < 64 => {
                        if umac_count == 0 {
                            first_umac_len = raw.len() as u32;
                        }
                        dram_entries.umac_img[umac_count] = buf_phys;
                        umac_count += 1;
                    }
                    _ => {}
                }
            }
            staging_off += raw.len();
        }
        fence(Ordering::SeqCst);

        self.staged_bytes = staging_off;
        self.staged_lmac = lmac_count;
        self.staged_umac = umac_count;
        self.staged_paging = paging_count;
        self.staged_truncated = truncated;

        log_info!(
            "[IWL3] fw_dram rt_count={} staged={} bytes lmac={} umac={} paging={} trunc={}",
            rt_count, staging_off, lmac_count, umac_count, paging_count, truncated
        );

        // --- Điền prph_scratch (1660 byte, packed) rồi ghi 1 lần qua write_unaligned ---
        // Theo ref/iwx/ctxt-info-gen3.c iwl_pcie_ctxt_info_gen3_init():
        //   prph_sc_ctrl->version.version = 0;
        //   prph_sc_ctrl->version.mac_id = cpu_to_le16((u16)trans->hw_rev);
        //   prph_sc_ctrl->version.size = cpu_to_le16(sizeof(*prph_scratch) / 4);
        //   control_flags |= IWL_PRPH_SCRATCH_RB_SIZE_4K | IWL_PRPH_SCRATCH_MTR_MODE |
        //                  IWL_PRPH_MTR_FORMAT_256B & IWL_PRPH_SCRATCH_MTR_FORMAT;
        let control_flags =
            PRPH_SCRATCH_RB_SIZE_4K | PRPH_SCRATCH_MTR_MODE | (PRPH_MTR_FORMAT_256B & PRPH_SCRATCH_MTR_FORMAT);
        let mut prph_scratch = IwxPrphScratch {
            ctrl_cfg: IwxPrphScratchCtrlCfg {
                version: IwxPrphScratchVersion {
                    mac_id: (self.hw_rev & 0xFFFF) as u16,
                    version: 0,
                    size: (core::mem::size_of::<IwxPrphScratch>() / 4) as u16, // 415 DWs
                    reserved: 0,
                },
                control: IwxPrphScratchControl {
                    control_flags,
                    reserved: 0,
                },
                pnvm_cfg: IwxPrphScratchPnvmCfg {
                    pnvm_base_addr: 0,
                    pnvm_size: 0,
                    reserved: 0,
                },
                hwm_cfg: IwxPrphScratchHwmCfg {
                    hwm_base_addr: 0,
                    hwm_size: 0,
                    debug_token_config: 0,
                },
                rbd_cfg: IwxPrphScratchRbdCfg {
                    free_rbd_addr: self.rfh_free_bd_phys,
                    reserved: 0,
                },
                reduce_power_cfg: IwxPrphScratchUefiCfg {
                    base_addr: 0,
                    size: 0,
                    reserved: 0,
                },
                step_cfg: IwxPrphScratchStepCfg {
                    mbx_addr_0: 0,
                    mbx_addr_1: 0,
                },
            },
            fseq_override: 0,
            step_analog_params: 0,
            reserved: [0; 8],
            dram: dram_entries,
        };

        unsafe {
            core::ptr::write_unaligned(self.prph_scratch_virt as *mut IwxPrphScratch, prph_scratch);
        }

        // --- Điền ctxt_info_gen3 (104 byte, packed) rồi ghi 1 lần qua write_volatile ---
        // Theo ref/iwx/ctxt-info-gen3.c:
        //   ctxt_info_gen3->version = 0; size = 0; config = 0;
        //   prph_info_base_addr = prph_info_dma_addr;
        //   cr_head_idx_arr_base_addr = rx_status_dma (rxq->rb_stts_dma);
        //   tr_tail_idx_arr_base_addr = prph_info_dma_addr + PAGE_SIZE/2;
        //   cr_tail_idx_arr_base_addr = prph_info_dma_addr + 3*PAGE_SIZE/4;
        //   mtr_base_addr = cmdq dma_addr;
        //   mcr_base_addr = used_bd_dma;
        //   mtr_size = TFD_QUEUE_CB_SIZE(cmdq_size) = 5;
        //   mcr_size = RX_QUEUE_CB_SIZE(num_rbds) = 8;
        //   prph_scratch_base_addr = prph_scratch_dma_addr;
        //   prph_scratch_size = sizeof(*prph_scratch) = 1660;
        let ctxt_info = IwlContextInfoGen3 {
            version: 0,
            size: 0,
            config: 0,
            prph_info_base_addr: self.prph_info_phys,
            cr_head_idx_arr_base_addr: self.rx_status_phys,
            tr_tail_idx_arr_base_addr: self.prph_info_phys + 2048,
            cr_tail_idx_arr_base_addr: self.prph_info_phys + 3072,
            tr_head_idx_arr_base_addr: 0,
            cr_idx_arr_size: 0,
            tr_idx_arr_size: 0,
            mtr_base_addr: self.tfd_cmd_phys,
            mcr_base_addr: self.rfh_used_bd_phys,
            mtr_size: 5,
            mcr_size: 8,
            mtr_doorbell_vec: 0,
            mcr_doorbell_vec: 0,
            mtr_msi_vec: 0,
            mcr_msi_vec: 0,
            mtr_opt_header_size: 0,
            mtr_opt_footer_size: 0,
            mcr_opt_header_size: 0,
            mcr_opt_footer_size: 0,
            msg_rings_ctrl_flags: 0,
            prph_info_msi_vec: 0,
            prph_scratch_base_addr: self.prph_scratch_phys,
            prph_scratch_size: core::mem::size_of::<IwxPrphScratch>() as u32,
            reserved: 0,
        };

        unsafe {
            core::ptr::write_volatile(self.ctx_info_virt as *mut IwlContextInfoGen3, ctxt_info);
        }

        // --- Copy ảnh IML vào self.iml_virt ---
        unsafe {
            core::ptr::copy(iml_data.as_ptr(), self.iml_virt as *mut u8, iml_data.len());
        }
        self.iml_len = iml_data.len();

        // --- Gen 3: zero và ghi giá trị ban đầu cho tr_tail (prph_info_virt + 2048) =
        // số buffer RX trống trong vòng free BD, để firmware biết có sẵn buffer để gửi
        // gói ALIVE (theo iwx_init_ctxt_info_gen3 / if_iwx.c).
        if self.prph_info_virt != 0 {
            unsafe { write_bytes(self.prph_info_virt as *mut u8, 0, 4096); }
            let tr_tail_virt = self.prph_info_virt as *mut u16;
            unsafe {
                write_volatile(tr_tail_virt.add(2048 / 2), (RFH_RX_BUF_COUNT & !7) as u16);
            }
            fence(Ordering::SeqCst);
        }

        // --- Chốt trạng thái ngắt Gen 3 TRƯỚC khi ghi CSR_CTXT_INFO_ADDR/CSR_IML_DATA_ADDR/CSR_IML_SIZE_ADDR,
        // theo iwl_enable_fw_load_int_ctx_info() trong ref/iwx/ctxt-info-gen3.c:
        //   iwl_enable_fw_load_int_ctx_info(trans);  // bật ngắt FW load trước
        //   iwl_write64(CSR_CTXT_INFO_ADDR, ...);
        //   iwl_write64(CSR_IML_DATA_ADDR, ...);
        //   iwl_write32(CSR_IML_SIZE_ADDR, ...);
        //   iwl_set_bit(CSR_CTXT_INFO_BOOT_CTRL, CSR_AUTO_FUNC_BOOT_ENA);
        self.w32(CSR_INT_MASK, CSR_INT_BIT_ALIVE | CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR | CSR_INT_BIT_FH_RX);
        // Gen 3 (AX210+): Intel MSI-X bit 1 = MASK, bit 0 = UNMASK. Ghi 0 để unmask toàn bộ,
        // và ack các cause cũ tại 0x2800 (FH) / 0x2808 (HW) trước khi bật.
        self.w32(0x2800, u32::MAX); // ack FH causes cũ
        self.w32(0x2808, u32::MAX); // ack HW causes cũ
        self.w32(0x2804, 0); // unmask toàn bộ FH causes (ALIVE, SW_ERR, HW_ERR)
        self.w32(0x280C, 0); // unmask toàn bộ HW causes
        self.w32(CSR_INT, u32::MAX);
        fence(Ordering::SeqCst);

        // --- Ghi CSR Gen 3 (sau khi đã bật ngắt) ---
        // CSR_CTXT_INFO_ADDR (0x118): low/hi 32-bit của ctx_info_phys.
        self.w32(CSR_CTXT_INFO_ADDR, (self.ctx_info_phys & 0xFFFF_FFFF) as u32);
        self.w32(
            CSR_CTXT_INFO_ADDR_HIGH,
            (self.ctx_info_phys >> 32) as u32,
        );
        // CSR_IML_DATA_ADDR (0x120): low/hi 32-bit của iml_phys.
        self.w32(CSR_IML_DATA_ADDR, (self.iml_phys & 0xFFFF_FFFF) as u32);
        self.w32(
            CSR_IML_DATA_ADDR + 4,
            (self.iml_phys >> 32) as u32,
        );
        // CSR_IML_SIZE_ADDR (0x128): kích thước IML.
        self.w32(CSR_IML_SIZE_ADDR, self.iml_len as u32);

        // Bật auto function boot theo iwl_pcie_ctxt_info_gen3_init() (ref/iwx/ctxt-info-gen3.c):
        // iwl_set_bit(trans, CSR_CTXT_INFO_BOOT_CTRL, CSR_AUTO_FUNC_BOOT_ENA).
        // Dùng set_bit (read-modify-write) để không ghi đè toàn bộ CSR offset 0x0.
        self.set_bit(CSR_CTXT_INFO_BOOT_CTRL, CSR_CTXT_INFO_BOOT_CTRL_AUTO_FUNC_BOOT_ENA);

        log_info!(
            "[IWL3] context_info_gen3 size={} ctx=0x{:08x} prph_scratch=0x{:08x} prph_info=0x{:08x}",
            core::mem::size_of::<IwlContextInfoGen3>(),
            self.ctx_info_phys,
            self.prph_scratch_phys,
            self.prph_info_phys
        );
        log_info!(
            "[IWL3] context_info_gen3 iml=0x{:08x} iml_len={} lmac={} umac={} paging={}",
            self.iml_phys,
            self.iml_len,
            lmac_count, umac_count, paging_count
        );
        log_info!(
            "[IWL3] ctxt_cfg mtr_sz={} mcr_sz={} cr_sz={} tr_sz={} ctrl=0x{:08x}",
            5u16, 8u16, 0u16, 0u16,
            PRPH_SCRATCH_RB_SIZE_4K | PRPH_SCRATCH_MTR_MODE | (PRPH_MTR_FORMAT_256B & PRPH_SCRATCH_MTR_FORMAT)
        );
        Ok(())
    }

    /// Ghi chỉ `IwxPrphScratchCtrlCfg` (84 byte đầu của `IwxPrphScratch`) vào vùng DMA
    /// `prph_scratch` với `scratch_version`, `pnvm_addr`/`pnvm_size` và `control_flags`
    /// theo case thiết lập. Gọi lại mỗi lần muốn đổi chế độ boot mà không tái tạo toàn
    // bộ context. Quan trọng: KHÔNG ghi đè toàn bộ `IwxPrphScratch` để giữ nguyên
    // mảng `dram` đã stage ở phía sau.
    pub(crate) fn write_gen3_prph_scratch(
        &self,
        version_size: u16,
        scratch_version: u16,
        pnvm_addr: u64,
        pnvm_size: u32,
        control_flags: u32,
    ) {
        let ctrl_cfg = IwxPrphScratchCtrlCfg {
            version: IwxPrphScratchVersion {
                mac_id: (self.hw_rev & 0xFFFF) as u16,
                version: scratch_version,
                size: version_size,
                reserved: 0,
            },
            control: IwxPrphScratchControl {
                control_flags: control_flags,
                reserved: 0,
            },
            pnvm_cfg: IwxPrphScratchPnvmCfg {
                pnvm_base_addr: pnvm_addr,
                pnvm_size: pnvm_size,
                reserved: 0,
            },
            hwm_cfg: IwxPrphScratchHwmCfg {
                hwm_base_addr: 0,
                hwm_size: 0,
                debug_token_config: 0,
            },
            rbd_cfg: IwxPrphScratchRbdCfg {
                free_rbd_addr: self.rfh_free_bd_phys,
                reserved: 0,
            },
            reduce_power_cfg: IwxPrphScratchUefiCfg {
                base_addr: 0,
                size: 0,
                reserved: 0,
            },
            step_cfg: IwxPrphScratchStepCfg {
                mbx_addr_0: 0,
                mbx_addr_1: 0,
            },
        };
        unsafe {
            core::ptr::write_unaligned(
                self.prph_scratch_virt as *mut IwxPrphScratchCtrlCfg,
                ctrl_cfg,
            );
        }
        fence(Ordering::SeqCst);
    }

    /// Ghi `iwl_context_info_gen3` (104 byte, packed) vào vùng DMA ctx_info với các trường
    /// thay đổi theo case: `version`, `size`, `mtr_size`, `mcr_size`, `prph_scratch_size`,
    /// `config`, `cr_idx_arr_size`, `tr_idx_arr_size`.
    /// Các địa chỉ ring/DMA giữ nguyên từ lần cấp phát đầu (fw_dram đã được stage 1 lần).
    pub(crate) fn write_gen3_ctxt_info(
        &self,
        version: u16,
        size: u16,
        mtr_size: u16,
        mcr_size: u16,
        prph_scratch_size: u32,
        config: u32,
        cr_idx_arr_size: u16,
        tr_idx_arr_size: u16,
    ) {
        let ctxt_info = IwlContextInfoGen3 {
            version,
            size,
            config,
            prph_info_base_addr: self.prph_info_phys,
            cr_head_idx_arr_base_addr: self.rx_status_phys,
            tr_tail_idx_arr_base_addr: self.prph_info_phys + 2048,
            cr_tail_idx_arr_base_addr: self.prph_info_phys + 3072,
            tr_head_idx_arr_base_addr: 0,
            cr_idx_arr_size,
            tr_idx_arr_size,
            mtr_base_addr: self.tfd_cmd_phys,
            mcr_base_addr: self.rfh_used_bd_phys,
            mtr_size,
            mcr_size,
            mtr_doorbell_vec: 0,
            mcr_doorbell_vec: 0,
            mtr_msi_vec: 0,
            mcr_msi_vec: 0,
            mtr_opt_header_size: 0,
            mtr_opt_footer_size: 0,
            mcr_opt_header_size: 0,
            mcr_opt_footer_size: 0,
            msg_rings_ctrl_flags: 0,
            prph_info_msi_vec: 0,
            prph_scratch_base_addr: self.prph_scratch_phys,
            prph_scratch_size,
            reserved: 0,
        };
        unsafe {
            core::ptr::write_volatile(self.ctx_info_virt as *mut IwlContextInfoGen3, ctxt_info);
        }
        fence(Ordering::SeqCst);
    }

    /// Kích CPU Gen 3 (AX210+) theo `iwl_pcie_ctxt_info_gen3_init()` trong
    /// ref/iwx/ctxt-info-gen3.c:
    /// - CSR_CTXT_INFO_BOOT_CTRL đã được set_bit(AUTO_FUNC_BOOT_ENA) ở build_context_info_gen3().
    /// - Đây chỉ grab nic access, write_umac_prph(UREG_CPU_INIT_RUN, 1), release.
    pub(crate) fn kick_cpu_gen3(&self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            return Err("iwlwifi-gen3: không grab nic access khi kick CPU");
        }
        // Ghi CSR_LTR_LONG_VAL_AD (LTR 250us) giống iwx_set_ltr() trong if_iwx.c:1018-1036
        // trước khi kick CPU, để card rời AX210 không vào trạng thái năng lượng thấp
        // và bỏ lỡ gói ALIVE.
        self.w32(CSR_LTR_LONG_VAL_AD, CSR_LTR_LONG_VAL_AD_250US);
        self.write_umac_prph_no_grab(UREG_CPU_INIT_RUN, UREG_CPU_INIT_RUN_VAL);
        self.release_nic_access();
        Ok(())
    }

    /// Parser container TLV PNVM (giong iwx_pnvm_parse / iwx_pnvm_handle_section
    /// trong ref/iwx/if_iwx.c:3778-3923): khong su dung alloc.
    /// Duyet cac TLV cap cao: PNVM_SKU (64) khop sku_id tu ALIVE, HW_TYPE (58) khop
    /// mac_type/rf_id voi hw_rev/hw_rf_id, SEC_RT (19) duoc ghép vao `out` neu khop hai tren.
    /// Tra ve so byte cua cac section SEC_RT da copy vao out (gioi han bo nho out.len()).
    fn parse_pnvm_tlv(
        blob: &[u8],
        sku_id: &[u32; 3],
        hw_rev: u32,
        hw_rf_id: u32,
        out: &mut [u8],
    ) -> usize {
        // Bien ma sku_id sang dang little-endian byte (giong tren wire trong PNVM TLV).
        let mut sku_bytes = [0u8; 12];
        for (i, &v) in sku_id.iter().enumerate() {
            sku_bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }

        let mac_type_want = iwx_csr_hw_rev_type(hw_rev);
        let rf_id_want = iwx_csr_hw_rfid_type(hw_rf_id);

        let mut pos = 0usize;
        let mut sku_match = false;
        let mut hw_match = false;
        let mut copied = 0usize;

        while pos + 8 <= blob.len() {
            let tlv_type = u32::from_le_bytes([
                blob[pos], blob[pos + 1], blob[pos + 2], blob[pos + 3],
            ]);
            let tlv_length = u32::from_le_bytes([
                blob[pos + 4], blob[pos + 5], blob[pos + 6], blob[pos + 7],
            ]);
            // checked_add tra ve break thay cho .unwrap() (neu tran so, dung duyet).
            let Some(data_start) = pos.checked_add(8) else { break };
            let Some(data_end) = data_start.checked_add(tlv_length as usize) else { break };
            if data_end > blob.len() {
                break; // TLV bi truncate, dung duyet.
            }
            let data = &blob[data_start..data_end];

            match tlv_type {
                IWX_UCODE_TLV_PNVM_SKU => {
                    // Neu da co SKU khop truoc do: neu da hoan tat (hw_match && copied > 0)
                    // thi ket thuc khoi SKU; nguoc lai reset de kiem tra SKU moi.
                    if sku_match {
                        if hw_match && copied > 0 {
                            break;
                        }
                        sku_match = false;
                        hw_match = false;
                        copied = 0;
                    }
                    if data.len() >= 12 && &data[..12] == sku_bytes {
                        sku_match = true;
                        log_info!("[IWL3] PNVM TLV: SKU khop");
                    }
                }
                IWX_UCODE_TLV_HW_TYPE => {
                    if sku_match && !hw_match && data.len() >= 4 {
                        let mac_type = u16::from_le_bytes([data[0], data[1]]) as u32;
                        let rf_id = u16::from_le_bytes([data[2], data[3]]) as u32;
                        if mac_type == mac_type_want && rf_id == rf_id_want {
                            hw_match = true;
                            log_info!(
                                "[IWL3] PNVM TLV: HW_TYPE khop mac_type=0x{:08X} rf_id=0x{:08X}",
                                mac_type,
                                rf_id
                            );
                        }
                    }
                }
                IWX_UCODE_TLV_SEC_RT => {
                    if sku_match && hw_match {
                        // Bo qua phan tach khoan (0xdddd_eeee) neu co.
                        let is_separator = data.len() >= 4
                            && u32::from_le_bytes([data[0], data[1], data[2], data[3]])
                                == 0xdddd_eeee;
                        if !is_separator {
                            // Cat bo sizeof(struct iwx_pnvm_section) (4 byte: offset)
                            // dau data truoc khi copy payload.
                            const PNVM_SECTION_HDR: usize = 4; // { u32 offset; data[]; } packed
                            let payload = if data.len() >= PNVM_SECTION_HDR {
                                &data[PNVM_SECTION_HDR..]
                            } else {
                                &[]
                            };
                            let remain = out.len().saturating_sub(copied);
                            let n = payload.len().min(remain);
                            if n > 0 {
                                out[copied..copied + n].copy_from_slice(&payload[..n]);
                                copied += n;
                            }
                        }
                    }
                }
                IWX_UCODE_TLV_PNVM_VERSION => {
                    log_info!("[IWL3] PNVM TLV: PNVM_VERSION len={}", tlv_length);
                }
                _ => {}
            }

            // Tien pos theo 8 (header) + round_up_to(tlv_length, 4) sau moi TLV.
            let padded = round_up_to(tlv_length as usize, 4);
            let Some(step) = 8usize.checked_add(padded) else { break };
            let Some(next_pos) = pos.checked_add(step) else { break };
            pos = next_pos;
        }

        if sku_match && hw_match && copied > 0 {
            copied
        } else {
            0
        }
    }

    /// Nạp Platform NVM (PNVM) theo cơ chế `iwx_load_pnvm()` trong ref/iwx/if_iwx.c:
    /// File .pnvm là container TLV đa SKU cần parser riêng theo sku_id. Parser TLV
    /// (không dùng alloc): khớp PNVM_SKU với sku_id từ ALIVE, rồi khớp HW_TYPE với
    /// hw_rev/hw_rf_id, cuối cùng ghép các section SEC_RT vào pnvm_virt và cập nhật
    /// pnvm_cfg. Nếu không khớp SKU/HW_TYPE, giữ pnvm_cfg = 0 để firmware dùng cấu hình
    /// mặc định và bỏ qua PNVM. Sau đó rung doorbell PNVM và chờ PNVM_INIT_COMPLETE.
    fn load_pnvm_gen3(&mut self) -> Result<(), &'static str> {
        let pnvm_name = match self.family {
            IntelSiliconFamily::IwlAx210Ty => "iwlwifi-ty-a0-gf-a0.pnvm",
            IntelSiliconFamily::IwlAx211So => "iwlwifi-so-a0-gf-a0.pnvm",
            _ => return Ok(()),
        };

        // Mac dinh: pnvm_cfg = 0 (firmware bo qua PNVM, dung cau hinh mac dinh).
        let mut pnvm_cfg = IwxPrphScratchPnvmCfg {
            pnvm_base_addr: 0,
            pnvm_size: 0,
            reserved: 0,
        };

        // Trich xuat blob PNVM bundled (neu co) de parser TLV truc tiep tren blob.
        if let Some((_name, pnvm_blob)) = lookup_bundled_pnvm(pnvm_name) {
            if self.sku_id != [0u32; 3] {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.pnvm_virt as *mut u8,
                        self.pnvm_len,
                    )
                };
                let parsed = Self::parse_pnvm_tlv(pnvm_blob, &self.sku_id, self.hw_rev, self.hw_rf_id, out);
                if parsed > 0 {
                    self.pnvm_data_len = parsed;
                    pnvm_cfg.pnvm_base_addr = self.pnvm_phys;
                    pnvm_cfg.pnvm_size = parsed as u32;
                    log_info!(
                        "[IWL3] PNVM {}: parse TLV OK, {} bytes duoc map vao pnvm_virt (phys=0x{:08x})",
                        pnvm_name,
                        parsed,
                        self.pnvm_phys
                    );
                } else {
                    log_warn!(
                        "[IWL3] PNVM {}: khong tim duoc SKU/HW_TYPE khop, bo qua PNVM",
                        pnvm_name
                    );
                }
            } else {
                log_warn!("[IWL3] PNVM {}: chua co sku_id tu ALIVE, bo qua PNVM", pnvm_name);
            }
        } else {
            log_warn!("[IWL3] khong tim thay PNVM bundled: {}", pnvm_name);
        }

        // Ghi pnvm_cfg vao prph_scratch (PERIPH_SCRATCH_PNVM_CFG_S, offset 16 byte).
        let pnvm_cfg_offset = 16usize;
        unsafe {
            core::ptr::write_unaligned(
                (self.prph_scratch_virt + pnvm_cfg_offset as u64) as *mut IwxPrphScratchPnvmCfg,
                pnvm_cfg,
            );
        }
        fence(Ordering::SeqCst);

        // Rung doorbell UREG_DOORBELL_TO_ISR6_PNVM trong grab_nic_access()
        // (giong iwx_load_pnvm() trong if_iwx.c:3990-3991) de bao FW bo qua/nhan PNVM.
        if self.grab_nic_access() {
            self.write_umac_prph_no_grab(UREG_DOORBELL_TO_ISR6, UREG_DOORBELL_TO_ISR6_PNVM);
            self.release_nic_access();
        } else {
            log_warn!("[IWL3] load_pnvm_gen3: khong grab nic access de rung doorbell PNVM");
        }

        // Cho PNVM_INIT_COMPLETE notification (opcode 0xFE, group REGULATORY_AND_NVM)
        // theo iwx_intr() trong if_iwx.c:9421-9422.
        let mut waited = 0u32;
        while waited < 1500 {
            // Thoat som neu firmware crash ngay tai pha PNVM.
            let csr_int = self.r32(CSR_INT);
            if (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
                return Err("iwlwifi-gen3: firmware SW_ERR/HW_ERR tai pha PNVM");
            }
            if let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes >= 8 {
                    let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                    log_info!(
                        "[IWL3] RX pha PNVM: cmd=0x{:02X} grp=0x{:02X} len={}",
                        pkt[4], pkt[5], total_bytes
                    );
                    if pkt[4] == MVM_NOTIF_PNVM_INIT_COMPLETE
                        && pkt[5] == MVM_GROUP_REGULATORY_AND_NVM
                    {
                        log_info!("[IWL3] Nhan PNVM_INIT_COMPLETE");
                        return Ok(());
                    }
                }
            }
            delay_ms(2);
            waited += 2;
        }
        log_warn!("[IWL3] Cho PNVM_INIT_COMPLETE qua thoi gian");
        Ok(())
    }


// Số entry của BC_TBL (mỗi entry 2 byte, 1 trang 4 KiB chứa 2048; dùng 256 entry cho 256 TFD slot).
const BC_TBL_ENTRIES: usize = 256;

// SCD_QUEUE_CFG v3 (operation) và TX_QUEUE_CFG (flag).
const IWX_SCD_QUEUE_ADD: u32 = 0;
const IWX_SCD_QUEUE_REMOVE: u32 = 1;
// ---------------------------------------------------------------------------
// Thanh ghi MMIO Gen 3 (r32/w32/set_bit/clear_bit) — dùng trực tiếp BAR0 đã map
// ---------------------------------------------------------------------------

}
impl IwlWifiGen3Card {
    #[inline]
    pub(crate) fn r32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.mmio + offset as u64) as *const u32) }
    }

    #[inline]
    pub(crate) fn w32(&self, offset: usize, val: u32) {
        unsafe { write_volatile((self.mmio + offset as u64) as *mut u32, val) }
    }

    #[inline]
    pub(crate) fn set_bit(&self, offset: usize, mask: u32) {
        let cur = self.r32(offset);
        self.w32(offset, cur | mask);
    }

    #[inline]
    pub(crate) fn clear_bit(&self, offset: usize, mask: u32) {
        let cur = self.r32(offset);
        self.w32(offset, cur & !mask);
    }

    // --- RX / TX Gen 3 ---

    /// Đọc một gói từ vòng RFH RX Used ring: trả về (virt_addr của buffer, độ dài).
    /// Gen 3: entry used BD là `iwx_rx_completion_desc` (32 byte, rbid u16 tại
    /// offset 4) theo `iwx_rx_pkt()` trong if_iwx.c — rbid chọn đúng buffer chứa gói.
    /// Đọc `closed_used_num` từ `rx_status_virt` (`Gen2RxStatus.closed_used_num & 0xFF`,
    /// KHÔNG đọc từ `prph_info_virt + 3072` theo yêu cầu ref/iwx/ctxt-info-gen3.c).
    pub(crate) fn pop_next_rx_packet(&mut self) -> Option<(u64, usize)> {
        let closed_used = if self.rx_status_virt != 0 {
            let status: Gen2RxStatus =
                unsafe { read_volatile(self.rx_status_virt as *const Gen2RxStatus) };
            (status.closed_used_num as u16) & 0xFF
        } else {
            0
        };

        loop {
            if self.rx_buf_offset == 0 {
                if self.rx_read_idx == closed_used {
                    return None;
                }
                let ring_idx = self.rx_read_idx as usize % RFH_RX_USED_BD_COUNT;
                let desc_virt = self.v(self.rfh_used_bd_phys) as *const IwxRxCompletionDesc;
                let _desc = unsafe { read_volatile(desc_virt.add(ring_idx)) };
            }

            let desc_virt = self.v(self.rfh_used_bd_phys) as *const IwxRxCompletionDesc;
            let desc = unsafe {
                read_volatile(desc_virt.add(self.rx_read_idx as usize % RFH_RX_USED_BD_COUNT))
            };
            let rbid = desc.rbid as usize % RFH_RX_BUF_COUNT;
            let buf_phys = self.rx_buf_base_phys + (rbid as u64) * RFH_RX_BUF_SIZE as u64;
            let buf_virt = self.v(buf_phys);
            let ptr = unsafe { (buf_virt as *mut u8).add(self.rx_buf_offset) };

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

            let qid = unsafe { *ptr.add(7) } & 0x7F;
            let idx = unsafe { *ptr.add(6) };
            let flags = unsafe { *ptr.add(5) };
            let cmd = unsafe { *ptr.add(4) };
            let is_empty_hdr = qid == 0 && idx == 0 && flags == 0 && cmd == 0;
            if is_empty_hdr {
                if self.rx_buf_offset == 0 {
                    log_warn!("[IWL3] RX drop buf={} off={} lnf=0x{:08X} b4={}:{}:{}:{}",
                        rbid, self.rx_buf_offset, len_n_flags, cmd, flags, idx, qid);
                }
                self.retire_rx_buffer();
                continue;
            }

            let pkt_len = (len_n_flags & 0x3FFF) as usize;
            let total_bytes = 4 + pkt_len;
            if pkt_len < 4 || self.rx_buf_offset + total_bytes > RFH_RX_BUF_SIZE {
                log_warn!("[IWL3] RX drop buf={} off={} lnf=0x{:08X} b4={}:{}:{}:{}",
                    rbid, self.rx_buf_offset, len_n_flags, cmd, flags, idx, qid);
                self.retire_rx_buffer();
                continue;
            }

            let pkt_virt = buf_virt + self.rx_buf_offset as u64;
            // Trên AX210, mỗi Rx buffer chỉ chứa 1 gói (theo comment "AX210 devices ship
            // only one packet per Rx buffer" trong if_iwx.c). Đặt rx_buf_offset về cuối
            // để lần gọi tiếp theo tự retire_rx_buffer().
            self.rx_buf_offset = RFH_RX_BUF_SIZE;
            return Some((pkt_virt, total_bytes));
        }
    }

    /// Trả buffer hiện tại về free BD ring. Gen 3: entry là `iwx_rx_transfer_desc` (12 byte)
    /// với rbid = rx_read_idx. Ghi `RFH_Q0_FRBDCB_WIDX_TRG` (KHÔNG ghi đè `rx_status_virt`).
    fn retire_rx_buffer(&mut self) {
        let buf_phys = self.rx_buf_base_phys
            + (self.rx_read_idx as usize % RFH_RX_BUF_COUNT) as u64 * RFH_RX_BUF_SIZE as u64;
        let buf_virt = self.v(buf_phys);
        unsafe { write_bytes(buf_virt as *mut u8, 0, RFH_RX_BUF_SIZE); }
        let free_idx = self.rx_write_posted as usize % RFH_RX_FREE_BD_COUNT;
        let desc_virt = self.v(self.rfh_free_bd_phys) as *mut IwxRxTransferDesc;
        unsafe {
            write_volatile(
                desc_virt.add(free_idx),
                IwxRxTransferDesc {
                    rbid: self.rx_read_idx,
                    reserved: [0; 3],
                    addr: buf_phys,
                },
            );
        }
        fence(Ordering::SeqCst);
        self.rx_write_posted = (self.rx_write_posted + 1) % (RFH_RX_FREE_BD_COUNT as u16);
        if (self.rx_write_posted & 7) == 0 {
            self.w32(RFH_Q0_FRBDCB_WIDX_TRG, self.rx_write_posted as u32);
        }
        self.rx_read_idx = (self.rx_read_idx + 1) & 0xFF;
        self.rx_buf_offset = 0;
    }

    /// Đợi gói ALIVE từ firmware qua vòng RFH RX Used ring (không gọi log hệ thống).
    /// Theo `iwx_intr()` trong ref/iwx/if_iwx.c:9545-9552, khi nhận ngắt ALIVE ta phải
    /// ack CSR_INT rồi rung doorbell RX `RFH_Q0_FRBDCB_WIDX_TRG = 8` để firmware
    /// tiếp tục DMA gói ALIVE vào buffer.
    /// Gói ALIVE được đọc trực tiếp bằng `read_unaligned` từ `&pkt[8..]` theo
    /// struct `iwx_alive_resp_v5` / `iwx_alive_resp_v6` (if_iwxreg.h:2337-2358),
    /// KHÔNG dùng offset hardcoded.
    fn wait_for_alive(&mut self, timeout_ms: u32) -> Result<(), &'static str> {
        let mut waited = 0u32;
        let mut alive_int_handled = false;
        let mut seen_csr_int: u32 = 0;
        while waited < timeout_ms {
            let csr_int = self.r32(CSR_INT);
            seen_csr_int |= csr_int;
            if (csr_int & CSR_INT_BIT_ALIVE) != 0 && !alive_int_handled {
                // Ack ngắt ALIVE (ghi lại giá trị đã đọc để xóa các bit đang set).
                self.w32(CSR_INT, csr_int);
                // Rung doorbell RX theo iwx_intr() trong if_iwx.c:9552.
                self.w32(RFH_Q0_FRBDCB_WIDX_TRG, 8);
                alive_int_handled = true;
            }
            if (csr_int & CSR_INT_BIT_FH_RX) != 0 {
                self.w32(CSR_INT, CSR_INT_BIT_FH_RX);
                self.w32(CSR_FH_INT_STATUS, u32::MAX);
            }
            if let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes >= 8 {
                    let pkt = unsafe {
                        core::slice::from_raw_parts(buf_virt as *const u8, total_bytes)
                    };
                    let cmd_id = pkt[4];
                    let group_id = pkt[5];
                    if cmd_id == MVM_CMD_ALIVE && group_id == 0 {
                        // Payload bắt đầu tại pkt[8] (sau 8-byte host command header).
                        let payload_len = total_bytes - 8;
                        if payload_len == core::mem::size_of::<IwxAliveRespV5>()
                            || payload_len == core::mem::size_of::<IwxAliveRespV6>()
                        {
                            let payload = &pkt[8..];
                            let status = unsafe {
                                if payload_len == core::mem::size_of::<IwxAliveRespV5>() {
                                    let r: IwxAliveRespV5 = read_unaligned(
                                        payload.as_ptr() as *const IwxAliveRespV5,
                                    );
                                    // Chỉ lưu lmac_data[0] (KHÔNG ghi đè bởi lmac_data[1]).
                                    self.lmac_err_tbl_ptr =
                                        r.lmac_data[0].dbg_ptrs.error_event_table_ptr;
                                    self.umac_err_tbl_ptr =
                                        r.umac_data.dbg_ptrs.error_info_addr;
                                    self.sku_id = r.sku_id.data;
                                    r.status
                                } else {
                                    let r: IwxAliveRespV6 = read_unaligned(
                                        payload.as_ptr() as *const IwxAliveRespV6,
                                    );
                                    self.lmac_err_tbl_ptr =
                                        r.lmac_data[0].dbg_ptrs.error_event_table_ptr;
                                    self.umac_err_tbl_ptr =
                                        r.umac_data.dbg_ptrs.error_info_addr;
                                    self.sku_id = r.sku_id.data;
                                    r.status
                                }
                            };
                            if status == IWL_ALIVE_STATUS_OK {
                                log_info!(
                                    "[IWL3] ALIVE OK len={} sku=[{:08x},{:08x},{:08x}] err_ptr=[lmac=0x{:08x},umac=0x{:08x}]",
                                    total_bytes,
                                    self.sku_id[0], self.sku_id[1], self.sku_id[2],
                                    self.lmac_err_tbl_ptr, self.umac_err_tbl_ptr
                                );
                                let _ = seen_csr_int; // đã ghi nhận csr_int trong quá trình chờ
                                return Ok(());
                            }
                        }
                    }
                }
            }
            if (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
                return Err("iwlwifi-gen3: firmware SW_ERR/HW_ERR khi chờ ALIVE");
            }
            delay_ms(2);
            waited += 2;
        }
        Err("iwlwifi-gen3: chờ ALIVE quá thời gian")
    }

    /// Cấu hình RFH RX ring Gen 3 theo `iwx_nic_rx_init()` trong ref/iwx/if_iwx.c:
    /// dừng DMA, chờ idle, ghi địa chỉ ring (LSB/MSB) vào PRPH, reset chỉ số,
    /// cấu hình DMA, bật RX queue, pre-fill free BD ring, ghi WIDX_TRG (MMIO BAR0),
    /// tắt MSI-X. Phải được gọi khi grab_nic_access() đã được giữ.
    /// Cấu hình RX free ring Gen 3 theo `iwx_nic_rx_init()` trong ref/iwx/if_iwx.c:2898-2907:
    /// "We don't configure the RFH; the firmware will do that." — vì vậy KHÔNG ghi
    /// `RFH_Q0_FRBDCB_BA_LSB/MSB`, `RFH_RXF_DMA_CFG`, `RFH_GEN_CFG`, `RFH_RXF_RXQ_ACTIVE`
    /// vào PRPH. Chỉ pre-fill free BD ring và rung doorbell RX `RFH_Q0_FRBDCB_WIDX_TRG (0x1C80)`
    /// qua MMIO BAR0, cùng tắt MSI/MSI-X qua UREG_CHICK (theo if_iwxreg.h:1048-1049).
    fn init_rfh_rx_gen3(&mut self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            log_warn!("[IWL3] init_rfh_rx_gen3: không grab nic access");
            return Err("iwlwifi-gen3: init_rfh_rx_gen3 không grab nic access");
        }

        // Pre-fill free BD ring (16 byte/entry) với 128 buffer.
        self.prefill_rfh_free_bd();

        // Ghi WIDX_TRG = n (bội số của 8) qua MMIO BAR0 trực tiếp (0x1C80), KHÔNG phải PRPH.
        // Đây là doorbell RX free ring cho Gen 3 (if_iwxreg.h:874, if_iwx.c:9492/9552/9689).
        self.w32(RFH_Q0_FRBDCB_WIDX_TRG, (RFH_RX_BUF_COUNT & !7) as u32);
        self.rx_write_posted = (RFH_RX_BUF_COUNT & !7) as u16;

        // Tắt cả MSI và MSI-X: card báo ngắt qua CSR_INT (0x008) thay vì MSI/MSI-X.
        // AX210+ không dùng bit 24 MSI_ENABLE (if_iwx.c:iwx_init_rfh_rx tương đương).
        let chick = self.read_umac_prph_no_grab(UREG_CHICK);
        self.write_umac_prph_no_grab(
            UREG_CHICK,
            chick & !(UREG_CHICK_MSI_ENABLE | UREG_CHICK_MSIX_ENABLE),
        );

        self.release_nic_access();
        Ok(())
    }

    // --- Firmware boot Gen 3 ---

    fn boot_ucode(&mut self, image: &[u8]) -> Result<(), &'static str> {
        // Reset con trœur vòng RX/TX và xóa trạng thái RX cũ trước mỗi lần nạp firmware.
        self.rx_read_idx = 0;
        self.rx_write_posted = 0;
        self.rx_buf_offset = 0;
        self.cmd_write_idx = 0;
        self.data_tx_write_idx = 0;
        self.data_tx_cons_idx = 0;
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
        self.pending_rx_head = 0;
        self.pending_rx_count = 0;
        if self.rx_status_virt != 0 {
            unsafe { write_bytes(self.rx_status_virt as *mut u8, 0, core::mem::size_of::<Gen2RxStatus>()); }
        }
        if self.rfh_used_bd_virt != 0 {
            unsafe { write_bytes(self.rfh_used_bd_virt as *mut u8, 0, RFH_RX_USED_BD_COUNT * core::mem::size_of::<IwxRxCompletionDesc>()); }
        }
        fence(Ordering::SeqCst);

        self.stop_master_and_reset();
        self.apm_init()?;

        // Cấu hình RFH RX ring (địa chỉ free/used/status BD vào PRPH, bật DMA snoop,
        // pre-fill free BD, ghi WIDX_TRG, tắt MSI/MSI-X) theo iwx_nic_rx_init() trong
        // ref/iwx/if_iwx.c — Gen 3 KHÔNG được bỏ qua bước này, nếu không các vùng DMA
        // (prph_info, rx_status, rfh_used_bd, rx_buf) sẽ là 0 từ perspectiva của firmware.
        self.init_rfh_rx_gen3()?;

        let parsed = parse_iwl_ucode(image).map_err(|e| {
            let err_name: &str = match e {
                TlvParseError::BufferTooShort => "BufferTooShort",
                TlvParseError::BadMagic => "BadMagic",
                TlvParseError::TruncatedTlv { .. } => "TruncatedTlv",
                TlvParseError::MalformedSection { .. } => "MalformedSection",
                TlvParseError::TooManySections => "TooManySections",
                TlvParseError::MissingRuntimeImage => "MissingRuntimeImage",
            };
            log_warn!("[IWL3] parse_iwl_ucode err={} len={}", err_name, image.len());
            serial_println!("[IWLWIFI-GEN3] parse_iwl_ucode lỗi: {:?}", e);
            "iwlwifi-gen3: phân tích firmware thất bại"
        })?;

        self.phy_sku = parsed.phy_sku;
        self.n_scan_channels = parsed.n_scan_channels;
        self.api_flags = parsed.api_flags;
        self.capa_flags = parsed.capa_flags;

        self.set_bit(CSR_MAC_SHADOW_REG_CTRL, 0x800F_FFFF);

        // pre-fill free BD + ghi WIDX_TRG + tắt MSI/MSI-X đã được làm trong init_rfh_rx_gen3() ở trên.

        // Build context_info_gen3 (IML + PNVM + PRPH scratch).
        // Ghi CSR_CTXT_INFO_BOOT_CTRL = CSR_AUTO_FUNC_BOOT_ENA (bit 1) để firmware tự boot (theo ref/iwx/ctxt-info-gen3.c).
        self.build_context_info_gen3(&parsed, image)?;

        // Kick CPU qua UREG_CPU_INIT_RUN (bit 7) — theo if_iwx.c:1224, OpenBSD gọi CẢ
        // CSR_AUTO_FUNC_BOOT_ENA (bit 1, ở trên) CẢ UREG_CPU_INIT_RUN (bit 7, đây) để
        // khởi động firmware Gen 3. Linux chỉ dùng bit 1 (autoboot), nhưng gọi bit 7
        // không gây hại và giúp AX210 boot trên một số mainboard.
        self.kick_cpu_gen3()?;

        self.wait_for_alive(1500)?;
        log_info!("[IWL3] ALIVE OK");

        // Nạp PNVM trước INIT_COMPLETE.
        self.load_pnvm_gen3()?;

        // Chuỗi lệnh init theo iwx_run_init_mvm_ucode().
        self.send_init_extended_cfg()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau INIT_EXTENDED_CFG");
        }
        self.send_nvm_access_complete()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau NVM_ACCESS_COMPLETE");
        }
        self.wait_for_init_complete(1500)?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash khi chờ INIT_COMPLETE");
        }

        self.send_tx_ant_cfg()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau TX_ANT_CFG");
        }

        self.send_bt_init_conf()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau BT_CONFIG");
        }
        self.send_soc_conf()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau SOC_CONFIGURATION");
        }
        if self.capa_flags[0] & (1u32 << IWL_CAPA_LAR_SUPPORT) != 0
            || self.capa_flags[0] & (1u32 << IWL_CAPA_LAR_MULTI_MCC) != 0
        {
            self.send_mcc_update()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen3: firmware crash sau MCC_UPDATE");
            }
        }
        if self.capa_flags[0] & (1u32 << IWL_CAPA_DQA_SUPPORT) != 0 {
            self.send_dqa_enable()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen3: firmware crash sau DQA_ENABLE");
            }
        }

        // --- Bước khởi tạo runtime sau INIT_COMPLETE (theo iwx_init_hw trong if_iwx.c) ---
        // Parse TLV_CMD_VERSIONS để lấy phiên bản lệnh firmware.
        self.scan_cfg_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_SCAN_CFG)
            .unwrap_or(0);
        self.scan_req_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_SCAN_REQ_UMAC)
            .unwrap_or(0);
        self.phy_ctxt_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_LONG, MVM_CMD_PHY_CONTEXT)
            .unwrap_or(0);
        self.rlc_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_RLC_CONFIG)
            .unwrap_or(0);
        self.tlc_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_TLC_MNG_CONFIG)
            .unwrap_or(0);
        self.scd_queue_cfg_ver = parsed
            .lookup_cmd_ver(MVM_GROUP_DATA_PATH, MVM_CMD_SCD_QUEUE_CFG_V3)
            .unwrap_or(0);
        let tx_notif_ver = parsed.lookup_notif_ver(MVM_GROUP_LONG, MVM_CMD_TX).unwrap_or(0);
        self.tx_rate_n_flags_ver = if tx_notif_ver > 6 { 2 } else { 1 };
        log_info!(
            "[IWL3] cmd_ver: SCAN_CFG={} SCAN_REQ_UMAC={} PHY_CONTEXT={} RLC_CONFIG={} SCD_QUEUE_CFG={}",
            self.scan_cfg_ver, self.scan_req_ver, self.phy_ctxt_ver, self.rlc_ver, self.scd_queue_cfg_ver
        );

        // PHY_CONTEXT (ADD phy id=0, UHB nếu IWL_CAPA_ULTRA_HB_CHANNELS).
        self.send_phy_ctxt_gen3(1, IWX_FW_CTXT_ACTION_ADD)?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau PHY_CONTEXT");
        }
        if self.rlc_ver == 2 {
            self.send_rlc_config_gen3(0)?;
            if self.fw_crashed {
                return Err("iwlwifi-gen3: firmware crash sau RLC_CONFIG");
            }
        }

        // TEMP_REPORT_THRESHOLDS (nếu IWL_CAPA_CT_KILL_BY_FW).
        if self.capa_flags[2] & (1u32 << (IWL_CAPA_CT_KILL_BY_FW - 64)) != 0 {
            self.send_temp_report_ths_gen3()?;
            if self.fw_crashed {
                return Err("iwlwifi-gen3: firmware crash sau TEMP_REPORT_THRESHOLDS");
            }
        }

        // POWER_TABLE_CMD (CAM / luôn thức).
        self.send_power_table_gen3()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau POWER_TABLE_CMD");
        }

        // SCAN_CFG_CMD (tx_chains, rx_chains, bcast_sta_id).
        self.send_scan_cfg_gen3()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau SCAN_CFG_CMD");
        }

        // BEACON_FILTER (disable).
        self.send_disable_beacon_filter_gen3()?;
        if self.fw_crashed {
            return Err("iwlwifi-gen3: firmware crash sau BEACON_FILTER_CMD");
        }

        self.stage = IwlGen3BringupStage::RuntimeReady;
        Ok(())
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
                let (umac_pc, lmac_pc, gp, msix_causes) =
                    if self.grab_nic_access() {
                        let umac_pc = self.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                        let lmac_pc = self.read_umac_prph_no_grab(LMAC1_CURRENT_PC);
                        let gp = self.r32(CSR_GP_CNTRL);
                        let msix_causes = self.r32(CSR_MSIX_FH_INT_CAUSES_AD);
                        self.dump_fw_error_tables();
                        self.release_nic_access();
                        (umac_pc, lmac_pc, gp, msix_causes)
                    } else {
                        (0, 0, 0, 0)
                    };
                log_warn!(
                    "[IWL3] host cmd lỗi CSR_INT=0x{:08x} grp=0x{:02x} cmd=0x{:02x} \
                     umac_pc=0x{:08x} lmac_pc=0x{:08x} gp=0x{:08x} msix=0x{:08x}",
                    csr_int, group_id, cmd_id, umac_pc, lmac_pc, gp, msix_causes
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
                self.buffer_or_scan_rx_mpdu_during_cmd(pkt);

                log_info!(
                    "[IWL3] RX cmd=0x{:02x} grp=0x{:02x} idx={} qid={} len={}",
                    pkt[4], pkt[5], pkt[6], pkt[7], total_bytes
                );

                let r_cmd = pkt[4];
                let r_grp = pkt[5];
                let r_idx = pkt[6];
                let r_qid = pkt[7] & 0x7F;
                let r_flags = pkt[5];

                if (pkt[7] & 0x80) == 0
                    && r_qid == CMD_QUEUE_ID as u8
                    && r_idx == sent_idx
                    && r_cmd == cmd_id
                {
                    if (r_flags & 0x40) != 0 {
                        serial_println!(
                            "[IWLWIFI-GEN3] host cmd failed: grp=0x{:02x} cmd=0x{:02x} flags=0x{:02x}",
                            group_id, cmd_id, r_flags
                        );
                        return false;
                    }
                    let rsp_data = &pkt[8..total_bytes.min(8 + 16)];
                    self.last_cmd_rsp[..rsp_data.len()].copy_from_slice(rsp_data);
                    self.last_cmd_rsp_len = rsp_data.len();
                    log_info!("[IWL3] cmd OK grp=0x{:02x} cmd=0x{:02x}", group_id, cmd_id);
                    return true;
                }

                if r_cmd == MVM_CMD_NVM_GET_INFO && r_grp == MVM_GROUP_REGULATORY_AND_NVM && total_bytes >= 16 {
                    if (r_flags & 0x40) == 0 {
                        let sec_id = u16::from_le_bytes([pkt[8], pkt[9]]);
                        let status = u16::from_le_bytes([pkt[14], pkt[15]]);
                        if sec_id == 11 && status == 0 && total_bytes >= 24 {
                            let cand = [pkt[18], pkt[19], pkt[20], pkt[21], pkt[22], pkt[23]];
                            if cand != [0; 6] && cand != [0xFF; 6] && (cand[0] & 1) == 0 {
                                self.mac = cand;
                                serial_println!(
                                    "[IWLWIFI-GEN3] NVM MAC override: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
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

        let status: Gen2RxStatus =
            unsafe { read_volatile(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = (status.closed_used_num as u16) & 0x0FFF;
        let csr_int = self.r32(CSR_INT);
        let (scd_rdptr, scd_wrptr, tfd0_num_tbs, tfd0_tb_len, tfd0_addr) =
            if self.grab_nic_access() {
                let scd_rdptr = self.read_prph_no_grab(0x00A02800);
                let scd_wrptr = self.read_prph_no_grab(0x00A02840);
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
            "[IWL3] host cmd hết thời gian chờ: grp=0x{:02x} cmd=0x{:02x} idx={} waited={}ms \
             closed_used={} rx_read_idx={} CSR_INT=0x{:08x} \
             scd_rdptr=0x{:08x} scd_wrptr=0x{:08x} tfd0={}:{}@0x{:016x}",
            group_id, cmd_id, sent_idx, waited,
            closed_used, self.rx_read_idx, csr_int,
            scd_rdptr, scd_wrptr, tfd0_num_tbs, tfd0_tb_len, tfd0_addr
        );
        false
    }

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

    fn enqueue_host_cmd_ver(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        cmd_ver: u8,
        payload: &[u8],
    ) -> Option<u8> {
        let is_narrow = group_id == MVM_GROUP_LEGACY;
        let hdr_group = if is_narrow { MVM_GROUP_LONG } else { group_id };
        let hdr_len = 8;
        if hdr_len + payload.len() > 4096 {
            return None;
        }

        let idx = self.cmd_write_idx as usize;
        let cmd_buf_virt = self.cmd_buf_virt + (idx % 8) as u64 * 4096;
        let cmd_buf_phys = self.cmd_buf_phys + (idx % 8) as u64 * 4096;
        let cmd_buf_ptr = cmd_buf_virt as *mut u8;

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

        let total_len = hdr_len + payload.len();
        self.write_tfd(idx, cmd_buf_phys, total_len as u16);

        self.cmd_write_idx = self.cmd_write_idx.wrapping_add(1);
        self.write_targ_wrptr(CMD_QUEUE_ID, self.cmd_write_idx as u32);
        Some(idx as u8)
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
        // Cho phép MVM_NOTIF_SCAN_COMPLETE_UMAC và MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC
        // ở cả MVM_GROUP_LEGACY lẫn MVM_GROUP_LONG (theo if_iwxreg.h).
        if cmd == MVM_NOTIF_SCAN_COMPLETE_UMAC
            && (grp == MVM_GROUP_LEGACY || grp == MVM_GROUP_LONG)
        {
            crate::net::wifi::UMAC_SCAN_COMPLETE.fetch_add(1, Ordering::Relaxed);
            self.umac_scan_active = false;
            log_info!(
                "[IWL3] SCAN_COMPLETE_UMAC notif (grp=0x{:02x}, cmd=0x0F)",
                grp
            );
        }
        if cmd == MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC
            && (grp == MVM_GROUP_LEGACY || grp == MVM_GROUP_LONG)
        {
            crate::net::wifi::UMAC_SCAN_ITER_COMPLETE.fetch_add(1, Ordering::Relaxed);
            log_info!(
                "[IWL3] SCAN_ITER_COMPLETE_UMAC notif (grp=0x{:02x}, cmd=0xB5)",
                grp
            );
        }
        if grp == MVM_GROUP_LEGACY && cmd == MVM_CMD_INIT_COMPLETE {
            self.init_complete_received = true;
            log_info!("[IWL3] INIT_COMPLETE received (notif)");
        }
    }

    /// Giữ gói Data/EAPOL/Mgmt vào `pending_rx` và parse Beacon/ProbeResp từ RX_MPDU
    /// để điền kết quả quét vào `scan_results`.
    /// Khi `data_txq_enabled` đang bật, các khung Auth/Assoc/Deauth/Action/EAPOL/Data
    /// được buffer vào `pending_rx_virt` để `receive_80211()` lấy ngay sau khi
    /// `on_associated()` kết thúc — tránh rớt EAPOL Msg 1/4.
    fn buffer_or_scan_rx_mpdu_during_cmd(&mut self, pkt: &[u8]) {
        // TX_RESP: cập nhật data_tx_cons_idx.
        if pkt.len() >= 8
            && pkt[4] == MVM_REPLY_TX
            && pkt[5] != MVM_GROUP_LONG
            && (pkt[7] & 0x7F) == self.data_tx_qid as u8
        {
            self.data_tx_cons_idx = pkt[6].wrapping_add(1);
            return;
        }
        // RX_MPDU (0xC1, group 0): parse Beacon/ProbeResp cho kết quả quét,
        // buffer các khung còn lại vào pending_rx nếu data_txq_enabled.
        // Frame offset = 8 (cmd_hdr) + 64 (desc_v3) = 72 byte.
        if pkt.len() < RX_MPDU_DESC_V3_SIZE + 8 + 10
            || pkt[4] != MVM_REPLY_RX_MPDU
            || pkt[5] != 0
        {
            return;
        }
        const FRAME_OFF: usize = 8 + RX_MPDU_DESC_V3_SIZE;
        // Đọc struct iwx_rx_mpdu_desc (v3) từ &pkt[8..] bằng read_unaligned.
        let desc: IwxRxMpduDesc =
            unsafe { read_unaligned(pkt[8..].as_ptr() as *const IwxRxMpduDesc) };
        let mpdu_len = desc.mpdu_len as usize;
        if (desc.status & 0x03) != 0x03
            || mpdu_len < 10
            || FRAME_OFF + mpdu_len > pkt.len()
        {
            return;
        }
        let frame = &pkt[FRAME_OFF..FRAME_OFF + mpdu_len];
        let fc = u16::from_le_bytes([frame[0], frame[1]]);
        let mtype = (fc >> 2) & 0x03;
        let msubtype = (fc >> 4) & 0x0F;
        // Beacon/ProbeResp: vẫn xử lý quét qua handle_rx_mpdu_gen3, không buffer vào pending_rx.
        if mtype == 0 && (msubtype == 8 || msubtype == 5) {
            self.handle_rx_mpdu_gen3(pkt);
            return;
        }
        // Buffer Auth/Assoc/Deauth/Action/EAPOL/Data vào pending_rx khi data_txq_enabled.
        if self.data_txq_enabled && self.pending_rx_count < GEN3_PENDING_RX_SLOTS as u8 {
            let pad = if desc.mac_flags2 & 0x20 != 0 { 2 } else { 0 };
            let hdrlen = dot11_hdrlen(frame);
            if pad != 0 && hdrlen + 2 > mpdu_len {
                return;
            }
            let clean_len = mpdu_len.saturating_sub(pad);
            if clean_len > GEN3_PENDING_RX_SLOT_SIZE || clean_len < 10 {
                return;
            }
            let slot = ((self.pending_rx_head as usize) + (self.pending_rx_count as usize))
                % GEN3_PENDING_RX_SLOTS;
            let dst = unsafe {
                core::slice::from_raw_parts_mut(
                    (self.pending_rx_virt
                        + (slot * GEN3_PENDING_RX_SLOT_SIZE) as u64)
                        as *mut u8,
                    GEN3_PENDING_RX_SLOT_SIZE,
                )
            };
            if pad != 0 {
                // 2 byte PAD nằm SAU MAC header: copy header rồi body (bo qua 2 byte pad).
                dst[..hdrlen].copy_from_slice(&frame[..hdrlen]);
                dst[hdrlen..clean_len].copy_from_slice(&frame[hdrlen + 2..mpdu_len]);
            } else {
                dst[..clean_len].copy_from_slice(&frame[..mpdu_len]);
            }
            self.pending_rx_lens[slot] = clean_len as u16;
            self.pending_rx_count += 1;
            log_info!(
                "[IWL3] RX_SAVED_PENDING mtype={} msubtype={} len={} qcnt={}",
                mtype,
                msubtype,
                clean_len,
                self.pending_rx_count
            );
        }
    }

    /// Đưa toàn bộ các section RT firmware vào fw_dram (đã làm trong build_context_info_gen3).
    /// payload theo `struct iwx_init_extended_cfg_cmd` (4 byte, if_iwxreg.h:2399): init_flags = 2.
    fn send_init_extended_cfg(&mut self) -> Result<(), &'static str> {
        // INIT_EXTENDED_CFG_CMD (SYSTEM_GROUP, cmd=0x03), init_flags = IWX_INIT_NVM = 2.
        let payload: [u8; 4] = [0x02, 0, 0, 0]; // init_flags = 2
        let ok = self.send_host_cmd_sync(MVM_CMD_INIT_EXTENDED_CFG, MVM_GROUP_SYSTEM, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("INIT_EXTENDED_CFG thất bại");
        }
        Ok(())
    }

    fn send_nvm_access_complete(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0, 0, 0, 0];
        let ok = self.send_host_cmd_sync(MVM_CMD_NVM_ACCESS_COMPLETE, MVM_GROUP_REGULATORY_AND_NVM, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("NVM_ACCESS_COMPLETE thất bại");
        }
        Ok(())
    }

    fn wait_for_init_complete(&mut self, timeout_ms: u32) -> Result<(), &'static str> {
        let mut waited = 0u32;
        while waited < timeout_ms && !self.init_complete_received {
            if let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes >= 8 {
                    let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                    if pkt[4] == MVM_CMD_INIT_COMPLETE {
                        self.init_complete_received = true;
                        log_info!("[IWL3] INIT_COMPLETE OK");
                        return Ok(());
                    }
                }
            }
            delay_ms(2);
            waited += 2;
        }
        if self.init_complete_received {
            log_info!("[IWL3] INIT_COMPLETE OK");
            Ok(())
        } else {
            Err("chờ INIT_COMPLETE quá thời gian")
        }
    }

    fn send_tx_ant_cfg(&mut self) -> Result<(), &'static str> {
        // TX_ANT_CFG_CMD: skip on Gen 3 (the same rationale as Gen 2 AX201).
        let _payload: [u8; 4] = [0, 0, 0, 0];
        Ok(())
    }

    fn send_bt_init_conf(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 8] = [0; 8];
        let ok = self.send_host_cmd_sync(MVM_CMD_BT_CONFIG, MVM_GROUP_LEGACY, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("BT_CONFIG thất bại");
        }
        Ok(())
    }

    /// SOC config cho card rời AX210: flags = IWX_SOC_CONFIG_CMD_FLAGS_DISCRETE (1 << 0)
    /// (if_iwxreg.h:2361, if_iwx.c:8355), latency = 0. Payload 8 byte.
    fn send_soc_conf(&mut self) -> Result<(), &'static str> {
        // struct iwx_soc_configuration_cmd: flags(u32) + latency(u32) = 8 byte.
        let payload: [u8; 8] = [0x01, 0, 0, 0, 0, 0, 0, 0]; // flags = DISCRETE
        let ok = self.send_host_cmd_sync(MVM_CMD_SOC_CONFIGURATION, MVM_GROUP_SYSTEM, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("SOC_CONFIGURATION thất bại");
        }
        Ok(())
    }

    /// MCC update theo `struct iwx_mcc_update_cmd` (16 byte, if_iwxreg.h:7651): mcc(u16)
    /// + source_id(u8) + reserved(u8) + key(u32) + reserved2[5](20 byte) = 28 byte.
    /// KHÔNG gửi 4 byte ngắn nếu struct gốc lớn hơn.
    fn send_mcc_update(&mut self) -> Result<(), &'static str> {
        // struct iwx_mcc_update_cmd: mcc(2) + source_id(1) + reserved(1) + key(4) + reserved2[5](20) = 28 byte.
        let mut payload: [u8; 28] = [0; 28];
        payload[0] = 0x5A; // mcc low
        payload[1] = 0x5A; // mcc high
        payload[2] = 0x10; // source_id
        // key = 0, reserved2 = 0 (đã zero)
        let ok = self.send_host_cmd_sync(MVM_CMD_MCC_UPDATE, MVM_GROUP_LEGACY, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("MCC_UPDATE thất bại");
        }
        Ok(())
    }

    fn send_dqa_enable(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [1, 0, 0, 0];
        let ok = self.send_host_cmd_sync(MVM_CMD_DQA_ENABLE, MVM_GROUP_DATA_PATH, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("DQA_ENABLE thất bại");
        }
        Ok(())
    }

    /// Số antenna TX hợp lệ từ bit [16:19] của phy_sku (IWX_FW_PHY_CFG_TX_CHAIN_POS = 16).
    fn valid_tx_ant(&self) -> u8 {
        let ant = ((self.phy_sku >> 16) & 0xF) as u8;
        if ant == 0 { 0x03 } else { ant }
    }

    /// Số antenna RX hợp lệ từ bit [20:23] của phy_sku.
    fn valid_rx_ant(&self) -> u8 {
        let ant = ((self.phy_sku >> 20) & 0xF) as u8;
        if ant == 0 { 0x03 } else { ant }
    }

    /// Tính `rxchain_info` (theo iwx_phy_send_rlc / iwx_init_hw trong if_iwx.c):
    /// valid_rx_ant ở bit IWX_PHY_RX_CHAIN_VALID_POS, idle_cnt=1, active_cnt=1.
    fn phy_rxchain_info(&self) -> u32 {
        let valid = self.valid_rx_ant() as u32;
        (valid << 1) | (1 << 10) | (1 << 12)
    }

    /// Giá trị `rxchain_info` trong PHY_CONTEXT_CMD: 0 nếu phy_ctxt_ver >= 4 hoặc rlc_ver == 2
    /// (chuỗi RX được bật qua RLC_CONFIG_CMD v2 thay vì PHY_CONTEXT).
    fn phy_ctxt_cmd_rxchain_info(&self) -> u32 {
        if self.phy_ctxt_ver < 4 && self.rlc_ver != 2 {
            self.phy_rxchain_info()
        } else {
            0
        }
    }

    /// Gửi PHY_CONTEXT (ADD/MODIFY/REMOVE phy id=0, struct UHB nếu IWL_CAPA_ULTRA_HB_CHANNELS)
    /// theo iwx_phy_ctxt_cmd_uhb_v3_v4() trong if_iwx.c:5081.
    /// `action` là một trong `IWX_FW_CTXT_ACTION_ADD/MODIFY/REMOVE`.
    fn send_phy_ctxt_gen3(&mut self, channel: u8, action: u32) -> Result<(), &'static str> {
        let id_and_color: u32 = 0; // id=0, color=0
        let band: u8 = if channel <= 14 { 1 } else { 0 };
        // lmac_id: 0 nếu 2.4 GHz hoặc bit IWL_CAPA_CDB_SUPPORT không bật, ngược lại 1.
        let lmac_id: u32 = if band == 1
            || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
        {
            0
        } else {
            1
        };
        let rxchain_info = self.phy_ctxt_cmd_rxchain_info();

        let cmd = IwxPhyContextCmdUhb {
            id_and_color,
            action,
            ci: IwxFwChannelInfo {
                channel: channel as u32,
                band,
                width: 0,
                ctrl_pos: 0,
                reserved: 0,
            },
            lmac_id,
            rxchain_info,
            dsp_cfg_flags: 0,
            reserved: 0,
        };
        let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
        let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("PHY_CONTEXT thất bại");
        }
        if action == IWX_FW_CTXT_ACTION_ADD {
            self.phy_ctxt_added = true;
            self.phy_ctxt_band = band;
        } else if action == IWX_FW_CTXT_ACTION_REMOVE {
            self.phy_ctxt_added = false;
        }
        Ok(())
    }

    /// Gửi RLC_CONFIG_CMD (nếu rlc_ver == 2) theo if_iwx.c:7518.
    fn send_rlc_config_gen3(&mut self, phy_id: u32) -> Result<(), &'static str> {
        let rxchain_info = self.phy_rxchain_info();
        let cmd = IwxRlcConfigCmd {
            phy_id,
            rlc: IwxRlcProperties {
                rx_chain_info: rxchain_info,
                reserved: 0,
            },
            sad: IwxSadProperties {
                chain_a_sad_mode: 0,
                chain_b_sad_mode: 0,
                mac_id: 0,
                reserved: 0,
            },
            flags: 0,
            _reserved: [0, 0, 0],
        };
        let payload: [u8; 32] = unsafe { core::mem::transmute(cmd) };
        let ok = self.send_host_cmd_sync(MVM_CMD_RLC_CONFIG, MVM_GROUP_DATA_PATH, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("RLC_CONFIG_CMD thất bại");
        }
        Ok(())
    }

    /// Gửi TEMP_REPORT_THRESHOLDS (nếu IWL_CAPA_CT_KILL_BY_FW) theo if_iwx.c.
    fn send_temp_report_ths_gen3(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 20] = [0; 20];
        let ok = self.send_host_cmd_sync(MVM_CMD_TEMP_REPORT_THRESHOLDS, MVM_GROUP_PHY_OPS, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("TEMP_REPORT_THRESHOLDS thất bại");
        }
        Ok(())
    }

    /// Gửi POWER_TABLE_CMD (flags = 0, CAM / luôn thức) theo if_iwx.c.
    fn send_power_table_gen3(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0x00, 0x00, 0x00, 0x00];
        let ok = self.send_host_cmd_sync(MVM_CMD_POWER_TABLE, MVM_GROUP_LEGACY, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("POWER_TABLE_CMD thất bại");
        }
        Ok(())
    }

    /// Gửi SCAN_CFG_CMD (iwx_config_umac_scan_reduced): tx_chains, rx_chains,
    /// bcast_sta_id = 0xff nếu scan_cfg_ver < 5, ngược lại 0.
    fn send_scan_cfg_gen3(&mut self) -> Result<(), &'static str> {
        let mut payload: [u8; 12] = [0; 12];
        payload[2] = if self.scan_cfg_ver >= 5 { 0 } else { 0xFF };
        payload[4] = self.valid_tx_ant();
        payload[8] = self.valid_rx_ant();
        let ok = self.send_host_cmd_sync(MVM_CMD_SCAN_CFG, MVM_GROUP_LONG, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("SCAN_CFG_CMD thất bại");
        }
        log_info!(
            "[IWL3] SCAN_CFG_CMD ok=1 ver={} tx_ant={} rx_ant={} bcast_sta_id=0x{:02x}",
            self.scan_cfg_ver,
            self.valid_tx_ant(),
            self.valid_rx_ant(),
            payload[2]
        );
        Ok(())
    }

    /// Gửi BEACON_FILTER_CMD (disable, 60 byte zero) theo if_iwx.c.
    fn send_disable_beacon_filter_gen3(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 60] = [0; 60];
        let ok = self.send_host_cmd_sync(MVM_CMD_BEACON_FILTER, MVM_GROUP_LEGACY, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("BEACON_FILTER_CMD thất bại");
        }
        Ok(())
    }

    /// Gửi CLEAR_STATISTICS (flags = CLEAR = 1) theo iwx_clear_statistics trong if_iwx.c.
    fn send_clear_statistics_gen3(&mut self) -> Result<(), &'static str> {
        let cmd = IwxStatisticsCmd { flags: MVM_STATISTICS_FLG_CLEAR };
        let payload: [u8; 4] = unsafe { core::mem::transmute(cmd) };
        let ok = self.send_host_cmd_sync(MVM_CMD_STATISTICS, MVM_GROUP_LEGACY, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("CLEAR_STATISTICS thất bại");
        }
        Ok(())
    }

    /// Gửi SCD_QUEUE_CFG v3 để bật vòng TX dữ liệu/quản lý (theo iwx_enable_txq trong if_iwx.c).
    /// Trả về `fwqid` (queue ID do firmware cấp) qua `out_fwqid`.
    fn send_scd_queue_cfg_gen3(&mut self) -> Result<(), &'static str> {
        // Reset sạch vòng TFD data + BC_TBL trước khi gọi SCD_QUEUE_CFG.
        self.data_tx_write_idx = 0;
        self.data_tx_cons_idx = 0;
        if self.tfd_data_virt != 0 {
            unsafe {
                write_bytes(
                    self.tfd_data_virt as *mut u8,
                    0,
                    GEN3_TFD_DATA_PAGES * 4096,
                );
            }
        }
        if self.bc_tbl_virt != 0 {
            unsafe {
                write_bytes(self.bc_tbl_virt as *mut u8, 0, GEN3_BC_TBL_PAGES * 4096);
            }
        }
        fence(Ordering::SeqCst);

        let cmd = IwxScdQueueCfgCmd {
            operation: 0, // IWX_SCD_QUEUE_ADD
            sta_mask: 1u32 << IWX_STATION_ID,
            tid: IWX_MGMT_TID,
            _reserved: [0, 0, 0],
            flags: 0,
            cb_size: 5, // 256 TFD (IWX_TFD_QUEUE_CB_SIZE(256) = 5)
            bc_dram_addr: self.bc_tbl_phys,
            tfdq_dram_addr: self.tfd_data_phys,
        };
        let payload: [u8; 36] = unsafe { core::mem::transmute(cmd) };
        let ok = self.send_packed_cmd(MVM_CMD_SCD_QUEUE_CFG_V3, MVM_GROUP_DATA_PATH, &payload, 300);
        if !ok || self.fw_crashed {
            return Err("SCD_QUEUE_CFG v3 thất bại");
        }
        if self.last_cmd_rsp_len >= 6 {
            // struct iwx_tx_queue_cfg_rsp v3: queue_number(0-1), flags(2-3), write_pointer(4-5)
            let fwqid = u16::from_le_bytes([self.last_cmd_rsp[0], self.last_cmd_rsp[1]]) as u16;
            let wr_idx = u16::from_le_bytes([self.last_cmd_rsp[4], self.last_cmd_rsp[5]]) as u16;
            self.data_tx_qid = fwqid as u16;
            self.data_tx_write_idx = wr_idx as u8;
            self.data_tx_cons_idx = wr_idx as u8;
            log_info!(
                "[IWL3] SCD_QUEUE_CFG v3 sta_id={} tid=MGMT(15) fwqid={} wr_idx={}",
                IWX_STATION_ID, fwqid, wr_idx
            );
        }
        self.data_txq_enabled = true;
        Ok(())
    }

    /// Đẩy kết quả quét vào hàng đợi (dedup theo BSSID, giữ RSSI cao nhất).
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

    /// Parse RX MPDU (0xC1) Gen 3 (AX210): struct iwx_rx_mpdu_desc v3 (if_iwxreg.h:3712-3734).
    ///   offset 0-1:  mpdu_len          -> desc.mpdu_len
    ///   offset 2-3:  mac_flags1, mac_flags2 (bit5 = PAD) -> desc.mac_flags1, desc.mac_flags2
    ///   offset 12-13: status          -> desc.status
    ///   offset 32-34: energy_a, energy_b, channel -> desc._v3.energy_a/b/channel
    ///   offset 36-39: gp2_on_air_rise -> desc._v3.gp2_on_air_rise
    ///   Frame 802.11 bắt đầu tại offset 8 + sizeof(desc_v3) = 8 + 64 = 72.
    ///   Nếu PAD flag (mac_flags2 bit5 = 0x20), 2 byte pad nằm SAU header 802.11.
    fn handle_rx_mpdu_gen3(&mut self, pkt: &[u8]) {
        // Frame offset = 8 (cmd_hdr) + 64 (desc_v3) = 72 byte.
        let frame_off: usize = 8 + RX_MPDU_DESC_V3_SIZE;
        if pkt.len() < frame_off + 10 {
            return;
        }
        let cmd_id = pkt[4];
        let grp = pkt[5];
        if cmd_id != MVM_REPLY_RX_MPDU || grp != 0 {
            return;
        }

        // Đọc struct iwx_rx_mpdu_desc (v3) từ &pkt[8..] bằng read_unaligned.
        let desc: IwxRxMpduDesc =
            unsafe { read_unaligned(pkt[8..].as_ptr() as *const IwxRxMpduDesc) };

        let mpdu_len = desc.mpdu_len as usize;
        if mpdu_len < 10 || frame_off + mpdu_len > pkt.len() {
            return;
        }

        // Kiểm tra status: bỏ gói nếu (status & 0x03) != 0x03 (CRC_OK | OVERRUN_OK).
        let status = desc.status;
        if (status & 0x03) != 0x03 {
            if self.data_txq_enabled && self.mpdus_dropped < 16 {
                self.mpdus_dropped += 1;
                log_warn!(
                    "[IWL3] MPDU_DROP len={} st=0x{:04x} ch={}",
                    pkt.len(), status, desc._v3.channel
                );
            }
            return;
        }

        // Đọc RSSI từ desc v3 (energy_a, energy_b).
        let raw_a = desc._v3.energy_a as i16;
        let raw_b = desc._v3.energy_b as i16;
        let e = |raw: i16| -> i16 { if raw != 0 { -raw } else { -256 } };
        let mut rssi = e(raw_a).max(e(raw_b));
        if raw_a == 0 && raw_b == 0 {
            rssi = -60;
        }
        let desc_chan = desc._v3.channel;
        let gp2 = desc._v3.gp2_on_air_rise;
        if gp2 != 0 {
            self.last_rx_gp2 = gp2;
        }
        self.last_rssi_dbm = rssi as i8;
        self.last_rx_chan = if desc_chan != 0 { desc_chan } else { self.active_channel };

        let fc = u16::from_le_bytes([pkt[frame_off], pkt[frame_off + 1]]);
        let mtype = (fc >> 2) & 0x03;
        let msubtype = (fc >> 4) & 0x0F;
        if mtype == 0 && msubtype != 8 && msubtype != 5 {
            log_info!(
                "[IWL3] RX_MGMT fc=0x{:04x} st={} ch={} rssi={} mpdu_len={} pad={}",
                fc, msubtype, self.last_rx_chan, rssi as i8, mpdu_len,
                if desc.mac_flags2 & 0x20 != 0 { 2 } else { 0 }
            );
        }

        // Nếu PAD flag (mac_flags2 bit5 = 0x20), 2 byte pad nằm SAW header 802.11.
        let pad = if desc.mac_flags2 & 0x20 != 0 { 2 } else { 0 };
        let clean_len = mpdu_len.saturating_sub(pad);

                let dot11_full = &pkt[frame_off..frame_off + clean_len];
        if mtype == 0 && (msubtype == 8 || msubtype == 5) {
            self.record_bss_beacon_timing(dot11_full, gp2);
            if let Some(net) = parse_beacon_or_probe_resp(dot11_full, self.last_rx_chan, rssi as i8) {
                self.scan_queue_push(net);
            }
        }
    }

    /// Ghi nhận thông tin đồng bộ thời gian thực tế từ Beacon/ProbeResp (giống gen2).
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

    fn dump_fw_error_tables(&self) {
        // Dump bang loi firmware tu SRAM (giong iwx_nic_error / iwx_nic_umac_error
        // trong ref/iwx/if_iwx.c:8797-8839, 8890-8939). Con tro duoc trich xuat tu
        // goi ALIVE (lmac_err_tbl_ptr / umac_err_tbl_ptr) trong wait_for_alive().

        // UMAC: iwx_umac_error_event_table (if_iwx.c:8775)
        //   +0 valid, +4 error_id, +8 blink1, +12 blink2, +24 data1, +28 data2,
        //   +32 data3, +52 cmd_header
        if self.umac_err_tbl_ptr != 0 && self.umac_err_tbl_ptr >= 0x400000 {
            let ptr = self.umac_err_tbl_ptr;
            let valid = self.read_sram_u32_no_grab(ptr);
            let error_id = self.read_sram_u32_no_grab(ptr + 4);
            let blink1 = self.read_sram_u32_no_grab(ptr + 8);
            let blink2 = self.read_sram_u32_no_grab(ptr + 12);
            let data1 = self.read_sram_u32_no_grab(ptr + 24);
            let data2 = self.read_sram_u32_no_grab(ptr + 28);
            let data3 = self.read_sram_u32_no_grab(ptr + 32);
            let cmd_header = self.read_sram_u32_no_grab(ptr + 52);
            log_warn!(
                "[IWL3] UMAC bang loi @0x{:08X}: valid=0x{:08X} error_id=0x{:08X} blink1=0x{:08X} blink2=0x{:08X} data1=0x{:08X} data2=0x{:08X} data3=0x{:08X} cmd_header=0x{:08X}",
                ptr, valid, error_id, blink1, blink2, data1, data2, data3, cmd_header
            );
        } else if self.umac_err_tbl_ptr != 0 {
            log_info!(
                "[IWL3] UMAC bang loi ptr=0x{:08X} (khong hop le, bo qua)",
                self.umac_err_tbl_ptr
            );
        }

        // LMAC: iwx_error_event_table (if_iwx.c:8720)
        //   +0 valid, +4 error_id, +16 blink2, +28 data1, +32 data2, +36 data3,
        //   +116 last_cmd_id
        if self.lmac_err_tbl_ptr != 0 && self.lmac_err_tbl_ptr >= 0x400000 {
            let ptr = self.lmac_err_tbl_ptr;
            let valid = self.read_sram_u32_no_grab(ptr);
            let error_id = self.read_sram_u32_no_grab(ptr + 4);
            let blink2 = self.read_sram_u32_no_grab(ptr + 16);
            let data1 = self.read_sram_u32_no_grab(ptr + 28);
            let data2 = self.read_sram_u32_no_grab(ptr + 32);
            let data3 = self.read_sram_u32_no_grab(ptr + 36);
            let last_cmd_id = self.read_sram_u32_no_grab(ptr + 116);
            log_warn!(
                "[IWL3] LMAC bang loi @0x{:08X}: valid=0x{:08X} error_id=0x{:08X} blink2=0x{:08X} data1=0x{:08X} data2=0x{:08X} data3=0x{:08X} last_cmd_id=0x{:08X}",
                ptr, valid, error_id, blink2, data1, data2, data3, last_cmd_id
            );
        } else if self.lmac_err_tbl_ptr != 0 {
            log_info!(
                "[IWL3] LMAC bang loi ptr=0x{:08X} (khong hop le, bo qua)",
                self.lmac_err_tbl_ptr
            );
        }
    }

    /// Tự động khôi phục firmware khi phát hiện SW_ERR / firmware crash.
    /// Trước khi `prepare_station_context()` hoặc `start_scan()` thực hiện, nếu `fw_crashed == true`:
    ///   - Reset phần cứng (stop_master_and_reset), dọn sạch TX/RX ring, con trỏ wr_idx,
    ///     danh sách queue/STA/MAC/PHY/Binding context cũ.
    ///   - Chạy lại quy trình nạp bundled ucode + PNVM và khởi tạo runtime (giống lúc boot).
    /// Giới hạn 1 lần thử recovery cho mỗi vận hành kết nối/quét (theo `recovery_attempted`).
    /// Ghi log rõ qua log_warn!/log_info! khi bắt đầu và kết thúc recovery.
    fn recover_if_crashed(&mut self) -> Result<(), NetError> {
        if !self.fw_crashed {
            return Ok(());
        }
        if self.recovery_attempted {
            self.stage = IwlGen3BringupStage::FirmwareLoadFailed("firmware crash, đã thử recovery");
            return Err(NetError::Hardware(
                "firmware Gen 3 đã crash, đã thử recovery 1 lần",
            ));
        }
        self.recovery_attempted = true;

        log_warn!(
            "[IWL3] Bắt đầu recovery firmware sau SW_ERR / crash (fw_crashed=true)..."
        );

        // Đặt lại cờ crash trước khi thử boot lại (boot_ucode cũng đặt fw_crashed = false).
        self.fw_crashed = false;

        // Tìm firmware nhúng sẵn phù hợp với thiết bị này.
        let candidates = self.family.firmware_candidates_with_device(self.device_id);
        let mut last_err: Option<&'static str> = None;
        for &cand in candidates {
            if let Some((name, blob)) = lookup_bundled_firmware(&[cand]) {
                log_info!("[IWL3] recovery: thử boot bundled ucode: {}", name);
                match self.boot_ucode(blob) {
                    Ok(()) => {
                        self.loaded_fw_name = name;
                        self.stage = IwlGen3BringupStage::RuntimeReady;
                        log_info!("[IWL3] recovery firmware thành công: {}", name);
                        return Ok(());
                    }
                    Err(e) => {
                        last_err = Some(e);
                        log_warn!(
                            "[IWL3] recovery: boot bundled ucode thất bại: {} err={}",
                            name,
                            e
                        );
                    }
                }
            }
        }

        log_warn!(
            "[IWL3] recovery firmware thất bại: {}",
            last_err.unwrap_or("không tìm thấy firmware nhúng sẵn")
        );
        self.stage = IwlGen3BringupStage::FirmwareLoadFailed("recovery failed");
        Err(NetError::Hardware("không thể khôi phục firmware Gen 3"))
    }

    /// Xóa ngữ cảnh trạm cũ theo thứ tự ngược `iwx_deauth()` trong if_iwx.c:
    /// 1) SESSION_PROTECTION REMOVE, 2) SCD_QUEUE_CFG v3 REMOVE,
    /// 3) REMOVE_STA, 4) BINDING REMOVE, 5) MAC_CONTEXT REMOVE.
    /// Gửi best-effort (bỏ qua lỗi phản hồi), sau đó cờ trạng thái được reset.
    /// Xóa ngữ cảnh trạm theo trình tự `iwx_run_stop()` → `iwx_deauth()` trong if_iwx.c:
    /// 0) Nếu đang associated: MAC_CONTEXT MODIFY (sta.is_assoc = 0) trước khi gỡ STA/Binding
    ///    để tránh UMAC assert 0x20100232 trên BINDING REMOVE.
    /// 1) SESSION_PROTECTION REMOVE, 2) SCD_QUEUE_CFG v3 REMOVE,
    /// 3) REMOVE_STA, 4) BINDING REMOVE (lmac_id tính đúng theo phy_ctxt_band, group LONG),
    /// 5) MAC_CONTEXT REMOVE. Gửi best-effort, sau đó reset cờ trạng thái.
    fn stop_station_context(&mut self) {
        let id_and_color = self.mac_id | (self.mac_color << 8);
        let mut had_context = false;

        // 0) Disassociate trước khi gỡ STA/Binding (theo iwx_deauth(): hạ is_assoc = 0 qua
        //    MAC_CONTEXT MODIFY trước REMOVE_STA/BINDING để tránh UMAC assert 0x20100232).
        if self.mac_is_assoc && self.mac_ctxt_added {
            had_context = true;
            let new_band: u8 = if self.active_channel <= 14 { 1 } else { 0 };
            let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
            let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };
            let filter_flags: u32 = IWX_MAC_FILTER_ACCEPT_GRP
                | IWX_MAC_FILTER_DIS_DECRYPT
                | IWX_MAC_FILTER_DIS_GRP_DECRYPT;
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
                log_warn!("[IWL3] firmware crash sau MAC_CONTEXT MODIFY trong stop_station_context, dừng teardown");
                return;
            }
        }

        // 1) SESSION_PROTECTION REMOVE (Nhóm MAC_CONF, cmd 0x05).
        if self.session_prot_active {
            had_context = true;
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
                log_warn!("[IWL3] firmware crash sau SESSION_PROTECTION REMOVE, dừng teardown");
                return;
            }
        }

        // 2) SCD_QUEUE_CFG v3 REMOVE (12 byte operation/sta_mask/tid trong payload 36 byte).
        if self.data_txq_enabled {
            had_context = true;
            let mut rm = [0u8; 36];
            rm[0..4].copy_from_slice(&1u32.to_le_bytes()); // IWX_SCD_QUEUE_REMOVE
            rm[4..8].copy_from_slice(&(1u32 << self.sta_id).to_le_bytes());
            rm[8..12].copy_from_slice(&(IWX_MGMT_TID as u32).to_le_bytes());
            let _ = self.send_host_cmd_sync(
                MVM_CMD_SCD_QUEUE_CFG_V3,
                MVM_GROUP_DATA_PATH,
                &rm,
                60,
            );
            self.data_txq_enabled = false;
            if self.fw_crashed {
                log_warn!("[IWL3] firmware crash sau SCD_QUEUE_CFG REMOVE, dừng teardown");
                return;
            }
        }

        // 3) REMOVE_STA (4 byte: sta_id + 3 byte reserve).
        if self.ap_sta_added {
            had_context = true;
            let rm_sta: [u8; 4] = [self.sta_id, 0, 0, 0];
            let _ = self.send_host_cmd_sync(MVM_CMD_REMOVE_STA, MVM_GROUP_LEGACY, &rm_sta, 60);
            self.ap_sta_added = false;
            if self.fw_crashed {
                log_warn!("[IWL3] firmware crash sau REMOVE_STA, dừng teardown");
                return;
            }
        }

        // 4) BINDING REMOVE (id_and_color = 0, action = REMOVE).
        //    Tính đúng lmac_id theo phy_ctxt_band và gửi qua MVM_GROUP_LONG (đồng bộ với lúc ADD).
        if self.binding_added {
            had_context = true;
            let lmac_id: u32 = if self.phy_ctxt_band == 1
                || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
            {
                0
            } else {
                1
            };
            let cmd = IwxBindingCmd {
                id_and_color: 0,
                action: IWX_FW_CTXT_ACTION_REMOVE,
                macs: [id_and_color, IWX_FW_CTXT_INVALID, IWX_FW_CTXT_INVALID],
                phy: 0,
                lmac_id,
            };
            let _ = self.send_packed_cmd(MVM_CMD_BINDING_CMD, MVM_GROUP_LONG, &cmd, 60);
            self.binding_added = false;
            if self.fw_crashed {
                log_warn!("[IWL3] firmware crash sau BINDING REMOVE, dừng teardown");
                return;
            }
        }

        // 5) MAC_CONTEXT REMOVE (toàn bộ payload 148 byte = 0 sau id_and_color/action).
        if self.mac_ctxt_added {
            had_context = true;
            let mut rm_mac = [0u8; 148];
            rm_mac[0..4].copy_from_slice(&id_and_color.to_le_bytes());
            rm_mac[4..8].copy_from_slice(&IWX_FW_CTXT_ACTION_REMOVE.to_le_bytes());
            let _ = self.send_host_cmd_sync(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &rm_mac, 60);
            self.mac_ctxt_added = false;
            if self.fw_crashed {
                log_warn!("[IWL3] firmware crash sau MAC_CONTEXT REMOVE, dừng teardown");
                return;
            }
        }

        self.mac_is_assoc = false;
        if had_context {
            log_info!("[IWL3] Ngữ cảnh trạm cũ đã xóa (best-effort)");
        }
    }

    /// Đặt kênh radio: đối chiếu `iwx_phy_ctxt_update()` trong if_iwx.c.
    /// - Nếu PHY_CONTEXT id=0 đã thêm và đổi băng tần (có IWL_CAPA_BINDING_CDB_SUPPORT):
    ///   gửi PHY_CONTEXT REMOVE (kênh cũ) rồi ADD (kênh mới).
    /// - Ngược lại: gửi PHY_CONTEXT MODIFY (đã thêm) hoặc ADD (chưa thêm).
    /// Nếu `rlc_ver == 2`, gửi thêm RLC_CONFIG_CMD. Cập nhật `active_channel`/`phy_ctxt_band`.
    fn program_radio_channel(&mut self, channel: u8) -> Result<(), NetError> {
        let new_band: u8 = if channel <= 14 { 1 } else { 0 };
        let lmac_id: u32 = if new_band == 1
            || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
        {
            0
        } else {
            1
        };

        // Đổi băng tần + BINDING_CDB_SUPPORT: xóa PHY_CONTEXT cũ trước khi ADD mới.
        if self.phy_ctxt_added && new_band != self.phy_ctxt_band
            && self.capa_flags[1] & (1u32 << (IWL_CAPA_BINDING_CDB_SUPPORT - 32)) != 0
        {
            self.send_phy_ctxt_gen3(self.active_channel, IWX_FW_CTXT_ACTION_REMOVE)
                .map_err(|e| NetError::Hardware(e))?;
        }

        let action = if self.phy_ctxt_added {
            IWX_FW_CTXT_ACTION_MODIFY
        } else {
            IWX_FW_CTXT_ACTION_ADD
        };
        self.send_phy_ctxt_gen3(channel, action)
            .map_err(|e| NetError::Hardware(e))?;

        if self.rlc_ver == 2 {
            self.send_rlc_config_gen3(0).map_err(|e| NetError::Hardware(e))?;
        }

        self.active_channel = channel;
        self.phy_ctxt_band = new_band;
        log_info!(
            "[IWL3] program_radio_channel ch={} band={} lmac={} action={}",
            channel,
            new_band,
            lmac_id,
            action
        );
        Ok(())
    }

    /// Định dạng `rate_n_flags` theo TX_CMD (iwx_tx_fill_cmd trong if_iwx.c):
    /// Ant A (bit 14), rate index 0 — OFDM 6 Mbps cho Data unicast, CCK 1 Mbps trên
    /// 2.4 GHz cho khung quản lý/multicast (tx_rate_n_flags_ver >= 2). KHÔNG dùng index 6.
    fn tx_rate_n_flags(&self, dot11_frame: &[u8]) -> u32 {
        let ant_msk: u32 = IWX_RATE_MCS_ANT_A_MSK; // Ant A, rate index 0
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
            _ => ant_msk | IWX_RATE_MCS_LEGACY_OFDM_MSK, // OFDM 6 Mbps, rate index 0
        }
    }


    fn send_packed_cmd<T>(
        &mut self,
        cmd_id: u8,
        group_id: u8,
        cmd: &T,
        wait_ms: u32,
    ) -> bool {
        unsafe {
            let bytes = core::slice::from_raw_parts(
                cmd as *const T as *const u8,
                core::mem::size_of::<T>(),
            );
            self.send_host_cmd_sync(cmd_id, group_id, bytes, wait_ms)
        }
    }
}

// ---------------------------------------------------------------------------
// Thanh regi MMIO Gen 3 (r32/w32/set_bit/clear_bit) — dùng trực tiếp BAR0 đã map
// ---------------------------------------------------------------------------

impl IwlWifiGen3Card {
    pub(crate) fn grab_nic_access(&self) -> bool {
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
            "[IWL3] grab_nic_access fail gp=0x{:08x} cfg=0x{:08x} int=0x{:08x}",
            self.r32(CSR_GP_CNTRL),
            self.r32(CSR_HW_IF_CONFIG_REG),
            self.r32(CSR_INT),
        );
        false
    }

    pub(crate) fn release_nic_access(&self) {
        self.clear_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
    }

    /// Nạp firmware Gen 3 từ VFS (blob gốc vào `fw_raw` staging, rồi `boot_ucode` parse TLV,
    /// xây context_info/IML/PNVM, kích CPU và chờ ALIVE+INIT_COMPLETE).
    pub fn load_and_boot_from_vfs(
        &mut self,
        vfs: &mut crate::vfs::Vfs,
    ) -> Result<&'static str, &'static str> {
        if self.stage == IwlGen3BringupStage::RuntimeReady {
            return Ok(self.loaded_fw_name);
        }
        let gp_cntrl = self.r32(CSR_GP_CNTRL);
        self.rf_kill_blocked = (gp_cntrl & CSR_GP_CNTRL_HW_RF_KILL_SW) == 0;
        if self.rf_kill_blocked {
            self.stage = IwlGen3BringupStage::RfKillBlocked;
            return Err("Công tắc phần cứng RF-Kill đang khóa Wi-Fi.");
        }

        let candidates = self.family.firmware_candidates_with_device(self.device_id);
        if !self.bundled_attempted {
            let mut last_boot_err_local: Option<&'static str> = None;
            for &cand in candidates {
                let Some((bundled_name, bundled_blob)) = lookup_bundled_firmware(&[cand]) else {
                    continue;
                };
                log_info!("[IWL3] thử boot bundled ucode: {}", bundled_name);
                match self.boot_ucode(bundled_blob) {
                    Ok(()) => {
                        self.loaded_fw_name = bundled_name;
                        return Ok(bundled_name);
                    }
                    Err(err) => {
                        last_boot_err_local = Some(err);
                        self.last_boot_err = Some(err);
                        log_warn!("[IWL3] boot bundled ucode thất bại: {} err={}", bundled_name, err);
                    }
                }
            }
            self.bundled_attempted = true;
            self.last_boot_err = last_boot_err_local;
        }

        if self.fw_raw_virt == 0 {
            return Err(
                self.last_boot_err
                    .unwrap_or("Tất cả firmware Gen 3 đều thất bại."),
            );
        }
        let (loaded_len, matched_idx) = {
            let staging = unsafe {
                core::slice::from_raw_parts_mut(self.fw_raw_virt as *mut u8, self.fw_raw_len)
            };
            load_first_matching_firmware(vfs, candidates, staging)
                .map_err(|e| match e {
                    FirmwareError::NotFound => {
                        "Chưa tìm thấy tệp firmware .ucode cho Gen 3 trong /firmware/wifi."
                    }
                    FirmwareError::EmptyFile => "Tệp firmware Gen 3 bị rỗng.",
                    _ => "Lỗi đọc firmware Gen 3 từ VFS.",
                })?
        };

        let fw_blob =
            unsafe { core::slice::from_raw_parts(self.fw_raw_virt as *const u8, loaded_len) };
        match self.boot_ucode(fw_blob) {
            Ok(()) => {
                let name = candidates.get(matched_idx).copied().unwrap_or("gen3-fw");
                self.loaded_fw_name = name;
                Ok(name)
            }
            Err(err) => {
                self.last_boot_err = Some(err);
                Err(err)
            }
        }
    }

    #[inline]


    /// Mặt nạ địa chỉ PRPH: 24-bit (0x00FF_FFFF) cho Gen 3 (AX210/AX211/22560+).
    fn prph_mask(&self) -> u32 {
        0x00FF_FFFF
    }

    /// Offset PRPH của UMAC (0x0030_0000) cố định cho Gen 3, không cần nhánh.
    fn umac_prph_offset(&self) -> u32 {
        0x0030_0000
    }

    /// Pre-fill `rfh_free_bd` RAM với RX buffer. Gen 3: entry là `iwx_rx_transfer_desc`
    /// (16 byte: rbid + addr) theo `iwx_update_rx_desc()` trong if_iwx.c — rbid là chỉ số
    /// buffer (tag duy nhất), firmware dùng rbid để trỏ tới buffer thay vì chỉ số ring.
    pub(crate) fn prefill_rfh_free_bd(&mut self) {
        let n = RFH_RX_BUF_COUNT & !7;
        for i in 0..RFH_RX_BUF_COUNT {
            let buf_phys = self.rx_buf_base_phys + (i as u64) * RFH_RX_BUF_SIZE as u64;
            let desc_virt = self.v(self.rfh_free_bd_phys) as *mut IwxRxTransferDesc;
            unsafe {
                write_volatile(
                    desc_virt.add(i),
                    IwxRxTransferDesc {
                        rbid: i as u16,
                        reserved: [0; 3],
                        addr: buf_phys,
                    },
                );
            }
        }
        fence(Ordering::SeqCst);
        self.rx_write_posted = n as u16;
    }


    pub(crate) fn read_prph_no_grab(&self, addr: u32) -> u32 {
        self.w32(HBUS_TARG_PRPH_RADDR, (addr & self.prph_mask()) | (3 << 24));
        fence(Ordering::SeqCst);
        self.r32(HBUS_TARG_PRPH_RDAT)
    }

    fn write_prph_no_grab(&self, addr: u32, val: u32) {
        self.w32(HBUS_TARG_PRPH_WADDR, (addr & self.prph_mask()) | (3 << 24));
        fence(Ordering::SeqCst);
        self.w32(HBUS_TARG_PRPH_WDAT, val);
    }

    pub(crate) fn read_umac_prph_no_grab(&self, addr: u32) -> u32 {
        self.read_prph_no_grab(addr + self.umac_prph_offset())
    }

    pub(crate) fn write_umac_prph_no_grab(&self, addr: u32, val: u32) {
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
            log_warn!("[IWL3] write_targ_wrptr: grab_nic_access thất bại, ghi MMIO trực tiếp");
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

    /// Cấp phát `count` trang DMA liên tục, lặp lại nếu vùng trả về nằm dưới 1 MiB
    /// (< 0x0010_0000, đe dọa vùng EBDA `0x9E000`/`0x9F000`) — chỉ dùng cho các vùng
    /// DMA Gen 3 (AX210+). Các trang dưới 1 MiB bị bỏ qua (bỏ lỡ) để tránh ghi vào EBDA.
    fn alloc_dma_pages_above_1m(&mut self, count: usize, phys_offset: u64) -> Option<(u64, u64)> {
        const MIN_PHYS: u64 = 0x0010_0000; // 1 MiB
        const MAX_TRIES: usize = 256;
        for _ in 0..MAX_TRIES {
            if let Some((p, v)) = self.alloc_dma_pages(count, phys_offset) {
                if p >= MIN_PHYS {
                    return Some((p, v));
                }
                // Vùng dưới 1 MiB: bỏ qua (bỏ lỡ), tiếp tục cấp phát lần tiếp theo.
            } else {
                break;
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Trait WifiPhy cho Gen 3 (các phương thức public, gọi được từ network.rs / mod.rs)
// ---------------------------------------------------------------------------


// ---------------------------------------------------------------------------
// Trait WifiPhy cho Gen 3 (cac phuong thuc public, goi duoc tu network.rs / mod.rs)
// ---------------------------------------------------------------------------

impl WifiPhy for IwlWifiGen3Card {
    fn driver_name(&self) -> &'static str {
        self.family.label()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn needs_firmware(&self) -> bool {
        self.stage != IwlGen3BringupStage::RuntimeReady
    }

    fn firmware_candidates(&self) -> &'static [&'static str] {
        self.family.firmware_candidates()
    }

    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        self.boot_ucode(image).map_err(NetError::Hardware)
    }

    fn start_scan(&mut self) -> Result<(), NetError> {
        // Mỗi lần quét mới: reset cờ recovery để có thể thử lại nếu firmware crash.
        self.recovery_attempted = false;
        self.recover_if_crashed()?;
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 3 chưa khởi động (ALIVE)."));
        }
        // Xóa kết quả quét cũ.
        self.scan_q_head = 0;
        self.scan_q_tail = 0;
        self.scan_q_count = 0;
        for net in &mut self.scan_results {
            *net = ScannedNetwork::EMPTY;
        }

        // Xây dựng SCAN_REQ_UMAC v14/v15 (1940 byte) trong buffer static — TUYỆT ĐỐI KHÔNG trên stack.
        let mut buf = SCAN_REQ_UMAC_BUF.lock();
        for b in buf.iter_mut() {
            *b = 0;
        }
        let cmd: &mut IwlScanReqUmacV15 = unsafe { &mut *(buf.as_mut_ptr() as *mut IwlScanReqUmacV15) };

        // uid = 0, ooc_priority = IWX_SCAN_PRIORITY_EXT_6 (6)
        cmd.uid = 0;
        cmd.ooc_priority = 6;

        // --- Scan general params (v10) ---
        let gp = &mut cmd.scan_params.general_params;
        // flags: FORCE_PASSIVE(0x800) | PASS_ALL(0x2) | NTFY_ITER_COMPLETE(0x4) | ADAPTIVE_DWELL(0x80)
        gp.flags = 0x0886;
        gp.reserved = 0;
        gp.scan_start_mac_id = 0;
        gp.active_dwell = [10, 10];
        gp.adwell_default_2g = 2;
        gp.adwell_default_5g = 8;
        gp.adwell_default_social_chn = 10;
        gp.reserved1 = 0;
        gp.adwell_max_budget = 300;
        gp.max_out_of_time = [0, 0];
        gp.suspend_time = [0, 0];
        gp.scan_priority = 6;
        gp.passive_dwell = [110, 110];
        gp.num_of_fragments = [0, 0];

        // --- Channel params (v6) ---
        let cp = &mut cmd.scan_params.channel_params;
        cp.flags = 0x20; // ENABLE_CHAN_ORDER
        cp.count = 13; // kênh 1..=13, 2.4 GHz
        cp.n_aps_override = [10, 2];
        for i in 0..13usize {
            cp.channel_config[i].flags = 0;
            cp.channel_config[i].channel_num = (i + 1) as u8;
            cp.channel_config[i].band = 1; // IWX_PHY_BAND_24 = 1 (2.4 GHz)
            cp.channel_config[i].iter_count = 1;
            cp.channel_config[i].iter_interval = 0;
        }

        // --- Periodic params (v1) ---
        let pp = &mut cmd.scan_params.periodic_params;
        pp.schedule[0].interval = 0;
        pp.schedule[0].iter_count = 1;
        pp.schedule[0].reserved = 0;
        pp.schedule[1].interval = 0;
        pp.schedule[1].iter_count = 0;
        pp.schedule[1].reserved = 0;
        pp.delay = 0;
        pp._reserved = 0;

        // --- Probe params (v4) ---
        let pr = &mut cmd.scan_params.probe_params;
        // preq.mac_header: offset=0, len=26
        pr.preq.mac_header.offset = 0;
        pr.preq.mac_header.len = 26;
        // preq.band_data[0]: offset=26 (len gán lại = 10 bên dưới)
        pr.preq.band_data[0].offset = 26;
        // preq.band_data[1]: offset=34 (len gán lại = 10 bên dưới)
        pr.preq.band_data[1].offset = 34;
        // preq.band_data[2]: offset=0, len=0
        pr.preq.band_data[2].offset = 0;
        pr.preq.band_data[2].len = 0;
        // preq.common_data: offset=0, len=0
        pr.preq.common_data.offset = 0;
        pr.preq.common_data.len = 0;
        // preq.buf: Probe Request frame (MAC source được firmware dien vao)
        let pb = &mut pr.preq.buf;
    	pb[0] = 0x40; // frame control: subtype = Probe Request
        pb[1] = 0x00;
        pb[2] = 0x00; pb[3] = 0x00; // duration
        pb[4..10].copy_from_slice(&[0xFF; 6]); // DA broadcast
        pb[10..16].copy_from_slice(&self.mac); // SA
        pb[16..22].copy_from_slice(&[0xFF; 6]); // BSSID broadcast
        pb[22] = 0x00; pb[23] = 0x00; // sequence control
        pb[24] = 0x00; // SSID IE id = 0
        pb[25] = 0x00; // SSID IE len = 0
        let rates_2g: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 0x24, 0x30, 0x48, 0x6c];
        // band_data[0]: offset=26, len=10 (SSID IE + Supported Rates IE)
        pr.preq.band_data[0].offset = 26;
        pr.preq.band_data[0].len = 10;
        pb[26] = 0x01; // Supported Rates IE id
        pb[27] = 0x08; // len
        pb[28..36].copy_from_slice(&rates_2g);
        let rates_5g: [u8; 8] = [0x8c, 0x98, 0xd0, 0xe0, 0x30, 0x48, 0x60, 0x6c];
        // band_data[1]: offset=36, len=10 (Supported Rates IE 5G)
        pr.preq.band_data[1].offset = 36;
        pr.preq.band_data[1].len = 10;
        pb[36] = 0x01; // Supported Rates IE id
        pb[37] = 0x08; // len
        pb[38..46].copy_from_slice(&rates_5g);
        // short_ssid_num, bssid_num, _reserved, direct_scan, short_ssid, bssid_array deuoc zero o tren

        let total = core::mem::size_of::<IwlScanReqUmacV15>();
        assert!(total == 1940, "SCAN_REQ_UMAC v14/v15 phai la 1940 byte, nhan {} byte", total);

        // Tom tắt bang offset/size tung phan tu
        log_info!(
            "[IWL3] SCAN_REQ_UMAC layout: uid=4 ooc_priority=4 scan_params=1932 \
             (general_params_v10=36 channel_params_v6=540 periodic_params_v1=12 probe_params_v4=1344) \
             total={} byte",
            total
        );

        let payload =
            unsafe { core::slice::from_raw_parts(cmd as *const IwlScanReqUmacV15 as *const u8, total) };
        let ok = self.send_host_cmd_sync_ver(
            MVM_CMD_SCAN_REQ_UMAC,
            MVM_GROUP_LONG,
            0, // version = 0 (khớp iwx_umac_scan_v14 trong if_iwx.c:6747)
            payload,
            300,
        );
        if ok {
            self.umac_scan_active = true;
            self.umac_scan_supported = true;
            log_info!(
                "[IWL3] SCAN_REQ_UMAC ok=1 ver=0 chans=13 size={}",
                total
            );
            Ok(())
        } else {
            self.umac_scan_supported = false;
            self.umac_scan_active = false;
            Err(NetError::Hardware("UMAC scan không được hỗ trợ."))
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        // Chỉ nhận gói khi firmware chưa crash và đã sẵn sàng runtime.
        if self.fw_crashed || self.stage != IwlGen3BringupStage::RuntimeReady {
            return None;
        }

        // Kiểm tra firmware crash qua CSR_INT.
        let csr_int = self.r32(CSR_INT);
        if csr_int != u32::MAX
            && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
        {
            self.fw_crashed = true;
            self.w32(CSR_INT, csr_int);
            if self.grab_nic_access() {
                self.dump_fw_error_tables();
                self.release_nic_access();
            }
            return None;
        }

        // Ack ngắt nếu có.
        if csr_int != 0 && csr_int != u32::MAX {
            self.w32(CSR_INT, csr_int);
            if (csr_int & CSR_INT_BIT_FH_RX) != 0 {
                self.w32(CSR_FH_INT_STATUS, u32::MAX);
            }
        }

        // rút tối đa 32 gói từ vòng RX, gọi handle_common_notif và
        // buffer_or_scan_rx_mpdu_during_cmd để parse Beacon/ProbeResp.
        for _ in 0..32 {
            let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() else {
                break;
            };
            if total_bytes < 8 {
                continue;
            }
            let pkt =
                unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
            self.handle_common_notif(pkt);
            self.buffer_or_scan_rx_mpdu_during_cmd(pkt);
        }

        self.scan_queue_pop()
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 3 bi loi"));
        }
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 3 chua khoi dong (ALIVE)."));
        }
        self.program_radio_channel(channel)
    }

    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 3 bi loi"));
        }
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::LinkDown);
        }
        if !self.data_txq_enabled {
            return Err(NetError::LinkDown);
        }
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
        let pad = (4 - (hdrlen & 3)) & 3;
        let body_len = dot11_frame.len() - hdrlen;
        let total_len = 32 + hdrlen + pad + body_len; // cmd_hdr(4) + tx_cmd(28) + 802.11 frame
        if total_len > 2048 {
            return Err(NetError::InvalidFrame);
        }

        let idx = self.data_tx_write_idx as usize;
        let tx_buf_virt = self.tx_buf_virt + (idx % GEN3_TX_BUF_SLOTS) as u64 * 2048;
        let tx_buf_phys = self.tx_buf_phys + (idx % GEN3_TX_BUF_SLOTS) as u64 * 2048;

        let rate_n_flags = self.tx_rate_n_flags(dot11_frame);
        let offload_assist_u32: u32 = if pad > 0 { IWX_TX_CMD_OFFLD_PAD } else { 0 };
        let hdr0 = MVM_CMD_TX as u8;
        let hdr1 = 0u8;
        let hdr2 = idx as u8;
        let hdr3 = self.data_tx_qid as u8;
        let tx_len: u16 = dot11_frame.len() as u16;
        let is_mgmt = (dot11_frame[0] & 0x0C) == 0x00;
        let is_data = (dot11_frame[0] & 0x0C) == 0x08;
        let is_broadcast = dot11_frame.len() >= 10 && (dot11_frame[4] & 0x01) != 0;
        let is_eapol = is_data
            && (dot11_frame[1] & 0x40) == 0
            && dot11_frame.len() >= hdrlen + 8
            && dot11_frame[hdrlen + 6] == 0x88
            && dot11_frame[hdrlen + 7] == 0x8E;
        // uses_hw_ccmp() == false (mã hóa mềm) → LUÔN bật ENCRYPT_DIS cho mọi khung.
        // CMD_RATE cho Mgmt/EAPOL/Broadcast (firmware dùng rate_n_flags cố định).
        // Data unicast sau khi đã mac_is_assoc: giữ CMD_RATE vì chưa gửi TLC_MNG_CONFIG_CMD
        // (bảng rate scaling chưa khởi tạo). Nếu sau này gửi TLC_MNG_CONFIG, có thể bỏ
        // CMD_RATE cho Data unicast để firmware tự điều chỉnh tốc độ.
        // HIGH_PRI cho Mgmt/EAPOL.
        let tx_flags: u32 = IWX_TX_FLAGS_ENCRYPT_DIS
            | if is_mgmt || is_eapol || is_broadcast {
                IWX_TX_FLAGS_CMD_RATE
            } else if self.mac_is_assoc {
                IWX_TX_FLAGS_CMD_RATE
            } else {
                IWX_TX_FLAGS_CMD_RATE
            }
            | if is_mgmt || is_eapol {
                IWX_TX_FLAGS_HIGH_PRI
            } else {
                0
            };
        let tx_offload: u32 = offload_assist_u32;
        let tx_rate: u32 = rate_n_flags;

        unsafe {
            let hdr = tx_buf_virt as *mut u8;
            // cmd_hdr (4 byte)
            write_volatile(hdr, hdr0);
            write_volatile(hdr.add(1), hdr1);
            write_volatile(hdr.add(2), hdr2);
            write_volatile(hdr.add(3), hdr3);
            // tx_cmd len (2 byte LE)
            write_volatile(hdr.add(4) as *mut u16, tx_len);
            // tx_cmd flags (2 byte LE)
            write_volatile(hdr.add(6) as *mut u16, tx_flags as u16);
            // tx_cmd offload_assist (4 byte LE)
            write_volatile(hdr.add(8) as *mut u32, tx_offload);
            // tx_cmd dram_info (8 byte zero)
            write_volatile(hdr.add(12) as *mut u32, 0u32);
            write_volatile(hdr.add(16) as *mut u16, 0u16);
            write_volatile(hdr.add(18) as *mut u16, 0u16);
            // tx_cmd rate_n_flags (4 byte LE)
            write_volatile(hdr.add(20) as *mut u32, tx_rate);
            // tx_cmd reserved[8] (8 byte zero)
            for i in 0..8 {
                write_volatile(hdr.add(24).add(i), 0u8);
            }
        }
        let num_tbs: u16 = if body_len > 0 { 3 } else { 2 };
        let tb1_len = (32usize - IWX_FIRST_TB_SIZE) + hdrlen + pad;
        // 802.11 frame tai offset 32: header, roi pad, roi body.
        unsafe {
            let frame_ptr = (tx_buf_virt as *mut u8).add(32);
            copy_nonoverlapping(dot11_frame.as_ptr(), frame_ptr, hdrlen);
            if pad > 0 {
                write_bytes(frame_ptr.add(hdrlen), 0, pad);
            }
            if body_len > 0 {
                copy_nonoverlapping(dot11_frame.as_ptr().add(hdrlen), frame_ptr.add(hdrlen + pad), body_len);
            }
            // Ghi TFD Gen 2 day du vao vong data queue.
            let tfd_virt = self.tfd_data_virt
                + (idx % TFD_DATA_QUEUE_COUNT) as u64 * TFD_GEN2_SIZE as u64;
            let tfd_ptr = tfd_virt as *mut IwlTfdGen2;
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
                    addr: tx_buf_phys + 32u64 + hdrlen as u64 + pad as u64,
                };
            }
            write_volatile(tfd_ptr, tfd);
        }

        // BC_TBL entry: byte count = dot11_frame.len() (don vi byte), chunk o bit [14:15].
        let filled_tfd_size = 2usize + num_tbs as usize * 10;
        let num_fetch_chunks = (filled_tfd_size + 63) / 64 - 1;
        let bc_entry: u16 = (dot11_frame.len() as u16) | ((num_fetch_chunks as u16) << 14);
        let bc_tbl_virt = self.bc_tbl_virt + (idx % 256) as u64 * 2;
        unsafe {
            write_volatile(bc_tbl_virt as *mut u16, bc_entry);
        }

        // Ghi TFD write pointer (doorbell): tang chi so truoc khi rung doorbell.
        self.data_tx_write_idx = self.data_tx_write_idx.wrapping_add(1);
        self.write_targ_wrptr(self.data_tx_qid as usize, self.data_tx_write_idx as u32);
        Ok(())
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 3 bị lỗi"));
        }
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::WouldBlock);
        }
        // Kiểm tra và ack CSR_INT (giống poll_scanned_network trong if_iwx.c):
        // đọc SW_ERR/HW_ERR TRƯỚC khi ack, rồi dump bảng lỗi firmware.
        let csr_int = self.r32(CSR_INT);
        if csr_int != u32::MAX && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0 {
            self.fw_crashed = true;
            log_warn!("[IWL3] RX lỗi CSR_INT=0x{:08x} fw_crashed=true", csr_int);
            if csr_int != 0 {
                self.w32(CSR_INT, csr_int);
                if (csr_int & CSR_INT_BIT_FH_RX) != 0 {
                    self.w32(CSR_FH_INT_STATUS, u32::MAX);
                }
            }
            if self.grab_nic_access() {
                self.dump_fw_error_tables();
                self.release_nic_access();
            }
            return Err(NetError::Hardware("Firmware Gen 3 bị lỗi"));
        }
        if csr_int != 0 && csr_int != u32::MAX {
            self.w32(CSR_INT, csr_int); // ack các bit ngắt đã đọc
            if (csr_int & CSR_INT_BIT_FH_RX) != 0 {
                self.w32(CSR_FH_INT_STATUS, u32::MAX);
            }
        }

        // Trả các khung đã buffer trong pending_rx (ví dụ EAPOL Msg 1/4 đến trong lúc
        // on_associated() đang chạy) trước khi đọc vòng RX phần cứng — tránh rớt khung.
        while self.pending_rx_count > 0 {
            let slot = self.pending_rx_head as usize % GEN3_PENDING_RX_SLOTS;
            let saved_len = self.pending_rx_lens[slot] as usize;
            self.pending_rx_head = ((slot + 1) % GEN3_PENDING_RX_SLOTS) as u8;
            self.pending_rx_count -= 1;
            if self.pending_rx_virt != 0 && saved_len >= 10 && saved_len <= buf.len() {
                let src_ptr =
                    (self.pending_rx_virt + (slot * GEN3_PENDING_RX_SLOT_SIZE) as u64)
                        as *const u8;
                buf[..saved_len].copy_from_slice(unsafe {
                    core::slice::from_raw_parts(src_ptr, saved_len)
                });
                return Ok(saved_len);
            }
        }

        for _ in 0..32 {
            let (pkt_virt, dot11_len) = match self.pop_next_rx_packet() {
                Some(p) => p,
                None => return Err(NetError::WouldBlock),
            };
            if dot11_len < 8 + RX_MPDU_DESC_V3_SIZE {
                continue;
            }
            let pkt =
                unsafe { core::slice::from_raw_parts(pkt_virt as *const u8, dot11_len) };
            self.handle_common_notif(pkt);

            // MVM_REPLY_TX (0x1C): giải phóng chỗ TFD trong vòng data TX, kiểm tra status.
            if pkt[4] == MVM_REPLY_TX
                && pkt[5] != MVM_GROUP_LONG
                && (pkt[7] & 0x7F) == self.data_tx_qid as u8
            {
                self.data_tx_cons_idx = pkt[6].wrapping_add(1);
                // Kiểm tra TX status (byte 48-49 của gói TX_RESP theo gen2): 0x01=thành công, 0x02=thành công sau retry, khác = lỗi.
                if pkt.len() >= 50 {
                    let tx_status = u16::from_le_bytes([pkt[48], pkt[49]]) & 0xFF;
                    if tx_status != 0x01 && tx_status != 0x02 {
                        self.tx_ack_fail_count = self.tx_ack_fail_count.saturating_add(1);
                        if self.tx_ack_fail_count < 16 {
                            log_warn!(
                                "[IWL3] TX_ACK_FAIL idx={} status=0x{:02x} qid={}",
                                pkt[6],
                                tx_status,
                                pkt[7] & 0x7F
                            );
                        }
                    }
                }
                continue;
            }
            // MVM_NOTIF_MISSED_BEACONS (0xA2): firmware báo miss beacon, có thể dẫn đến
            // AP gửi Deauth/Disassoc reason=8. Ghi chẩn đoán với giới hạn tần suất.
            if pkt[4] == MVM_NOTIF_MISSED_BEACONS {
                self.beacon_miss_count = self.beacon_miss_count.saturating_add(1);
                if self.beacon_miss_count < 16 {
                    log_warn!(
                        "[IWL3] MISSED_BEACONS count={} (co the gay Deauth reason=8)",
                        self.beacon_miss_count
                    );
                }
                continue;
            }
            // Chỉ xử lý RX_MPDU (0xC1, group 0).
            if pkt[4] != MVM_REPLY_RX_MPDU || pkt[5] != 0 {
                continue;
            }
            // Đọc struct iwx_rx_mpdu_desc (v3) từ &pkt[8..] bằng read_unaligned.
            let desc: IwxRxMpduDesc =
                unsafe { read_unaligned(pkt[8..].as_ptr() as *const IwxRxMpduDesc) };
            let frame_off: usize = 8 + RX_MPDU_DESC_V3_SIZE;
            let mpdu_len = desc.mpdu_len as usize;
            if (desc.status & 0x03) != 0x03
                || mpdu_len < 10
                || frame_off + mpdu_len > dot11_len
            {
                continue;
            }
            let frame = &pkt[frame_off..frame_off + mpdu_len];
            let fc = u16::from_le_bytes([frame[0], frame[1]]);
            let mtype = (fc >> 2) & 0x03;
            let msubtype = (fc >> 4) & 0x0F;
            // Bỏ qua Beacon trong đường dẫn nhận dữ liệu (MLME chờ Auth/Assoc/EAPOL/Data);
            // Beacon vẫn được xử lý quét qua buffer_or_scan_rx_mpdu_during_cmd().
            if mtype == 0 && msubtype == 8 {
                continue;
            }
            let pad = if desc.mac_flags2 & 0x20 != 0 { 2 } else { 0 };
            let clean_len = mpdu_len.saturating_sub(pad);
            if buf.len() < clean_len {
                return Err(NetError::InvalidFrame);
            }
            if pad != 0 {
                // 2 byte PAD nằm SAU MAC header: copy header rồi body (bo qua 2 byte pad).
                let hdrlen = dot11_hdrlen(frame);
                if hdrlen + 2 > mpdu_len {
                    continue;
                }
                buf[..hdrlen].copy_from_slice(&frame[..hdrlen]);
                buf[hdrlen..clean_len].copy_from_slice(&frame[hdrlen + 2..mpdu_len]);
            } else {
                buf[..clean_len].copy_from_slice(&frame[..mpdu_len]);
            }

            // Log chẩn đoán khung quản lý không phải Beacon/ProbeResp (Disassoc/Deauth/Action).
            // buf[..clean_len] đã được bóc sạch 2 byte PAD (nếu có), nên đọc DA/SA/extra từ buf.
            if mtype == 0 && msubtype != 8 && msubtype != 5 {
                self.rx_mgmt_count = self.rx_mgmt_count.saturating_add(1);
                if clean_len < 24 {
                    continue;
                }
                let da = &buf[4..10];
                let sa = &buf[10..16];
                let is_broadcast = da == &[0xFFu8; 6];
                let is_to_self = da == self.mac;
                if (msubtype == 10 || msubtype == 12 || msubtype == 13) && self.rx_mgmt_count < 32 {
                    let mut extra: u32 = 0;
                    if (msubtype == 10 || msubtype == 12) && clean_len >= 26 {
                        // Reason code nằm ở 2 byte sau header 24 byte (trong buf đã bóc PAD).
                        extra = u16::from_le_bytes([buf[24], buf[25]]) as u32;
                    } else if msubtype == 13 && clean_len >= 25 {
                        // Category là byte đầu của body khung Action (trong buf đã bóc PAD).
                        extra = buf[24] as u32;
                    }
                    log_info!(
                        "[IWL3] RX_MGMT st={} da={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} sa={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} len={} extra={}",
                        msubtype,
                        da[0], da[1], da[2], da[3], da[4], da[5],
                        sa[0], sa[1], sa[2], sa[3], sa[4], sa[5],
                        clean_len,
                        extra
                    );
                }
                // Bỏ qua (không trả về MLME) nếu DA không phải self.mac và không phải broadcast
                // — tránh bị nhiễu bởi khung Disassoc/Deauth của thiết bị khác trên cùng kênh.
                if !is_to_self && !is_broadcast {
                    continue;
                }
            }

            return Ok(clean_len);
        }
        Err(NetError::WouldBlock)
    }

    fn stop_hw(&mut self, dev: PciHandle) {
        self.stop_master_and_reset();
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !0x0004); // tat Bus Master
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
    }

    fn restart_umac_scan(&mut self) -> Result<(), NetError> {
        if self.fw_crashed {
            return Err(NetError::Hardware("Firmware Gen 3 bi loi"));
        }
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::Hardware("Firmware Gen 3 chua khoi dong (ALIVE)."));
        }
        if !self.umac_scan_supported {
            return Err(NetError::Hardware("UMAC scan khong duoc ho tro."));
        }
        self.start_scan()
    }

    fn uses_hw_ccmp(&self) -> bool {
        false
    }

    fn prepare_station_context(&mut self, bssid: [u8; 6], channel: u8) -> Result<(), NetError> {
        // Mỗi lần kết nối mới: reset cờ recovery để có thể thử lại nếu firmware crash.
        self.recovery_attempted = false;
        self.recover_if_crashed()?;
        if self.stage != IwlGen3BringupStage::RuntimeReady {
            return Err(NetError::LinkDown);
        }
        if self.mac_ctxt_added || self.binding_added || self.ap_sta_added || self.data_txq_enabled {
            self.stop_station_context();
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
        self.dbg_rx_after_tx = 0;
        self.dbg_tx_resp_logged = 0;
        self.mpdus_dropped = 0;
        self.dbg_rx_retire = 0;
        self.rx_mgmt_count = 0;
        self.tx_ack_fail_count = 0;
        self.beacon_miss_count = 0;
        self.pending_rx_head = 0;
        self.pending_rx_count = 0;
        self.active_bssid = bssid;
        self.program_radio_channel(channel)?;

        let new_band: u8 = if channel <= 14 { 1 } else { 0 };
        let id_and_color: u32 = self.mac_id | (self.mac_color << 8);
        let lmac_id: u32 = if new_band == 1
            || self.capa_flags[1] & (1u32 << (IWL_CAPA_CDB_SUPPORT - 32)) == 0
        {
            0
        } else {
            1
        };
        let filter_flags: u32 = IWX_MAC_FILTER_ACCEPT_GRP
            | IWX_MAC_FILTER_DIS_DECRYPT
            | IWX_MAC_FILTER_DIS_GRP_DECRYPT
            | IWX_MAC_FILTER_IN_BEACON;
        let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
        let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };
        let mut ac = [IwxAcQos {
            cw_min: 0,
            cw_max: 0,
            aifsn: 0,
            fifos_mask: 0,
            edca_txop: 0,
        }; 5];
        ac[1] = IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 7, fifos_mask: 1 << 1, edca_txop: 0 };
        ac[2] = IwxAcQos { cw_min: 15, cw_max: 1023, aifsn: 3, fifos_mask: 1 << 2, edca_txop: 0 };
        ac[3] = IwxAcQos { cw_min: 7, cw_max: 15, aifsn: 2, fifos_mask: 1 << 3, edca_txop: 3008 };
        ac[4] = IwxAcQos { cw_min: 3, cw_max: 7, aifsn: 2, fifos_mask: 1 << 4, edca_txop: 1504 };

        let cmd = IwxMacCtxCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_ADD,
            mac_type: IWX_FW_MAC_TYPE_BSS_STA,
            tsf_id: IWX_TSF_ID_A,
            node_addr: self.mac,
            _reserved_node_addr: 0,
            bssid_addr: bssid,
            _reserved_bssid_addr: 0,
            cck_rates: if new_band == 1 { 0x0F } else { 0 },
            ofdm_rates: 0x15,
            protection_flags: 0,
            cck_short_preamble,
            short_slot,
            filter_flags,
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
        let ok = self.send_packed_cmd(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &cmd, 300);
        if !ok || self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        self.mac_ctxt_added = true;

        let bind_cmd = IwxBindingCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_ADD,
            macs: [id_and_color, IWX_FW_CTXT_INVALID, IWX_FW_CTXT_INVALID],
            phy: 0,
            lmac_id,
        };
        let ok = self.send_packed_cmd(MVM_CMD_BINDING_CMD, MVM_GROUP_LONG, &bind_cmd, 300);
        if !ok || self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        self.binding_added = true;

        let sta_cmd = IwxAddStaCmd {
            add_modify: 0, // ADD mới (add_modify = 1 chỉ dùng trong on_associated() khi UPDATE)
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
            assoc_id: 0,
            beamform_flags: 0,
            tfd_queue_msk: 0,
            rx_ba_window: 0,
            sp_length: 0,
            uapsd_acs: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_ADD_STA, MVM_GROUP_LEGACY, &sta_cmd, 300);
        if !ok || self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        self.ap_sta_added = true;

        // Bật vòng TX dữ liệu/quản lý (SCD_QUEUE_CFG v3) để bước tiếp theo có thể kết nối AP luôn.
        self.send_scd_queue_cfg_gen3().map_err(|e| NetError::Hardware(e))?;
        if self.fw_crashed {
            return Err(NetError::LinkDown);
        }

        // Xóa thống kê firmware (bỏ qua lỗi nhẹ nếu không crash).
        let _ = self.send_clear_statistics_gen3();

        // Gửi SESSION_PROTECTION ADD (conf_id = 0, duration_tu = 900) theo iwx_auth() trong if_iwx.c.
        let id_and_color = self.mac_id | (self.mac_color << 8);
        let prot_cmd = IwxSessionProtCmd {
            id_and_color,
            action: IWX_FW_CTXT_ACTION_ADD,
            conf_id: 0,
            duration_tu: 900,
            repetition_count: 0,
            interval: 0,
        };
        let ok = self
            .send_packed_cmd(MVM_CMD_SESSION_PROTECTION, MVM_GROUP_MAC_CONF, &prot_cmd, 300);
        if !ok || self.fw_crashed {
            return Err(NetError::LinkDown);
        }
        self.session_prot_active = true;

        Ok(())
    }

    fn on_associated(&mut self, bssid: [u8; 6], aid: u16) {
        if self.fw_crashed || self.stage != IwlGen3BringupStage::RuntimeReady {
            return;
        }
        if !self.mac_ctxt_added {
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
            if self.fw_crashed {
                return;
            }
            let _ = ok_sta;
        }

        let new_band: u8 = if self.active_channel <= 14 { 1 } else { 0 };
        let short_slot: u32 = if new_band == 1 { 0x10 } else { 0 };
        let cck_short_preamble: u32 = if new_band == 1 { 0x20 } else { 0 };
        let filter_flags: u32 = IWX_MAC_FILTER_ACCEPT_GRP
            | IWX_MAC_FILTER_DIS_DECRYPT
            | IWX_MAC_FILTER_DIS_GRP_DECRYPT;

        // Tra bss_timings theo bssid để điền thông tin DTIM/Beacon thực tế (theo iwx_run() trong if_iwx.c).
        let mut bi: u32 = 100;
        let mut dtim_interval: u32 = 100;
        let mut dtim_tsf: u64 = 0;
        let mut dtim_time: u32 = 0;
        for entry in &self.bss_timings {
            if entry.bssid == bssid && entry.bssid != [0; 6] && entry.bssid != [0xFF; 6] {
                bi = if (20..=1000).contains(&entry.bi) {
                    entry.bi as u32
                } else {
                    100
                };
                let dtim_period = if entry.dtim_period == 0 {
                    1
                } else {
                    entry.dtim_period as u32
                };
                let dtim_count = entry.dtim_count as u32;
                let dtim_off = dtim_count as u64 * bi as u64 * 1024;
                dtim_interval = bi * dtim_period;
                dtim_tsf = entry.tsf.wrapping_add(dtim_off);
                dtim_time = entry.gp2.wrapping_add(dtim_off as u32);
                break;
            }
        }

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
            ofdm_rates: 0x15,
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
                bi,
                _reserved1: 0,
                dtim_interval,
                data_policy: 0,
                listen_interval: 10,
                assoc_id: (aid & 0x3FFF) as u32,
                assoc_beacon_arrive_time: 0,
            },
            _union_pad: 0,
        };
        let ok = self.send_packed_cmd(MVM_CMD_MAC_CONTEXT, MVM_GROUP_LEGACY, &cmd, 300);
        if self.fw_crashed {
            return;
        }
        if ok {
            self.mac_is_assoc = true;
            self.session_prot_active = false;

            // Gửi MCAST_FILTER (0xD0, MVM_GROUP_LEGACY): cho phép khung multicast qua BSSID này.
            // Kiểm tra phản hồi firmware: nếu bị từ chối (flags & 0x40) thì log warn để chẩn đoán
            // nguyên nhân AP gửi Deauth/Disassoc sau khi kết nối.
            let mcast_cmd = IwxMcastFilterCmd {
                filter_own: 1,
                port_id: 0,
                count: 0,
                pass_all: 1,
                bssid,
                _pad: [0, 0],
            };
            let mcast_ok = self.send_packed_cmd(MVM_CMD_MCAST_FILTER, MVM_GROUP_LEGACY, &mcast_cmd, 60);
            if !mcast_ok || self.fw_crashed {
                log_warn!("[IWL3] MCAST_FILTER (0xD0) bị firmware từ chối hoặc crash");
            }

            // Gửi MAC_PM_POWER_TABLE (0xA9, MVM_GROUP_LEGACY): CAM (không sleep),
            // keep_alive_seconds = 25 để firmware tự phát keep-alive giữ kết nối AP Mesh.
            // Toàn bộ các trường còn lại (timeout, U-APSD, snooze, threshold...) = 0.
            let power_cmd = IwxMacPowerCmd {
                id_and_color,
                flags: 0,
                keep_alive_seconds: 25,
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
            let power_ok = self.send_packed_cmd(MVM_CMD_MAC_PM_POWER_TABLE, MVM_GROUP_LEGACY, &power_cmd, 60);
            if !power_ok || self.fw_crashed {
                log_warn!("[IWL3] MAC_PM_POWER_TABLE (0xA9) bị firmware từ chối hoặc crash");
            }
        }
    }

    /// Dọn ngữ cảnh trạm sau khi ngắt kết nối (Deauth đã được gửi bởi mod.rs::disconnect()).
    /// Thứ tự teardown chuẩn iwlwifi:
    ///   0) Chờ ngắn (~30–50 ms) + poll RX để khung Deauth thoát khỏi hàng đợi TX.
    ///   1) TXPATH_FLUSH (grp=0x0, cmd=0x1E) flush toàn bộ TID của sta_id=0.
    ///   2) SCD_QUEUE_CFG (0x17) xóa hàng đợi TX (trong stop_station_context).
    ///   3) REMOVE_STA (0x19), 4) BINDING_REMOVE (0x2B), 5) MAC_CONTEXT_REMOVE (0x28).
    /// Nếu bất kỳ lệnh nào phát hiện SW_ERR/firmware lỗi → dừng ngay, đánh dấu fw_crashed
    /// để recovery tự động khôi phục sau này.
    fn clear_station_context(&mut self) {
        // 0) Chờ ngắn (~30–50 ms) để khung Deauth vừa gửi kịp thoát khỏi hàng đợi TX.
        //    Poll vòng RX để xử lý TX_CMD response / notification đang về.
        let mut waited = 0u32;
        while waited < 48 && !self.fw_crashed {
            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes >= 8 {
                    let pkt =
                        unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                    self.handle_common_notif(pkt);
                    self.buffer_or_scan_rx_mpdu_during_cmd(pkt);
                }
            }
            let csr_int = self.r32(CSR_INT);
            if csr_int != u32::MAX
                && (csr_int & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR)) != 0
            {
                self.fw_crashed = true;
                self.w32(CSR_INT, csr_int);
                log_warn!(
                    "[IWL3] SW_ERR/HW_ERR phát hiện khi chờ drain TX, dừng clear_station_context"
                );
                return;
            }
            if csr_int != 0 && csr_int != u32::MAX {
                self.w32(CSR_INT, csr_int);
            }
            delay_ms(2);
            waited += 2;
        }
        if self.fw_crashed {
            return;
        }

        // 1) Gửi TXPATH_FLUSH để flush toàn bộ TID của sta_id=0 trước khi xóa queue TX.
        let flush_cmd = IwxTxpathFlushCmd {
            queues: 0xFFFF_FFFF,
            sta_id: self.sta_id,
            tid: IWX_MGMT_TID,
            _reserved: [0, 0],
        };
        let ok = self.send_packed_cmd(MVM_CMD_TXPATH_FLUSH, MVM_GROUP_LEGACY, &flush_cmd, 100);
        if !ok || self.fw_crashed {
            log_warn!(
                "[IWL3] TXPATH_FLUSH thất bại hoặc firmware crash, dừng clear_station_context"
            );
            return;
        }
        log_info!(
            "[IWL3] TXPATH_FLUSH OK sta_id={} tid=MGMT(15)",
            self.sta_id
        );

        // 2-5) Dọn ngữ cảnh trạm theo thứ tự chuẩn iwlwifi (trong stop_station_context).
        self.stop_station_context();
    }
}

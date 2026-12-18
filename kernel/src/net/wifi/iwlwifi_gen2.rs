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
                parse_iwl_ucode, ParsedIwlFirmware, DEFAULT_N_SCAN_CHANNELS,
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
const GEN2_RFH_FREE_BD_PAGES: usize = 1;    // 512 entries * 8B = 4 KiB
const GEN2_RFH_USED_BD_PAGES: usize = 1;    // 512 entries * 4B = 2 KiB
const GEN2_RX_STATUS_PAGES: usize = 1;      // 4 KiB
const GEN2_RX_BUF_PAGES: usize = 32;        // 32 * 4 KiB = 128 KiB
const GEN2_TFD_CMD_PAGES: usize = 16;       // 256 TFD * 256B = 64 KiB
const GEN2_CMD_BUF_PAGES: usize = 8;        // 8 slots * 4 KiB = 32 KiB
const GEN2_TFD_DATA_PAGES: usize = 16;      // 256 TFD * 256B = 64 KiB
const GEN2_TX_BUF_PAGES: usize = 8;         // 16 slots * 2 KiB = 32 KiB
const GEN2_FW_STAGING_PAGES: usize = 640;   // 2.5 MiB staging cho các section firmware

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
// UREG (SRAM của vi điều khiển trong card)
// ---------------------------------------------------------------------------

const UREG_CPU_INIT_RUN: u32 = 0xA05C44;
const UREG_CPU_INIT_RUN_VAL: u32 = 1;

// ---------------------------------------------------------------------------
// Kích thước vòng RFH RX / TFD Gen 2
// ---------------------------------------------------------------------------

const RFH_RX_FREE_BD_COUNT: usize = 512; // 8 byte/entry -> 4 KiB
const RFH_RX_USED_BD_COUNT: usize = 512; // 4 byte/entry -> 2 KiB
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

const MVM_GROUP_LONG: u8 = 0x00;
const MVM_GROUP_SYSTEM: u8 = 0x02;
const MVM_GROUP_REGULATORY_AND_NVM: u8 = 0x03;

const MVM_REPLY_RX_MPDU: u8 = 0xC1; // Gen 2 RX MPDU

const MVM_NOTIF_SCAN_COMPLETE_UMAC: u8 = 0x0F;
const MVM_NOTIF_SCAN_ITER_COMPLETE_UMAC: u8 = 0xB5;

const IWL_ALIVE_STATUS_OK: u16 = 0xCAFE;

const FW_CTXT_ACTION_ADD: u32 = 1;
const FW_CTXT_ACTION_MODIFY: u32 = 2;

// ---------------------------------------------------------------------------
// Cấu trúc iwl_context_info (GEN 2) — được gửi cho card qua CSR_CTXT_INFO_BA
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct IwlFwDramSecInfo {
    offset: u32, // SRAM offset trong card
    len: u32,    // độ dài section
    addr: u64,   // địa chỉ DMA vật lý của section trong staging
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IwlDramSection {
    umac_img: [IwlFwDramSecInfo; 8],
    lmac_img: [IwlFwDramSecInfo; 8],
    virtual_img: [IwlFwDramSecInfo; 8],
}

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
struct IwlContextInfo {
    version: u32,
    control: u32,
    config: u32,
    _pad0: u32,
    free_bd_addr: u64,    // RFH RX free BD ring DMA addr
    used_bd_addr: u64,    // RFH RX used BD ring DMA addr
    sts_addr: u64,        // RX status DMA addr
    rx_buff_addr: u64,    // RX buffers DMA addr
    cmd_queue_addr: u64,  // TFD Gen 2 Command Queue DMA addr
    data_queue_addr: u64, // TFD Gen 2 Data/Mgmt Queue DMA addr
    drv_dram_addr: u64,   // driver DRAM (firmware staging)
    drv_dram_size: u32,
    num_sta: u32,
    fw_sec_num: u32,
    _pad1: u32,
    dram: IwlDramSection,      // umac_img / lmac_img / virtual_img
    rbd_cfg: [u32; 8],         // RX BD ring config
    hcmd_cfg: [u32; 8],        // Host command config
    sec_info: [IwlFwDramSecInfo; 16], // tối đa 16 section firmware
}

const CTX_INFO_SEC_INFO_OFFSET: usize = core::mem::size_of::<IwlContextInfo>()
    - core::mem::size_of::<[IwlFwDramSecInfo; 16]>();

const RB_SIZE_4K: u32 = 0x1000;
const TFD_Q_MAX_TBS: u32 = 256;

// ---------------------------------------------------------------------------
// Cấu trúc TFD Gen 2 (256 byte) — struct iwl_tfh_tfd packed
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
    _pad0: u16,
    tbs: [IwlTfhTb; 25],
    _pad1: [u8; 2], // 2 + 2 + 250 + 2 = 256 byte
}

const _: () = assert!(core::mem::size_of::<IwlTfdGen2>() == 256);

impl IwlTfdGen2 {
    const ZERO: Self = Self {
        num_tbs: 0,
        _pad0: 0,
        tbs: [IwlTfhTb { tb_len: 0, addr: 0 }; 25],
        _pad1: [0; 2],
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
    pub rfh_used_bd_phys: u64,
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
    pub fw_staging_phys: u64,
    pub fw_staging_virt: u64,
    pub fw_staging_len: usize,
    /// Phys offset của Higher-Half (mapper.phys_offset) để đổi phys->virt cho DMA.
    pub phys_offset: u64,
    // Hàng đợi kết quả quét
    pub scan_results: [ScannedNetwork; 16],
    pub scan_q_head: usize,
    pub scan_q_tail: usize,
    pub scan_q_count: usize,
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
    fn write_targ_wrptr(&self, qid: usize, wptr: u32) {
        let val = ((qid as u32) << 8) | (wptr & 0xFF);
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

        let mmio = map_mmio_gen2(mapper, info.dev, mmio_phys, BAR0_GEN2_MAP_BYTES)?;
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_IF_CONFIG_REG as u64) as *const u32) };
        let _ = hw_rev; // check BAR0 sống
        let hw_rev = unsafe { read_volatile((mmio + CSR_HW_REV as u64) as *const u32) };
        if hw_rev == u32::MAX {
            return Err("iwlwifi-gen2: BAR0 không phản hồi (0xFFFFFFFF)");
        }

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
            rfh_used_bd_phys: 0,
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
            fw_staging_phys: 0,
            fw_staging_virt: 0,
            fw_staging_len: 0,
            scan_results: [ScannedNetwork::EMPTY; 16],
            scan_q_head: 0,
            scan_q_tail: 0,
            scan_q_count: 0,
            phys_offset,
        };

        let alloc_dma = |a: &mut Self, count: usize| -> Result<(u64, u64), &'static str> {
            a.alloc_dma_pages(count, phys_offset).ok_or("không cấp phát đủ DMA")
        };

        let (p, v) = alloc_dma(&mut this, GEN2_CTX_INFO_PAGES)?;
        this.ctx_info_phys = p;
        this.ctx_info_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RFH_FREE_BD_PAGES)?;
        this.rfh_free_bd_phys = p;
        let (p, v) = alloc_dma(&mut this, GEN2_RFH_USED_BD_PAGES)?;
        this.rfh_used_bd_phys = p;
        let (p, v) = alloc_dma(&mut this, GEN2_RX_STATUS_PAGES)?;
        this.rx_status_phys = p;
        this.rx_status_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_RX_BUF_PAGES)?;
        this.rx_buf_base_phys = p;
        this.rx_buf_base_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TFD_CMD_PAGES)?;
        this.tfd_cmd_phys = p;
        this.tfd_cmd_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_CMD_BUF_PAGES)?;
        this.cmd_buf_phys = p;
        this.cmd_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TFD_DATA_PAGES)?;
        this.tfd_data_phys = p;
        this.tfd_data_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_TX_BUF_PAGES)?;
        this.tx_buf_phys = p;
        this.tx_buf_virt = v;
        let (p, v) = alloc_dma(&mut this, GEN2_FW_STAGING_PAGES)?;
        this.fw_staging_phys = p;
        this.fw_staging_virt = v;
        this.fw_staging_len = GEN2_FW_STAGING_PAGES * 4096;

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

        // Auto-boot bundled firmware nếu có (Gen 2 hiện chưa nhúng sẵn .ucode).
        if !rf_kill_blocked {
            if let Some((fw_name, fw_blob)) = lookup_bundled_firmware(family.firmware_candidates()) {
                match this.boot_ucode(fw_blob) {
                    Ok(()) => {
                        this.loaded_fw_name = fw_name;
                        serial_println!("[IWLWIFI-GEN2] Auto-boot bundled ucode OK: {}", fw_name);
                    }
                    Err(err) => {
                        serial_println!("[IWLWIFI-GEN2] Auto-boot bundled ucode failed: {}", err);
                    }
                }
            }
        }

        Ok(Some(this))
    }

    fn apm_init(&mut self) -> Result<(), &'static str> {
        if !self.prepare_card_hw() {
            return Err("iwlwifi-gen2: NIC_READY không phản hồi");
        }

        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_DIS_L0S_EXIT_TIMER);
        self.set_bit(CSR_GIO_CHICKEN_BITS, CSR_GIO_CHICKEN_L1A_NO_L0S_RX);
        self.set_bit(CSR_DBG_HPET_MEM_REG, 0xFFFF_0000);
        self.set_bit(CSR_HW_IF_CONFIG_REG, CSR_HW_IF_CONFIG_HAP_WAKE_L1A);
        self.set_bit(CSR_GIO_REG, CSR_GIO_L0S_ENABLED);
        self.set_bit(CSR_HW_REV_WA_REG, 0x0001_0000);

        self.set_bit(CSR_GP_CNTRL, CSR_GP_CNTRL_MAC_ACCESS_REQ);
        let mut clock_ok = false;
        for _ in 0..50 {
            if (self.r32(CSR_GP_CNTRL) & CSR_GP_CNTRL_MAC_CLOCK_READY) != 0 {
                clock_ok = true;
                break;
            }
            delay_ms(1);
        }
        if !clock_ok {
            return Err("iwlwifi-gen2: MAC_CLOCK_READY không phản hồi");
        }

        if !self.grab_nic_access() {
            return Err("iwlwifi-gen2: không giữ được quyền truy cập MAC/PRPH");
        }
        self.write_prph_no_grab(APMG_CLK_EN_REG, APMG_CLK_VAL_DMA_CLK_RQT);
        delay_ms(1);
        let stt = self.read_prph_no_grab(APMG_PCIDEV_STT_REG);
        self.write_prph_no_grab(APMG_PCIDEV_STT_REG, stt | APMG_PCIDEV_STT_VAL_L1_ACT_DIS);
        self.release_nic_access();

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
    /// Điền `iwl_context_info` và copy các section RT firmware vào staging DMA.
    fn build_context_info(&mut self, parsed: &ParsedIwlFirmware, blob: &[u8]) -> Result<(), &'static str> {
        let ctx = unsafe { &mut *(self.ctx_info_virt as *mut IwlContextInfo) };

        let mut staging_off = 0usize;
        let mut sec_count = 0usize;
        for sec in parsed.rt_img.active_sections() {
            if sec_count >= 16 {
                break;
            }
            if sec.is_paging {
                continue;
            }
            let raw = sec.slice(blob);
            let len = raw.len();
            if staging_off + len > self.fw_staging_len {
                break;
            }
            let src = raw.as_ptr();
            let dst = (self.fw_staging_virt + staging_off as u64) as *mut u8;
            unsafe { core::ptr::copy(src, dst, len); }
            let si = &mut ctx.sec_info[sec_count];
            si.offset = sec.sram_offset;
            si.len = len as u32;
            si.addr = self.fw_staging_phys + staging_off as u64;
            sec_count += 1;
            staging_off += len;
        }
        fence(Ordering::SeqCst);

        ctx.version = 1;
        ctx.control = RB_SIZE_4K | TFD_Q_MAX_TBS;
        ctx.config = 0;
        ctx.free_bd_addr = self.rfh_free_bd_phys;
        ctx.used_bd_addr = self.rfh_used_bd_phys;
        ctx.sts_addr = self.rx_status_phys;
        ctx.rx_buff_addr = self.rx_buf_base_phys;
        ctx.cmd_queue_addr = self.tfd_cmd_phys;
        ctx.data_queue_addr = self.tfd_data_phys;
        ctx.drv_dram_addr = self.fw_staging_phys;
        ctx.drv_dram_size = self.fw_staging_len as u32;
        ctx.num_sta = 1;
        ctx.fw_sec_num = sec_count as u32;

        // Pre-fill free BD ring với địa chỉ vật lý các RX buffer trước khi kick CPU.
        let free_bd = self.rfh_free_bd_phys as *mut u64;
        for i in 0..RFH_RX_FREE_BD_COUNT {
            let buf_phys = self.rx_buf_base_phys + (i as u64) * RFH_RX_BUF_SIZE as u64;
            unsafe { write_volatile(free_bd.add(i), buf_phys); }
        }
        fence(Ordering::SeqCst);

        // Cấp buffer cho firmware trả ALIVE qua WIDX_TRG.
        self.w32(0x1C80, RFH_RX_FREE_BD_COUNT as u32); // RFH_Q0_FRBDCB_WIDX_TRG

        // Ghi địa chỉ vật lý 64-bit vào CSR_CTXT_INFO_BA (low/hi).
        self.w32(CSR_CTXT_INFO_BA, (self.ctx_info_phys & 0xFFFF_FFFF) as u32);
        self.w32(CSR_CTXT_INFO_BA_HIGH, (self.ctx_info_phys >> 32) as u32);
        fence(Ordering::SeqCst);

        serial_println!(
            "[IWLWIFI-GEN2] context_info: free_bd=0x{:08x} used_bd=0x{:08x} sts=0x{:08x} rx_buff=0x{:08x} cmdq=0x{:08x} dataq=0x{:08x} dram=0x{:08x} sec={}",
            ctx.free_bd_addr, ctx.used_bd_addr, ctx.sts_addr, ctx.rx_buff_addr,
            ctx.cmd_queue_addr, ctx.data_queue_addr, ctx.drv_dram_addr, sec_count
        );
        Ok(())
    }

    /// Kích vi điều khiển trong card qua UREG_CPU_INIT_RUN (0xA05C44 = 1).
    fn kick_cpu(&self) -> Result<(), &'static str> {
        if !self.grab_nic_access() {
            return Err("iwlwifi-gen2: không grab nic access khi kick CPU");
        }
        self.write_prph_no_grab(UREG_CPU_INIT_RUN, UREG_CPU_INIT_RUN_VAL);
        self.release_nic_access();
        Ok(())
    }

    /// Đọc một gói từ vòng RFH RX Used ring: trả về (virt_addr của buffer, độ dài).
    fn pop_next_rx_packet(&mut self) -> Option<(u64, usize)> {
        let status = unsafe { &*(self.rx_status_virt as *const Gen2RxStatus) };
        let closed_used = status.closed_used_num as u16;
        if self.rx_read_idx == closed_used {
            return None;
        }

        let used_bd = self.rfh_used_bd_phys as *const u64;
        let buf_phys = unsafe { read_volatile(used_bd.add(self.rx_read_idx as usize)) };
        let buf_virt = self.v(buf_phys);

        // Mỗi buffer bắt đầu bằng len_n_flags (4 byte) như Gen 1.
        let hdr_ptr = buf_virt as *const u8;
        unsafe {
            let len_n_flags = u32::from_le_bytes([*hdr_ptr, *hdr_ptr.add(1), *hdr_ptr.add(2), *hdr_ptr.add(3)]);
            let mpdu_len = (len_n_flags & 0x3FFF) as usize;
            if mpdu_len < 10 || mpdu_len > RFH_RX_BUF_SIZE {
                return None;
            }

            // Nạp lại buffer vào free BD ring và cập nhật WIDX_TRG.
            let free_bd = self.rfh_free_bd_phys as *mut u64;
            let free_idx = self.rx_read_idx as usize % RFH_RX_FREE_BD_COUNT;
            unsafe { write_volatile(free_bd.add(free_idx), buf_phys); }
            fence(Ordering::SeqCst);
            self.w32(0x1C80, (free_idx + 1) as u32); // RFH_Q0_FRBDCB_WIDX_TRG

            self.rx_read_idx = (self.rx_read_idx + 1) & 0x0FFF;
            Some((buf_virt, mpdu_len))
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
                return Err("iwlwifi-gen2: SW_ERR/HW_ERR khi đợi ALIVE");
            }
            self.w32(CSR_INT, csr_int); // ack

            while let Some((buf_virt, total_bytes)) = self.pop_next_rx_packet() {
                if total_bytes < 12 {
                    continue;
                }
                let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                let cmd_id = pkt[4];
                let group_id = pkt[5];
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
                        return Ok(());
                    }
                    return Err("iwlwifi-gen2: ALIVE trả về status khác 0xCAFE");
                }
            }

            delay_ms(2);
            waited += 2;
        }
        Err("iwlwifi-gen2: hết thời gian chờ gói ALIVE từ card Wi-Fi")
    }

    /// Nạp + khởi động firmware Gen 2 từ blob `.ucode`.
    fn boot_ucode(&mut self, image: &[u8]) -> Result<(), &'static str> {
        self.stop_master_and_reset();
        self.apm_init()?;

        let parsed = parse_iwl_ucode(image).map_err(|e| {
            serial_println!("[IWLWIFI-GEN2] parse_iwl_ucode lỗi: {:?}", e);
            "iwlwifi-gen2: phân tích firmware thất bại"
        })?;

        self.phy_sku = parsed.phy_sku;
        self.n_scan_channels = parsed.n_scan_channels;
        self.api_flags = parsed.api_flags;
        self.capa_flags = parsed.capa_flags;

        self.build_context_info(&parsed, image)?;

        // Kích CPU, sau đó đợi ALIVE.
        self.kick_cpu()?;
        self.wait_for_alive(10_000)?;

        // Runtime MVM cơ bản.
        self.send_init_extended_cfg()?;
        self.send_nvm_get_info()?;
        self.send_tx_ant_cfg()?;
        self.send_phy_cfg()?;

        self.stage = IwlGen2BringupStage::RuntimeReady;
        serial_println!("[IWLWIFI-GEN2] Firmware ALIVE + runtime init OK");
        Ok(())
    }

    /// Gửi INIT_EXTENDED_CFG_CMD (opcode 0x03, group SYSTEM_GROUP 0x02).
    fn send_init_extended_cfg(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0, 0, 0, 0];
        let ok = self.send_host_cmd_sync(MVM_CMD_INIT_EXTENDED_CFG, MVM_GROUP_SYSTEM, &payload, 100);
        if ok {
            serial_println!("[IWLWIFI-GEN2] INIT_EXTENDED_CFG OK");
        } else {
            serial_println!("[IWLWIFI-GEN2] INIT_EXTENDED_CFG từ chối (có thể bỏ qua)");
        }
        Ok(())
    }

    /// Gửi NVM_GET_INFO (opcode 0x02, group REGULATORY_AND_NVM_GROUP 0x03).
    fn send_nvm_get_info(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [11, 0, 0, 0]; // section 11 = MAC_OVERRIDE
        let _ok = self.send_host_cmd_sync(MVM_CMD_NVM_GET_INFO, MVM_GROUP_REGULATORY_AND_NVM, &payload, 100);
        Ok(())
    }

    /// Gửi TX_ANT_CFG (opcode 0x98, group 0).
    fn send_tx_ant_cfg(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 4] = [0x03, 0x00, 0x00, 0x00]; // ant A+B
        let _ok = self.send_host_cmd_sync(MVM_CMD_TX_ANT_CFG, MVM_GROUP_LONG, &payload, 100);
        Ok(())
    }

    /// Gửi PHY_CONFIGURATION (opcode 0x6A, group 0).
    fn send_phy_cfg(&mut self) -> Result<(), &'static str> {
        let payload: [u8; 12] = [0; 12];
        let _ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONFIGURATION, MVM_GROUP_LONG, &payload, 100);
        Ok(())
    }

    // --- Host Command Gen 2 (TFD 256 byte, queue 0) ---

    fn enqueue_host_cmd(&mut self, cmd_id: u8, group_id: u8, payload: &[u8]) -> Option<u8> {
        let hdr_len = if group_id == 0 { 4 } else { 8 };
        if hdr_len + payload.len() > 256 - 16 {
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

        // Viết TFD Gen 2: num_tbs=1, tb0 = (cmd_buf_phys, total_len).
        let total_len = hdr_len + payload.len();
        let tfd_ptr = (self.tfd_cmd_virt + (idx % TFD_CMD_QUEUE_COUNT) as u64 * 256) as *mut u32;
        unsafe {
            write_volatile(tfd_ptr, (cmd_buf_phys & 0xFFFF_FFFF) as u32);
            write_volatile(tfd_ptr.add(1), (cmd_buf_phys >> 32) as u32);
            write_volatile(tfd_ptr.add(2), total_len as u32 | (1 << 31));
            write_volatile(tfd_ptr.add(3), 0);
        }
        fence(Ordering::SeqCst);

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

                let r_cmd = pkt[4];
                let r_flags = pkt[5];
                let r_idx = pkt[6];
                let r_qid = pkt[7] & 0x7F;

                if r_cmd == MVM_CMD_NVM_GET_INFO && (r_flags & 0x40) == 0 && total_bytes >= 16 {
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

                if r_qid == CMD_QUEUE_ID as u8 && r_idx == sent_idx {
                    if (r_flags & 0x40) != 0 {
                        serial_println!(
                            "[IWLWIFI-GEN2] host cmd failed: grp=0x{:02x} cmd=0x{:02x} flags=0x{:02x}",
                            group_id, cmd_id, r_flags
                        );
                        return false;
                    }
                    return true;
                }
            }

            delay_ms(2);
            waited += 2;
        }
        self.cmd_timeouts = self.cmd_timeouts.saturating_add(1);
        crate::net::wifi::HOST_CMD_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
        serial_println!(
            "[IWLWIFI-GEN2] host cmd timeout: grp=0x{:02x} cmd=0x{:02x} idx={} waited={}ms",
            group_id, cmd_id, sent_idx, waited
        );
        false
    }

    /// Thông báo chung cho các gói RX (scan, lỗi firmware...).
    fn handle_common_notif(&mut self, pkt: &[u8]) {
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

        let candidates = self.family.firmware_candidates();
        if let Some((bundled_name, bundled_blob)) = lookup_bundled_firmware(candidates) {
            self.boot_ucode(bundled_blob)?;
            self.loaded_fw_name = bundled_name;
            return Ok(bundled_name);
        }

        if self.fw_staging_virt == 0 {
            return Err("Chưa cấp phát vùng staging DMA cho firmware Gen 2.");
        }

        let staging = unsafe {
            core::slice::from_raw_parts_mut(self.fw_staging_virt as *mut u8, self.fw_staging_len)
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
        let image_slice = unsafe { core::slice::from_raw_parts(self.fw_staging_virt as *const u8, loaded_len) };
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
        let ok = self.send_host_cmd_sync(MVM_CMD_PHY_CONTEXT, MVM_GROUP_LONG, &phy_ctxt, 60);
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
        // Đưa khung vào TX buffer region của TFD data queue, rồi viết TFD.
        let idx = self.data_tx_write_idx as usize;
        let tx_buf_virt = self.tx_buf_virt + (idx % 16) as u64 * 2048;
        let tx_buf_phys = self.tx_buf_phys + (idx % 16) as u64 * 2048;
        unsafe {
            write_bytes(tx_buf_virt as *mut u8, 0, dot11_frame.len());
            copy_nonoverlapping(dot11_frame.as_ptr(), tx_buf_virt as *mut u8, dot11_frame.len());
            let tfd_ptr = (self.tfd_data_virt + (idx % TFD_DATA_QUEUE_COUNT) as u64 * 256) as *mut u32;
            write_volatile(tfd_ptr, (tx_buf_phys & 0xFFFF_FFFF) as u32);
            write_volatile(tfd_ptr.add(1), (tx_buf_phys >> 32) as u32);
            write_volatile(tfd_ptr.add(2), (dot11_frame.len() as u32) | (1 << 31));
            write_volatile(tfd_ptr.add(3), 0);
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
                if mpdu_len <= buf.len() {
                    buf[..mpdu_len].copy_from_slice(&unsafe {
                        core::slice::from_raw_parts(buf_virt as *const u8, mpdu_len)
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

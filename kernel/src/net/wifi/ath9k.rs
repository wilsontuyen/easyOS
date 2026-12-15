//! Driver phần cứng gốc (`#![no_std]`, không cần tệp firmware ngoài) cho dòng
//! **Qualcomm Atheros `ath9k` (`vendor = 0x168C`, kiến trúc `AR9003` EDMA)**,
//! tối ưu trực tiếp cho chip **Qualcomm Atheros AR9485 (`PCI 168c:0032` / `168c:0037`, `SREV 0x240`)**
//! băng tần 2.4 GHz 802.11b/g/n (1T1R).
//!
//! Toàn bộ quy trình đánh thức RTC, khởi tạo BB/RTC DPLL, giải nén hiệu chuẩn EEPROM/OTP
//! (`ar9300_eeprom`), nạp bảng thanh ghi INI (`ar9485_initvals`), điều chỉnh bộ tổng hợp tần số
//! `SYNTH4/SYNTH7` và vòng DMA `EDMA` (`ar9003_rxs` 48 byte, `ar9003_txc` 128 byte, `ar9003_txs` 36 byte)
//! được đối chiếu 1:1 với đặc tả phần cứng Qualcomm Atheros `ath9k` (Dual BSD/ISC).

#![allow(dead_code)]

use crate::{
    memory::FRAME_ALLOCATOR,
    net::{
        device::{delay_ms, wake_pci_d0, NetError, PciNetInfo},
        wifi::{
            ar9485_initvals::{
                AR9485_BB_CORE, AR9485_BB_POSTAMBLE_2G20, AR9485_BB_PREAMBLE, AR9485_MAC_CORE,
                AR9485_MAC_POSTAMBLE_2G20, AR9485_PCIE_SERDES, AR9485_RADIO_CORE,
                AR9485_RADIO_POSTAMBLE, AR9485_RX_GAIN_WO_XLNA, AR9485_RX_GAIN_XLNA,
                AR9485_SOC_PREAMBLE, AR9485_TX_GAIN_GREEN_OB_DB_2G20,
                AR9485_TX_GAIN_GREEN_SPUR_2G20, AR9485_TX_GAIN_HIGH_OB_DB_2G20,
                AR9485_TX_GAIN_HIGH_POWER_2G20, AR9485_TX_GAIN_LOW_OB_DB_2G20,
            },
            mlme::channel_to_freq_mhz,
            ScannedNetwork, WifiPhy,
        },
    },
    pci, serial_println,
};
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
const HP_RX_COUNT: usize = 8; // <= độ sâu FIFO phần cứng HP (16)
const LP_RX_COUNT: usize = 48; // <= độ sâu FIFO phần cứng LP (128)
const RX_BUF_STRIDE: usize = 2048;
const RX_STATUS_BYTES: usize = 48; // sizeof(struct ar9003_rxs) = 12 * 4
const RX_DATABUF_BYTES: u32 = (RX_BUF_STRIDE - RX_STATUS_BYTES) as u32; // 2000

const TXC_RING_COUNT: usize = 16; // 16 * 128 B = 2048 B
const TXS_RING_COUNT: usize = 32; // 32 * 36 B = 1152 B
const TX_BUF_COUNT: usize = 8; // 8 * 2048 B = 16384 B

const OFF_HP_RX_BUFS: usize = 0x00000; // 8 * 2048 = 16 KiB (0x00000..0x04000)
const OFF_LP_RX_BUFS: usize = 0x04000; // 48 * 2048 = 96 KiB (0x04000..0x1C000)
const OFF_TXC_RING: usize = 0x1C000; // 16 * 128 = 2 KiB (0x1C000..0x1C800)
const OFF_TXS_RING: usize = 0x1D000; // 32 * 36 = 1152 B (0x1D000..0x1D480)
const OFF_TX_BUFS: usize = 0x1E000; // 8 * 2048 = 16 KiB (0x1E000..0x22000)
const OFF_EEP_UNPACK: usize = 0x22000; // 1088 B vùng giải nén ar9300_eeprom
const OFF_EEP_RAW: usize = 0x23000; // 2048 B vùng đọc khối nén EEPROM/OTP
const AR9300_EEPROM_STRUCT_BYTES: usize = 1088;

const ATHEROS_VENDOR_ID: u32 = 0x168C;
const AR_SREV_VERSION_9485: u32 = 0x240;

// ============================================================================
// Thanh ghi MAC / DMA / QCU / DCU / RTC / PHY của dòng AR9003 (AR9485)
// ============================================================================
const AR_CR: usize = 0x0008;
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
const AR_SREV: usize = 0x4020;
const AR_INTR_SYNC_CAUSE_CLR: usize = 0x402C;
const AR_INTR_ASYNC_MASK: usize = 0x4030;
const AR_INTR_SYNC_MASK: usize = 0x4034;
const AR_GPIO_IN_OUT: usize = 0x4048;
const AR_GPIO_OE_OUT: usize = 0x4050;
const AR_GPIO_OUTPUT_MUX1: usize = 0x4068;
const AR_GPIO_OUTPUT_MUX2: usize = 0x406C;
const AR_GPIO_OUTPUT_MUX3: usize = 0x4070;
const AR_EEPROM_STATUS_DATA: usize = 0x4084;

const AR_RTC_RC: usize = 0x7000;
const AR_RTC_PLL_CONTROL: usize = 0x7014;
const AR_RTC_RESET: usize = 0x7040;
const AR_RTC_STATUS: usize = 0x7044;
const AR_RTC_SLEEP_CLK: usize = 0x7048;
const AR_RTC_FORCE_WAKE: usize = 0x704C;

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
const AR_SELFGEN_MASK: usize = 0x832C;
const AR_PCU_TXBUF_CTRL: usize = 0x8340;
const AR_PCU_MISC_MODE2: usize = 0x8344;

const AR_PHY_TIMING3: usize = 0x9808;
const AR_PHY_RX_DELAY: usize = 0x9914;

const AR_PHY_GEN_CTRL: usize = 0xA204;
const AR_PHY_MODE: usize = 0xA208;
const AR_PHY_ACTIVE: usize = 0xA20C;
const AR_PHY_RFBUS_REQ: usize = 0xA23C;
const AR_PHY_RFBUS_GRANT: usize = 0xA240;
const AR_PHY_SWITCH_CHAIN_0: usize = 0xA284;
const AR_PHY_SWITCH_COM: usize = 0xA288;
const AR_PHY_SWITCH_COM_2: usize = 0xA28C;
const AR_PHY_RX_CHAINMASK: usize = 0xA2A0;
const AR_PHY_CAL_CHAINMASK: usize = 0xA2C0;
const AR_PHY_AGC_CONTROL: usize = 0xA2C4;
const AR_PHY_SYNTH_CONTROL: usize = 0xA340;
const AR_PHY_POWER_TX_RATE_BASE: usize = 0xA3C0; // 0xA3C0..=0xA3E4 (9 thanh ghi công suất phát)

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
const AR_DIAG_RX_DIS: u32 = 0x0000_0020;
const AR_DIAG_RX_ABORT: u32 = 0x0200_0000;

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

const AR9300_BASE_ADDR_4K: i32 = 0x0FFF;
const AR9300_BASE_ADDR: i32 = 0x03FF;
const AR9300_BASE_ADDR_512: i32 = 0x01FF;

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

/// Tính hệ số bộ tổng hợp tần số `channelSel` 2.4 GHz (40 MHz refclk, `div = 120`) của AR9485 (`ar9003_hw_set_channel`).
pub const fn ar9485_synth_channel_sel_2g(freq_mhz: u32) -> u32 {
    let div = 120u32;
    let chan_int = (freq_mhz * 4) / div;
    let chan_frac = (((freq_mhz * 4) % div) * 0x20000) / div;
    (chan_int << 17) | chan_frac
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AtherosSiliconFamily {
    Ar9485,
    Ar9003Other,
    LegacyAr9002,
    QcaAth10k,
}

impl AtherosSiliconFamily {
    pub const fn classify(device_id: u16) -> Self {
        match device_id {
            0x0032 | 0x0037 => Self::Ar9485,
            0x0030 | 0x0033 | 0x0034 | 0x0036 => Self::Ar9003Other,
            0x0023 | 0x0024 | 0x0027 | 0x0029 | 0x002A | 0x002B | 0x002C | 0x002D | 0x002E => {
                Self::LegacyAr9002
            }
            _ => Self::QcaAth10k,
        }
    }

    pub const fn label(self, device_id: u16) -> &'static str {
        match self {
            Self::Ar9485 => match device_id {
                0x0037 => "Qualcomm Atheros AR9485/AR1111 Wireless",
                _ => "Qualcomm Atheros AR9485 Wireless",
            },
            Self::Ar9003Other => match device_id {
                0x0030 => "Qualcomm Atheros AR938x Wireless",
                0x0034 => "Qualcomm Atheros AR9462 Wireless",
                0x0036 => "Qualcomm Atheros QCA9565/AR9565 Wireless",
                _ => "Qualcomm Atheros AR9003 Wireless",
            },
            Self::LegacyAr9002 => "Qualcomm Atheros AR928x Wireless",
            Self::QcaAth10k => "Qualcomm Atheros QCA Wireless",
        }
    }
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
    // Giá trị mặc định chuẩn từ mẫu `ar9300_h116` (templateVersion = 4, 1x1/2x2 PCIe 2.4G)
    const DEFAULT_H116: Self = Self {
        feature_enable: 0x1D, // bật internal regulator + fastClock + doubling + temp comp
        tuning_caps: 0,
        txrx_gain: 0x10, // tx_gain_idx = 1 / low_ob_db, rx_gain_idx = 0 (xLNA) -> nếu ko có OTP dùng wo_xlna (1)
        rf_silent: 0,
        ant_ctrl_common: 0x0000_0110,
        ant_ctrl_common2: 0x0004_4444,
        ant_ctrl_chain0: 0x0010,
    };
}

pub struct Ath9kCard {
    pub pci_dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub srev: u32,
    pub family: AtherosSiliconFamily,
    pub stage: AthBringupStage,
    pub rf_kill_blocked: bool,
    mmio: u64,
    mac: [u8; 6],
    calib: Ar9485BoardCalib,
    eeprom_loaded: bool,
    dma_phys: u64,
    dma_virt: u64,
    hp_rx_idx: usize,
    lp_rx_idx: usize,
    txc_idx: usize,
    txs_tail: usize,
    tx_buf_idx: usize,
    active_channel: u8,
    active_bssid: [u8; 6],
    associated: bool,
    assoc_aid: u16,
    last_rssi_dbm: i8,
    last_rx_chan: u8,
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

    #[inline]
    fn rmw_field(&self, offset: usize, mask: u32, shift: u32, val: u32) {
        let cur = self.r32(offset);
        self.w32(offset, (cur & !mask) | ((val << shift) & mask));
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
        self.family.label(self.device_id)
    }

    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        if !info.is_wifi() || info.vendor_id != 0x168C {
            return Ok(None);
        }
        let Some(mmio_phys) = info.mmio_base else {
            return Ok(None);
        };

        let mut family = AtherosSiliconFamily::classify(info.device_id);
        let provisional_mac = [
            0x02,
            0x16,
            0x8C,
            info.dev.bus,
            info.dev.slot,
            (info.device_id & 0xFF) as u8,
        ];

        // QCA ath10k cần firmware riêng — không đụng MMIO khác kiến trúc.
        if family == AtherosSiliconFamily::QcaAth10k {
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id: info.vendor_id,
                device_id: info.device_id,
                srev: 0,
                family,
                stage: AthBringupStage::UnsupportedGeneration(
                    "Chip Qualcomm QCA 802.11ac (ath10k) cần tệp firmware riêng.",
                ),
                rf_kill_blocked: false,
                mmio: 0,
                mac: provisional_mac,
                calib: Ar9485BoardCalib::DEFAULT_H116,
                eeprom_loaded: false,
                dma_phys: 0,
                dma_virt: 0,
                hp_rx_idx: 0,
                lp_rx_idx: 0,
                txc_idx: 0,
                txs_tail: 0,
                tx_buf_idx: 0,
                active_channel: 1,
                active_bssid: [0xFF; 6],
                associated: false,
                assoc_aid: 0,
                last_rssi_dbm: -65,
                last_rx_chan: 1,
            }));
        }

        // AR9002 (AR928x và họ cũ): đánh thức PCI, map MMIO BAR0, đọc SREV và MAC để confirm
        // chip sống trên máy thật trước khi quyết định viết init radio Legacy DMA riêng.
        wake_pci_d0(info.dev);
        clear_pci_retry_timeout(info.dev);

        let cmd = info.dev.read(0x04) as u16;
        info.dev.command((cmd | 0x0406) & !0x0001);
        pci::enable_upstream_bus_master(info.dev);
        pci::disable_msi_msix(info.dev);

        let mmio = match map_mmio(mapper, info.dev, mmio_phys, BAR0_ATH9K_BYTES) {
            Ok(m) => m,
            Err(e) => {
                return Ok(Some(Self {
                    pci_dev: info.dev,
                    vendor_id: info.vendor_id,
                    device_id: info.device_id,
                    srev: 0,
                    family,
                    stage: AthBringupStage::HardwareInitFailed(e),
                    rf_kill_blocked: false,
                    mmio: 0,
                    mac: provisional_mac,
                    calib: Ar9485BoardCalib::DEFAULT_H116,
                    eeprom_loaded: false,
                    dma_phys: 0,
                    dma_virt: 0,
                    hp_rx_idx: 0,
                    lp_rx_idx: 0,
                    txc_idx: 0,
                    txs_tail: 0,
                    tx_buf_idx: 0,
                    active_channel: 1,
                    active_bssid: [0xFF; 6],
                    associated: false,
                    assoc_aid: 0,
                    last_rssi_dbm: -65,
                    last_rx_chan: 1,
                }));
            }
        };

        let srev = unsafe { read_volatile((mmio + AR_SREV as u64) as *const u32) };
        if srev == u32::MAX {
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id: info.vendor_id,
                device_id: info.device_id,
                srev: 0,
                family,
                stage: AthBringupStage::HardwareInitFailed("ath9k: BAR0 AR9002 không phản hồi (0xFFFFFFFF)"),
                rf_kill_blocked: false,
                mmio,
                mac: provisional_mac,
                calib: Ar9485BoardCalib::DEFAULT_H116,
                eeprom_loaded: false,
                dma_phys: 0,
                dma_virt: 0,
                hp_rx_idx: 0,
                lp_rx_idx: 0,
                txc_idx: 0,
                txs_tail: 0,
                tx_buf_idx: 0,
                active_channel: 1,
                active_bssid: [0xFF; 6],
                associated: false,
                assoc_aid: 0,
                last_rssi_dbm: -65,
                last_rx_chan: 1,
            }));
        }

        // Thử đọc MAC từ AR_STA_ID0/AR_STA_ID1 (BIOS có thể đã khởi tạo sẵn).
        let mut mac = provisional_mac;
        let st = unsafe { read_volatile((mmio + AR_RTC_STATUS as u64) as *const u32) };
        if st != u32::MAX && (st & 0x0F) == 0x02 {
            let id0 = unsafe { read_volatile((mmio + AR_STA_ID0 as u64) as *const u32) };
            let id1 = unsafe { read_volatile((mmio + AR_STA_ID1 as u64) as *const u32) };
            if id0 != 0 && id0 != u32::MAX {
                let b0 = id0.to_le_bytes();
                let b1 = (id1 & 0xFFFF).to_le_bytes();
                let cand = [b0[0], b0[1], b0[2], b0[3], b1[0], b1[1]];
                if cand != [0; 6] && cand != [0xFF; 6] && (cand[0] & 1) == 0 {
                    mac = cand;
                }
            }
        }

        serial_println!(
            "[ATH9K] AR928x detected ({:04x}:{:04x} srev=0x{:08x}) MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} — cần viết init radio AR9002 Legacy DMA",
            info.vendor_id,
            info.device_id,
            srev,
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
        );

        return Ok(Some(Self {
            pci_dev: info.dev,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            srev,
            family,
            stage: AthBringupStage::UnsupportedGeneration(
                "Chip Qualcomm Atheros AR928x (AR9002) detected; cần viết init radio Legacy DMA.",
            ),
            rf_kill_blocked: false,
            mmio,
            mac,
            calib: Ar9485BoardCalib::DEFAULT_H116,
            eeprom_loaded: false,
            dma_phys: 0,
            dma_virt: 0,
            hp_rx_idx: 0,
            lp_rx_idx: 0,
            txc_idx: 0,
            txs_tail: 0,
            tx_buf_idx: 0,
            active_channel: 1,
            active_bssid: [0xFF; 6],
            associated: false,
            assoc_aid: 0,
            last_rssi_dbm: -65,
            last_rx_chan: 1,
        }));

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

        let ver2 = (srev >> 18) & 0x3FFF;
        if ver2 == AR_SREV_VERSION_9485 {
            family = AtherosSiliconFamily::Ar9485;
        }

        if family != AtherosSiliconFamily::Ar9485 {
            return Ok(Some(Self {
                pci_dev: info.dev,
                vendor_id: info.vendor_id,
                device_id: info.device_id,
                srev,
                family,
                stage: AthBringupStage::UnsupportedGeneration(
                    "Biến thể Qualcomm AR9003 chưa nạp bảng RF INI riêng.",
                ),
                rf_kill_blocked: false,
                mmio,
                mac: provisional_mac,
                calib: Ar9485BoardCalib::DEFAULT_H116,
                eeprom_loaded: false,
                dma_phys: 0,
                dma_virt: 0,
                hp_rx_idx: 0,
                lp_rx_idx: 0,
                txc_idx: 0,
                txs_tail: 0,
                tx_buf_idx: 0,
                active_channel: 1,
                active_bssid: [0xFF; 6],
                associated: false,
                assoc_aid: 0,
                last_rssi_dbm: -65,
                last_rx_chan: 1,
            }));
        }

        let phys_offset = mapper.phys_offset().as_u64();
        let dma_phys = {
            let mut alloc = FRAME_ALLOCATOR.lock();
            alloc
                .alloc_contiguous_32bit(ATH_DMA_PAGES)
                .ok_or("ath9k: thiếu vùng RAM 32-bit liên tục cho vòng EDMA")?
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
            family,
            stage: AthBringupStage::HardwareInitFailed("Chưa khởi tạo radio AR9485."),
            rf_kill_blocked: false,
            mmio,
            mac: provisional_mac,
            calib: Ar9485BoardCalib {
                txrx_gain: 0x01, // mặc định an toàn wo_xlna nếu không đọc được OTP
                ..Ar9485BoardCalib::DEFAULT_H116
            },
            eeprom_loaded: false,
            dma_phys,
            dma_virt,
            hp_rx_idx: 0,
            lp_rx_idx: 0,
            txc_idx: 0,
            txs_tail: 0,
            tx_buf_idx: 0,
            active_channel: 1,
            active_bssid: [0xFF; 6],
            associated: false,
            assoc_aid: 0,
            last_rssi_dbm: -65,
            last_rx_chan: 1,
        };

        match card.bringup_ar9485_radio() {
            Ok(()) => {
                serial_println!(
                    "[ATH9K] {} READY ({:04x}:{:04x} srev=0x{:08x}) eep={} gain=0x{:02x} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    card.model_label(),
                    card.vendor_id,
                    card.device_id,
                    card.srev,
                    card.eeprom_loaded,
                    card.calib.txrx_gain,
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
                serial_println!("[ATH9K] AR9485 bringup failed: {}", err);
            }
        }

        Ok(Some(card))
    }

    /// Đánh thức khối RTC, lưu MAC sẵn có (nếu BIOS đã nạp), reset MAC và giải nén hiệu chuẩn EEPROM/OTP.
    fn bringup_ar9485_radio(&mut self) -> Result<(), &'static str> {
        self.disable_hw_interrupts();

        // Tắt L1 ASPM/D3 workaround (`AR_WA`) và ép RTC thức (`AR_RTC_FORCE_WAKE`)
        let wa = self.r32(AR_WA);
        let base_wa = if wa == 0 || wa == u32::MAX {
            0x0040_073F
        } else {
            wa | (1 << 14) | (1 << 13)
        };
        self.w32(AR_WA, base_wa);
        udelay_approx(20);
        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        udelay_approx(20);

        // Thử đọc MAC từ `AR_STA_ID0/1` trước khi cold-reset trong trường hợp BIOS đã khởi tạo sẵn
        self.try_capture_bios_sta_mac();

        self.power_on_and_reset_rtc()?;
        self.init_ar9485_pll();

        // Đọc và giải nén cấu hình nhà máy từ EEPROM hoặc OTP on-chip
        self.restore_eeprom_or_otp();

        // Khởi động đầy đủ MAC + Baseband + Radio + EDMA trên kênh 1 (2412 MHz)
        self.reset_hw_to_channel(1)?;
        self.stage = AthBringupStage::RadioReady;
        Ok(())
    }

    fn disable_hw_interrupts(&self) {
        self.w32(AR_IER, 0);
        self.w32(AR_INTR_ASYNC_MASK, 0);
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

    fn power_on_and_reset_rtc(&self) -> Result<(), &'static str> {
        self.w32(AR_RTC_FORCE_WAKE, 0x03);
        // Nếu RTC chưa ở trạng thái ON (0x02), thực hiện chu trình Power-On Reset
        if (self.r32(AR_RTC_STATUS) & 0x0F) != 0x02 {
            self.w32(AR_RTC_RESET, 0);
            udelay_approx(20);
            self.w32(AR_RTC_RESET, 1);
            if !self.wait_reg(AR_RTC_STATUS, 0x0F, 0x02, 20_000) {
                return Err("ath9k: khối nguồn AR_RTC_STATUS không bật lên ON");
            }
        }

        // Cold + Warm MAC reset (`AR_RTC_RC = 0x03 -> 0`)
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

    /// Thiết lập BB DPLL và RTC PLL cho AR9485 (40 MHz refclk) khớp `ath9k_hw_init_pll` (`hw.c:768-797, 915`).
    fn init_ar9485_pll(&self) {
        // 1. Đưa DPLL vào trạng thái power-down trước khi đổi hệ số nhân/chia
        self.w32(AR_CH0_BB_DPLL2, (1 << 16) | (0x40 << 19) | (0x04 << 26));
        // REFDIV = 5 [31:27], NINI = 0x58 [26:18], NFRAC = 0
        self.w32(AR_CH0_BB_DPLL1, (0x05 << 27) | (0x58 << 18));
        // LOCAL_PLL = 1 (bit 30), KI = 4 [29:26], KD = 0x40 [25:19], EN_NEGTRIG = 1 (bit 18), PLL_PWD = 1 (bit 16), OUTDIV = 1 [15:13]
        let dpll2_cfg =
            (1 << 30) | (0x04 << 26) | (0x40 << 19) | (1 << 18) | (1 << 16) | (1 << 13);
        self.w32(AR_CH0_BB_DPLL2, dpll2_cfg);
        // PHASE_SHIFT = 0x6 [29:23]
        let dpll3 = (self.r32(AR_CH0_BB_DPLL3) & !(0x7F << 23)) | (0x06 << 23);
        self.w32(AR_CH0_BB_DPLL3, dpll3);
        udelay_approx(20);
        // Xóa cờ PLL_PWD (bit 16) để khóa vòng pha DPLL
        self.w32(AR_CH0_BB_DPLL2, dpll2_cfg & !(1 << 16));
        delay_ms(1);

        // 2. Cấu hình `AR_RTC_PLL_CONTROL` (`REFDIV = 5 << 10 | DIV = 0x2C`)
        self.w32(AR_RTC_PLL_CONTROL, (0x05 << 10) | 0x2C);
        delay_ms(1);
        self.w32(AR_RTC_SLEEP_CLK, 1 << 1); // AR_RTC_FORCE_DERIVED_CLK
    }

    // ========================================================================
    // Đọc & giải nén EEPROM / OTP định dạng AR9300 (`ar9003_eeprom.c`)
    // ========================================================================
    fn nvram_read_word_eeprom(&self, word_off: usize) -> Option<u16> {
        let _ = self.r32(AR5416_EEPROM_OFFSET + (word_off << 2));
        if !self.wait_reg(AR_EEPROM_STATUS_DATA, 0x0005_0000, 0, 1500) {
            return None;
        }
        Some((self.r32(AR_EEPROM_STATUS_DATA) & 0xFFFF) as u16)
    }

    fn read_eeprom_rev(&self, mut address: i32, out: &mut [u8]) -> bool {
        if address < 0 || ((address as usize + out.len()) / 2) > 4095 {
            return false;
        }
        let mut pos = 0usize;
        let mut count = out.len();

        if (address & 1) == 0 && count > 0 {
            let Some(w) = self.nvram_read_word_eeprom((address / 2) as usize) else {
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
            let Some(w) = self.nvram_read_word_eeprom((address / 2) as usize) else {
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
            let Some(w) = self.nvram_read_word_eeprom((address / 2) as usize) else {
                return false;
            };
            out[pos] = (w >> 8) as u8;
        }
        true
    }

    fn otp_read_word(&self, word_addr: usize) -> Option<u32> {
        let _ = self.r32(AR9300_OTP_BASE + (word_addr << 2));
        // AR9300_OTP_STATUS_TYPE (0x7) == AR9300_OTP_STATUS_VALID (0x4)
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
        // Điền các trường nền tảng của `ar9300_default / h112 / h116 / x112 / x113` tại offset chuẩn:
        // [32]=txrxMask, [42]=featureEnable, [48]=txrxgain, [53..57]=antCtrlCommon, [57..61]=antCtrlCommon2, [61..63]=antCtrlChain[0]
        let (txrx_mask, feat, gain, ant_com, ant_com2, ant_ch0): (u8, u8, u8, u32, u32, u16) =
            match template_id {
                3 => (0x77, 0x0D, 0x10, 0x110, 0x44444, 0x0150), // ar9300_h112
                4 => (0x33, 0x0D, 0x10, 0x110, 0x44444, 0x0010), // ar9300_h116 (chuẩn AR9485!)
                5 => (0x77, 0x0D, 0x00, 0x110, 0x22222, 0x0010), // ar9300_x112
                6 => (0x77, 0x0D, 0x21, 0x110, 0x44444, 0x0150), // ar9300_x113
                _ => (0x77, 0x0C, 0x00, 0x110, 0x22222, 0x0150), // ar9300_default (2)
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
                    // _CompressNone
                    eep_buf.copy_from_slice(&raw_buf[4..4 + length]);
                    applied_blocks += 1;
                } else if code == 3 {
                    // _CompressBlock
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

    // ========================================================================
    // Khởi tạo MAC / Baseband / Radio / EDMA theo đúng `ath9k_hw_reset`
    // ========================================================================
    fn prog_ini_slice(&self, table: &[(u32, u32)]) {
        for (i, &(reg, val)) in table.iter().enumerate() {
            self.w32(reg as usize, val);
            if (i & 0x1F) == 0x1F {
                udelay_approx(1);
            }
        }
    }

    fn configure_gpio_output_mux(&self, gpio: u32, mux_type: u32) {
        if gpio >= 16 {
            return;
        }
        let addr = if gpio > 11 {
            AR_GPIO_OUTPUT_MUX3
        } else if gpio > 5 {
            AR_GPIO_OUTPUT_MUX2
        } else {
            AR_GPIO_OUTPUT_MUX1
        };
        let shift = (gpio % 6) * 5;
        let cur = self.r32(addr);
        self.w32(addr, (cur & !(0x1F << shift)) | ((mux_type & 0x1F) << shift));
        // Cấu hình hướng chân GPIO là Output (2 bit mỗi chân trong AR_GPIO_OE_OUT, 0x3 = Always Output)
        let oe_shift = gpio * 2;
        let oe = self.r32(AR_GPIO_OE_OUT);
        self.w32(AR_GPIO_OE_OUT, (oe & !(0x3 << oe_shift)) | (0x3 << oe_shift));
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
        // 1. Nếu bo mạch dùng eLNA ngoài (`rx_gain_idx == 0`), bật điều khiển xLNA trên GPIO 9
        if rx_gain_idx == 0 {
            self.configure_gpio_output_mux(9, 1); // AR_GPIO_OUTPUT_MUX_AS_PCIE_ATTENTION_LED = 1
        }

        // 2. Bảng chuyển mạch ăng-ten 2.4 GHz (`AR_PHY_SWITCH_COM`, `COM_2`, `CHAIN_0`)
        self.rmw_field(AR_PHY_SWITCH_COM, 0x0000_FFFF, 0, self.calib.ant_ctrl_common);
        self.rmw_field(
            AR_PHY_SWITCH_COM_2,
            0x00FF_FFFF,
            0,
            self.calib.ant_ctrl_common2,
        );
        self.rmw_field(
            AR_PHY_SWITCH_CHAIN_0,
            0x0000_0FFF,
            0,
            self.calib.ant_ctrl_chain0 as u32,
        );

        // 3. Bộ ổn áp nội PMU (`featureEnable & BIT(4)`) cho AR9485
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

        // 4. Hiệu chỉnh tụ thạch anh XTAL (`featureEnable & 0x40`)
        if (self.calib.feature_enable & 0x40) != 0 {
            let caps = (self.calib.tuning_caps & 0x7F) as u32;
            self.rmw_field(AR_CH0_XTAL, 0x7F00_0000, 24, caps);
            self.rmw_field(AR_CH0_XTAL, 0x00FE_0000, 17, caps);
        }

        // 5. Công suất phát mục tiêu an toàn (16 dBm = 32 half-dB = 0x20 mỗi tốc độ CCK/OFDM/HT20)
        for i in 0..9usize {
            self.w32(AR_PHY_POWER_TX_RATE_BASE + i * 4, 0x2020_2020);
        }
    }

    fn set_delta_slope(&self, freq_mhz: u32) {
        let coef_scaled = 0x6400_0000u32 / freq_mhz.max(2400);
        let mut msb = 31u32;
        while msb > 0 {
            if ((coef_scaled >> msb) & 1) != 0 {
                break;
            }
            msb -= 1;
        }
        // COEF_SCALE_S = 24 -> coef_exp = 14 - (msb - 24) = 38 - msb
        let coef_exp = 38u32.saturating_sub(msb);
        let shift = 24u32.saturating_sub(coef_exp);
        let half = if shift > 0 { 1u32 << (shift - 1) } else { 0 };
        let ds_coef_man = coef_scaled.wrapping_add(half) >> shift;
        let ds_coef_exp = coef_exp.saturating_sub(16);

        self.rmw_field(AR_PHY_TIMING3, 0xFFFE_0000, 17, ds_coef_man);
        self.rmw_field(AR_PHY_TIMING3, 0x0001_E000, 13, ds_coef_exp);
    }

    fn set_synth_freq_2g(&self, freq_mhz: u32) {
        let chan_sel = ar9485_synth_channel_sel_2g(freq_mhz);
        // bMode = 1 (bit 29) cho 2.4 GHz
        self.w32(AR_PHY_SYNTH_CONTROL, 1 << 29);
        // AR_PHY_SYNTH4_LONG_SHIFT_SELECT = bit 1
        self.set_bit(AR_PHY_65NM_CH0_SYNTH4, 1 << 1);
        // Nạp SYNTH7 và chốt xung `loadSynthChannel` (bit 31)
        let base = (chan_sel << 2) | (1 << 30);
        self.w32(AR_PHY_65NM_CH0_SYNTH7, base);
        self.w32(AR_PHY_65NM_CH0_SYNTH7, base | (1 << 31));
    }

    fn program_mac_addresses_and_filter(&self) {
        let sta0 = u32::from_le_bytes([self.mac[0], self.mac[1], self.mac[2], self.mac[3]]);
        let sta1 = (u16::from_le_bytes([self.mac[4], self.mac[5]]) as u32)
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
            // Khi đang quét hoặc bắt tay Auth/Assoc, bật thêm PROM để thu trọn mọi Beacon & Probe Response.
            rx_filter |= AR_RX_PROM;
        }
        self.w32(AR_RX_FILTER, rx_filter);
        self.w32(AR_PHY_ERR, 0);
    }

    fn init_mac_clocks_and_qcu0(&mut self) {
        // Xung nhịp 2.4 GHz HT20 = 40 MHz (`clockrate = 40`, `AR_USEC = 39`)
        let cur_usec = self.r32(AR_USEC);
        self.w32(AR_USEC, (cur_usec & !0xFF) | 39);
        self.w32(AR_D_GBL_IFS_SIFS, 10 * 40); // 10 us
        self.w32(AR_D_GBL_IFS_SLOT, 9 * 40); // 9 us short slot
        self.w32(AR_D_GBL_IFS_EIFS, 3600);
        self.w32(AR_TIME_OUT, (2500 << 16) | 2500); // ACK & CTS timeout (~62 us)
        self.w32(AR_RSSI_THR, 0x0000_0702);
        self.w32(AR_MAX_CFP_DUR, 0);

        // Kích hoạt QCU 0 ánh xạ sang DCU 0 (`ath9k_hw_resettxqueue`)
        self.w32(AR_Q_TXD, 0x03FF);
        udelay_approx(10);
        self.w32(AR_Q_TXD, 0);
        self.w32(AR_D0_QCUMASK, 1 << 0);
        // CWMIN = 15, CWMAX = 1023 (shift 10), AIFS = 2 (shift 20)
        self.w32(AR_D0_LCL_IFS, 15 | (1023 << 10) | (2 << 20));
        // FR_SH = 10, STA_SH = 32 (shift 8), STA_LG = 32 (shift 14)
        self.w32(AR_D0_RETRY_LIMIT, 10 | (10 << 4) | (32 << 8) | (32 << 14));
        self.w32(AR_Q0_MISC, 0x0000_0800); // AR_Q_MISC_DCU_EARLY_TERM_REQ
        self.w32(AR_D0_MISC, 0x0000_1102); // CW_BKOFF_EN | FRAG_WAIT_EN | 0x2

        // Cấu hình DMA EDMA 128-byte burst (`AR_DMASIZE_128B = 5`)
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

        // Khởi tạo vòng trạng thái TX EDMA (`ar9003_txs` * 32)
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
        let txs_end =
            txs_start + (TXS_RING_COUNT * core::mem::size_of::<Ar9003Txs>()) as u32;
        self.w32(AR_Q_STATUS_RING_START, txs_start);
        self.w32(AR_Q_STATUS_RING_END, txs_end);
    }

    fn setup_edma_rx_fifos(&mut self) {
        self.hp_rx_idx = 0;
        self.lp_rx_idx = 0;
        self.w32(AR_DATABUF_SIZE, RX_DATABUF_BYTES);
        self.w32(AR_RXBP_THRESH, (1 << 8) | 1); // LP thresh = 1, HP thresh = 1

        // Xóa sạch 48-byte `Ar9003Rxs` ở đầu từng buffer rồi nạp địa chỉ vật lý vào FIFO HP & LP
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

    fn reset_hw_to_channel(&mut self, channel: u8) -> Result<(), &'static str> {
        let freq = channel_to_freq_mhz(channel).unwrap_or(2412) as u32;
        if freq > 2484 {
            return Err("ath9k: AR9485 chỉ hỗ trợ băng tần 2.4 GHz");
        }
        self.active_channel = channel;

        // Tắt baseband trước khi reset MAC
        self.w32(AR_PHY_ACTIVE, 0);
        self.power_on_and_reset_rtc()?;
        self.init_ar9485_pll();
        self.disable_hw_interrupts();

        // Nạp đầy đủ chuỗi bảng INI 2.4 GHz HT20 (`ar9003_hw_process_ini`)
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
            _ => AR9485_TX_GAIN_LOW_OB_DB_2G20, // mode 0 & mode 2
        };
        self.prog_ini_slice(tx_gain_tbl);
        self.prog_ini_slice(AR9485_PCIE_SERDES);

        // `ar9003_hw_override_ini`: chặn RX tạm thời cho đến khi nạp xong FIFO EDMA
        self.set_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        let misc2 = (self.r32(AR_PCU_MISC_MODE2) & !0x0000_0040) | 0x0200_1000;
        self.w32(AR_PCU_MISC_MODE2, misc2);

        // Chế độ vô tuyến 2.4 GHz Dynamic (CCK + OFDM) + HT20
        self.w32(AR_PHY_MODE, 0x04);
        let gen_ctrl = (self.r32(AR_PHY_GEN_CTRL) | 0x0000_1005) & !0x0000_0010;
        self.w32(AR_PHY_GEN_CTRL, gen_ctrl);

        // Cấu hình 1x1 chainmask (Chain 0)
        self.w32(AR_PHY_RX_CHAINMASK, 0x01);
        self.w32(AR_PHY_CAL_CHAINMASK, 0x01);
        self.w32(AR_SELFGEN_MASK, 0x01);

        self.set_delta_slope(freq);
        self.apply_ar9485_board_values();
        self.set_synth_freq_2g(freq);

        self.program_mac_addresses_and_filter();
        self.init_mac_clocks_and_qcu0();
        self.setup_edma_rx_fifos();

        // Bật PHY & chờ bộ tổng hợp tần số khóa pha (`ar9003_hw_init_bb`)
        let rx_delay = self.r32(AR_PHY_RX_DELAY) & 0x3FFF;
        self.w32(AR_PHY_ACTIVE, 1);
        udelay_approx((rx_delay / 10).clamp(200, 3000));

        // Hiệu chuẩn offset ADC/AGC (`AR_PHY_AGC_CONTROL_CAL = bit 0`)
        self.set_bit(AR_PHY_AGC_CONTROL, 1);
        let _ = self.wait_reg(AR_PHY_AGC_CONTROL, 1, 0, 20_000);

        // Mở khóa thu gói EDMA RX (`ar9003_hw_rx_enable` + `ath9k_hw_startpcureceive`)
        self.w32(AR_CR, 0);
        self.clear_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
        Ok(())
    }

    /// Đổi kênh nhanh trên dải 2.4 GHz (`ath9k_hw_channel_change`) chỉ mất ~0.2 ms, giữ nguyên FIFO EDMA.
    fn fast_tune_channel_2g(&mut self, channel: u8) -> Result<(), NetError> {
        let Some(freq) = channel_to_freq_mhz(channel) else {
            return Err(NetError::InvalidFrame);
        };
        if channel > 14 || freq > 2484 {
            return Err(NetError::InvalidFrame);
        }
        if self.active_channel == channel {
            return Ok(());
        }

        // Chờ hàng đợi QCU 0 phát nốt khung đang dở (nếu có) trước khi xin RF bus
        let _ = self.wait_reg(AR_Q_TXE, 1, 0, 2500);

        self.w32(AR_PHY_RFBUS_REQ, 1);
        if !self.wait_reg(AR_PHY_RFBUS_GRANT, 1, 1, 1500) {
            self.w32(AR_PHY_RFBUS_REQ, 0);
            // Nếu RF bus đang kẹt, fallback về reset đầy đủ trên kênh mới
            return self
                .reset_hw_to_channel(channel)
                .map_err(NetError::Hardware);
        }

        self.set_synth_freq_2g(freq as u32);
        self.set_delta_slope(freq as u32);
        udelay_approx(150);
        self.w32(AR_PHY_RFBUS_REQ, 0);

        self.active_channel = channel;
        self.w32(AR_CR, 0);
        Ok(())
    }

    fn drain_tx_status_ring(&mut self) {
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

            let mut copied_len: Option<usize> = None;
            // Atheros đính kèm 4 byte FCS ở cuối payload 802.11 (`raw_len = mpdu_len + 4`)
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
                    if (1..=90).contains(&rssi_rel) {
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

            // Xóa sạch header `Ar9003Rxs` (48 byte) và đẩy trả buffer vào cuối FIFO phần cứng ngay lập tức
            unsafe {
                write_bytes(buf_virt, 0, RX_STATUS_BYTES);
            }
            fence(Ordering::SeqCst);
            self.w32(rxdp_reg, buf_phys);

            if let Some(n) = copied_len {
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
        // AR9485 không dùng firmware ngoài; trả `true` chỉ khi phần cứng chưa sẵn sàng để chặn quét lỗi.
        self.stage != AthBringupStage::RadioReady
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
                self.fast_tune_channel_2g(1)
            }
            AthBringupStage::UnsupportedGeneration(msg)
            | AthBringupStage::HardwareInitFailed(msg) => Err(NetError::Hardware(msg)),
            AthBringupStage::RfKillBlocked => Err(NetError::Hardware(
                "Công tắc phần cứng RF-Kill đang khóa Wi-Fi Qualcomm.",
            )),
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        None
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        if self.stage != AthBringupStage::RadioReady {
            return Err(NetError::Hardware("Radio Qualcomm Atheros chưa sẵn sàng."));
        }
        self.fast_tune_channel_2g(channel)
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
        self.fast_tune_channel_2g(channel)?;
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
        if self.stage != AthBringupStage::RadioReady {
            return Err(NetError::LinkDown);
        }
        if dot11_frame.len() < 24 || dot11_frame.len() + 4 > RX_BUF_STRIDE {
            return Err(NetError::InvalidFrame);
        }

        self.drain_tx_status_ring();
        // Chờ ngắn (tối đa ~3 ms) nếu QCU 0 còn đang phát nốt khung trước đó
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
        // info: DescId = 0x168C [31:16], TxRxDesc = 1 (bit 15), CtrlStat = 1 (bit 14), QCU = 0 [11:8], len = 0x17 (23 dwords)
        txc.info = (ATHEROS_VENDOR_ID << 16) | (1 << 15) | (1 << 14) | 0x17;
        txc.link = 0;
        txc.data0 = pkt_phys;
        txc.ctl3 = ((dot11_frame.len() as u32) << 16) & 0x0FFF_0000;
        txc.ctl10 = ar9003_calc_ptr_checksum(&txc) as u32;
        // ctl11: FrameLen (kèm 4B FCS) | XmitPower0 (0x3F = tuân theo bảng rate power) | ClrDestMask (bit 24)
        txc.ctl11 = (pkt_len_with_fcs & 0x0FFF) | (0x3F << 16) | 0x0100_0000;
        // ctl12: NoAck (bit 24) cho khung quảng bá, FrameType = NORMAL (0)
        txc.ctl12 = if is_multicast { 0x0100_0000 } else { 0 };
        // ctl13: XmitDataTries0 [19:16] | DurUpdateEna (bit 15)
        txc.ctl13 = (tries << 16) | (if is_multicast { 0 } else { 0x0000_8000 });
        txc.ctl14 = hw_rate;
        // ctl18: ChainSel0 = 0x01 (Chain 0 tại bits [4:2])
        txc.ctl18 = 0x01 << 2;
        // ctl19: AR_Not_Sounding (bit 29)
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
        if self.stage != AthBringupStage::RadioReady {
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

    fn stop_hw(&mut self, dev: pci::Device) {
        if self.mmio != 0 {
            self.disable_hw_interrupts();
            self.w32(AR_Q_TXD, 0x03FF);
            self.set_bit(AR_DIAG_SW, AR_DIAG_RX_DIS | AR_DIAG_RX_ABORT);
            self.w32(AR_PHY_ACTIVE, 0);
        }
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !0x0004);
    }
}

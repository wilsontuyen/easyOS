//! Driver polling tối giản cho Intel LPSS DesignWare I2C + thiết bị I2C-HID
//! (ví dụ touchpad laptop Asus Vivobook A510U).
//! Thuộc tính: `#![no_std]` (kế thừa từ crate root), không `alloc`, không ngắt,
//! busy-wait có timeout để không bao giờ treo boot, không đặt mảng lớn trên stack
//! (tối đa 256 byte cho một input report).

use x86_64::structures::paging::{
    Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::memory;
use crate::pci;
use crate::ps2::InputEvent;
use crate::timer;

/// Vùng VA riêng dùng để ánh xạ MMIO của từng controller LPSS I2C.
const MMIO_BASE: u64 = 0xffff_c000_0400_0000;
const MMIO_SIZE: u64 = 0x1000;
const MAX_CTRL: usize = 2;

// Thanh ghi DesignWare I2C (offset so với BAR0 đã map).
const IC_CON: u16 = 0x00;
const IC_TAR: u16 = 0x04;
const IC_DATA_CMD: u16 = 0x10;
const IC_RAW_INTR_STAT: u16 = 0x34; // bit 6 = TX_ABRT
const IC_INTR_MASK: u16 = 0x30;
const IC_FS_SCL_HCNT: u16 = 0x1c;
const IC_FS_SCL_LCNT: u16 = 0x20;
const IC_STATUS: u16 = 0x70; // bit 5 = MST_ACTIVITY
const IC_TXFLR: u16 = 0x74;
const IC_RXFLR: u16 = 0x78;
const IC_CLR_TX_ABRT: u16 = 0x54;
const IC_ENABLE: u16 = 0x6c;
const IC_ENABLE_STATUS: u16 = 0x9c; // bit 0 = IC_EN
const IC_COMP_TYPE: u16 = 0xfc;

const IC_COMP_TYPE_EXPECTED: u32 = 0x4457_0140;

// Thanh ghi riêng của LPSS (offset so với BAR0 đã map).
const LPSS_PRV_CLOCK_PARAMS: u16 = 0x200;
const LPSS_RESET: u16 = 0x204;

fn is_lpss_i2c(device: u16) -> bool {
    matches!(
        device,
        0x9d60..=0x9d65
            | 0xa160..=0xa163
            | 0x9de8..=0x9deb
            | 0x02e8..=0x02eb
            | 0xa0e8..=0xa0eb
            | 0x51e8..=0x51eb
            | 0x54e8..=0x54eb
            | 0x43e8..=0x43eb
    )
}

struct Ctrl {
    base: VirtAddr,
}

static mut CTRLS: [Option<Ctrl>; MAX_CTRL] = [None, None];
static mut CTRL_COUNT: usize = 0;

static mut HID_READY: bool = false;
static mut HID_CTRL: usize = 0;
static mut HID_ADDR: u8 = 0;
static mut HID_MAX_IN: u16 = 0;
static mut HID_CMD_REG: u16 = 0;
static mut HID_DATA_REG: u16 = 0;
static mut HID_IN_REG: u16 = 0;

/// Bộ đệm tĩnh 1 KiB dùng đọc HID Report Descriptor (tránh đặt mảng lớn trên stack 16 KiB).
static mut REPORT_DESC_BUF: [u8; 1024] = [0; 1024];

// Cấu hình & bố cục bit của gói Precision Touchpad (PTP) rút trích từ HID Report Descriptor.
const MAX_PTP_SLOTS: usize = 5;

static mut PTP_IN_ID: u8 = 0;
static mut PTP_IN_BYTES: u8 = 0;
static mut PTP_MAX_X: u16 = 0;
static mut PTP_MAX_Y: u16 = 0;
static mut PTP_SLOT_COUNT: u8 = 0;
static mut PTP_TIP_BITS: [u16; MAX_PTP_SLOTS] = [0; MAX_PTP_SLOTS];
static mut PTP_CID_BITS: [u16; MAX_PTP_SLOTS] = [0; MAX_PTP_SLOTS];
static mut PTP_CID_SIZES: [u8; MAX_PTP_SLOTS] = [0; MAX_PTP_SLOTS];
static mut PTP_X_BITS: [u16; MAX_PTP_SLOTS] = [0; MAX_PTP_SLOTS];
static mut PTP_Y_BITS: [u16; MAX_PTP_SLOTS] = [0; MAX_PTP_SLOTS];
static mut PTP_HAS_X: bool = false;
static mut PTP_X_SIZE: u8 = 16;
static mut PTP_HAS_Y: bool = false;
static mut PTP_Y_SIZE: u8 = 16;
static mut PTP_HAS_CC: bool = false;
static mut PTP_CC_BIT: u16 = 0;
static mut PTP_CC_SIZE: u8 = 8;
static mut PTP_HAS_BTN: bool = false;
static mut PTP_BTN_BIT: u16 = 0;

// Trạng thái theo dõi chuyển động & cử chỉ PTP qua các lần poll().
static mut PTP_REPORTS_LOGGED: u8 = 0;
static mut PTP_HAS_PREV: bool = false;
static mut PTP_PREV_SLOT: u8 = 0xFF;
static mut PTP_PREV_X: u16 = 0;
static mut PTP_PREV_Y: u16 = 0;
static mut PTP_LAST_X: u16 = 0;
static mut PTP_LAST_Y: u16 = 0;
static mut PTP_REM_X: isize = 0;
static mut PTP_REM_Y: isize = 0;
static mut PTP_PREV_BTN: bool = false;
static mut PTP_LEFT_DOWN: bool = false;
static mut PTP_PREV_CONTACTS: u8 = 0;
static mut PTP_TWO_FINGER_ACTIVE: bool = false;
static mut PTP_TWO_FINGER_TICK: u64 = 0;
static mut PTP_GESTURE_HAD_BTN: bool = false;
static mut PTP_HYBRID_REM: u8 = 0;
static mut PTP_HYBRID_DOWN: u8 = 0;
static mut PTP_HYBRID_TOTAL: u8 = 0;
static mut PTP_HYBRID_FIRST_CID: u8 = 0;
static mut PTP_HYBRID_FIRST_X: u16 = 0;
static mut PTP_HYBRID_FIRST_Y: u16 = 0;
static mut PTP_HYBRID_HAS_FIRST: bool = false;

static mut HID_SCREEN_W: usize = 0;
static mut HID_SCREEN_H: usize = 0;
static mut HID_SEED: bool = false;
static mut HID_PREV_LEFT: bool = false;
static mut HID_PREV_RIGHT: bool = false;
static mut HID_REPORTS_LOGGED: u8 = 0;
static mut HID_ERR_COUNT: u8 = 0;
static mut HID_LAST_ERR_TICK: u64 = 0;

const HEX: &[u8; 16] = b"0123456789abcdef";

fn fmt_u8_hex(out: &mut [u8; 2], v: u8) -> &str {
    out[0] = HEX[(v >> 4) as usize];
    out[1] = HEX[(v & 0x0F) as usize];
    core::str::from_utf8(out).expect("hex is ASCII")
}

fn fmt_u16_hex(out: &mut [u8; 6], v: u16) -> &str {
    out[0] = b'0';
    out[1] = b'x';
    for i in 0..4usize {
        out[2 + i] = HEX[((v >> (12 - 4 * i)) & 0x0F) as usize];
    }
    core::str::from_utf8(out).expect("hex is ASCII")
}

fn fmt_u32_hex(out: &mut [u8; 10], v: u32) -> &str {
    out[0] = b'0';
    out[1] = b'x';
    for i in 0..8usize {
        out[2 + i] = HEX[((v >> (28 - 4 * i)) & 0x0F) as usize];
    }
    core::str::from_utf8(out).expect("hex is ASCII")
}

fn fmt_u64_hex(out: &mut [u8; 18], v: u64) -> &str {
    out[0] = b'0';
    out[1] = b'x';
    for i in 0..16usize {
        out[2 + i] = HEX[((v >> (60 - 4 * i)) & 0x0F) as usize];
    }
    core::str::from_utf8(out).expect("hex is ASCII")
}

unsafe fn mmio_read32(base: VirtAddr, offset: u16) -> u32 {
    let ptr: *mut u32 = (base.as_u64() + offset as u64) as *mut u32;
    ptr.read_volatile()
}

unsafe fn mmio_write32(base: VirtAddr, offset: u16, value: u32) {
    let ptr: *mut u32 = (base.as_u64() + offset as u64) as *mut u32;
    ptr.write_volatile(value);
}

/// Trả true nếu TX_ABRT đang được báo (thiết bị NACK địa chỉ).
unsafe fn tx_abrt_pending(base: VirtAddr) -> bool {
    mmio_read32(base, IC_RAW_INTR_STAT) & (1 << 6) != 0
}

/// Xóa cờ TX_ABRT (đọc IC_CLR_TX_ABRT).
unsafe fn clear_tx_abrt(base: VirtAddr) {
    let _ = mmio_read32(base, IC_CLR_TX_ABRT);
}

/// Chờ điều kiện, thoát sớm nếu TX_ABRT. Giới hạn `max_iter` vòng lặp.
unsafe fn wait_until_no_abort(base: VirtAddr, mut cond: impl FnMut() -> bool, max_iter: u64) -> bool {
    for _ in 0..max_iter {
        if tx_abrt_pending(base) {
            return false;
        }
        if cond() {
            return true;
        }
    }
    false
}

/// Đợi `ticks` tick PIT (1 tick = 10 ms).
fn wait_ticks(ticks: u64) {
    let start = timer::ticks();
    while timer::ticks().saturating_sub(start) < ticks {}
}

/// Chọn mục tiêu I2C trước khi thay IC_TAR: tắt IC_ENABLE, chờ dừng, xóa TX_ABRT,
/// ghi IC_TAR, rồi bật IC_ENABLE. Chỉ dùng trong init().
unsafe fn set_target(base: VirtAddr, addr: u8) {
    mmio_write32(base, IC_ENABLE, 0);
    let _ = wait_until_no_abort(base, || mmio_read32(base, IC_ENABLE_STATUS) & 1 == 0, 5_000);
    clear_tx_abrt(base);
    mmio_write32(base, IC_TAR, addr as u32);
    mmio_write32(base, IC_ENABLE, 1);
}

/// Ghi `buf` lên bus I2C (byte cuối có bit STOP 0x200). Trả false nếu timeout/TX_ABRT.
unsafe fn i2c_write(base: VirtAddr, _addr: u8, buf: &[u8]) -> bool {
    let last = buf.len().saturating_sub(1);
    for (i, &byte) in buf.iter().enumerate() {
        if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) < 8, 5_000) {
            return false;
        }
        let cmd = if i == last {
            byte as u32 | 0x200 // STOP trên byte cuối
        } else {
            byte as u32
        };
        mmio_write32(base, IC_DATA_CMD, cmd);
        if tx_abrt_pending(base) {
            clear_tx_abrt(base);
            return false;
        }
    }
    if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) == 0, 5_000) {
        return false;
    }
    if !wait_until_no_abort(base, || mmio_read32(base, IC_STATUS) & (1 << 5) == 0, 5_000) {
        return false;
    }
    if tx_abrt_pending(base) {
        clear_tx_abrt(base);
        return false;
    }
    true
}

/// Ghi `wbuf` rồi đọc `rbuf` (RESTART giữa hai phần, không STOP giữa).
/// Byte đọc cuối có bit STOP 0x200; rút RX FIFO xen kẽ trong lúc gửi lệnh đọc.
/// `max_spins` giới hạn số vòng chờ rút RX FIFO (`3_000` cho `poll()`, `50_000` khi đọc Report Descriptor dài).
unsafe fn i2c_write_read(
    base: VirtAddr,
    _addr: u8,
    wbuf: &[u8],
    rbuf: &mut [u8],
    max_spins: u64,
) -> bool {
    let step_limit = max_spins.max(5_000);
    // Ghi phần wbuf (không STOP, sẽ RESTART sang phần đọc).
    let w_last = wbuf.len().saturating_sub(1);
    for (i, &byte) in wbuf.iter().enumerate() {
        if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) < 8, step_limit) {
            return false;
        }
        let cmd = if rbuf.is_empty() && i == w_last {
            byte as u32 | 0x200 // STOP nếu không có phần đọc
        } else {
            byte as u32
        };
        mmio_write32(base, IC_DATA_CMD, cmd);
        if tx_abrt_pending(base) {
            clear_tx_abrt(base);
            return false;
        }
    }
    // Gửi lệnh đọc, rút RX FIFO xen kẽ. Giữ số lệnh đọc đang bay (i - rx_idx) < 8
    // để không bao giờ tràn RX FIFO ngay cả khi ngắt timer chen ngang lúc đọc 1024 byte.
    let mut rx_idx = 0usize;
    for i in 0..rbuf.len() {
        while mmio_read32(base, IC_RXFLR) > 0 && rx_idx < rbuf.len() {
            rbuf[rx_idx] = mmio_read32(base, IC_DATA_CMD) as u8;
            rx_idx += 1;
        }
        if i.saturating_sub(rx_idx) >= 8 {
            if !wait_until_no_abort(base, || mmio_read32(base, IC_RXFLR) > 0, step_limit) {
                return false;
            }
            while mmio_read32(base, IC_RXFLR) > 0 && rx_idx < rbuf.len() {
                rbuf[rx_idx] = mmio_read32(base, IC_DATA_CMD) as u8;
                rx_idx += 1;
            }
        }
        if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) < 8, step_limit) {
            return false;
        }
        let cmd = if i == rbuf.len() - 1 {
            0x100 | 0x200 // CMD=read + STOP trên byte đọc cuối
        } else {
            0x100 // CMD=read
        };
        mmio_write32(base, IC_DATA_CMD, cmd);
        if tx_abrt_pending(base) {
            clear_tx_abrt(base);
            return false;
        }
    }
    // Đợi cho đến khi tất cả byte đọc đã được rút ra RX FIFO hoặc TX_ABRT.
    let mut spins = 0u64;
    loop {
        if rx_idx == rbuf.len() {
            break;
        }
        while mmio_read32(base, IC_RXFLR) > 0 && rx_idx < rbuf.len() {
            rbuf[rx_idx] = mmio_read32(base, IC_DATA_CMD) as u8;
            rx_idx += 1;
        }
        if tx_abrt_pending(base) {
            clear_tx_abrt(base);
            return false;
        }
        spins += 1;
        if spins > max_spins {
            return false;
        }
    }
    if !wait_until_no_abort(base, || mmio_read32(base, IC_STATUS) & (1 << 5) == 0, step_limit) {
        return false;
    }
    if tx_abrt_pending(base) {
        clear_tx_abrt(base);
        return false;
    }
    rx_idx == rbuf.len()
}

/// Đọc `len` byte từ thiết bị I2C (không lệnh điều khiển trước đó).
unsafe fn i2c_read(base: VirtAddr, addr: u8, buf: &mut [u8], max_spins: u64) -> bool {
    i2c_write_read(base, addr, &[], buf, max_spins)
}

/// Kiểm tra một địa chỉ slave có phản hồi ACK trên bus (ghi 1 byte dummy + STOP, xem TX_ABRT).
#[allow(dead_code)]
unsafe fn i2c_probe_addr(base: VirtAddr, _addr: u8) -> bool {
    if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) < 8, 5_000) {
        return false;
    }
    mmio_write32(base, IC_DATA_CMD, 0x00 | 0x200); // byte giả + STOP
    if !wait_until_no_abort(base, || mmio_read32(base, IC_TXFLR) == 0, 5_000) {
        return false;
    }
    if !wait_until_no_abort(base, || mmio_read32(base, IC_STATUS) & (1 << 5) == 0, 5_000) {
        return false;
    }
    let abrt = tx_abrt_pending(base);
    clear_tx_abrt(base);
    !abrt
}

/// Đọc thanh ghi PMCSR qua danh sách PCI Capabilities (bắt đầu ở offset 0x34, Cap ID 0x01).
unsafe fn pmcsr_read(dev: pci::Device) -> u16 {
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    for _ in 0..32 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        if (header as u8) == 0x01 {
            return (dev.read(cap + 4) & 0xFFFF) as u16;
        }
        cap = ((header >> 8) & 0xFC) as u8;
    }
    0xFFFF
}

/// Ghi thanh ghi PMCSR (chỉ bit 0..1, giữ lại các bit cao của thanh ghi).
unsafe fn pmcsr_write(dev: pci::Device, value: u16) {
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    for _ in 0..32 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        if (header as u8) == 0x01 {
            let mut reg = dev.read(cap + 4);
            reg = (reg & !0x3u32) | ((value as u32) & 0x3);
            dev.write32(cap + 4, reg);
            return;
        }
        cap = ((header >> 8) & 0xFC) as u8;
    }
}

#[derive(Clone, Copy)]
struct HidDesc {
    w_rep_desc_len: u16,
    w_rep_desc_reg: u16,
    in_reg: u16,
    w_max_in: u16,
    cmd_reg: u16,
    w_data_reg: u16,
    vid: u16,
    pid: u16,
}

/// Đọc HID Descriptor (30 byte) ở một địa chỉ descriptor, kiểm tra tính hợp lệ.
/// Theo Microsoft I2C-HID Specification:
///   buf[0..2]   = wHIDDescLength (phải == 30)
///   buf[2..4]   = bcdVersion (phải == 0x0100)
///   buf[4..6]   = wReportDescLength (w_rep_desc_len)
///   buf[6..8]   = wReportDescRegister (w_rep_desc_reg)
///   buf[8..10]  = wInputRegister (in_reg)
///   buf[10..12] = wMaxInputLength (w_max_in)
///   buf[16..18] = wCommandRegister (cmd_reg)
///   buf[18..20] = wDataRegister (w_data_reg)
///   buf[20..22] = wVendorID (vid)
///   buf[22..24] = wProductID (pid)
unsafe fn probe_hid(base: VirtAddr, addr: u8) -> Option<HidDesc> {
    for &desc_addr in &[0x0001u16, 0x0020u16] {
        let cmd = [desc_addr as u8, (desc_addr >> 8) as u8];
        let mut buf = [0u8; 30];
        if !i2c_write_read(base, addr, &cmd, &mut buf, 3_000) {
            continue;
        }
        let w_hid_desc_len = u16::from_le_bytes([buf[0], buf[1]]);
        let bcd_version = u16::from_le_bytes([buf[2], buf[3]]);
        let w_rep_desc_len = u16::from_le_bytes([buf[4], buf[5]]);
        let w_rep_desc_reg = u16::from_le_bytes([buf[6], buf[7]]);
        let in_reg = u16::from_le_bytes([buf[8], buf[9]]);
        let w_max_in = u16::from_le_bytes([buf[10], buf[11]]);
        let cmd_reg = u16::from_le_bytes([buf[16], buf[17]]);
        let w_data_reg = u16::from_le_bytes([buf[18], buf[19]]);
        let vid = u16::from_le_bytes([buf[20], buf[21]]);
        let pid = u16::from_le_bytes([buf[22], buf[23]]);
        if w_hid_desc_len != 30 {
            continue;
        }
        if bcd_version != 0x0100 {
            continue;
        }
        if !(3..=256).contains(&w_max_in) {
            continue;
        }
        return Some(HidDesc {
            w_rep_desc_len,
            w_rep_desc_reg,
            in_reg,
            w_max_in,
            cmd_reg,
            w_data_reg,
            vid,
            pid,
        });
    }
    None
}

#[derive(Clone, Copy)]
struct HidGlobalState {
    usage_page: u16,
    logical_max: u32,
    report_size: u16,
    report_count: u16,
    report_id: u8,
}

impl HidGlobalState {
    const fn empty() -> Self {
        Self {
            usage_page: 0,
            logical_max: 0,
            report_size: 0,
            report_count: 0,
            report_id: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct PtpDescInfo {
    ptp_feat_id: u8,
    ptp_feat_bits: u16,
    input_mode_bit: u16,
    sel_feat_id: u8,
    sel_feat_bits: u16,
    sel_bit: u16,
    ptp_in_id: u8,
    ptp_in_bits: u16,
    max_x: u16,
    max_y: u16,
    slot_count: u8,
    tip_bits: [u16; MAX_PTP_SLOTS],
    cid_bits: [u16; MAX_PTP_SLOTS],
    cid_sizes: [u8; MAX_PTP_SLOTS],
    x_bits: [u16; MAX_PTP_SLOTS],
    y_bits: [u16; MAX_PTP_SLOTS],
    has_x: bool,
    x_size: u8,
    has_y: bool,
    y_size: u8,
    has_cc: bool,
    cc_bit: u16,
    cc_size: u8,
    has_btn: bool,
    btn_bit: u16,
}

impl PtpDescInfo {
    const fn empty() -> Self {
        Self {
            ptp_feat_id: 0,
            ptp_feat_bits: 0,
            input_mode_bit: 0,
            sel_feat_id: 0,
            sel_feat_bits: 0,
            sel_bit: 0,
            ptp_in_id: 0,
            ptp_in_bits: 0,
            max_x: 0,
            max_y: 0,
            slot_count: 0,
            tip_bits: [0; MAX_PTP_SLOTS],
            cid_bits: [0; MAX_PTP_SLOTS],
            cid_sizes: [0; MAX_PTP_SLOTS],
            x_bits: [0; MAX_PTP_SLOTS],
            y_bits: [0; MAX_PTP_SLOTS],
            has_x: false,
            x_size: 16,
            has_y: false,
            y_size: 16,
            has_cc: false,
            cc_bit: 0,
            cc_size: 8,
            has_btn: false,
            btn_bit: 0,
        }
    }
}

/// Quét HID Report Descriptor tìm:
/// - `ptp_feat_id`: Feature report có `Usage Page == 0x0D` và `Usage == 0x52` (Input Mode)
/// - `sel_feat_id`: Feature report có `Usage Page == 0x0D` và `Usage == 0x57`/`0x58` (Selective Reporting)
/// - `ptp_in_id`: Input report thuộc collection Touchpad (`Usage Page == 0x0D`, `Usage == 0x05`)
/// - `max_x`, `max_y` và vị trí bit chính xác của Tip, Contact ID, X, Y, Contact Count, Button.
fn parse_ptp_report_desc(desc: &[u8]) -> PtpDescInfo {
    let mut info = PtpDescInfo::empty();
    let mut global = HidGlobalState::empty();
    let mut stack = [HidGlobalState::empty(); 4];
    let mut stack_len = 0usize;

    let mut local_usages = [(0u16, 0u16); 16];
    let mut local_count = 0usize;
    let mut usage_min: Option<(u16, u16)> = None;
    let mut usage_max: Option<u16> = None;

    let mut col_depth = 0u8;
    let mut touchpad_depth = 0u8;
    let mut ptp_in_confirmed = false;
    let mut x_count = 0usize;
    let mut y_count = 0usize;
    let mut cid_count = 0usize;

    let mut in_bit_off = [0u16; 32];
    let mut feat_bit_off = [0u16; 32];

    let mut pos = 0usize;
    while pos < desc.len() {
        let prefix = desc[pos];
        if prefix == 0xFE {
            // Long item: [0xFE, bDataSize, bLongItemTag, data...]
            if pos + 2 >= desc.len() {
                break;
            }
            let dlen = desc[pos + 1] as usize;
            pos = pos.saturating_add(3 + dlen);
            continue;
        }

        let dlen = match prefix & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if pos + 1 + dlen > desc.len() {
            break;
        }
        let uval: u32 = match dlen {
            0 => 0,
            1 => desc[pos + 1] as u32,
            2 => u16::from_le_bytes([desc[pos + 1], desc[pos + 2]]) as u32,
            _ => u32::from_le_bytes([
                desc[pos + 1],
                desc[pos + 2],
                desc[pos + 3],
                desc[pos + 4],
            ]),
        };
        pos += 1 + dlen;

        match prefix & 0xFC {
            // Global items
            0x04 => global.usage_page = (uval & 0xFFFF) as u16,
            0x24 => global.logical_max = uval,
            0x74 => global.report_size = (uval & 0xFFFF) as u16,
            0x84 => global.report_id = (uval & 0xFF) as u8,
            0x94 => global.report_count = (uval & 0xFFFF) as u16,
            0xA4 => {
                if stack_len < stack.len() {
                    stack[stack_len] = global;
                    stack_len += 1;
                }
            }
            0xB4 => {
                if stack_len > 0 {
                    stack_len -= 1;
                    global = stack[stack_len];
                }
            }

            // Local items
            0x08 => {
                let (up, uid) = if dlen == 4 {
                    (((uval >> 16) & 0xFFFF) as u16, (uval & 0xFFFF) as u16)
                } else {
                    (global.usage_page, (uval & 0xFFFF) as u16)
                };
                if local_count < local_usages.len() {
                    local_usages[local_count] = (up, uid);
                    local_count += 1;
                }
            }
            0x18 => {
                let (up, uid) = if dlen == 4 {
                    (((uval >> 16) & 0xFFFF) as u16, (uval & 0xFFFF) as u16)
                } else {
                    (global.usage_page, (uval & 0xFFFF) as u16)
                };
                usage_min = Some((up, uid));
            }
            0x28 => {
                usage_max = Some((uval & 0xFFFF) as u16);
            }

            // Main: Collection
            0xA0 => {
                col_depth = col_depth.saturating_add(1);
                if touchpad_depth == 0 {
                    for i in 0..local_count {
                        if local_usages[i] == (0x0D, 0x05) {
                            touchpad_depth = col_depth;
                            break;
                        }
                    }
                }
                local_count = 0;
                usage_min = None;
                usage_max = None;
            }

            // Main: End Collection
            0xC0 => {
                if touchpad_depth != 0 && col_depth == touchpad_depth {
                    touchpad_depth = 0;
                }
                col_depth = col_depth.saturating_sub(1);
                local_count = 0;
                usage_min = None;
                usage_max = None;
            }

            // Main: Input
            0x80 => {
                let rid = global.report_id;
                let rsize = global.report_size;
                let rcount = global.report_count;
                let base_bit = if (rid as usize) < in_bit_off.len() {
                    in_bit_off[rid as usize]
                } else {
                    0
                };

                if touchpad_depth != 0 && rid != 0 {
                    if info.ptp_in_id == 0 {
                        info.ptp_in_id = rid;
                    }
                    let check_n = rcount.min(32);
                    for idx in 0..check_n {
                        let (up, uid) = resolve_field_usage(
                            idx,
                            global.usage_page,
                            &local_usages,
                            local_count,
                            usage_min,
                            usage_max,
                        );
                        if (up == 0x0D && uid == 0x42) || (up == 0x01 && uid == 0x30) {
                            if !ptp_in_confirmed && info.ptp_in_id != rid {
                                info.ptp_in_id = rid;
                                info.max_x = 0;
                                info.max_y = 0;
                                info.slot_count = 0;
                                info.has_x = false;
                                info.has_y = false;
                                info.has_cc = false;
                                info.has_btn = false;
                                x_count = 0;
                                y_count = 0;
                                cid_count = 0;
                            }
                            ptp_in_confirmed = true;
                        }
                    }

                    // Chỉ trích xuất trường dữ liệu (bỏ qua Constant/Padding bit 0 = 1).
                    if rid == info.ptp_in_id && (uval & 0x01) == 0 {
                        for idx in 0..check_n {
                            let (up, uid) = resolve_field_usage(
                                idx,
                                global.usage_page,
                                &local_usages,
                                local_count,
                                usage_min,
                                usage_max,
                            );
                            let field_bit = base_bit.saturating_add(idx.saturating_mul(rsize));
                            if up == 0x0D && uid == 0x42 {
                                if (info.slot_count as usize) < MAX_PTP_SLOTS {
                                    info.tip_bits[info.slot_count as usize] = field_bit;
                                    info.slot_count += 1;
                                }
                            } else if up == 0x0D && uid == 0x51 {
                                if cid_count < MAX_PTP_SLOTS {
                                    info.cid_bits[cid_count] = field_bit;
                                    info.cid_sizes[cid_count] = (rsize as u8).min(8);
                                    cid_count += 1;
                                }
                            } else if up == 0x01 && uid == 0x30 {
                                if x_count < MAX_PTP_SLOTS {
                                    info.x_bits[x_count] = field_bit;
                                    x_count += 1;
                                }
                                if !info.has_x {
                                    info.has_x = true;
                                    info.x_size = (rsize as u8).clamp(1, 16);
                                    info.max_x = (global.logical_max.min(0xFFFF)) as u16;
                                }
                            } else if up == 0x01 && uid == 0x31 {
                                if y_count < MAX_PTP_SLOTS {
                                    info.y_bits[y_count] = field_bit;
                                    y_count += 1;
                                }
                                if !info.has_y {
                                    info.has_y = true;
                                    info.y_size = (rsize as u8).clamp(1, 16);
                                    info.max_y = (global.logical_max.min(0xFFFF)) as u16;
                                }
                            } else if up == 0x0D && uid == 0x54 {
                                if !info.has_cc {
                                    info.has_cc = true;
                                    info.cc_bit = field_bit;
                                    info.cc_size = (rsize as u8).clamp(1, 8);
                                }
                            } else if up == 0x09 && uid == 0x01 {
                                if !info.has_btn {
                                    info.has_btn = true;
                                    info.btn_bit = field_bit;
                                }
                            }
                        }
                    }
                }

                if (rid as usize) < in_bit_off.len() {
                    in_bit_off[rid as usize] =
                        base_bit.saturating_add(rsize.saturating_mul(rcount));
                }
                local_count = 0;
                usage_min = None;
                usage_max = None;
            }

            // Main: Feature
            0xB0 => {
                let rid = global.report_id;
                let rsize = global.report_size;
                let rcount = global.report_count;
                let base_bit = if (rid as usize) < feat_bit_off.len() {
                    feat_bit_off[rid as usize]
                } else {
                    0
                };

                if rid != 0 && (uval & 0x01) == 0 {
                    let check_n = rcount.min(32);
                    for idx in 0..check_n {
                        let (up, uid) = resolve_field_usage(
                            idx,
                            global.usage_page,
                            &local_usages,
                            local_count,
                            usage_min,
                            usage_max,
                        );
                        let field_bit = base_bit.saturating_add(idx.saturating_mul(rsize));
                        if up == 0x0D && uid == 0x52 && info.ptp_feat_id == 0 {
                            info.ptp_feat_id = rid;
                            info.input_mode_bit = field_bit;
                        }
                        if up == 0x0D && (uid == 0x57 || uid == 0x58) && info.sel_feat_id == 0 {
                            info.sel_feat_id = rid;
                            info.sel_bit = field_bit;
                        }
                    }
                }

                if (rid as usize) < feat_bit_off.len() {
                    feat_bit_off[rid as usize] =
                        base_bit.saturating_add(rsize.saturating_mul(rcount));
                }
                local_count = 0;
                usage_min = None;
                usage_max = None;
            }

            // Main: Output (dọn trạng thái local)
            0x90 => {
                local_count = 0;
                usage_min = None;
                usage_max = None;
            }

            _ => {}
        }
    }

    if (info.ptp_in_id as usize) < in_bit_off.len() {
        info.ptp_in_bits = in_bit_off[info.ptp_in_id as usize];
    }
    if (info.ptp_feat_id as usize) < feat_bit_off.len() {
        info.ptp_feat_bits = feat_bit_off[info.ptp_feat_id as usize];
    }
    if (info.sel_feat_id as usize) < feat_bit_off.len() {
        info.sel_feat_bits = feat_bit_off[info.sel_feat_id as usize];
    }
    info
}

fn resolve_field_usage(
    idx: u16,
    default_page: u16,
    local_usages: &[(u16, u16); 16],
    local_count: usize,
    usage_min: Option<(u16, u16)>,
    usage_max: Option<u16>,
) -> (u16, u16) {
    if let (Some((up, umin)), Some(umax)) = (usage_min, usage_max) {
        let uid = umin.saturating_add(idx).min(umax);
        (up, uid)
    } else if local_count > 0 {
        let k = (idx as usize).min(local_count - 1);
        local_usages[k]
    } else {
        (default_page, 0)
    }
}

/// Gửi lệnh I2C-HID `SET_REPORT` cho Feature report (`Report Type = 0x03`, `OpCode = 0x03`).
/// Với `report_id` trong `1..=14` và payload 1 byte (`value`), gói ghi đúng chuẩn 10 byte:
/// `[cmd_lo, cmd_hi, 0x30 | id, 0x03, data_lo, data_hi, 0x04, 0x00, id, value]`.
unsafe fn send_set_feature_report(
    base: VirtAddr,
    addr: u8,
    cmd_reg: u16,
    data_reg: u16,
    report_id: u8,
    payload: &[u8],
) -> bool {
    if report_id == 0 || payload.is_empty() || payload.len() > 8 {
        return false;
    }
    let data_len = (2 + 1 + payload.len()) as u16;
    let mut pkt = [0u8; 20];
    let mut n = 0usize;
    pkt[n] = cmd_reg as u8;
    pkt[n + 1] = (cmd_reg >> 8) as u8;
    n += 2;
    if report_id < 0x0F {
        pkt[n] = 0x30 | report_id;
        pkt[n + 1] = 0x03;
        n += 2;
    } else {
        pkt[n] = 0x3F;
        pkt[n + 1] = 0x03;
        pkt[n + 2] = report_id;
        n += 3;
    }
    pkt[n] = data_reg as u8;
    pkt[n + 1] = (data_reg >> 8) as u8;
    pkt[n + 2] = data_len as u8;
    pkt[n + 3] = (data_len >> 8) as u8;
    pkt[n + 4] = report_id;
    n += 5;
    pkt[n..n + payload.len()].copy_from_slice(payload);
    n += payload.len();
    i2c_write(base, addr, &pkt[..n])
}

/// Đọc trường nguyên không dấu tối đa 16 bit tại vị trí `bit_off` (tính từ byte sau Report ID).
fn extract_u16_bits(payload: &[u8], bit_off: u16, bit_len: u8) -> Option<u16> {
    if bit_len == 0 || bit_len > 16 {
        return None;
    }
    let end_bit = bit_off as usize + bit_len as usize;
    if end_bit > payload.len() * 8 {
        return None;
    }
    let mut val = 0u32;
    for b in 0..(bit_len as usize) {
        let abs_bit = bit_off as usize + b;
        if (payload[abs_bit / 8] & (1 << (abs_bit & 7))) != 0 {
            val |= 1u32 << b;
        }
    }
    Some(val as u16)
}

/// Quét toàn bus PCI tìm Intel LPSS I2C (bất kể class), đánh thức từ D3hot → D0,
/// map MMIO đúng địa chỉ vật lý của BAR0, nhả reset/bật clock, cấu hình master polling,
/// rồi dò thiết bị I2C-HID. Không quét toàn bus I2C (5 địa chỉ đã đủ).
pub unsafe fn init(mapper: &mut OffsetPageTable<'static>, _phys_offset_virt: VirtAddr) {
    let mut va_slot = 0usize;
    'bus: for bus in 0..=255u8 {
        for slot in 0..32u8 {
            let first = pci::Device { bus, slot, function: 0 };
            if first.read(0) as u16 == 0xffff {
                continue;
            }
            let functions = if first.read(12) & 0x0080_0000 != 0 {
                8
            } else {
                1
            };
            for function in 0..functions {
                if va_slot >= MAX_CTRL {
                    break 'bus;
                }
                let dev = pci::Device { bus, slot, function };
                let ids = dev.read(0);
                let vendor = ids as u16;
                let device = (ids >> 16) as u16;
                if vendor != 0x8086 || !is_lpss_i2c(device) {
                    continue;
                }

                // Đọc BAR0: chỉ chấp nhận Memory BAR, khác 0.
                let bar0 = dev.read_bar(0x10);
                if (bar0 & 1) != 0 {
                    continue;
                }
                let base_addr = bar0 & !0xF;
                if base_addr == 0 {
                    continue;
                }
                // BAR 64-bit (bit 6:4 == 100b) thì ghép BAR1.
                let phys: u64 = if (bar0 & 6) == 4 {
                    let bar1 = dev.read_bar(0x14);
                    ((bar1 as u64) << 32) | (base_addr as u64)
                } else {
                    base_addr as u64
                };

                dev.enable_mmio_bus_master();

                // Đánh thức thiết bị từ D3hot/D1/D2 sang D0 trước khi chạm MMIO.
                let mut pmcsr = pmcsr_read(dev);
                if (pmcsr & 0x3) != 0 && pmcsr != 0xFFFF {
                    pmcsr_write(dev, pmcsr & !0x3);
                    wait_ticks(2);
                    pmcsr = pmcsr_read(dev);
                }

                // Map 1 trang MMIO trực tiếp vào đúng địa chỉ vật lý `phys`
                // (không cấp frame mới), vào vùng VA riêng. Mỗi controller dùng 1 VA_slot.
                let va = VirtAddr::new(MMIO_BASE + (va_slot as u64) * MMIO_SIZE);
                let page = Page::<Size4KiB>::containing_address(va);
                let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys));
                let flags = PageTableFlags::PRESENT
                    | PageTableFlags::WRITABLE
                    | PageTableFlags::NO_CACHE
                    | PageTableFlags::WRITE_THROUGH
                    | PageTableFlags::NO_EXECUTE;
                let mut allocator = memory::FRAME_ALLOCATOR.lock();
                match mapper.map_to(page, frame, flags, &mut *allocator) {
                    Ok(flush) => flush.flush(),
                    Err(_) => {
                        drop(allocator);
                        continue;
                    }
                }
                drop(allocator);
                va_slot += 1;

                // Nhả reset khối LPSS.
                mmio_write32(va, LPSS_RESET, 0x7);
                // Bật clock nếu chưa bật.
                let clk = mmio_read32(va, LPSS_PRV_CLOCK_PARAMS);
                if (clk & 1) == 0 {
                    let val = if clk == 0 { 0x8002_0003 } else { clk | 1 };
                    mmio_write32(va, LPSS_PRV_CLOCK_PARAMS, val);
                    wait_ticks(1);
                }
                let comp = mmio_read32(va, IC_COMP_TYPE);

                // Log chẩn đoán cho mỗi controller khớp PCI ID.
                let mut ob = [0u8; 2];
                let mut os = [0u8; 2];
                let mut od = [0u8; 6];
                let mut opm = [0u8; 6];
                let mut oc = [0u8; 10];
                let mut op = [0u8; 18];
                crate::log_info!(
                    "[I2C-HID] ctrl {}:{}.{} did={} phys={} pmcsr={} comp={}",
                    fmt_u8_hex(&mut ob, bus),
                    fmt_u8_hex(&mut os, slot),
                    function,
                    fmt_u16_hex(&mut od, device),
                    fmt_u64_hex(&mut op, phys),
                    fmt_u16_hex(&mut opm, pmcsr),
                    fmt_u32_hex(&mut oc, comp),
                );

                if comp != IC_COMP_TYPE_EXPECTED {
                    continue;
                }

                // Chế độ master polling, không ngắt.
                mmio_write32(va, IC_ENABLE, 0);
                mmio_write32(va, IC_INTR_MASK, 0);
                let hcnt = mmio_read32(va, IC_FS_SCL_HCNT);
                let lcnt = mmio_read32(va, IC_FS_SCL_LCNT);
                if hcnt == 0 && lcnt == 0 {
                    mmio_write32(va, IC_FS_SCL_HCNT, 100);
                    mmio_write32(va, IC_FS_SCL_LCNT, 160);
                }
                mmio_write32(va, IC_CON, 0x65); // Master + Fast Mode + Restart + Slave Disable
                mmio_write32(va, IC_ENABLE, 1);

                let idx = va_slot - 1;
                CTRLS[idx] = Some(Ctrl { base: va });
                CTRL_COUNT = idx + 1;

                // Dò thiết bị I2C-HID trên các địa chỉ thường gặp (không quét toàn bus).
                // set_target(va, addr) nạp IC_TAR cho mỗi controller và mỗi địa chỉ ứng viên.
                let mut hid_found = false;
                for &addr in &[0x15u8, 0x2C, 0x38, 0x20, 0x10] {
                    set_target(va, addr);
                    if let Some(desc) = probe_hid(va, addr) {
                        let max_in = desc.w_max_in;
                        let cmd_reg = desc.cmd_reg;
                        let data_reg = desc.w_data_reg;
                        let in_reg = desc.in_reg;
                        let vid = desc.vid;
                        let pid = desc.pid;

                        // SET_POWER(ON): [wCommandRegister LE, 0x00, 0x08]
                        let pwr = [cmd_reg as u8, (cmd_reg >> 8) as u8, 0x00, 0x08];
                        let _ = i2c_write(va, addr, &pwr);
                        // RESET: [wCommandRegister LE, 0x00, 0x01]
                        let rst = [cmd_reg as u8, (cmd_reg >> 8) as u8, 0x00, 0x01];
                        let _ = i2c_write(va, addr, &rst);
                        // Chờ ~50 ms sau RESET (PIT = 10 ms/tick).
                        wait_ticks(5);
                        // Đọc xả gói reset sentinel 0x0000.
                        let mut sentinel = [0u8; 2];
                        let _ = i2c_read(va, addr, &mut sentinel, 3_000);

                        // Đọc HID Report Descriptor (tối đa 1024 byte) vào vùng nhớ tĩnh REPORT_DESC_BUF.
                        let req_desc_len = (desc.w_rep_desc_len as usize).min(1024);
                        let mut read_desc_len = 0usize;
                        let mut ptp = PtpDescInfo::empty();
                        if req_desc_len > 0 {
                            let rep_cmd = [
                                desc.w_rep_desc_reg as u8,
                                (desc.w_rep_desc_reg >> 8) as u8,
                            ];
                            let desc_buf = &mut *core::ptr::addr_of_mut!(REPORT_DESC_BUF);
                            desc_buf[..req_desc_len].fill(0);
                            if i2c_write_read(
                                va,
                                addr,
                                &rep_cmd,
                                &mut desc_buf[..req_desc_len],
                                50_000,
                            ) {
                                read_desc_len = req_desc_len;
                            } else {
                                // Thử lại 1 lần nếu MCU cần thêm ~30 ms để hoàn tất RESET.
                                wait_ticks(3);
                                let _ = i2c_read(va, addr, &mut sentinel, 3_000);
                                if i2c_write_read(
                                    va,
                                    addr,
                                    &rep_cmd,
                                    &mut desc_buf[..req_desc_len],
                                    50_000,
                                ) {
                                    read_desc_len = req_desc_len;
                                }
                            }
                            if read_desc_len > 0 {
                                ptp = parse_ptp_report_desc(&desc_buf[..read_desc_len]);
                            }
                        }

                        crate::log_info!(
                            "[I2C-HID] ptp desc len={} feat_id={} in_id={} max_x={} max_y={}",
                            read_desc_len,
                            ptp.ptp_feat_id,
                            ptp.ptp_in_id,
                            ptp.max_x,
                            ptp.max_y,
                        );
                        crate::serial_println!(
                            "[I2C-HID] ptp desc len={} (raw={}) feat_id={} in_id={} sel_id={} slots={} max_x={} max_y={}",
                            read_desc_len,
                            desc.w_rep_desc_len,
                            ptp.ptp_feat_id,
                            ptp.ptp_in_id,
                            ptp.sel_feat_id,
                            ptp.slot_count,
                            ptp.max_x,
                            ptp.max_y,
                        );

                        // Bật chế độ Precision Touchpad (Input Mode = 0x03) qua SET_REPORT Feature.
                        if ptp.ptp_feat_id != 0 {
                            let feat_bytes = ((ptp.ptp_feat_bits.saturating_add(7)) / 8)
                                .clamp(1, 8) as usize;
                            if feat_bytes == 1 && (ptp.input_mode_bit % 8) == 0 {
                                // Gói chuẩn 10 byte khi ptp_feat_id thuộc 1..=14:
                                // [cmd_lo, cmd_hi, 0x30 | id, 0x03, data_lo, data_hi, 0x04, 0x00, id, 0x03]
                                let mut val = 0x03u8;
                                if ptp.sel_feat_id == ptp.ptp_feat_id {
                                    val |= 0x03u8.wrapping_shl((ptp.sel_bit % 8) as u32);
                                }
                                let _ = send_set_feature_report(
                                    va,
                                    addr,
                                    cmd_reg,
                                    data_reg,
                                    ptp.ptp_feat_id,
                                    &[val],
                                );
                            } else {
                                let mut payload = [0u8; 8];
                                let im_byte = (ptp.input_mode_bit / 8) as usize;
                                let im_shift = (ptp.input_mode_bit % 8) as u32;
                                if im_byte < feat_bytes {
                                    payload[im_byte] |= 0x03u8.wrapping_shl(im_shift);
                                }
                                if ptp.sel_feat_id == ptp.ptp_feat_id {
                                    let sb = (ptp.sel_bit / 8) as usize;
                                    let ss = (ptp.sel_bit % 8) as u32;
                                    if sb < feat_bytes {
                                        payload[sb] |= 0x03u8.wrapping_shl(ss);
                                    }
                                }
                                let _ = send_set_feature_report(
                                    va,
                                    addr,
                                    cmd_reg,
                                    data_reg,
                                    ptp.ptp_feat_id,
                                    &payload[..feat_bytes],
                                );
                            }
                            wait_ticks(1);
                        }

                        // Bật thêm Selective Reporting (Surface Switch + Button Switch = 0x03) nếu tách riêng Report ID.
                        if ptp.sel_feat_id != 0 && ptp.sel_feat_id != ptp.ptp_feat_id {
                            let sel_bytes = ((ptp.sel_feat_bits.saturating_add(7)) / 8)
                                .clamp(1, 8) as usize;
                            let mut payload = [0u8; 8];
                            let sb = (ptp.sel_bit / 8) as usize;
                            let ss = (ptp.sel_bit % 8) as u32;
                            if sb < sel_bytes {
                                payload[sb] |= 0x03u8.wrapping_shl(ss);
                            } else {
                                payload[0] = 0x03;
                            }
                            let _ = send_set_feature_report(
                                va,
                                addr,
                                cmd_reg,
                                data_reg,
                                ptp.sel_feat_id,
                                &payload[..sel_bytes],
                            );
                            wait_ticks(1);
                        }

                        HID_CTRL = idx;
                        HID_ADDR = addr;
                        HID_MAX_IN = max_in;
                        HID_CMD_REG = cmd_reg;
                        HID_DATA_REG = data_reg;
                        HID_IN_REG = in_reg;

                        PTP_IN_ID = ptp.ptp_in_id;
                        PTP_IN_BYTES = ((ptp.ptp_in_bits.saturating_add(7)) / 8).min(250) as u8;
                        PTP_MAX_X = ptp.max_x;
                        PTP_MAX_Y = ptp.max_y;
                        PTP_SLOT_COUNT = ptp.slot_count;
                        PTP_TIP_BITS = ptp.tip_bits;
                        PTP_CID_BITS = ptp.cid_bits;
                        PTP_CID_SIZES = ptp.cid_sizes;
                        PTP_X_BITS = ptp.x_bits;
                        PTP_Y_BITS = ptp.y_bits;
                        PTP_HAS_X = ptp.has_x;
                        PTP_X_SIZE = ptp.x_size;
                        PTP_HAS_Y = ptp.has_y;
                        PTP_Y_SIZE = ptp.y_size;
                        PTP_HAS_CC = ptp.has_cc;
                        PTP_CC_BIT = ptp.cc_bit;
                        PTP_CC_SIZE = ptp.cc_size;
                        PTP_HAS_BTN = ptp.has_btn;
                        PTP_BTN_BIT = ptp.btn_bit;

                        PTP_REPORTS_LOGGED = 0;
                        PTP_HAS_PREV = false;
                        PTP_PREV_SLOT = 0xFF;
                        PTP_REM_X = 0;
                        PTP_REM_Y = 0;
                        PTP_PREV_BTN = false;
                        PTP_LEFT_DOWN = false;
                        PTP_PREV_CONTACTS = 0;
                        PTP_TWO_FINGER_ACTIVE = false;
                        PTP_GESTURE_HAD_BTN = false;
                        PTP_HYBRID_REM = 0;

                        HID_READY = true;
                        hid_found = true;

                        let mut ob = [0u8; 2];
                        let mut oa = [0u8; 2];
                        let mut ov = [0u8; 6];
                        let mut op = [0u8; 6];
                        let mut oi = [0u8; 6];
                        let mut ocm = [0u8; 6];
                        crate::log_info!(
                            "[I2C-HID] found ctrl={} addr={} vid={} pid={} max_in={} in_reg={} cmd_reg={}",
                            fmt_u8_hex(&mut ob, idx as u8),
                            fmt_u8_hex(&mut oa, addr),
                            fmt_u16_hex(&mut ov, vid),
                            fmt_u16_hex(&mut op, pid),
                            max_in,
                            fmt_u16_hex(&mut oi, in_reg),
                            fmt_u16_hex(&mut ocm, cmd_reg),
                        );
                        crate::serial_println!(
                            "[I2C-HID] found ctrl={} addr=0x{:02x} vid=0x{:04x} pid=0x{:04x} max_in={} in_reg=0x{:x} cmd_reg=0x{:x} data_reg=0x{:x}",
                            idx,
                            addr,
                            vid,
                            pid,
                            max_in,
                            in_reg,
                            cmd_reg,
                            data_reg
                        );
                        break;
                    }
                }

                if !hid_found {
                    crate::log_info!(
                        "[I2C-HID] ctrl#{} no I2C-HID device found on known addresses",
                        idx
                    );
                }
            }
        }
    }
    if CTRL_COUNT == 0 {
        crate::log_info!("[I2C-HID] no LPSS I2C controller found on PCI");
    }
}

pub fn set_screen_size(width: usize, height: usize) {
    unsafe {
        HID_SCREEN_W = width;
        HID_SCREEN_H = height;
    }
}

/// Poll tối đa một gói sự kiện chuột. Không bao giờ treo (timeout ngắn trên mỗi bước I2C).
/// Lấy tọa độ gốc từ `seed_x`/`seed_y` (con trỏ PS2/USB hiện tại) để không bị nhảy
/// khi cùng lúc có nhiều thiết bị chỉ thị.
pub fn poll(seed_x: usize, seed_y: usize) -> Option<InputEvent> {
    unsafe {
        if !HID_READY {
            return None;
        }
        if !HID_SEED {
            HID_SEED = true;
        }
        // Bảo vệ GUI: nếu quá nhiều lỗi liên tiếp, tạm dừng 100 tick (1 giây) rồi thử lại.
        if HID_ERR_COUNT >= 10 {
            let now = timer::ticks();
            if now.saturating_sub(HID_LAST_ERR_TICK) < 100 {
                return None;
            }
            HID_LAST_ERR_TICK = now;
            // Thử một lần đọc; nếu vẫn lỗi thì tiếp tục pause.
        }
        let base = (*core::ptr::addr_of!(CTRLS))[HID_CTRL].as_ref()?.base;
        let addr = HID_ADDR;
        let len = HID_MAX_IN.min(256) as usize;

        // Xả sạch RX FIFO cũ (nếu có) trước khi đọc gói mới.
        while mmio_read32(base, IC_RXFLR) > 0 {
            let _ = mmio_read32(base, IC_DATA_CMD);
        }

        let mut total_dx: isize = 0;
        let mut total_dy: isize = 0;
        let mut any_mouse_event = false;
        let mut final_buttons = 0u8;
        let mut ptp_click_event: Option<PtpClickKind> = None;
        let mut ptp_moved = false;

        // Gom tối đa 4 gói liên tiếp (hoặc tối đa 6 nếu đang nối nốt khung Hybrid nhiều ngón).
        let mut iter = 0u8;
        while iter < 4 || (PTP_HYBRID_REM > 0 && iter < 6) {
            iter += 1;
            let mut buf = [0u8; 256];
            if !i2c_read(base, addr, &mut buf[..len], 3_000) {
                if any_mouse_event || ptp_moved || ptp_click_event.is_some() {
                    break;
                }
                HID_ERR_COUNT = HID_ERR_COUNT.saturating_add(1);
                if HID_ERR_COUNT == 10 {
                    let raw = mmio_read32(base, IC_RAW_INTR_STAT);
                    let status = mmio_read32(base, IC_STATUS);
                    HID_LAST_ERR_TICK = timer::ticks();
                    let mut oraw = [0u8; 10];
                    let mut ost = [0u8; 10];
                    crate::log_info!(
                        "[I2C-HID] paused after errors (raw_intr={} status={})",
                        fmt_u32_hex(&mut oraw, raw),
                        fmt_u32_hex(&mut ost, status),
                    );
                }
                return None;
            }
            HID_ERR_COUNT = 0;

            let report_len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
            if report_len == 0 || report_len == 0xFFFF || report_len < 3 || report_len > len {
                // Không có gói tiếp theo: dọn cờ khung Hybrid dở (nếu có) và dừng gom.
                PTP_HYBRID_REM = 0;
                break;
            }

            let report_id = buf[2];

            // Nhánh 1: Gói Precision Touchpad (PTP).
            if PTP_IN_ID != 0 && report_id == PTP_IN_ID {
                if PTP_REPORTS_LOGGED < 5 {
                    let n = 16usize.min(report_len);
                    let mut hb = [0u8; 48];
                    for i in 0..n {
                        let v = buf[i];
                        hb[i * 3] = HEX[(v >> 4) as usize];
                        hb[i * 3 + 1] = HEX[(v & 0x0F) as usize];
                        hb[i * 3 + 2] = b' ';
                    }
                    let hex = core::str::from_utf8(&hb[..n * 3]).unwrap_or("");
                    PTP_REPORTS_LOGGED += 1;
                    crate::log_info!(
                        "[I2C-HID] ptp len={} id={} data={}",
                        report_len,
                        report_id,
                        hex
                    );
                }

                let min_ptp_len = if PTP_IN_BYTES >= 6 {
                    (3 + PTP_IN_BYTES as usize).min(12)
                } else {
                    12
                };
                if report_len >= min_ptp_len {
                    let (dx, dy, click) = decode_ptp_packet(&buf[..report_len]);
                    if dx != 0 || dy != 0 {
                        total_dx += dx;
                        total_dy += dy;
                        ptp_moved = true;
                    }
                    if click.is_some() {
                        ptp_click_event = click;
                        // Ngừng gom ngay khi có sự kiện bấm/nhả rời rạc để không bị gói kế tiếp ghi đè.
                        break;
                    }
                }
                continue;
            }

            // Nhánh 2 (Fallback): Gói Mouse Collection tương đối (thường id == 1).
            if HID_REPORTS_LOGGED < 3 {
                let n = 12usize.min(report_len);
                let mut hb = [0u8; 48];
                for i in 0..n {
                    let v = buf[i];
                    hb[i * 3] = HEX[(v >> 4) as usize];
                    hb[i * 3 + 1] = HEX[(v & 0x0F) as usize];
                    hb[i * 3 + 2] = b' ';
                }
                let hex = core::str::from_utf8(&hb[..n * 3]).unwrap_or("");
                HID_REPORTS_LOGGED += 1;
                crate::log_info!(
                    "[I2C-HID] report len={} id={} data={}",
                    report_len,
                    report_id,
                    hex
                );
            }

            if report_id != 1 && PTP_IN_ID != 0 {
                continue;
            }
            if report_len < 6 {
                break;
            }

            final_buttons = buf[3];
            total_dx += buf[4] as i8 as isize;
            total_dy += buf[5] as i8 as isize;
            any_mouse_event = true;

            // Nếu gói này không có dịch chuyển hoặc trạng thái nút vừa đổi, dừng gom sớm.
            let btn_changed = ((final_buttons & 0x01) != 0) != HID_PREV_LEFT
                || ((final_buttons & 0x02) != 0) != HID_PREV_RIGHT;
            if btn_changed || (buf[4] == 0 && buf[5] == 0) {
                break;
            }
        }

        let new_x = (seed_x as isize + total_dx)
            .clamp(0, (HID_SCREEN_W.saturating_sub(1)) as isize) as usize;
        let new_y = (seed_y as isize + total_dy)
            .clamp(0, (HID_SCREEN_H.saturating_sub(1)) as isize) as usize;

        if let Some(click) = ptp_click_event {
            return Some(match click {
                PtpClickKind::LeftDown => InputEvent::MouseLeftClick(new_x, new_y),
                PtpClickKind::LeftUp => InputEvent::MouseLeftUp(new_x, new_y),
                PtpClickKind::RightClick => InputEvent::MouseRightClick(new_x, new_y),
            });
        }
        if ptp_moved && !any_mouse_event {
            return Some(InputEvent::MouseMove(new_x, new_y));
        }

        if !any_mouse_event {
            return None;
        }

        let left = (final_buttons & 0x01) != 0;
        let right = (final_buttons & 0x02) != 0;
        let clicked = left && !HID_PREV_LEFT;
        let released = !left && HID_PREV_LEFT;
        let right_clicked = right && !HID_PREV_RIGHT;
        HID_PREV_LEFT = left;
        HID_PREV_RIGHT = right;

        if clicked {
            Some(InputEvent::MouseLeftClick(new_x, new_y))
        } else if released {
            Some(InputEvent::MouseLeftUp(new_x, new_y))
        } else if right_clicked {
            Some(InputEvent::MouseRightClick(new_x, new_y))
        } else if total_dx != 0 || total_dy != 0 {
            Some(InputEvent::MouseMove(new_x, new_y))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
enum PtpClickKind {
    LeftDown,
    LeftUp,
    RightClick,
}

/// Giải mã một gói PTP (`report_len >= 12`) thành độ lệch con trỏ `(dx, dy)` và sự kiện click (nếu có).
unsafe fn decode_ptp_packet(pkt: &[u8]) -> (isize, isize, Option<PtpClickKind>) {
    let payload = &pkt[3..];
    let eff_max_x = if PTP_MAX_X >= 64 { PTP_MAX_X } else { 3200 };
    let eff_max_y = if PTP_MAX_Y >= 64 { PTP_MAX_Y } else { 2100 };

    let raw_cc = if PTP_HAS_CC {
        extract_u16_bits(payload, PTP_CC_BIT, PTP_CC_SIZE).unwrap_or(0) as u8
    } else {
        pkt[pkt.len() - 2].min(10)
    };

    let phys_btn = if PTP_HAS_BTN {
        extract_u16_bits(payload, PTP_BTN_BIT, 1).unwrap_or(0) != 0
    } else {
        (pkt[pkt.len() - 1] & 0x01) != 0
    };

    // Xác định số ngón đang thực sự chạm mặt kính (`active_contacts`) và tọa độ ngón chính.
    let (active_contacts, primary_slot, primary_x, primary_y) = if PTP_SLOT_COUNT >= 2 {
        // Parallel Mode: nhiều khe ngón tay nằm chung trong một gói.
        let slots = (PTP_SLOT_COUNT as usize).min(MAX_PTP_SLOTS);
        let mut down_count = 0u8;
        let mut first_slot = 0xFFu8;
        let mut fx = 0u16;
        let mut fy = 0u16;
        for s in 0..slots {
            let tip = extract_u16_bits(payload, PTP_TIP_BITS[s], 1).unwrap_or(0) != 0;
            if tip {
                if down_count == 0 {
                    first_slot = s as u8;
                    fx = if PTP_HAS_X {
                        extract_u16_bits(payload, PTP_X_BITS[s], PTP_X_SIZE).unwrap_or(0)
                    } else {
                        u16::from_le_bytes([pkt[4], pkt[5]])
                    };
                    fy = if PTP_HAS_Y {
                        extract_u16_bits(payload, PTP_Y_BITS[s], PTP_Y_SIZE).unwrap_or(0)
                    } else {
                        u16::from_le_bytes([pkt[6], pkt[7]])
                    };
                }
                down_count += 1;
            }
        }
        let contacts = if down_count == 0 {
            0
        } else {
            down_count.max(raw_cc.min(10))
        };
        (contacts, first_slot, fx, fy)
    } else {
        // Hybrid Mode (1 khe ngón tay mỗi gói) hoặc fallback mặc định theo chuẩn PTP.
        let tip = if PTP_SLOT_COUNT == 1 {
            extract_u16_bits(payload, PTP_TIP_BITS[0], 1).unwrap_or(0) != 0
        } else {
            (pkt[3] & 0x01) != 0
        };
        let cid = if PTP_CID_SIZES[0] > 0 {
            extract_u16_bits(payload, PTP_CID_BITS[0], PTP_CID_SIZES[0]).unwrap_or(0) as u8
        } else {
            (pkt[3] >> 2) & 0x0F
        };
        let x = if PTP_HAS_X {
            extract_u16_bits(payload, PTP_X_BITS[0], PTP_X_SIZE).unwrap_or(0)
        } else {
            u16::from_le_bytes([pkt[4], pkt[5]])
        };
        let y = if PTP_HAS_Y {
            extract_u16_bits(payload, PTP_Y_BITS[0], PTP_Y_SIZE).unwrap_or(0)
        } else {
            u16::from_le_bytes([pkt[6], pkt[7]])
        };

        if PTP_HYBRID_REM > 0 && raw_cc == 0 {
            // Gói nối tiếp của cùng khung đa điểm trong Hybrid Mode.
            if tip {
                if !PTP_HYBRID_HAS_FIRST {
                    PTP_HYBRID_HAS_FIRST = true;
                    PTP_HYBRID_FIRST_CID = cid;
                    PTP_HYBRID_FIRST_X = x;
                    PTP_HYBRID_FIRST_Y = y;
                }
                PTP_HYBRID_DOWN = PTP_HYBRID_DOWN.saturating_add(1);
            }
            PTP_HYBRID_REM -= 1;
            if PTP_HYBRID_REM > 0 {
                // Chưa đủ các gói của khung hiện tại.
                return (0, 0, None);
            }
            let contacts = if PTP_HYBRID_DOWN == 0 {
                0
            } else {
                PTP_HYBRID_DOWN.max(PTP_HYBRID_TOTAL)
            };
            (
                contacts,
                PTP_HYBRID_FIRST_CID,
                PTP_HYBRID_FIRST_X,
                PTP_HYBRID_FIRST_Y,
            )
        } else if raw_cc >= 2 && raw_cc <= 5 {
            // Gói mở đầu khung đa điểm Hybrid Mode: chờ thêm `raw_cc - 1` gói tiếp theo.
            PTP_HYBRID_REM = raw_cc - 1;
            PTP_HYBRID_TOTAL = raw_cc;
            PTP_HYBRID_DOWN = u8::from(tip);
            PTP_HYBRID_HAS_FIRST = tip;
            PTP_HYBRID_FIRST_CID = cid;
            PTP_HYBRID_FIRST_X = x;
            PTP_HYBRID_FIRST_Y = y;
            // Xóa mốc di chuyển 1 ngón ngay khi bắt đầu khung >= 2 ngón.
            PTP_HAS_PREV = false;
            PTP_REM_X = 0;
            PTP_REM_Y = 0;
            return (0, 0, None);
        } else {
            PTP_HYBRID_REM = 0;
            let contacts = if tip { 1 } else { 0 };
            (contacts, cid, x, y)
        }
    };

    let now = timer::ticks();

    // Theo dõi chu kỳ cử chỉ chạm 2 ngón (tap-to-right-click <= 25 ticks / 250 ms).
    if PTP_PREV_CONTACTS == 0 && active_contacts > 0 {
        PTP_GESTURE_HAD_BTN = phys_btn;
        PTP_TWO_FINGER_ACTIVE = active_contacts >= 2;
        if active_contacts >= 2 {
            PTP_TWO_FINGER_TICK = now;
        }
    } else if active_contacts > 0 {
        if phys_btn {
            PTP_GESTURE_HAD_BTN = true;
        }
        if active_contacts >= 2 && !PTP_TWO_FINGER_ACTIVE {
            PTP_TWO_FINGER_ACTIVE = true;
            PTP_TWO_FINGER_TICK = now;
        }
    }

    // 1. Di chuyển con trỏ khi có đúng 1 ngón chạm mặt bàn di.
    let mut dx: isize = 0;
    let mut dy: isize = 0;
    if active_contacts == 1 {
        PTP_LAST_X = primary_x;
        PTP_LAST_Y = primary_y;
        if PTP_HAS_PREV && PTP_PREV_SLOT == primary_slot {
            let raw_dx = (primary_x as isize) - (PTP_PREV_X as isize);
            let raw_dy = (primary_y as isize) - (PTP_PREV_Y as isize);
            let max_jump_x = ((eff_max_x as isize) / 4).max(64);
            let max_jump_y = ((eff_max_y as isize) / 4).max(64);
            if raw_dx.abs() <= max_jump_x && raw_dy.abs() <= max_jump_y {
                let sw = HID_SCREEN_W.max(1) as isize;
                let sh = HID_SCREEN_H.max(1) as isize;
                let num_x = raw_dx * sw + PTP_REM_X;
                let num_y = raw_dy * sh + PTP_REM_Y;
                dx = (num_x / (eff_max_x as isize)).clamp(-120, 120);
                dy = (num_y / (eff_max_y as isize)).clamp(-120, 120);
                PTP_REM_X = num_x % (eff_max_x as isize);
                PTP_REM_Y = num_y % (eff_max_y as isize);
            } else {
                // Kẹp bỏ bước nhảy bất thường (đổi ngón hoặc nhiễu).
                PTP_REM_X = 0;
                PTP_REM_Y = 0;
            }
        } else {
            PTP_HAS_PREV = true;
            PTP_PREV_SLOT = primary_slot;
            PTP_REM_X = 0;
            PTP_REM_Y = 0;
        }
        PTP_PREV_X = primary_x;
        PTP_PREV_Y = primary_y;
    } else {
        // Nhấc tay hoặc đặt >= 2 ngón: xóa tọa độ trước để không bị giật khi chạm lại.
        PTP_HAS_PREV = false;
        PTP_PREV_SLOT = 0xFF;
        PTP_REM_X = 0;
        PTP_REM_Y = 0;
    }

    // 2. Xử lý nút bấm vật lý Clickpad và chạm nhanh 2 ngón.
    let mut click_event = None;
    if phys_btn && !PTP_PREV_BTN {
        PTP_PREV_BTN = true;
        PTP_GESTURE_HAD_BTN = true;
        let in_bottom_right = active_contacts == 1
            && (PTP_LAST_X as u32) > (eff_max_x as u32) * 65 / 100
            && (PTP_LAST_Y as u32) > (eff_max_y as u32) * 75 / 100;
        if active_contacts >= 2 || in_bottom_right {
            PTP_LEFT_DOWN = false;
            click_event = Some(PtpClickKind::RightClick);
        } else {
            PTP_LEFT_DOWN = true;
            click_event = Some(PtpClickKind::LeftDown);
        }
    } else if !phys_btn && PTP_PREV_BTN {
        PTP_PREV_BTN = false;
        if PTP_LEFT_DOWN {
            PTP_LEFT_DOWN = false;
            click_event = Some(PtpClickKind::LeftUp);
        }
    } else if active_contacts == 0 && PTP_PREV_CONTACTS > 0 {
        // Vừa nhấc hết tay khỏi touchpad: kiểm tra cử chỉ chạm nhanh 2 ngón (<= 25 ticks / 250 ms).
        if PTP_TWO_FINGER_ACTIVE
            && !PTP_GESTURE_HAD_BTN
            && now.saturating_sub(PTP_TWO_FINGER_TICK) <= 25
        {
            click_event = Some(PtpClickKind::RightClick);
        }
        PTP_TWO_FINGER_ACTIVE = false;
        PTP_GESTURE_HAD_BTN = false;
    }

    if active_contacts == 0 {
        PTP_TWO_FINGER_ACTIVE = false;
        PTP_GESTURE_HAD_BTN = false;
    }
    PTP_PREV_CONTACTS = active_contacts;

    (dx, dy, click_event)
}

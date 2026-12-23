//! Hỗ trợ card mạng USB LAN qua tầng xHCI (ASIX AX88772 và CDC-ECM / Realtek).
//! Kiến trúc 2 lớp: `UsbNicOps` (trang bị) + `UsbNetDevice` (bọc đóng gói làm `NetDevice`).
//! `#![no_std]`, không dùng `alloc`: tối đa MAX_USB_NET thiết bị, buffer RX/TX cố định.
//! Ghi toàn bộ nhật ký vào Nhật ký hệ thống qua `crate::log` (prefix [USB-NET], [AX88772], [CDC-ECM]).
//!
//! An toàn: các hàm điều khiển chip (`init`, `link_up`, ...) nhận `xhci: &mut XhciController`
//! từ điểm gọi ngoài cùng, KHÔNG tự lấy `unsafe { crate::XHCI.as_mut() }` lại bên trong,
//! tránh tạo aliased `&mut XhciController` (Undefined Behavior -> #DF double fault).
//! Các buffer lớn (rx/stage/tx, 2 KiB x 3) duong sang mang `static mut` ber rieng theo
//! chi so thiet bi de `UsbNetDevice` nho gon, khong tran stack (16 KiB).

#![allow(dead_code)]

use crate::net::device::{NetDevice, NetError};
use crate::pci;
use crate::usb::{
    self, UsbController, UsbDevice, USB_CLASS_MASS_STORAGE, USB_DIR_IN, USB_DIR_OUT,
    USB_ENDPOINT_ADDR_MASK, USB_ENDPOINT_DIR_MASK, USB_ENDPOINT_XFERTYPE_MASK,
    USB_ENDPOINT_XFER_BULK, USB_RECIP_DEVICE, USB_RECIP_INTERFACE, USB_REQ_SET_CONFIGURATION,
    USB_REQ_SET_INTERFACE, USB_TYPE_CLASS, USB_TYPE_STANDARD,
};
use crate::xhci::XhciController;

pub mod asix_ax88772;
pub mod cdc_ecm;
pub mod sr9700;

use asix_ax88772::AsixAx88772;
use cdc_ecm::{
    CdcEcm, CDC_REQ_SET_ETHERNET_PACKET_FILTER, PID_RTL8152, PID_RTL8153, PID_RTL8156,
    REALTEK_VID,
};
use sr9700::{PID_8101, PID_9700, PID_9702, SR9700_VID, Sr9700};

pub const MAX_USB_NET: usize = 4;
const RX_BUF_SIZE: usize = 2048;
const TX_BUF_SIZE: usize = 2048;
const MAX_RX_FRAMES: usize = 32;

/// Endpoint Bulk IN/OUT cua mot trang bi mang USB.
#[derive(Clone, Copy, Debug)]
pub struct BulkEndpoints {
    pub bulk_in_addr: u8,
    pub bulk_in_max_packet: u16,
    pub bulk_out_addr: u8,
    pub bulk_out_max_packet: u16,
}

/// Dieu khien mot the mang USB (tiet dong EP0 Control, Bulk IN/OUT).
pub trait UsbNicOps {
    fn name(&self) -> &'static str;
    /// Khoi tao chip qua EP0 Control Request. `xhci` lay tu goi goi o ngoai cung.
    fn init(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(), &'static str>;
    fn mac_address(&self) -> [u8; 6];
    /// Kiem tra lien ket (cap nhat bo nho dem tra ve).
    fn link_up(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> bool;
    fn bulk_endpoints(&self) -> BulkEndpoints;
    /// Dong goi khung Ethernet vao bo dem gui Bulk (them header cua ASIX neu can).
    fn encapsulate_tx(&self, eth_frame: &[u8], out_buf: &mut [u8]) -> Result<usize, &'static str>;
    /// Tach bo dem nhan Bulk thanh mang tham chao khung Ethernet (khong sao chep du lieu).
    /// `'a` (usb_buf) phai xuoi ngang `'b` (cac slice tra ve trong out_frames).
    fn decapsulate_rx<'a: 'b, 'b>(&self, usb_buf: &'a [u8], out_frames: &mut [&'b [u8]]) -> usize;
}

pub enum UsbNicDriver {
    Asix(AsixAx88772),
    CdcEcm(CdcEcm),
    Sr9700(Sr9700),
}

impl UsbNicOps for UsbNicDriver {
    fn name(&self) -> &'static str {
        match self {
            Self::Asix(d) => d.name(),
            Self::CdcEcm(d) => d.name(),
            Self::Sr9700(d) => d.name(),
        }
    }

    fn init(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(), &'static str> {
        match self {
            Self::Asix(d) => d.init(xhci, dev),
            Self::CdcEcm(d) => d.init(xhci, dev),
            Self::Sr9700(d) => d.init(xhci, dev),
        }
    }

    fn mac_address(&self) -> [u8; 6] {
        match self {
            Self::Asix(d) => d.mac_address(),
            Self::CdcEcm(d) => d.mac_address(),
            Self::Sr9700(d) => d.mac_address(),
        }
    }

    fn link_up(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> bool {
        match self {
            Self::Asix(d) => d.link_up(xhci, dev),
            Self::CdcEcm(d) => d.link_up(xhci, dev),
            Self::Sr9700(d) => d.link_up(xhci, dev),
        }
    }

    fn bulk_endpoints(&self) -> BulkEndpoints {
        match self {
            Self::Asix(d) => BulkEndpoints {
                bulk_in_addr: d.bulk_in_addr,
                bulk_in_max_packet: d.bulk_in_max_packet,
                bulk_out_addr: d.bulk_out_addr,
                bulk_out_max_packet: d.bulk_out_max_packet,
            },
            Self::CdcEcm(d) => BulkEndpoints {
                bulk_in_addr: d.bulk_in_addr,
                bulk_in_max_packet: d.bulk_in_max_packet,
                bulk_out_addr: d.bulk_out_addr,
                bulk_out_max_packet: d.bulk_out_max_packet,
            },
            Self::Sr9700(d) => BulkEndpoints {
                bulk_in_addr: d.bulk_in_addr,
                bulk_in_max_packet: d.bulk_in_max_packet,
                bulk_out_addr: d.bulk_out_addr,
                bulk_out_max_packet: d.bulk_out_max_packet,
            },
        }
    }

    fn encapsulate_tx(&self, eth_frame: &[u8], out_buf: &mut [u8]) -> Result<usize, &'static str> {
        match self {
            Self::Asix(d) => d.encapsulate_tx(eth_frame, out_buf),
            Self::CdcEcm(d) => d.encapsulate_tx(eth_frame, out_buf),
            Self::Sr9700(d) => d.encapsulate_tx(eth_frame, out_buf),
        }
    }

    fn decapsulate_rx<'a: 'b, 'b>(
        &self,
        usb_buf: &'a [u8],
        out_frames: &mut [&'b [u8]],
    ) -> usize {
        match self {
            Self::Asix(d) => d.decapsulate_rx(usb_buf, out_frames),
            Self::CdcEcm(d) => d.decapsulate_rx(usb_buf, out_frames),
            Self::Sr9700(d) => d.decapsulate_rx(usb_buf, out_frames),
        }
    }
}

/// Mot thiet bo mang USB da xac dinh.
/// `rx_buf`/`stage_buf`/`tx_buf` (2 KiB x 3) KHONG o trong struct nay o stack;
/// chung o trong mang `static mut` ben duoc chi boi `buf_idx` (slot 0..MAX_USB_NET),
/// trong khi `dev_idx` la chi so vao bang `usb::devices()` (0..MAX_DEVICES, co the > 4).
/// Tach hai chi so nay tranh panic out-of-bounds khi thiet bi USB o dev_idx >= 4.
/// Struct nho gon (~100 byte), khoi tao truc tiep vao slot `DEVICES`, khong tran stack.
pub struct UsbNetDevice {
    pub drv: UsbNicDriver,
    pub ctrl_idx: usize,
    pub hw_slot: u8,
    pub dev_idx: usize,  // chi so vao usb::devices() (dung cho xu ly thiet bi qua xHCI/EP0).
    pub buf_idx: usize,  // chi so slot 0..MAX_USB_NET vao DEVICES + mang buffer static RX/TX/STAGE.
    pub mac: [u8; 6],
    pub bulk_in_addr: u8,
    pub bulk_out_addr: u8,
    pub link: bool,
    /// Dang co mot TRB Bulk IN duoc nguat va cho hoan tat.
    pub rx_active: bool,
    /// Vi tri va do dai cac khung da tach tu mot lay nhan (nhieu khung noi tiep).
    /// Luu trong mang static `STAGE_OFF` / `STAGE_LEN_ARR` (khong o struct, tranh tran stack).
    pub stage_count: usize,
    pub stage_cursor: usize,
    pub packets_rx: u64,
    pub packets_tx: u64,
}

impl UsbNetDevice {
    pub fn new(
        drv: UsbNicDriver,
        ctrl_idx: usize,
        hw_slot: u8,
        dev_idx: usize,
        buf_idx: usize,
    ) -> Self {
        Self {
            drv,
            ctrl_idx,
            hw_slot,
            dev_idx,
            buf_idx,
            mac: [0; 6],
            bulk_in_addr: 0,
            bulk_out_addr: 0,
            link: false,
            rx_active: false,
            stage_count: 0,
            stage_cursor: 0,
            packets_rx: 0,
            packets_tx: 0,
        }
    }

    /// Cap nhat trang thai lien ket tu chip qua EP0 va luu vao `self.link`.
    /// Tra ve trang thia lien ket moi. Goi dinh ky (~1 Hz) tu `network::poll()`
    /// cho the dang active (da duoc `take_device()` khoi ra khoi `DEVICES`).
    pub fn refresh_link(&mut self, xhci: &mut XhciController) -> bool {
        let dev_idx = self.dev_idx;
        let mut dev = match usb::devices()[dev_idx].as_mut() {
            Some(d) => d,
            None => return self.link,
        };
        let link = self.drv.link_up(xhci, &mut dev);
        self.link = link;
        link
    }
}

/// Lay bo dem RX (DMA) cua thiet bo `dev_idx` tu mang static (khong o stack, khong muon `self`).
fn rx_buf_of(dev_idx: usize) -> &'static mut [u8; RX_BUF_SIZE] {
    unsafe { &mut RX_BUFS[dev_idx] }
}

/// Lay bo dem TX cua thiet bo `dev_idx` tu mang static (khong o stack, khong muon `self`).
fn tx_buf_of(dev_idx: usize) -> &'static mut [u8; TX_BUF_SIZE] {
    unsafe { &mut TX_BUFS[dev_idx] }
}

/// Lay bo dem stage (tach khung) cua thiet bo `dev_idx` tu mang static (khong o stack, khong muon `self`).
fn stage_buf_of(dev_idx: usize) -> &'static mut [u8; RX_BUF_SIZE] {
    unsafe { &mut STAGE_BUFS[dev_idx] }
}

/// Lay mang vi tri bat dau cac khung stage cua thiet bo `dev_idx` (khong o stack).
fn stage_off_of(dev_idx: usize) -> &'static mut [usize; MAX_RX_FRAMES] {
    unsafe { &mut STAGE_OFF[dev_idx] }
}

/// Lay mang do dai cac khung stage cua thiet bo `dev_idx` (khong o stack).
fn stage_len_arr_of(dev_idx: usize) -> &'static mut [usize; MAX_RX_FRAMES] {
    unsafe { &mut STAGE_LEN_ARR[dev_idx] }
}

impl NetDevice for UsbNetDevice {
    fn driver_name(&self) -> &'static str {
        self.drv.name()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn is_link_up(&self) -> bool {
        self.link
    }

    fn stop(&mut self, _dev: pci::Device) {
        // Thiet bi USB khong co thanh ghi PCI de tat; giu nguyen trang thai.
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if !(14..=1514).contains(&frame.len()) {
            return Err(NetError::InvalidFrame);
        }
        if !self.link {
            return Err(NetError::LinkDown);
        }
        // Pad khung Ethernet ngan hon 60 byte (gia thuan cua cac switch).
        let mut pad = [0u8; 60];
        let payload: &[u8] = if frame.len() < 60 {
            pad[..frame.len()].copy_from_slice(frame);
            &pad[..60]
        } else {
            frame
        };
        let n = self
            .drv
            .encapsulate_tx(payload, tx_buf_of(self.buf_idx))
            .map_err(|e| NetError::Hardware(e))?;
        let mut dev = usb::devices()[self.dev_idx]
            .as_mut()
            .ok_or(NetError::Hardware("USB-NET: thiet bi bo mat"))?;
        let xhci = crate::xhci::xhci_mut()
            .ok_or(NetError::Hardware("USB-NET: xHCI chua khoi tao"))?;
        let expected_tx_len = n; // do dai da encapsulate (4 byte header + payload da pad chan)
        let n = xhci
            .bulk_transfer(
                &mut dev,
                self.bulk_out_addr,
                &mut tx_buf_of(self.buf_idx)[..n],
                false,
            )
            .map_err(|e| NetError::Hardware(e))?;
        if n == 0 {
            return Err(NetError::TxBusy);
        }
        // Log goi DNS bulk tx (riet biet, it hon, gioi han 5 lan dau): in=frame.len(), out=bulk_len, sent=bulk_transfer tra ve.
        if frame.len() >= 34
            && u16::from_be_bytes([frame[12], frame[13]]) == 0x0800
            && frame.get(23).copied() == Some(17)
        {
            let ihl = ((frame[14] & 0x0f) as usize) * 4;
            let udp_off = 14 + ihl;
            if udp_off + 4 <= frame.len()
                && u16::from_be_bytes([frame[udp_off + 2], frame[udp_off + 3]]) == 53
                && unsafe { USB_NET_TX_DNS_LOGGED } < 5
            {
                unsafe { USB_NET_TX_DNS_LOGGED += 1; }
                crate::log_info!(
                    "[USB-NET] DNS bulk tx in={} out={} sent={}",
                    frame.len(),
                    expected_tx_len,
                    n
                );
                if n != expected_tx_len {
                    crate::log_warn!(
                        "[USB-NET] DNS bulk tx sent={} != bulk_len={} (khong khop)",
                        n,
                        expected_tx_len
                    );
                }
            }
        }
        if n != expected_tx_len {
            crate::log_warn!(
                "[USB-NET] TX sent={} != expected={} (khong khop)",
                n,
                expected_tx_len
            );
        }
        self.packets_tx += 1;
        crate::pcnet::note_tx();
        Ok(())
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        // Tra khung da luu tu lay nhan truoc (nhieu khung noi tiep trong 1 Bulk IN).
        if self.stage_cursor < self.stage_count {
            let k = self.stage_cursor;
            self.stage_cursor += 1;
            let off = stage_off_of(self.buf_idx)[k];
            let n = stage_len_arr_of(self.buf_idx)[k].min(buf.len());
            buf[..n].copy_from_slice(&stage_buf_of(self.buf_idx)[off..off + n]);
            if self.stage_cursor == self.stage_count {
                self.stage_count = 0;
                self.stage_cursor = 0;
            }
            self.packets_rx += 1;
            return Ok(n);
        }
        self.stage_count = 0;
        self.stage_cursor = 0;
        if !self.link {
            return Err(NetError::LinkDown);
        }
        let xhci = crate::xhci::xhci_mut()
            .ok_or(NetError::Hardware("USB-NET: xHCI chua khoi tao"))?;
        let len = unsafe {
            xhci.bulk_recv_poll(
                self.ctrl_idx,
                self.hw_slot,
                self.bulk_in_addr,
                rx_buf_of(self.buf_idx),
            )
        }
        .map_err(|e| {
            if e.contains("would block") {
                NetError::WouldBlock
            } else {
                // Log lỗi Bulk IN khac "would block" vao System Log (toi da 5 lan).
                unsafe {
                    if USB_NET_BULK_RX_ERR_LOGGED < 5 {
                        USB_NET_BULK_RX_ERR_LOGGED += 1;
                        crate::log_warn!("[USB-NET] bulk_rx err: {}", e);
                    }
                }
                NetError::Hardware(e)
            }
        })?;
        // Log chẩn đoán Bulk IN sau khi có IP DHCP (toi da 10 lan): raw_len, nf, 4 byte header đầu.
        if unsafe { USB_NET_POST_DHCP_RX_LOGGED } < 10 {
            unsafe { USB_NET_POST_DHCP_RX_LOGGED += 1; }
            let header4 = &rx_buf_of(self.buf_idx)[..4.min(len)];
            crate::log_info!(
                "[USB-NET] bulk_rx raw_len={} nf=? header={:02x}{:02x}{:02x}{:02x}",
                len,
                header4.get(0).copied().unwrap_or(0),
                header4.get(1).copied().unwrap_or(0),
                header4.get(2).copied().unwrap_or(0),
                header4.get(3).copied().unwrap_or(0)
            );
        }
        let rx_buf = rx_buf_of(self.buf_idx);
        let rx = &rx_buf[..len];
        let mut frames: [&[u8]; MAX_RX_FRAMES] = [rx; MAX_RX_FRAMES];
        let nf = self.drv.decapsulate_rx(rx, &mut frames);
        if nf == 0 {
            return Err(NetError::WouldBlock);
        }
        self.stage_count = nf;
        self.stage_cursor = 0;
        let mut used = 0usize;
        let stage_buf = stage_buf_of(self.buf_idx);
        let stage_off = stage_off_of(self.buf_idx);
        let stage_len_arr = stage_len_arr_of(self.buf_idx);
        for k in 0..nf {
            stage_off[k] = used;
            stage_len_arr[k] = frames[k].len();
            stage_buf[used..used + frames[k].len()].copy_from_slice(frames[k]);
            used += frames[k].len();
        }
        let k = self.stage_cursor;
        self.stage_cursor += 1;
        if self.stage_cursor == self.stage_count {
            self.stage_count = 0;
            self.stage_cursor = 0;
        }
        let off = stage_off[k];
        let n = stage_len_arr[k].min(buf.len());
        buf[..n].copy_from_slice(&stage_buf[off..off + n]);
        self.packets_rx += 1;
        crate::pcnet::note_rx();
        Ok(n)
    }

    fn rx_packets(&self) -> u64 {
        self.packets_rx
    }

    fn tx_packets(&self) -> u64 {
        self.packets_tx
    }
}

/// Cac bo dem DMA/RX/TX/stage cua toan da thiet bo USB net (static, khong o stack).
/// Chi duoc truy cap thong qua `UsbNetDevice::{rx_buf,tx_buf,stage_buf}` voi chi so `dev_idx`.
static mut RX_BUFS: [[u8; RX_BUF_SIZE]; MAX_USB_NET] = [[0; RX_BUF_SIZE]; MAX_USB_NET];
static mut TX_BUFS: [[u8; TX_BUF_SIZE]; MAX_USB_NET] = [[0; TX_BUF_SIZE]; MAX_USB_NET];
static mut STAGE_BUFS: [[u8; RX_BUF_SIZE]; MAX_USB_NET] = [[0; RX_BUF_SIZE]; MAX_USB_NET];
static mut STAGE_OFF: [[usize; MAX_RX_FRAMES]; MAX_USB_NET] = [[0; MAX_RX_FRAMES]; MAX_USB_NET];
static mut STAGE_LEN_ARR: [[usize; MAX_RX_FRAMES]; MAX_USB_NET] = [[0; MAX_RX_FRAMES]; MAX_USB_NET];

/// Bang thiet bi mang USB da bind.
static mut DEVICES: [Option<UsbNetDevice>; MAX_USB_NET] =
    [None, None, None, None];
static mut DEVICE_COUNT: usize = 0;
/// dev_idx cua cac thiet bi da duoc probe (tranh probe lap lai o moi khung).
static mut REGISTERED: [usize; MAX_USB_NET] = [0; MAX_USB_NET];
static mut REGISTERED_COUNT: usize = 0;
/// Lan kiem tra lien ket cuoi don vi ticks (PIT 100 Hz).
static mut LAST_LINK_TICK: u64 = 0;
/// Dem so lan da log goi TX DNS (IPv4 + UDP dst_port 53), gioi han 5 lan.
static mut USB_NET_TX_DNS_LOGGED: u8 = 0;
/// Dem so lan da log loi bulk_rx (khac "would block"), gioi han 5 lan.
static mut USB_NET_BULK_RX_ERR_LOGGED: u8 = 0;
/// Dem so lan da log goi RX sau khi DHCP bound, gioi han 10 lan.
static mut USB_NET_POST_DHCP_RX_LOGGED: u8 = 0;

pub fn device_count() -> usize {
    unsafe { DEVICE_COUNT }
}

pub fn device_at_mut(i: usize) -> Option<&'static mut UsbNetDevice> {
    unsafe { DEVICES.get_mut(i).and_then(|d| d.as_mut()) }
}

/// Chi so thiet bo dau tien co lien ket (neu co).
pub fn first_link_up_index() -> Option<usize> {
    unsafe {
        for i in 0..DEVICE_COUNT {
            if let Some(d) = DEVICES.get(i).and_then(|d| d.as_ref()) {
                if d.link {
                    return Some(i);
                }
            }
        }
        None
    }
}

/// Chi so thiet bo dau tien da bind (neu co), dung nhu mot thiet bo du phong.
pub fn first_index() -> Option<usize> {
    unsafe { if DEVICE_COUNT > 0 { Some(0) } else { None } }
}

/// Lay bo kiem soat cua thiet bo tai i (xoa khoi bang registry).
pub fn take_device(idx: usize) -> Option<UsbNetDevice> {
    unsafe { DEVICES.get_mut(idx).and_then(|d| d.take()) }
}

fn is_registered(dev_idx: usize) -> bool {
    unsafe { REGISTERED[..REGISTERED_COUNT].contains(&dev_idx) }
}

/// Quet bang thiet bi USB da xHCI enumerated, bind driver voi moi thiet bi mang moi phat hien.
/// Goi dinh ky (khong block neu thiet bi da duoc bind).
pub fn poll_and_register(xhci: &mut XhciController) {
    let devs = usb::devices();
    let mut count = unsafe { DEVICE_COUNT };
    for i in 0..devs.len() {
        if count >= MAX_USB_NET {
            break;
        }
        let Some(dev) = devs[i].as_ref() else {
            continue;
        };
        if is_registered(i) {
            continue;
        }
        if !net_device_match(dev) {
            continue;
        }
        let mut dev = *dev;
        match probe_device(xhci, i, &mut dev) {
            Ok(idx) => {
                if idx >= count {
                    count = idx + 1;
                }
            }
            Err(e) => {
                crate::log_warn!(
                    "[USB-NET] probe vid={:04X} pid={:04X} that bai: {}",
                    dev.vendor_id,
                    dev.product_id,
                    e
                );
            }
        }
        if !is_registered(i) && unsafe { REGISTERED_COUNT < REGISTERED.len() } {
            unsafe {
                REGISTERED[REGISTERED_COUNT] = i;
                REGISTERED_COUNT += 1;
            }
        }
    }
    unsafe { DEVICE_COUNT = count; }
}

/// Kiem tra thiet bi USB co phai the mang lan duoc ho tro (ASIX the VID/PID, hoac interface CDC-ECM).
fn net_device_match(dev: &UsbDevice) -> bool {
    // CoreChips SR9700 / Davicom DM9601 (VID 0x0FE6, PID 0x9702/0x9700/0x8101):
    // thiet bi composite (1 interface USB-MSD class 0x08 + 1 interface mang).
    if dev.vendor_id == SR9700_VID
        && matches!(
            dev.product_id,
            PID_9702 | PID_9700 | PID_8101
        )
    {
        return true;
    }
    if dev.vendor_id == asix_ax88772::ASIX_VID
        && matches!(
            dev.product_id,
            asix_ax88772::PID_AX88772 | asix_ax88772::PID_AX88772A | asix_ax88772::PID_AX88772B
        )
    {
        return true;
    }
    // Realtek RTL8152/8153/8156 (VID 0x0BDA): cau hinh 1 cua chung la class 0xFF (vendor),
    // CDC-ECM o cau hinh 2 -> duoc tim kiem sau trong find_ecm_config qua tat ca cau hinh.
    if dev.vendor_id == REALTEK_VID
        && matches!(
            dev.product_id,
            PID_RTL8152 | PID_RTL8153 | PID_RTL8156
        )
    {
        return true;
    }
    // CDC-ECM: interface class 0x02 (CDC), subclass 0x06 (ECM) - bao gom dongle chung.
    for i in 0..dev.interface_count {
        let itf = dev.interfaces[i];
        if itf.class == 0x02 && itf.subclass == 0x06 {
            return true;
        }
    }
    false
}

/// Bind mot thiet bi USB vua enumerated: tim endpoint, cau hinh xHCI, khoi tao chip qua EP0.
/// Khoi tao truc tiep vao slot `DEVICES` (khong tao struct lon tren stack roi gan).
fn probe_device(xhci: &mut XhciController, dev_idx: usize, dev: &mut UsbDevice) -> Result<usize, &'static str> {
    let virt_slot = dev.slot as usize;
    let slot_info = xhci.hw_slot_for(virt_slot);
    let Some((ctrl_idx, hw_slot)) = slot_info else {
        return Err("xHCI: khong tra duoc hw_slot cua thiet bi.");
    };

    let vid = dev.vendor_id;
    let pid = dev.product_id;
    let dev_class = dev
        .interfaces
        .iter()
        .take(dev.interface_count)
        .map(|itf| itf.class)
        .next()
        .unwrap_or(0);

    crate::log_info!(
        "[USB-NET] probe slot={} vid={:04X} pid={:04X} cls={:02X}",
        dev.slot,
        vid,
        pid,
        dev_class
    );

    let mut drv: UsbNicDriver;
    let mut cfg_value: u8 = 1;

    if vid == asix_ax88772::ASIX_VID
        && matches!(
            pid,
            asix_ax88772::PID_AX88772 | asix_ax88772::PID_AX88772A | asix_ax88772::PID_AX88772B
        )
    {
        let ep = find_bulk_endpoints(dev)?;
        drv = UsbNicDriver::Asix(AsixAx88772::new(
            ep.bulk_in_addr,
            ep.bulk_in_max_packet,
            ep.bulk_out_addr,
            ep.bulk_out_max_packet,
        ));
    } else if vid == SR9700_VID
        && matches!(pid, PID_9702 | PID_9700 | PID_8101)
    {
        let ep = find_non_msd_bulk_endpoints(dev)?;
        drv = UsbNicDriver::Sr9700(Sr9700::new(
            ep.bulk_in_addr,
            ep.bulk_in_max_packet,
            ep.bulk_out_addr,
            ep.bulk_out_max_packet,
        ));
    } else {
        let info = cdc_ecm::find_ecm_config(xhci, dev)?;
        cfg_value = info.cfg_value;

        // 1. Chuyen sang cau hinh chua CDC-ECM (neu cau hinh mac dinh 1 khong phai la no).
        //    Realtek dongle viec thiet mac dinh la cau hinh 1 (vendor, class 0xFF), CDC-ECM o cau hinh 2.
        if cfg_value != 1 {
            set_configuration(xhci, dev, cfg_value)?;
            crate::log_info!("[CDC-ECM] set_cfg={}", cfg_value);
        }

        // 2. Chon alternate setting cua interface CDC Data (neu can).
        if info.data_alt_setting != 0 {
            match set_interface(xhci, dev, info.data_iface_num, info.data_alt_setting) {
                Ok(()) => crate::log_info!(
                    "[CDC-ECM] set_if={} alt={}",
                    info.data_iface_num,
                    info.data_alt_setting
                ),
                Err(e) => crate::log_warn!(
                    "[CDC-ECM] set_if={} alt={} that bai: {}",
                    info.data_iface_num,
                    info.data_alt_setting,
                    e
                ),
            }
        }

        // 3. Bat bo loc goi Ethernet tren interface CDC Communications.
        //    Neu thiet bo STALL/loi chi canh bao va bo qua (van co the nhan goi).
        match set_ethernet_packet_filter(xhci, dev, info.comm_iface_num, 0x000E) {
            Ok(()) => crate::log_info!(
                "[CDC-ECM] pkt_filter=0x000E iface={}",
                info.comm_iface_num
            ),
            Err(e) => crate::log_warn!(
                "[CDC-ECM] pkt_filter iface={} that bai: {} (bo qua)",
                info.comm_iface_num,
                e
            ),
        }

        drv = UsbNicDriver::CdcEcm(CdcEcm::new(
            info.bulk_in_addr,
            info.bulk_in_max_packet,
            info.bulk_out_addr,
            info.bulk_out_max_packet,
            info.mac,
            cfg_value,
        ));
        crate::log_info!(
            "[CDC-ECM] bulk_in=0x{:02X} mps={} bulk_out=0x{:02X} mps={}",
            info.bulk_in_addr,
            info.bulk_in_max_packet,
            info.bulk_out_addr,
            info.bulk_out_max_packet,
        );
    }

    let endpoints = drv.bulk_endpoints();

    // Cau hinh hai endpoint Bulk trong xHCI Device Context (dung chung ham cua USB-MSD).
    unsafe {
        xhci.ensure_bulk_endpoint(ctrl_idx as usize, hw_slot, endpoints.bulk_in_addr, endpoints.bulk_in_max_packet)?;
        xhci.ensure_bulk_endpoint(ctrl_idx as usize, hw_slot, endpoints.bulk_out_addr, endpoints.bulk_out_max_packet)?;
    }

    // Khoi tao chip qua EP0 Control Request (software reset, doc MAC, Medium Status, RX Control).
    drv.init(xhci, dev)?;
    let mac = drv.mac_address();
    let link = drv.link_up(xhci, dev);

    match &drv {
        UsbNicDriver::Asix(_) => crate::log_info!(
            "[AX88772] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            if link { "UP" } else { "DOWN" }
        ),
        UsbNicDriver::CdcEcm(_) => crate::log_info!(
            "[CDC-ECM] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} cfg={} link={}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            cfg_value,
            if link { "UP" } else { "DOWN" }
        ),
        UsbNicDriver::Sr9700(_) => crate::log_info!(
            "[SR9700] init ok mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} bulk_in=0x{:02X} bulk_out=0x{:02X} link={}",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5],
            endpoints.bulk_in_addr,
            endpoints.bulk_out_addr,
            if link { "UP" } else { "DOWN" }
        ),
    }

    let idx = unsafe { DEVICE_COUNT };
    if idx >= MAX_USB_NET {
        return Err("USB-NET: da het slot thiet bo.");
    }
    // Khoi tao truc tiep vao slot (struct nho gon, khong tao tren stack roi move).
    unsafe {
        DEVICES[idx] = Some(UsbNetDevice::new(
            drv,
            ctrl_idx as usize,
            hw_slot,
            dev_idx, // chi so vao usb::devices()
            idx,     // chi so slot 0..MAX_USB_Net vao DEVICES + mang buffer static
        ));
        // Gan MAC, trang thai lien ket va dia chi endpoint Bulk da doc qua EP0 o tren.
        if let Some(d) = DEVICES[idx].as_mut() {
            d.mac = mac;
            d.link = link;
            d.bulk_in_addr = endpoints.bulk_in_addr;
            d.bulk_out_addr = endpoints.bulk_out_addr;
        }
        DEVICE_COUNT = idx + 1;
    }
    Ok(idx)
}

/// Tim endpoint Bulk IN va Bulk OUT trong cac interface da xHCI phan tich.
fn find_bulk_endpoints(dev: &UsbDevice) -> Result<BulkEndpoints, &'static str> {
    let mut bulk_in: Option<(u8, u16)> = None;
    let mut bulk_out: Option<(u8, u16)> = None;
    for i in 0..dev.interface_count {
        let itf = dev.interfaces[i];
        for j in 0..itf.endpoint_count {
            let ep = itf.endpoints[j];
            let is_in = (ep.addr & USB_ENDPOINT_DIR_MASK) == USB_DIR_IN;
            let is_bulk = (ep.attr & USB_ENDPOINT_XFERTYPE_MASK) == USB_ENDPOINT_XFER_BULK;
            if !is_bulk {
                continue;
            }
            if is_in && bulk_in.is_none() {
                bulk_in = Some((ep.addr, ep.max_packet));
            } else if !is_in && bulk_out.is_none() {
                bulk_out = Some((ep.addr, ep.max_packet));
            }
        }
    }
    let Some((addr, mps)) = bulk_in else {
        return Err("khong tim thay endpoint Bulk IN.");
    };
    let Some((oaddr, omps)) = bulk_out else {
        return Err("khong tim thay endpoint Bulk OUT.");
    };
    Ok(BulkEndpoints {
        bulk_in_addr: addr,
        bulk_in_max_packet: mps,
        bulk_out_addr: oaddr,
        bulk_out_max_packet: omps,
    })
}

/// Tim cap endpoint Bulk IN/OUT cua interface mang tren thiet bi composite SR9700/DM9601:
/// lap qua tat ca interface, BO QUA interface USB-MSD (class 0x08, o CD-ROM 128 MiB ao),
/// lay cap Bulk IN + Bulk OUT dau tien cua interface mang khong phai MSD.
fn find_non_msd_bulk_endpoints(dev: &UsbDevice) -> Result<BulkEndpoints, &'static str> {
    let mut bulk_in: Option<(u8, u16)> = None;
    let mut bulk_out: Option<(u8, u16)> = None;
    for i in 0..dev.interface_count {
        let itf = dev.interfaces[i];
        crate::log_info!(
            "[SR9700] iface={} cls={:02X} eps={}",
            i,
            itf.class,
            itf.endpoint_count
        );
        if itf.class == USB_CLASS_MASS_STORAGE {
            continue; // bo qua o CD-ROM 128 MiB ao (con lai o USB-MSD)
        }
        for j in 0..itf.endpoint_count {
            let ep = itf.endpoints[j];
            let is_in = (ep.addr & USB_ENDPOINT_DIR_MASK) == USB_DIR_IN;
            let is_bulk = (ep.attr & USB_ENDPOINT_XFERTYPE_MASK) == USB_ENDPOINT_XFER_BULK;
            if !is_bulk {
                continue;
            }
            if is_in && bulk_in.is_none() {
                bulk_in = Some((ep.addr, ep.max_packet));
            } else if !is_in && bulk_out.is_none() {
                bulk_out = Some((ep.addr, ep.max_packet));
            }
        }
    }
    let Some((addr, mps)) = bulk_in else {
        return Err("SR9700: khong tim thay endpoint Bulk IN (khong phai MSD).");
    };
    let Some((oaddr, omps)) = bulk_out else {
        return Err("SR9700: khong tim thay endpoint Bulk OUT (khong phai MSD).");
    };
    Ok(BulkEndpoints {
        bulk_in_addr: addr,
        bulk_in_max_packet: mps,
        bulk_out_addr: oaddr,
        bulk_out_max_packet: omps,
    })
}

/// Gui SET_CONFIGURATION de chuyen sang cau hinh ho tro CDC-ECM (neu khong phai cau hinh 1).
fn set_configuration(xhci: &mut XhciController, dev: &mut UsbDevice, value: u8) -> Result<(), &'static str> {
    let _ = xhci.control_transfer(
        dev,
        USB_TYPE_STANDARD | USB_RECIP_DEVICE,
        USB_REQ_SET_CONFIGURATION,
        value as u16,
        0,
        0,
        &mut [],
    )?;
    for _ in 0..50_000 {
        core::hint::spin_loop();
    }
    Ok(())
}

/// Gui SET_INTERFACE (standard request: bmRequestType=0x01, bRequest=0x0B)
/// de chon alternate setting cua mot interface.
fn set_interface(
    xhci: &mut XhciController,
    dev: &mut UsbDevice,
    iface: u8,
    alt: u8,
) -> Result<(), &'static str> {
    let _ = xhci.control_transfer(
        dev,
        USB_DIR_OUT | USB_TYPE_STANDARD | USB_RECIP_INTERFACE,
        USB_REQ_SET_INTERFACE,
        alt as u16,
        iface as u16,
        0,
        &mut [],
    )?;
    Ok(())
}

/// Gui CDC SET_ETHERNET_PACKET_FILTER (class request: bmRequestType=0x21, bRequest=0x43)
/// voi bo loc 0x000E (ALL_MULTICAST | DIRECTED | BROADCAST) tren interface Communications.
/// Neu thiet bo STALL/loi chi canh bao va bo qua: driver van hoat dung,
/// thiet bo co the bat bo loc sau khi link len.
fn set_ethernet_packet_filter(
    xhci: &mut XhciController,
    dev: &mut UsbDevice,
    comm_iface: u8,
    filter: u16,
) -> Result<(), &'static str> {
    let _ = xhci.control_transfer(
        dev,
        USB_DIR_OUT | USB_TYPE_CLASS | USB_RECIP_INTERFACE,
        CDC_REQ_SET_ETHERNET_PACKET_FILTER,
        filter,
        comm_iface as u16,
        0,
        &mut [],
    )?;
    Ok(())
}

/// Cap nhat trang thai lien tat ca thiet bi USB net da bind (co han 1 lan/giay de trang bi EP0 khong bi gay ngheng GUI).
pub fn poll_links(xhci: &mut XhciController) {
    // `xhci` lay tu goi goi o ngoai cung (network.rs/poll), khong lay alias lai ben trong.
    let now = crate::timer::ticks();
    if now.saturating_sub(unsafe { LAST_LINK_TICK }) < 100 {
        return; // ~1 giay (PIT 100 Hz)
    }
    unsafe { LAST_LINK_TICK = now; }

    let devs = usb::devices();
    let count = unsafe { DEVICE_COUNT };
    for i in 0..count {
        let slot_opt = unsafe { DEVICES.get_mut(i).and_then(|o| o.as_mut()) };
        let Some(d) = slot_opt else {
            continue;
        };
        let dev_idx = d.dev_idx;
        let mut dev = match devs[dev_idx].as_mut() {
            Some(d) => d,
            None => continue,
        };
        let link = d.drv.link_up(xhci, &mut dev);
        if link != d.link {
            d.link = link;
            crate::log_info!(
                "[USB-NET] slot={} link={}",
                d.hw_slot,
                if link { "UP" } else { "DOWN" }
            );
        }
    }
}

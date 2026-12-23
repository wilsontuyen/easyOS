//! Driver CoreChips SR9700 / Davicom DM9601 (USB Ethernet, VID 0x0FE6).
//! Thiet bi composite: 1 interface USB-MSD (class 0x08, o CD-ROM 128 MiB ao) +
//! 1 interface mang voi cap Bulk IN/OUT.
//! Giao dien EP0 Vendor Request chuan DM9601/SR9700:
//! bmRequestType: 0x40 (OUT) / 0xC0 (IN), bRequest = ma lenh.
//! RX/TX Bulk khung Ethernet co header 3 byte: 1 byte RSR (trang thai) + 2 byte do dai LE.
//! Toan nhat lu quy vao he thong qua `crate::log` (prefix [SR9700]), khong co serial log moi.
//!
//! An toan: tat ca ham lay `xhci: &mut XhciController` tu goi goi o ngoai cung,
//! KHONG su dung `unsafe { crate::XHCI.as_mut() }` ben trong (tranh aliased &mut -> #DF).

use crate::usb::{UsbController, UsbDevice, USB_DIR_IN, USB_DIR_OUT, USB_RECIP_DEVICE, USB_TYPE_VENDOR};
use crate::xhci::XhciController;
use crate::usb_net::{BulkEndpoints, UsbNicOps};

pub const SR9700_VID: u16 = 0x0FE6;
pub const PID_9702: u16 = 0x9702; // CoreChips SR9700 / Davicom DM9601
pub const PID_9700: u16 = 0x9700;
pub const PID_8101: u16 = 0x8101;

/// DM9601/SR9700 EP0 Vendor Request bRequest ma lenh.
const DM_READ_REGS: u8 = 0x00; // IN:  wValue=0, wIndex=reg, wLength=len, du lieu tra ve
const DM_WRITE_REGS: u8 = 0x01; // OUT: wValue=0, wIndex=reg, wLength=len, du lieu gui di
const DM_WRITE_REG: u8 = 0x03; // OUT: wValue=val, wIndex=reg, wLength=0

/// Thanh ghi chinh cua chip.
const DM_NET_CTRL: u8 = 0x00; // NCR: bit 0x01 = soft reset MAC
const DM_NET_STATUS: u8 = 0x01; // NSR: bit 0x40 = NSR_LINKST (lien ket)
const DM_RX_CTRL: u8 = 0x05; // RCR: che do nhan
const DM_PHYS_ADDR: u8 = 0x10; // PAR: dia chi MAC 6 byte
const DM_GPR_CTRL: u8 = 0x1E; // GPCR: dieu khien cong ngoai vi
const DM_GPR_DATA: u8 = 0x1F; // GPR: du lieu cong ngoai vi

const NCR_RESET: u8 = 0x01; // NCR: soft reset MAC
const GPCR_PHY_POWER_ON: u8 = 0x01; // GPCR: bat nguon Internal PHY
const RCR_VALUE: u8 = 0x31; // RCR: RXEN | DIS_LONG | DIS_CRC | ALL (unicast+broadcast+multicast, bo khung loi)
const NSR_LINKST: u8 = 0x40; // NSR: bit lien ket

/// So lan da log goi RX bi drop (toi da 5 lan) de khong spam nhat ky.
static mut SR9700_RX_DROP_LOGGED: u8 = 0;

pub struct Sr9700 {
    pub bulk_in_addr: u8,
    pub bulk_in_max_packet: u16,
    pub bulk_out_addr: u8,
    pub bulk_out_max_packet: u16,
    pub mac: [u8; 6],
    pub link: bool,
    /// Gia tri NSR lan doc truoc (dung de giam spam log lien ket).
    last_nsr: u8,
    /// Lan doc NSR that bai da duoc log chua (chi log 1 lan cho khi doc thanh công tro lai).
    link_err_logged: bool,
}

impl Sr9700 {
    pub fn new(
        bulk_in_addr: u8,
        bulk_in_max_packet: u16,
        bulk_out_addr: u8,
        bulk_out_max_packet: u16,
    ) -> Self {
        Self {
            bulk_in_addr,
            bulk_in_max_packet,
            bulk_out_addr,
            bulk_out_max_packet,
            mac: [0; 6],
            link: false,
            last_nsr: 0,
            link_err_logged: false,
        }
    }

    pub fn name(&self) -> &'static str {
        "SR9700/DM9601"
    }

    /// Gui Vendor Request OUT co du lieu (DM_WRITE_REGS / DM_WRITE_REG, wLength=0 neu khong co du lieu).
    fn dm_write(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        req: u8,
        reg: u16,
        val_or_len: u16,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        xhci.control_transfer(
            dev,
            USB_DIR_OUT | USB_TYPE_VENDOR | USB_RECIP_DEVICE,
            req,
            val_or_len,
            reg,
            data.len() as u16,
            data,
        )
    }

    /// Doc thanh ghi bang Vendor Request IN (DM_READ_REGS).
    fn dm_read(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        reg: u16,
        buf: &mut [u8],
    ) -> Result<usize, &'static str> {
        xhci.control_transfer(
            dev,
            USB_DIR_IN | USB_TYPE_VENDOR | USB_RECIP_DEVICE,
            DM_READ_REGS,
            0,
            reg,
            buf.len() as u16,
            buf,
        )
    }

    /// Ghi 1 byte vao thanh ghi (DM_WRITE_REG: wValue=val, wIndex=reg, wLength=0).
    fn dm_write_reg(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        reg: u8,
        val: u8,
    ) -> Result<(), &'static str> {
        let _ = Self::dm_write(xhci, dev, DM_WRITE_REG, reg as u16, val as u16, &mut [])?;
        Ok(())
    }

    /// Dam khoang `ms` ms (busy-wait, khong can timer).
    fn delay_ms(ms: u32) {
        for _ in 0..ms {
            for _ in 0..60_000 {
                core::hint::spin_loop();
            }
        }
    }

    /// Khoi tao chip theo chuoi DM9601/SR9700:
    /// 1) Reset MAC: NCR = 0x01 + dam ~20 ms.
    /// 2) Bat nguon Internal PHY: GPCR = 0x01, GPR = 0x00 + dam ~20 ms.
    /// 3) Doc MAC address 6 byte tai PAR (0x10), kiem tra hop le.
    /// 4) Bat nhan: RCR = 0x31.
    /// 5) Doc NSR (0x01) de lay trang thai link ban dau.
    pub fn init(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(), &'static str> {
        // 1. Soft reset MAC.
        crate::log_info!("[SR9700] reset: NCR=0x01");
        Self::dm_write_reg(xhci, dev, DM_NET_CTRL, NCR_RESET)?;
        Self::delay_ms(20);

        // 2. Bat nguon Internal PHY.
        crate::log_info!("[SR9700] phy: GPCR=0x01");
        Self::dm_write_reg(xhci, dev, DM_GPR_CTRL, GPCR_PHY_POWER_ON)?;
        crate::log_info!("[SR9700] phy: GPR=0x00");
        Self::dm_write_reg(xhci, dev, DM_GPR_DATA, 0x00)?;
        Self::delay_ms(20);

        // 3. Doc dia chi MAC (6 byte) tai PAR (0x10).
        crate::log_info!("[SR9700] read_mac: PAR=0x10");
        let mut mac_buf = [0u8; 6];
        Self::dm_read(xhci, dev, DM_PHYS_ADDR as u16, &mut mac_buf)?;
        if mac_buf == [0; 6] || mac_buf == [0xFF; 6] {
            crate::log_warn!("[SR9700] read_mac: gia tri khong hop le");
            return Err("SR9700: doc MAC khong hop le");
        }
        self.mac = mac_buf;
        crate::log_info!(
            "[SR9700] read_mac: ok = {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac_buf[0],
            mac_buf[1],
            mac_buf[2],
            mac_buf[3],
            mac_buf[4],
            mac_buf[5]
        );

        // 4. Bat bo nhan: RCR = 0x31.
        crate::log_info!("[SR9700] rx: RCR=0x31");
        Self::dm_write_reg(xhci, dev, DM_RX_CTRL, RCR_VALUE)?;

        // 5. Doc NSR (0x01) de lay trang thai link ban dau.
        let mut nsr_buf = [0u8; 1];
        let n = Self::dm_read(xhci, dev, DM_NET_STATUS as u16, &mut nsr_buf)?;
        let nsr = if n > 0 { nsr_buf[0] } else { 0 };
        self.last_nsr = nsr;
        self.link = (nsr & NSR_LINKST) != 0;
        crate::log_info!(
            "[SR9700] nsr={:02X} link={}",
            nsr,
            if self.link { "UP" } else { "DOWN" }
        );
        Ok(())
    }

    /// Doc thanh ghi NSR (0x01), kiem tra bit NSR_LINKST (0x40).
    /// Chi log `[SR9700] nsr=...` khi gia tri thay doi so voi lan doc truoc (tranh spam log).
    pub fn link_up(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> bool {
        let mut buf = [0u8; 1];
        match Self::dm_read(xhci, dev, DM_NET_STATUS as u16, &mut buf) {
            Ok(n) => {
                self.link_err_logged = false; // doc thanh cong: reset co cho phep log loi lan sau
                if n > 0 {
                    let nsr = buf[0];
                    if nsr != self.last_nsr {
                        crate::log_info!("[SR9700] nsr={:02X}", nsr);
                        self.last_nsr = nsr;
                    }
                    self.link = (nsr & NSR_LINKST) != 0;
                }
            }
            Err(e) => {
                if !self.link_err_logged {
                    self.link_err_logged = true;
                    crate::log_warn!("[SR9700] link_up: doc NSR that bai: {}", e);
                }
            }
        }
        self.link
    }
}

impl UsbNicOps for Sr9700 {
    fn name(&self) -> &'static str {
        "SR9700/DM9601"
    }

    fn init(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(), &'static str> {
        self.init(xhci, dev)
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn link_up(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> bool {
        self.link_up(xhci, dev)
    }

    fn bulk_endpoints(&self) -> BulkEndpoints {
        BulkEndpoints {
            bulk_in_addr: self.bulk_in_addr,
            bulk_in_max_packet: self.bulk_in_max_packet,
            bulk_out_addr: self.bulk_out_addr,
            bulk_out_max_packet: self.bulk_out_max_packet,
        }
    }

    /// Dong goi khung Ethernet vao bo dem gui Bulk (header DM9601/SR9700):
    /// 2 byte do dai khung little-endian, sau do du lieu khung.
    /// Neu tong do lan tran chia het cho max packet, them 1 byte 0x00 de tranh ZLP.
    fn encapsulate_tx(&self, eth_frame: &[u8], out_buf: &mut [u8]) -> Result<usize, &'static str> {
        if eth_frame.len() > 1514 {
            return Err("SR9700: khung qua dai");
        }
        if out_buf.len() < eth_frame.len() + 2 {
            return Err("SR9700: bo dem TX qua nho");
        }
        let len = eth_frame.len() as u16;
        out_buf[0] = (len & 0xFF) as u8;
        out_buf[1] = (len >> 8) as u8;
        out_buf[2..2 + eth_frame.len()].copy_from_slice(eth_frame);
        let mut total = 2 + eth_frame.len();
        let mps = self.bulk_out_max_packet.max(1) as usize;
        if total % mps == 0 && total + 1 <= out_buf.len() {
            out_buf[total] = 0x00;
            total += 1;
        }
        Ok(total)
    }

    /// Tach bo dem nhan Bulk thanh khung Ethernet (khong sao chep du lieu):
    /// 1 byte RSR + 2 byte pkt_len LE, sau do payload Ethernet (thue 4 byte CRC cuoi neu co).
    /// Dua 1 khung vao out_frames[0], tra ve 1 neu hop le, 0 neu bi drop.
    fn decapsulate_rx<'a: 'b, 'b>(&self, usb_buf: &'a [u8], out_frames: &mut [&'b [u8]]) -> usize {
        if out_frames.is_empty() {
            return 0;
        }
        if usb_buf.len() < 3 {
            unsafe {
                if SR9700_RX_DROP_LOGGED < 5 {
                    SR9700_RX_DROP_LOGGED += 1;
                    crate::log_info!(
                        "[SR9700] drop rsr=00 len=0 raw_len={}",
                        usb_buf.len()
                    );
                }
            }
            return 0;
        }
        let rsr = usb_buf[0];
        let pkt_len = u16::from_le_bytes([usb_buf[1], usb_buf[2]]) as usize;
        if (rsr & 0xBF) != 0 || pkt_len < 14 || 3 + pkt_len > usb_buf.len() {
            unsafe {
                if SR9700_RX_DROP_LOGGED < 5 {
                    SR9700_RX_DROP_LOGGED += 1;
                    crate::log_info!(
                        "[SR9700] drop rsr={:02X} len={} raw_len={}",
                        rsr,
                        pkt_len,
                        usb_buf.len()
                    );
                }
            }
            return 0;
        }
        let mut frame_len = pkt_len;
        if pkt_len >= 18 {
            frame_len = pkt_len - 4; // bo 4 byte CRC cuoi khung Ethernet
        }
        out_frames[0] = &usb_buf[3..3 + frame_len];
        1
    }
}

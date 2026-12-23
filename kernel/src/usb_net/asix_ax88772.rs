//! Driver ASIX AX88772 / AX88772A / AX88772B (USB Ethernet, VID 0x0B95).
//! Giao dien EP0 Vendor Request chuan ASIX (the Linux asix_devices.c / asix_common.c).
//! bmRequestType: 0x40 (OUT) / 0xC0 (IN), bRequest = ma lenh.
//!
//! An toan: tat ca ham lay `xhci: &mut XhciController` tu goi goi o ngoai cung,
//! KHONG su dung `unsafe { crate::XHCI.as_mut() }` ben trong (tranh aliased &mut -> #DF).

use crate::usb::{UsbController, UsbDevice, USB_DIR_IN, USB_DIR_OUT, USB_RECIP_DEVICE, USB_TYPE_VENDOR};
use crate::xhci::XhciController;
use crate::usb_net::UsbNicOps;

pub const ASIX_VID: u16 = 0x0B95;
pub const PID_AX88772: u16 = 0x7720;
pub const PID_AX88772A: u16 = 0x772A;
pub const PID_AX88772B: u16 = 0x772B;

/// ASIX EP0 Vendor Request bRequest ma lenh.
pub const AX_CMD_SET_SW_MII: u8 = 0x06;
pub const AX_CMD_READ_MII_REG: u8 = 0x07;
pub const AX_CMD_WRITE_MII_REG: u8 = 0x08;
pub const AX_CMD_SET_HW_MII: u8 = 0x0A;
pub const AX_CMD_READ_RX_CTL: u8 = 0x0F;
pub const AX_CMD_WRITE_RX_CTL: u8 = 0x10;
pub const AX_CMD_READ_NODE_ID: u8 = 0x13;
pub const AX_CMD_READ_PHY_ID: u8 = 0x19;
pub const AX_CMD_READ_MEDIUM_STATUS: u8 = 0x1A;
pub const AX_CMD_WRITE_MEDIUM_MODE: u8 = 0x1B;
pub const AX_CMD_WRITE_GPIOS: u8 = 0x1F;
pub const AX_CMD_SW_RESET: u8 = 0x20;
pub const AX_CMD_SW_PHY_SELECT: u8 = 0x22;

/// Cang SW_RESET (chuẩn AX88772 theo Linux asix_devices.c).
const AX_SWRESET_CLEAR: u16 = 0x00;
const AX_SWRESET_PRTE: u16 = 0x04;   // External PHY reset
const AX_SWRESET_PRL: u16 = 0x08;    // External PHY unreset
const AX_SWRESET_IPRL: u16 = 0x20;   // Internal PHY unreset
const AX_SWRESET_IPPD: u16 = 0x40;   // Internal PHY power down

/// Chon Internal PHY.
const ASIX_PHY_SELECT_INTERNAL: u16 = 0x0001;

/// Medium mode: full-duplex, 100Mbps, flow control, port enable.
const ASIX_MEDIUM_MODE_FD_100: u16 = 0x0336;

/// RX_CTL: tat bo nhan tam thoi.
const ASIX_RX_CTL_DISABLE: u16 = 0x0000;
/// RX_CTL: bat nhan (unicast + broadcast, bo loc loi).
const ASIX_RX_CTL_ENABLE: u16 = 0x0088;

/// Bit lien ket trong thanh ghi Medium Status (0x1A).
const ASIIX_MEDIUM_LINK: u16 = 0x0100;

pub struct AsixAx88772 {
    pub bulk_in_addr: u8,
    pub bulk_in_max_packet: u16,
    pub bulk_out_addr: u8,
    pub bulk_out_max_packet: u16,
    pub mac: [u8; 6],
    pub link: bool,
    /// Dia chi PHY tren bus MDIO (mac dinh 0x10, co xac nhan lai sau khi doc PHY ID).
    pub phy_addr: u8,
    /// Gia tri BMSR lan cuoc kiem tra lien ket truoc (dung de giam spam log).
    last_bmsr: u16,
}

impl AsixAx88772 {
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
            phy_addr: 0x10,
            last_bmsr: 0,
        }
    }

    pub fn name(&self) -> &'static str {
        "ASIX AX88772"
    }

    /// Gui lenh Vendor Request OUT (wLength=0).
    fn ax_write_cmd(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        cmd: u8,
        value: u16,
    ) -> Result<(), &'static str> {
        xhci.control_transfer(
            dev,
            USB_DIR_OUT | USB_TYPE_VENDOR | USB_RECIP_DEVICE,
            cmd,
            value,
            0,
            0,
            &mut [],
        )?;
        Ok(())
    }

    /// Doc du lieu bang Vendor Request IN.
    fn ax_read_cmd(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        cmd: u8,
        value: u16,
        index: u16,
        buf: &mut [u8],
    ) -> Result<usize, &'static str> {
        xhci.control_transfer(
            dev,
            USB_DIR_IN | USB_TYPE_VENDOR | USB_RECIP_DEVICE,
            cmd,
            value,
            index,
            buf.len() as u16,
            buf,
        )
    }

    /// Doc thanh ghi MII qua cua so SW_MII: SET_SW_MII -> READ_MII_REG -> SET_HW_MII.
    fn ax_read_mii_reg(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        phy_addr: u8,
        reg: u16,
    ) -> Result<u16, &'static str> {
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_SW_MII, 0)?;
        let mut buf = [0u8; 2];
        Self::ax_read_cmd(xhci, dev, AX_CMD_READ_MII_REG, phy_addr as u16, reg, &mut buf)?;
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_HW_MII, 0)?;
        Ok(u16::from_le_bytes([buf[0], buf[1]]))
    }

    /// Doc PHY ID bang lenh 0x19 (SET_SW_MII -> READ_PHY_ID -> SET_HW_MII).
    /// Tra ve 2 byte raw [ext_phy, int_phy] theo AX88772.
    fn ax_read_phy_id(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(u8, u8), &'static str> {
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_SW_MII, 0)?;
        let mut buf = [0u8; 2];
        let n = Self::ax_read_cmd(xhci, dev, AX_CMD_READ_PHY_ID, 0, 0, &mut buf)?;
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_HW_MII, 0)?;
        if n < 2 {
            return Err("AX88772: read PHY ID qua ngan");
        }
        Ok((buf[0], buf[1]))
    }

    /// Ghi thanh ghi MII (SET_SW_MII -> WRITE_MII_REG -> SET_HW_MII).
    /// AX_CMD_WRITE_MII_REG can du lieu 2 byte (little-endian).
    fn ax_write_mii_reg(
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
        phy_addr: u8,
        reg: u16,
        val: u16,
    ) -> Result<(), &'static str> {
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_SW_MII, 0)?;
        let mut data = val.to_le_bytes();
        xhci.control_transfer(
            dev,
            USB_DIR_OUT | USB_TYPE_VENDOR | USB_RECIP_DEVICE,
            AX_CMD_WRITE_MII_REG,
            phy_addr as u16,
            reg,
            2,
            &mut data,
        )?;
        Self::ax_write_cmd(xhci, dev, AX_CMD_SET_HW_MII, 0)?;
        Ok(())
    }

    /// Tre ngan ~`ms` ms (busy-wait, khong can timer).
    fn delay_ms(ms: u32) {
        for _ in 0..ms {
            for _ in 0..60_000 {
                core::hint::spin_loop();
            }
        }
    }

    /// Khoi tao chip theo chuoi chuan ASIX AX88772 (Internal PHY):
    /// GPIOS(0x00B0) -> SW_PHY_SELECT(0x01) ->
    /// SW_RESET(0x48 IPPD|PRL) -> delay 150ms ->
    /// SW_RESET(0x20 IPRL) -> delay 150ms ->
    /// SW_RESET(0x00 CLEAR) -> delay 50ms ->
    /// SW_RESET(0x20 IPRL) -> delay 50ms ->
    /// READ_NODE_ID (MAC) -> READ_PHY_ID (xac dinh phy_addr) ->
    /// WRITE_MII_REG BMCR=0x1200 (khoi dong auto-negotiation) ->
    /// WRITE_RX_CTL(0) -> WRITE_MEDIUM_MODE(0x0336) -> WRITE_RX_CTL(0x0088).
    pub fn init(
        &mut self,
        xhci: &mut XhciController,
        dev: &mut UsbDevice,
    ) -> Result<(), &'static str> {
        // 1. GPIO + chon Internal PHY.
        crate::log_info!("[AX88772] sw_reset: ghi GPIOS=0x00B0");
        Self::ax_write_cmd(xhci, dev, AX_CMD_WRITE_GPIOS, 0x00B0)?;
        Self::delay_ms(5);

        crate::log_info!("[AX88772] sw_reset: chon Internal PHY");
        Self::ax_write_cmd(xhci, dev, AX_CMD_SW_PHY_SELECT, ASIX_PHY_SELECT_INTERNAL)?;
        Self::delay_ms(5);

        // 2. Soft reset Internal PHY.
        crate::log_info!("[AX88772] sw_reset: IPPD|PRL=0x48");
        Self::ax_write_cmd(xhci, dev, AX_CMD_SW_RESET, AX_SWRESET_IPPD | AX_SWRESET_PRL)?;
        Self::delay_ms(150);

        crate::log_info!("[AX88772] sw_reset: IPRL=0x20");
        Self::ax_write_cmd(xhci, dev, AX_CMD_SW_RESET, AX_SWRESET_IPRL)?;
        Self::delay_ms(150);

        crate::log_info!("[AX88772] sw_reset: CLEAR=0x00");
        Self::ax_write_cmd(xhci, dev, AX_CMD_SW_RESET, AX_SWRESET_CLEAR)?;
        Self::delay_ms(50);

        crate::log_info!("[AX88772] sw_reset: IPRL=0x20");
        Self::ax_write_cmd(xhci, dev, AX_CMD_SW_RESET, AX_SWRESET_IPRL)?;
        Self::delay_ms(50);

        // 3. Doc dia chi MAC (Node ID) 6 byte.
        crate::log_info!("[AX88772] read_mac: NODE_ID");
        let mut mac_buf = [0u8; 6];
        Self::ax_read_cmd(xhci, dev, AX_CMD_READ_NODE_ID, 0, 0, &mut mac_buf)?;
        if mac_buf == [0; 6] || mac_buf == [0xFF; 6] {
            crate::log_warn!("[AX88772] read_mac: gia tri khong hop le");
            return Err("AX88772: doc MAC khong hop le");
        }
        self.mac = mac_buf;
        crate::log_info!(
            "[AX88772] read_mac: ok = {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac_buf[0],
            mac_buf[1],
            mac_buf[2],
            mac_buf[3],
            mac_buf[4],
            mac_buf[5]
        );

        // 4. Doc PHY ID (xac dinh phy_addr tren bus MDIO).
        match Self::ax_read_phy_id(xhci, dev) {
            Ok((phy0, phy1)) => {
                crate::log_info!("[AX88772] read_phy_id: phy0={} phy1={}", phy0, phy1);
                let int_phy = phy1 & 0x1F;
                if phy1 != 0xE0 && phy1 != 0xFF {
                    self.phy_addr = int_phy;
                    crate::log_info!("[AX88772] phy_addr=x{:02x} (tu phy1&0x1F)", int_phy);
                } else {
                    crate::log_info!("[AX88772] phy_addr=x10 (fallback, phy1={:02x})", phy1);
                    self.phy_addr = 0x10;
                }
            }
            Err(e) => {
                crate::log_warn!("[AX88772] read_phy_id: that bai: {}", e);
                self.phy_addr = 0x10;
            }
        }

        // 5. Khoi dong auto-negotiation cho Internal PHY (BMCR reg 0x00 = 0x1200).
        crate::log_info!("[AX88772] mii: write BMCR=0x1200 phy_addr=x{:02x}", self.phy_addr);
        Self::ax_write_mii_reg(xhci, dev, self.phy_addr, 0x00, 0x1200)?;

        // 6. Cai dat Medium Status va RX Control.
        crate::log_info!("[AX88772] medium_mode: rx_ctl tat (0x0000)");
        Self::ax_write_cmd(xhci, dev, AX_CMD_WRITE_RX_CTL, ASIX_RX_CTL_DISABLE)?;

        crate::log_info!("[AX88772] medium_mode: write 0x0336 (full-duplex/100Mbps)");
        Self::ax_write_cmd(xhci, dev, AX_CMD_WRITE_MEDIUM_MODE, ASIX_MEDIUM_MODE_FD_100)?;

        crate::log_info!("[AX88772] medium_mode: rx_ctl bat (0x0088)");
        Self::ax_write_cmd(xhci, dev, AX_CMD_WRITE_RX_CTL, ASIX_RX_CTL_ENABLE)?;

        // 7. Cap nhat trang thai lien ket.
        self.link = self.link_up(xhci, dev);
        Ok(())
    }

    /// Doc thanh ghi Medium Status va PHY BMSR de xac nhan lien ket.
    /// Uu tien bit Link Up trong BMSR (reg 0x01, bit 0x0004); fallback sang medium_status neu BMSR loi.
    /// BMSR co bit Link Status dang latch-low, nen doc 2 lan lien tiep va lay gia tri lan thu 2.
    pub fn link_up(
        &mut self,
        xhci: &mut XhciController,
        _dev: &mut UsbDevice,
    ) -> bool {
        let mut link_from_bmsr = false;
        let mut bmsr_ok = false;

        // Doc thanh ghi PHY BMSR (reg 0x01) 2 lan, lay gia tri lan thu 2 (latency-low latch).
        let mut bmsr: u16 = 0;
        for _ in 0..2 {
            match Self::ax_read_mii_reg(xhci, _dev, self.phy_addr, 0x01) {
                Ok(val) => {
                    bmsr = val;
                    bmsr_ok = true;
                }
                Err(e) => {
                    crate::log_warn!("[AX88772] link_up: doc BMSR that bai: {}", e);
                    bmsr_ok = false;
                    break;
                }
            }
        }
        if bmsr_ok {
            if bmsr != self.last_bmsr {
                crate::log_info!("[AX88772] bmsr={}", bmsr);
                self.last_bmsr = bmsr;
            }
            if bmsr != 0x0000 && bmsr != 0xFFFF {
                link_from_bmsr = (bmsr & 0x0004) != 0;
            }
        }

        // Fallback: doc thanh ghi Medium Status neu BMSR khong hop le.
        if !bmsr_ok {
            let mut buf = [0u8; 2];
            match Self::ax_read_cmd(xhci, _dev, AX_CMD_READ_MEDIUM_STATUS, 0, 0, &mut buf) {
                Ok(_) => {
                    let status = u16::from_le_bytes([buf[0], buf[1]]);
                    crate::log_info!("[AX88772] medium_status={}", status);
                    self.link = (status & ASIIX_MEDIUM_LINK) != 0;
                }
                Err(e) => {
                    crate::log_warn!("[AX88772] link_up: doc Medium Status that bai: {}", e);
                }
            }
        } else {
            self.link = link_from_bmsr;
        }

        self.link
    }
}

impl UsbNicOps for AsixAx88772 {
    fn name(&self) -> &'static str {
        "ASIX AX88772"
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

    fn bulk_endpoints(&self) -> crate::usb_net::BulkEndpoints {
        crate::usb_net::BulkEndpoints {
            bulk_in_addr: self.bulk_in_addr,
            bulk_in_max_packet: self.bulk_in_max_packet,
            bulk_out_addr: self.bulk_out_addr,
            bulk_out_max_packet: self.bulk_out_max_packet,
        }
    }

    /// Header 4 byte chuan ASIX AX88772: (len as u16) | (((!len) as u16) << 16), little-endian.
    fn encapsulate_tx(&self, eth_frame: &[u8], out_buf: &mut [u8]) -> Result<usize, &'static str> {
        if eth_frame.len() > 1514 {
            return Err("ASIX: khung qua dai");
        }
        if out_buf.len() < eth_frame.len() + 4 {
            return Err("ASIX: bo dem TX qua nho");
        }
        let len = eth_frame.len() as u16;
        let comp = !len;
        out_buf[0] = (len & 0xFF) as u8;
        out_buf[1] = (len >> 8) as u8;
        out_buf[2] = (comp & 0xFF) as u8;
        out_buf[3] = (comp >> 8) as u8;
        out_buf[4..4 + eth_frame.len()].copy_from_slice(eth_frame);
        let mut total = 4 + eth_frame.len();
        // ZLP neu khung chuyen duong day day chinh kich thuc max packet (chuan Linux asix_tx_fixup).
        let mps = self.bulk_out_max_packet.max(1) as usize;
        if total % mps == 0 && total + 4 <= out_buf.len() {
            out_buf[total] = 0x00;
            out_buf[total + 1] = 0x00;
            out_buf[total + 2] = 0xFF;
            out_buf[total + 3] = 0xFF;
            total += 4;
        }
        Ok(total)
    }

    /// Tach header 4 byte, ho tro nhieu khung Ethernet noi tiep trong 1 lay Bulk IN.
    fn decapsulate_rx<'a: 'b, 'b>(&self, usb_buf: &'a [u8], out_frames: &mut [&'b [u8]]) -> usize {
        let mut pos = 0usize;
        let mut count = 0usize;
        while pos + 4 <= usb_buf.len() && count < out_frames.len() {
            let len = u16::from_le_bytes([usb_buf[pos], usb_buf[pos + 1]]) as usize;
            let comp = u16::from_le_bytes([usb_buf[pos + 2], usb_buf[pos + 3]]);
            if comp != (!len as u16) {
                break; // header khong hop le: dung tach
            }
            if pos + 4 + len > usb_buf.len() {
                break; // khung bi cat: bo qua phan con lai
            }
            out_frames[count] = &usb_buf[pos + 4..pos + 4 + len];
            pos += 4 + ((len + 1) & !1);
            count += 1;
        }
        count
    }
}

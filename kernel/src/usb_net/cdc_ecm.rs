//! Driver CDC-ECM (USB Ethernet truc tuyen, interface class 0x02 / subclass 0x06).
//! Ho tro dongle chung (CDC-ECM) va Realtek RTL8152/8153/8156 (VID 0x0BDA, PID 0x8152/0x8153/0x8156):
//! neu Configuration 2 ho tro CDC-ECM thi gui SET_CONFIGURATION(2) truoc khi bind.
//! MAC doc tu string descriptor iMACAddress trong Ethernet Networking Functional Descriptor
//! (type 0x24, subtype 0x0F).
//! RX/TX thuan raw khung Ethernet qua Bulk IN/OUT (khong header them).

use crate::usb::{UsbController, UsbDevice, USB_DESC_CONFIG, USB_DESC_INTERFACE, USB_DESC_STRING, USB_DIR_IN, USB_RECIP_DEVICE, USB_REQ_GET_DESCRIPTOR, USB_TYPE_STANDARD, u16_at};
use crate::xhci::XhciController;
use crate::usb_net::{BulkEndpoints, UsbNicOps};

pub const REALTEK_VID: u16 = 0x0BDA;
pub const PID_RTL8152: u16 = 0x8152;
pub const PID_RTL8153: u16 = 0x8153;
pub const PID_RTL8156: u16 = 0x8156;

const USB_CLASS_CDC: u8 = 0x02;
const USB_CDC_SUBCLASS_ECM: u8 = 0x06;
const USB_CLASS_CDC_DATA: u8 = 0x0A;
const USB_DESC_CS_INTERFACE: u8 = 0x24;
const CDC_SUBTYPE_ETHERNET_NETWORKING: u8 = 0x0F;

const MAX_IFACE_PARSE: usize = 8;

#[derive(Clone, Copy)]
struct IfaceInfo {
    cfg_value: u8,
    class: u8,
    subclass: u8,
    mac_string: Option<u8>,
    bulk_in: Option<(u8, u16)>,
    bulk_out: Option<(u8, u16)>,
}

pub struct EcmInfo {
    pub cfg_value: u8,
    pub bulk_in_addr: u8,
    pub bulk_in_max_packet: u16,
    pub bulk_out_addr: u8,
    pub bulk_out_max_packet: u16,
    pub mac: [u8; 6],
}

pub struct CdcEcm {
    pub bulk_in_addr: u8,
    pub bulk_in_max_packet: u16,
    pub bulk_out_addr: u8,
    pub bulk_out_max_packet: u16,
    pub mac: [u8; 6],
    pub cfg_value: u8,
    pub link: bool,
}

impl CdcEcm {
    pub fn new(
        bulk_in_addr: u8,
        bulk_in_max_packet: u16,
        bulk_out_addr: u8,
        bulk_out_max_packet: u16,
        mac: [u8; 6],
        cfg_value: u8,
    ) -> Self {
        Self {
            bulk_in_addr,
            bulk_in_max_packet,
            bulk_out_addr,
            bulk_out_max_packet,
            mac,
            cfg_value,
            link: true, // CDC-ECM khong co thanh ghi lien ket; coi lien da co sau khi bind.
        }
    }

    pub fn name(&self) -> &'static str {
        "CDC-ECM"
    }

    /// CDC-ECM khong can cau hinh chip them: MAC da doc, lien ket coi da co.
    /// `xhci` lay tu goi goi o ngoai cung (khong su dung `XHCI.as_mut()` ben trong).
    pub fn init(
        &mut self,
        _xhci: &mut XhciController,
        _dev: &mut UsbDevice,
    ) -> Result<(), &'static str> {
        self.link = true;
        Ok(())
    }

    pub fn link_up(
        &mut self,
        _xhci: &mut XhciController,
        _dev: &mut UsbDevice,
    ) -> bool {
        self.link
    }
}

impl UsbNicOps for CdcEcm {
    fn name(&self) -> &'static str {
        "CDC-ECM"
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

    /// CDC-ECM gui thuan raw khung Ethernet (khong header them).
    fn encapsulate_tx(&self, eth_frame: &[u8], out_buf: &mut [u8]) -> Result<usize, &'static str> {
        if eth_frame.len() > out_buf.len() {
            return Err("CDC-ECM: bo dem TX qua nho");
        }
        out_buf[..eth_frame.len()].copy_from_slice(eth_frame);
        Ok(eth_frame.len())
    }

    /// CDC-ECM khong co header: toan bo bo dem nhan la mot khung Ethernet.
    fn decapsulate_rx<'a: 'b, 'b>(&self, usb_buf: &'a [u8], out_frames: &mut [&'b [u8]]) -> usize {
        if usb_buf.len() < 14 || out_frames.is_empty() {
            return 0;
        }
        out_frames[0] = usb_buf;
        1
    }
}

/// Tim cau hinh chua interface CDC-ECM (class 0x02, subclass 0x06) va endpoint Bulk cua no.
pub fn find_ecm_config(xhci: &mut XhciController, dev: &mut UsbDevice) -> Result<EcmInfo, &'static str> {
    // Lay do dai bo toan bo mo ta cau hinh.
    let mut hdr = [0u8; 9];
    xhci.control_transfer(
        dev,
        USB_DIR_IN | USB_TYPE_STANDARD | USB_RECIP_DEVICE,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_CONFIG as u16) << 8,
        0,
        9,
        &mut hdr,
    )?;
    let total_len = u16_at(&hdr, 2) as usize;
    if total_len < 9 || total_len > 512 {
        return Err("CDC-ECM: mo ta cau hinh khong hop le");
    }
    let mut buf = [0u8; 512];
    xhci.control_transfer(
        dev,
        USB_DIR_IN | USB_TYPE_STANDARD | USB_RECIP_DEVICE,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_CONFIG as u16) << 8,
        0,
        total_len as u16,
        &mut buf[..total_len],
    )?;

    let mut entries = [IfaceInfo {
        cfg_value: 0,
        class: 0,
        subclass: 0,
        mac_string: None,
        bulk_in: None,
        bulk_out: None,
    }; MAX_IFACE_PARSE];
    let mut count = 0usize;
    let mut current_cfg = 0u8;
    let mut cur: Option<usize> = None;

    let mut pos = 0usize;
    while pos + 2 <= buf.len() {
        let len = buf[pos] as usize;
        if len < 2 || pos + len > buf.len() {
            break;
        }
        let dtype = buf[pos + 1];
        match dtype {
            USB_DESC_CONFIG => {
                current_cfg = buf[pos + 5];
                cur = None;
            }
            USB_DESC_INTERFACE if len >= 9 && count < MAX_IFACE_PARSE => {
                entries[count] = IfaceInfo {
                    cfg_value: current_cfg,
                    class: buf[pos + 5],
                    subclass: buf[pos + 6],
                    mac_string: None,
                    bulk_in: None,
                    bulk_out: None,
                };
                cur = Some(count);
                count += 1;
            }
            USB_DESC_ENDPOINT if len >= 7 && cur.is_some() => {
                let ci = cur.unwrap();
                let addr = buf[pos + 2];
                let attr = buf[pos + 3];
                let mps = u16_at(&buf, pos + 4) & 0x07FF;
                let is_in = (addr & 0x80) != 0;
                let is_bulk = (attr & 0x03) == 2;
                if is_bulk {
                    if is_in && entries[ci].bulk_in.is_none() {
                        entries[ci].bulk_in = Some((addr, mps));
                    } else if !is_in && entries[ci].bulk_out.is_none() {
                        entries[ci].bulk_out = Some((addr, mps));
                    }
                }
            }
            USB_DESC_CS_INTERFACE => {
                let subtype = buf[pos + 2];
                if subtype == CDC_SUBTYPE_ETHERNET_NETWORKING && len >= 4 && cur.is_some() {
                    entries[cur.unwrap()].mac_string = Some(buf[pos + 3]);
                }
            }
            _ => {}
        }
        pos += len;
    }

    // Chon cau hinh chua interface CDC-ECM (class 0x02, subclass 0x06).
    let mut ecm: Option<usize> = None;
    for i in 0..count {
        if entries[i].class == USB_CLASS_CDC && entries[i].subclass == USB_CDC_SUBCLASS_ECM {
            ecm = Some(i);
            break;
        }
    }
    let Some(ci) = ecm else {
        return Err("CDC-ECM: khong tim thay interface class 0x02/sub 0x06");
    };
    let cfg_value = entries[ci].cfg_value;

    // Lay endpoint Bulk: uu tien interface CDC Data (class 0x0A) cung cau hinh,
    // sau interface ECM, cuoi cung bat ky interface trong cau hinh.
    let mut bulk_in: Option<(u8, u16)> = None;
    let mut bulk_out: Option<(u8, u16)> = None;
    for i in 0..count {
        if entries[i].cfg_value != cfg_value {
            continue;
        }
        if entries[i].class == USB_CLASS_CDC_DATA {
            bulk_in = entries[i].bulk_in;
            bulk_out = entries[i].bulk_out;
            break;
        }
    }
    if bulk_in.is_none() {
        bulk_in = entries[ci].bulk_in;
        bulk_out = entries[ci].bulk_out;
    }
    if bulk_in.is_none() {
        for i in 0..count {
            if entries[i].cfg_value != cfg_value {
                continue;
            }
            if entries[i].bulk_in.is_some() {
                bulk_in = entries[i].bulk_in;
                bulk_out = entries[i].bulk_out;
                break;
            }
        }
    }
    let Some((bi_addr, bi_mps)) = bulk_in else {
        return Err("CDC-ECM: khong tim thay endpoint Bulk IN.");
    };
    let Some((bo_addr, bo_mps)) = bulk_out else {
        return Err("CDC-ECM: khong tim thay endpoint Bulk OUT.");
    };

    // Doc MAC tu string descriptor iMACAddress (EOF functional descriptor subtype 0x0F).
    let mac = if let Some(idx) = entries[ci].mac_string {
        match read_string_mac(xhci, dev, idx) {
            Ok(m) => m,
            Err(e) => {
                crate::log_warn!("[CDC-ECM] {}", e);
                [0; 6]
            }
        }
    } else {
        crate::log_warn!("[CDC-ECM] khong tim thay chi so string iMACAddress");
        [0; 6]
    };

    Ok(EcmInfo {
        cfg_value,
        bulk_in_addr: bi_addr,
        bulk_in_max_packet: bi_mps,
        bulk_out_addr: bo_addr,
        bulk_out_max_packet: bo_mps,
        mac,
    })
}

/// Doc string descriptor chi so `index` va trich MAC (6 byte) tu chuoi hex (bo qua dau ':' '-' khoang trang).
fn read_string_mac(xhci: &mut XhciController, dev: &mut UsbDevice, index: u8) -> Result<[u8; 6], &'static str> {
    let mut hdr = [0u8; 2];
    xhci.control_transfer(
        dev,
        USB_DIR_IN | USB_TYPE_STANDARD | USB_RECIP_DEVICE,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_STRING as u16) << 8 | index as u16,
        0,
        2,
        &mut hdr,
    )?;
    let len = hdr[0] as usize;
    if len < 4 {
        return Err("CDC-ECM: string descriptor MAC qua ngan");
    }
    let mut buf = [0u8; 64];
    let n = len.min(buf.len());
    xhci.control_transfer(
        dev,
        USB_DIR_IN | USB_TYPE_STANDARD | USB_RECIP_DEVICE,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_STRING as u16) << 8 | index as u16,
        0,
        n as u16,
        &mut buf[..n],
    )?;
    let mut hex = [0u8; 16];
    let mut hex_len = 0usize;
    let mut i = 2usize;
    while i + 1 < n {
        let ch = u16::from_le_bytes([buf[i], buf[i + 1]]);
        if ch == 0 {
            break;
        }
        let c = ch as u8;
        if c.is_ascii_hexdigit() && hex_len < 16 {
            hex[hex_len] = c;
            hex_len += 1;
        }
        i += 2;
    }
    if hex_len < 12 {
        return Err("CDC-ECM: chuoi MAC khong du 12 ky tu hex");
    }
    let mut mac = [0u8; 6];
    for k in 0..6 {
        let hi = from_hex(hex[k * 2]).ok_or("CDC-ECM: ky tu MAC khong hex")?;
        let lo = from_hex(hex[k * 2 + 1]).ok_or("CDC-ECM: ky tu MAC khong hex")?;
        mac[k] = (hi << 4) | lo;
    }
    Ok(mac)
}

fn from_hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

//! Lõi USB: mô tả thiết bị, endpoint, yêu cầu điều khiển.
//! Kernel khong co alloc -> tat ca cau truc co kich thuoc co dinh.

/// Van toc USB.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
}

/// Loai lay descriptor.
pub const USB_DESC_DEVICE: u8 = 0x01;
pub const USB_DESC_CONFIG: u8 = 0x02;
pub const USB_DESC_STRING: u8 = 0x03;
pub const USB_DESC_INTERFACE: u8 = 0x04;
pub const USB_DESC_ENDPOINT: u8 = 0x05;
pub const USB_DESC_HID: u8 = 0x21;
pub const USB_DESC_REPORT: u8 = 0x22;

/// Loai yeu cau (bmRequestType truc tiep).
pub const USB_REQ_GET_STATUS: u8 = 0x00;
pub const USB_REQ_CLEAR_FEATURE: u8 = 0x01;
pub const USB_REQ_SET_FEATURE: u8 = 0x03;
pub const USB_REQ_SET_ADDRESS: u8 = 0x05;
pub const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const USB_REQ_SET_DESCRIPTOR: u8 = 0x07;
pub const USB_REQ_GET_CONFIGURATION: u8 = 0x08;
pub const USB_REQ_SET_CONFIGURATION: u8 = 0x09;
pub const USB_REQ_GET_INTERFACE: u8 = 0x0A;
pub const USB_REQ_SET_INTERFACE: u8 = 0x0B;
pub const USB_REQ_SYNCH_FRAME: u8 = 0x0C;

/// HID Class-Specific Requests.
pub const USB_HID_REQ_GET_REPORT: u8 = 0x01;
pub const USB_HID_REQ_GET_IDLE: u8 = 0x02;
pub const USB_HID_REQ_GET_PROTOCOL: u8 = 0x03;
pub const USB_HID_REQ_SET_REPORT: u8 = 0x09;
pub const USB_HID_REQ_SET_IDLE: u8 = 0x0A;
pub const USB_HID_REQ_SET_PROTOCOL: u8 = 0x0B;

pub const USB_DIR_OUT: u8 = 0x00;
pub const USB_DIR_IN: u8 = 0x80;
pub const USB_TYPE_STANDARD: u8 = 0x00 << 5;
pub const USB_TYPE_CLASS: u8 = 0x01 << 5;
pub const USB_TYPE_VENDOR: u8 = 0x02 << 5;
pub const USB_RECIP_DEVICE: u8 = 0x00;
pub const USB_RECIP_INTERFACE: u8 = 0x01;
pub const USB_RECIP_ENDPOINT: u8 = 0x02;

/// Gioi han endpoint.
pub const USB_ENDPOINT_ADDR_MASK: u8 = 0x0F;
pub const USB_ENDPOINT_DIR_MASK: u8 = 0x80;
pub const USB_ENDPOINT_XFERTYPE_MASK: u8 = 0x03;
pub const USB_ENDPOINT_XFER_CONTROL: u8 = 0;
pub const USB_ENDPOINT_XFER_ISOC: u8 = 1;
pub const USB_ENDPOINT_XFER_BULK: u8 = 2;
pub const USB_ENDPOINT_XFER_INT: u8 = 3;

/// Lop thiet bi USB.
pub const USB_CLASS_HID: u8 = 0x03;
pub const USB_CLASS_HUB: u8 = 0x09;
pub const USB_CLASS_MASS_STORAGE: u8 = 0x08;
pub const USB_SUBCLASS_BOOT_INTERFACE: u8 = 0x01;
pub const USB_SUBCLASS_SCSI: u8 = 0x06;
pub const USB_PROTOCOL_KEYBOARD: u8 = 0x01;
pub const USB_PROTOCOL_MOUSE: u8 = 0x02;
pub const USB_PROTOCOL_BOT: u8 = 0x50;

/// So luong thiet bi toi da duoc theo doi cung luc.
pub const MAX_DEVICES: usize = 16;
/// So luong interface toi da tren mot thiet bi.
pub const MAX_INTERFACES: usize = 4;
/// So luong endpoint toi da tren mot interface.
pub const MAX_ENDPOINTS: usize = 4;

/// Endpoint USB.
#[derive(Clone, Copy, Debug)]
pub struct UsbEndpoint {
    pub addr: u8,         // dia chi endpoint (bit 7 = IN)
    pub attr: u8,         // loai chuyen tien
    pub max_packet: u16,  // kich thuoc toi da
    pub interval: u8,     // khoang lay mau (ms) cho interrupt/isoc
}

/// Interface USB.
#[derive(Clone, Copy, Debug)]
pub struct UsbInterface {
    pub number: u8,       // bInterfaceNumber
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: [UsbEndpoint; MAX_ENDPOINTS],
    pub endpoint_count: usize,
}

/// Thiet bi USB duoc danh so va theo doi.
#[derive(Clone, Copy, Debug)]
pub struct UsbDevice {
    pub address: u8,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub speed: UsbSpeed,
    pub configured: bool,
    pub ep0_max_packet: u8,
    pub interfaces: [UsbInterface; MAX_INTERFACES],
    pub interface_count: usize,
}

impl UsbDevice {
    pub fn empty() -> Self {
        Self {
            address: 0,
            bus: 0,
            slot: 0,
            function: 0,
            vendor_id: 0,
            product_id: 0,
            speed: UsbSpeed::Full,
            configured: false,
            ep0_max_packet: 8,
            interfaces: [UsbInterface::empty(); MAX_INTERFACES],
            interface_count: 0,
        }
    }

    /// Tim interface HID dau tien (neu co).
    pub fn hid_interface(&self) -> Option<usize> {
        for i in 0..self.interface_count {
            let itf = self.interfaces[i];
            if itf.class == USB_CLASS_HID {
                return Some(i);
            }
        }
        None
    }

    /// Tim endpoint interrupt IN cua mot interface.
    pub fn interrupt_in_endpoint(&self, iface: usize) -> Option<UsbEndpoint> {
        if iface >= self.interface_count {
            return None;
        }
        let itf = self.interfaces[iface];
        for i in 0..itf.endpoint_count {
            let ep = itf.endpoints[i];
            if (ep.addr & USB_ENDPOINT_DIR_MASK) == USB_DIR_IN
                && (ep.attr & USB_ENDPOINT_XFERTYPE_MASK) == USB_ENDPOINT_XFER_INT
            {
                return Some(ep);
            }
        }
        None
    }
}

impl UsbInterface {
    pub fn empty() -> Self {
        Self {
            number: 0,
            class: 0,
            subclass: 0,
            protocol: 0,
            endpoints: [UsbEndpoint::empty(); MAX_ENDPOINTS],
            endpoint_count: 0,
        }
    }
}

impl UsbEndpoint {
    pub fn empty() -> Self {
        Self {
            addr: 0,
            attr: 0,
            max_packet: 8,
            interval: 0,
        }
    }
}

/// Bang thiet bi duoc quan ly boi USB stack.
static mut DEVICES: [Option<UsbDevice>; MAX_DEVICES] = [None; MAX_DEVICES];
static mut DEVICE_COUNT: usize = 0;

pub fn devices() -> &'static mut [Option<UsbDevice>; MAX_DEVICES] {
    unsafe { &mut DEVICES }
}

pub fn device_count() -> usize {
    unsafe { DEVICE_COUNT }
}

pub fn add_device(dev: UsbDevice) -> Option<usize> {
    unsafe {
        if DEVICE_COUNT >= MAX_DEVICES {
            return None;
        }
        let idx = DEVICE_COUNT;
        DEVICES[idx] = Some(dev);
        DEVICE_COUNT += 1;
        Some(idx)
    }
}

pub fn find_device_by_address(address: u8) -> Option<usize> {
    unsafe {
        for i in 0..DEVICE_COUNT {
            if let Some(d) = DEVICES[i] {
                if d.address == address {
                    return Some(i);
                }
            }
        }
        None
    }
}

/// Tra cuu bo gia tri 16-bit little-endian o vi tri offset trong moc descriptor.
pub fn u16_at(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

/// Tra cuu bo gia tri 32-bit little-endian o vi tri offset.
pub fn u32_at(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]])
}

/// Tat ca nhom chuc nang cua mot dieu khien USB (xHCI/EHCI/UHCI).
/// Duoc trien khai boi tung driver controller.
pub trait UsbController: Sized {
    /// Ten hien thi (vd: "xHCI #0").
    fn name(&self) -> &str;
    /// Khoi tao controller (reset, cap lenh, su kien, ...).
    fn init(&mut self) -> Result<(), &'static str>;
    /// Kiem tra mot cong co thiet bi moi coc chua.
    /// Tra ve (co_thiet_bi, toc_do) neu phat hien.
    fn poll_port(&mut self, port: u8) -> Result<Option<UsbSpeed>, &'static str>;
    /// Reset cong (port reset), tra ve toc do sau reset.
    fn reset_port(&mut self, port: u8) -> Result<UsbSpeed, &'static str>;
    /// Gui yeu cau dieu khien (control transfer) qua endpoint 0.
    fn control_transfer(
        &mut self,
        dev: &mut UsbDevice,
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
        data: &mut [u8],
    ) -> Result<usize, &'static str>;
    /// Doc du lieu tu endpoint interrupt IN (polling, khong block).
    fn poll_interrupt_in(
        &mut self,
        dev: &mut UsbDevice,
        ep: &UsbEndpoint,
        data: &mut [u8],
    ) -> Result<usize, &'static str>;
    /// Gui/nhan du lieu qua endpoint Bulk (dung cho USB Mass Storage BOT).
    /// `is_in` = true doc tu thiet bi, false gui den thiet bi.
    fn bulk_transfer(
        &mut self,
        _dev: &mut UsbDevice,
        _ep_addr: u8,
        _data: &mut [u8],
        _is_in: bool,
    ) -> Result<usize, &'static str> {
        Err("USB: bulk transfer khong duoc ho tro boi dieu khien nay.")
    }
    /// Quet cong USB len cham / cam nong (non-blocking, dinh ky).
    fn poll_hotplug(&mut self) {}
}

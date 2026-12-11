//! USB HID (Human Interface Device): bàn phím + chuột (hỗ trợ cả Boot Protocol & Report Protocol).
//! Xây trên `usb::UsbController`, trả về `InputEvent` cùng kiểu mà PS/2 dùng,
//! để vòng lặp GUI (`main.rs`) dùng chung cho cả PS/2 và USB.

use crate::ps2::{InputEvent, KeyEvent};
use crate::usb::{
    self, UsbController, USB_DESC_REPORT, USB_DIR_IN, USB_HID_REQ_SET_IDLE,
    USB_HID_REQ_SET_PROTOCOL, USB_RECIP_INTERFACE, USB_REQ_GET_DESCRIPTOR, USB_TYPE_CLASS,
};

const REPORT_DESC_MAX: usize = 512;
const MAX_HID_REPORT_BYTES: usize = 32;

/// Mô tả bố cục bit của báo cáo chuột HID (hỗ trợ Boot 3/4 byte lẫn Report Protocol có Report ID, 12/16-bit X/Y).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseReportLayout {
    pub report_id: Option<u8>,
    pub buttons_bit: u16,
    pub buttons_len: u8,
    pub x_bit: u16,
    pub x_len: u8,
    pub y_bit: u16,
    pub y_len: u8,
    pub wheel_bit: u16,
    pub wheel_len: u8,
}

impl MouseReportLayout {
    pub const fn boot_default() -> Self {
        Self {
            report_id: None,
            buttons_bit: 0,
            buttons_len: 8,
            x_bit: 8,
            x_len: 8,
            y_bit: 16,
            y_len: 8,
            wheel_bit: 24,
            wheel_len: 8,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HidKeyboard {
    pub dev_idx: usize,
    pub iface_index: usize,
    pub ep: Option<crate::usb::UsbEndpoint>,
    pub report_id: Option<u8>,
    pub modifier_byte: u8,
    pub keys_byte: u8,
    pub modifier: u8,
    pub keys: [u8; 6],
    pub shift: bool,
    pub rescue_fired: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct HidMouse {
    pub dev_idx: usize,
    pub iface_index: usize,
    pub ep: Option<crate::usb::UsbEndpoint>,
    pub layout: MouseReportLayout,
    pub x: usize,
    pub y: usize,
    pub buttons: u8,
}

#[derive(Clone, Copy)]
struct SharedReportCache {
    valid: bool,
    dev_idx: usize,
    ep_addr: u8,
    len: usize,
    data: [u8; MAX_HID_REPORT_BYTES],
}

impl SharedReportCache {
    const fn empty() -> Self {
        Self {
            valid: false,
            dev_idx: 0,
            ep_addr: 0,
            len: 0,
            data: [0; MAX_HID_REPORT_BYTES],
        }
    }
}

pub struct HidState {
    pub keyboards: [Option<HidKeyboard>; 4],
    pub keyboard_count: usize,
    pub mice: [Option<HidMouse>; 4],
    pub mouse_count: usize,
    pub screen_w: usize,
    pub screen_h: usize,
    hotplug_div: u8,
    shared_cache: SharedReportCache,
}

impl HidState {
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        Self {
            keyboards: [None; 4],
            keyboard_count: 0,
            mice: [None; 4],
            mouse_count: 0,
            screen_w,
            screen_h,
            hotplug_div: 0,
            shared_cache: SharedReportCache::empty(),
        }
    }
}

static mut HID: HidState = HidState {
    keyboards: [None; 4],
    keyboard_count: 0,
    mice: [None; 4],
    mouse_count: 0,
    screen_w: 0,
    screen_h: 0,
    hotplug_div: 0,
    shared_cache: SharedReportCache::empty(),
};

pub fn hid_state() -> &'static mut HidState {
    unsafe { &mut HID }
}

/// Lấy HID Report Descriptor qua control transfer (Get_Descriptor, Report).
unsafe fn get_report_descriptor<C: UsbController>(
    controller: &mut C,
    dev: &mut crate::usb::UsbDevice,
    iface_index: usize,
    buf: &mut [u8],
) -> Result<usize, &'static str> {
    if iface_index >= dev.interface_count {
        return Err("HID: interface index vuot gioi han.");
    }
    let w_index = dev.interfaces[iface_index].number as u16;
    let w_length = buf.len() as u16;
    let bm_request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    controller.control_transfer(
        dev,
        bm_request_type,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_REPORT as u16) << 8,
        w_index,
        w_length,
        buf,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedReportInfo {
    has_keyboard: bool,
    kb_report_id: Option<u8>,
    has_mouse: bool,
    mouse_layout: MouseReportLayout,
}

/// Phân tích chuẩn USB HID Short/Long Items (HID 1.11 Section 6.2.2).
fn parse_hid_report_descriptor(desc: &[u8]) -> ParsedReportInfo {
    let mut info = ParsedReportInfo {
        has_keyboard: false,
        kb_report_id: None,
        has_mouse: false,
        mouse_layout: MouseReportLayout::boot_default(),
    };

    let mut usage_page: u32 = 0;
    let mut report_size: u32 = 0;
    let mut report_count: u32 = 0;
    let mut current_report_id: u8 = 0;
    let mut any_report_id = false;
    let mut bit_offsets = [0u32; 256];

    let mut usages = [0u32; 32];
    let mut usage_count = 0usize;
    let mut usage_min: Option<u32> = None;
    let mut usage_max: Option<u32> = None;

    let mut app_is_mouse = false;
    let mut app_is_keyboard = false;
    let mut x_found = false;
    let mut y_found = false;
    let mut buttons_found = false;
    let mut wheel_found = false;

    let mut i = 0usize;
    while i < desc.len() {
        let b0 = desc[i];
        if b0 == 0xFE {
            // Long item: [0xFE, bDataSize, bLongItemTag, data...]
            if i + 2 >= desc.len() {
                break;
            }
            let dlen = desc[i + 1] as usize;
            i += 3 + dlen;
            continue;
        }

        let data_len = match b0 & 0x03 {
            0 => 0usize,
            1 => 1usize,
            2 => 2usize,
            _ => 4usize,
        };
        if i + 1 + data_len > desc.len() {
            break;
        }

        let uval = match data_len {
            0 => 0u32,
            1 => desc[i + 1] as u32,
            2 => u16::from_le_bytes([desc[i + 1], desc[i + 2]]) as u32,
            4 => u32::from_le_bytes([desc[i + 1], desc[i + 2], desc[i + 3], desc[i + 4]]),
            _ => 0,
        };

        let item_type = (b0 >> 2) & 0x03;
        let tag = b0 & 0xFC;

        match item_type {
            1 => {
                // Global items
                match tag {
                    0x04 => usage_page = uval,
                    0x74 => report_size = uval,
                    0x94 => report_count = uval,
                    0x84 => {
                        current_report_id = (uval & 0xFF) as u8;
                        if current_report_id != 0 {
                            any_report_id = true;
                        }
                    }
                    _ => {}
                }
            }
            2 => {
                // Local items
                match tag {
                    0x08 => {
                        let full_usage = if data_len == 4 {
                            uval
                        } else {
                            (usage_page << 16) | (uval & 0xFFFF)
                        };
                        if usage_count < usages.len() {
                            usages[usage_count] = full_usage;
                            usage_count += 1;
                        }
                    }
                    0x18 => {
                        usage_min = Some(if data_len == 4 {
                            uval
                        } else {
                            (usage_page << 16) | (uval & 0xFFFF)
                        });
                    }
                    0x28 => {
                        usage_max = Some(if data_len == 4 {
                            uval
                        } else {
                            (usage_page << 16) | (uval & 0xFFFF)
                        });
                    }
                    _ => {}
                }
            }
            0 => {
                // Main items
                match tag {
                    0xA0 => {
                        // Collection
                        if uval == 0x01 {
                            // Application Collection
                            let first_u = if usage_count > 0 {
                                usages[0]
                            } else {
                                usage_min.unwrap_or(0)
                            };
                            let up = (first_u >> 16) & 0xFFFF;
                            let uid = first_u & 0xFFFF;
                            app_is_mouse = up == 0x01 && matches!(uid, 0x01 | 0x02);
                            app_is_keyboard = up == 0x01 && matches!(uid, 0x06 | 0x07);
                            if app_is_keyboard {
                                info.has_keyboard = true;
                            }
                            if app_is_mouse {
                                info.has_mouse = true;
                            }
                        }
                        usage_count = 0;
                        usage_min = None;
                        usage_max = None;
                    }
                    0xC0 => {
                        // End Collection
                        usage_count = 0;
                        usage_min = None;
                        usage_max = None;
                    }
                    0x80 => {
                        // Input item
                        let is_const = (uval & 0x01) != 0;
                        let bit_pos = &mut bit_offsets[current_report_id as usize];
                        let total_bits = report_size.saturating_mul(report_count);

                        if !is_const && report_size > 0 && report_count > 0 {
                            if app_is_keyboard && info.kb_report_id.is_none() && any_report_id {
                                info.kb_report_id = Some(current_report_id);
                            }

                            // Kiểm tra Button page (0x0009)
                            let mut has_btn_usage = usage_page == 0x09;
                            for k in 0..usage_count {
                                if (usages[k] >> 16) == 0x09 {
                                    has_btn_usage = true;
                                }
                            }
                            if let Some(umin) = usage_min {
                                if (umin >> 16) == 0x09 {
                                    has_btn_usage = true;
                                }
                            }

                            if has_btn_usage && !buttons_found {
                                buttons_found = true;
                                info.has_mouse = true;
                                if any_report_id {
                                    info.mouse_layout.report_id = Some(current_report_id);
                                }
                                info.mouse_layout.buttons_bit = *bit_pos as u16;
                                info.mouse_layout.buttons_len = (total_bits.min(8)) as u8;
                            } else {
                                for idx in 0..report_count {
                                    let u = if (idx as usize) < usage_count {
                                        usages[idx as usize]
                                    } else if usage_count > 0 {
                                        usages[usage_count - 1]
                                    } else if let (Some(umin), Some(umax)) = (usage_min, usage_max) {
                                        umin.saturating_add(idx).min(umax)
                                    } else {
                                        0
                                    };
                                    let up = (u >> 16) & 0xFFFF;
                                    let uid = u & 0xFFFF;
                                    let field_bit = *bit_pos + idx * report_size;

                                    if up == 0x01 && uid == 0x30 && !x_found {
                                        x_found = true;
                                        info.has_mouse = true;
                                        if any_report_id {
                                            info.mouse_layout.report_id = Some(current_report_id);
                                        }
                                        info.mouse_layout.x_bit = field_bit as u16;
                                        info.mouse_layout.x_len = (report_size.min(16)) as u8;
                                    } else if up == 0x01 && uid == 0x31 && !y_found {
                                        y_found = true;
                                        info.has_mouse = true;
                                        if any_report_id {
                                            info.mouse_layout.report_id = Some(current_report_id);
                                        }
                                        info.mouse_layout.y_bit = field_bit as u16;
                                        info.mouse_layout.y_len = (report_size.min(16)) as u8;
                                    } else if up == 0x01 && uid == 0x38 && !wheel_found {
                                        wheel_found = true;
                                        info.mouse_layout.wheel_bit = field_bit as u16;
                                        info.mouse_layout.wheel_len = (report_size.min(16)) as u8;
                                    }
                                }
                            }
                        }

                        *bit_pos = bit_pos.saturating_add(total_bits);
                        usage_count = 0;
                        usage_min = None;
                        usage_max = None;
                    }
                    0x90 | 0xB0 => {
                        // Output / Feature items: reset local usages
                        usage_count = 0;
                        usage_min = None;
                        usage_max = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }

        i += 1 + data_len;
    }

    if !wheel_found {
        info.mouse_layout.wheel_len = 0;
    }
    info
}

fn extract_unsigned_bits(buf: &[u8], bit_offset: usize, bit_len: usize) -> u32 {
    if bit_len == 0 || bit_len > 24 {
        return 0;
    }
    let mut val = 0u32;
    for b in 0..bit_len {
        let abs_bit = bit_offset + b;
        let byte_idx = abs_bit / 8;
        let bit_idx = abs_bit % 8;
        if byte_idx >= buf.len() {
            break;
        }
        if (buf[byte_idx] & (1 << bit_idx)) != 0 {
            val |= 1 << b;
        }
    }
    val
}

fn extract_signed_bits(buf: &[u8], bit_offset: usize, bit_len: usize) -> i32 {
    if bit_len == 0 || bit_len > 24 {
        return 0;
    }
    let raw = extract_unsigned_bits(buf, bit_offset, bit_len);
    let sign_bit = 1u32 << (bit_len - 1);
    if (raw & sign_bit) != 0 {
        let mask = !0u32 << bit_len;
        (raw | mask) as i32
    } else {
        raw as i32
    }
}

/// Nhận diện giao diện HID (hỗ trợ cả Boot Interface `subclass = 1` lẫn Report Interface `subclass = 0`).
/// Trả về `0x01` (keyboard), `0x02` (mouse), hoặc `0x03` (composite keyboard + mouse trên cùng endpoint).
pub fn classify_hid_interface<C: UsbController>(
    controller: &mut C,
    dev: &mut crate::usb::UsbDevice,
    iface_index: usize,
) -> Option<u8> {
    if iface_index >= dev.interface_count {
        return None;
    }
    let itf = dev.interfaces[iface_index];
    if itf.class != usb::USB_CLASS_HID {
        return None;
    }
    let w_index = itf.number as u16;
    let bm_out_if = USB_TYPE_CLASS | USB_RECIP_INTERFACE;

    // 1. Với Boot Interface (subclass == 1), đặt SET_PROTOCOL(0 = Boot Protocol) và SET_IDLE(0).
    if itf.subclass == usb::USB_SUBCLASS_BOOT_INTERFACE {
        unsafe {
            let _ = controller.control_transfer(
                dev,
                bm_out_if,
                USB_HID_REQ_SET_PROTOCOL,
                0, // Boot Protocol
                w_index,
                0,
                &mut [],
            );
            let _ = controller.control_transfer(
                dev,
                bm_out_if,
                USB_HID_REQ_SET_IDLE,
                0,
                w_index,
                0,
                &mut [],
            );
        }
        if itf.protocol == usb::USB_PROTOCOL_KEYBOARD {
            return Some(0x01);
        }
        if itf.protocol == usb::USB_PROTOCOL_MOUSE {
            return Some(0x02);
        }
    } else {
        unsafe {
            let _ = controller.control_transfer(
                dev,
                bm_out_if,
                USB_HID_REQ_SET_IDLE,
                0,
                w_index,
                0,
                &mut [],
            );
        }
    }

    // 2. Đọc & phân tích HID Report Descriptor (bắt buộc cho subclass == 0, fallback cho subclass == 1, protocol == 0)
    let mut buf = [0u8; REPORT_DESC_MAX];
    let len = unsafe { get_report_descriptor(controller, dev, iface_index, &mut buf).ok()? };
    if len < 4 {
        return None;
    }
    let info = parse_hid_report_descriptor(&buf[..len]);
    match (info.has_keyboard, info.has_mouse) {
        (true, true) => Some(0x03),
        (true, false) => Some(0x01),
        (false, true) => Some(0x02),
        (false, false) => None,
    }
}

/// Đăng ký một interface HID cụ thể (hỗ trợ thiết bị composite có nhiều interface HID).
pub fn register_interface<C: UsbController>(
    controller: &mut C,
    state: &mut HidState,
    dev_idx: usize,
    dev: &mut crate::usb::UsbDevice,
    iface_index: usize,
    protocol: u8,
) -> Result<(), &'static str> {
    if iface_index >= dev.interface_count {
        return Err("HID: interface index khong hop le.");
    }
    let itf = dev.interfaces[iface_index];
    let ep = dev
        .interrupt_in_endpoint(iface_index)
        .ok_or("HID: khong tim thay endpoint interrupt IN")?;

    let mut parsed_info: Option<ParsedReportInfo> = None;
    if itf.subclass != usb::USB_SUBCLASS_BOOT_INTERFACE || protocol == 0x03 {
        let mut buf = [0u8; REPORT_DESC_MAX];
        if let Ok(len) = unsafe { get_report_descriptor(controller, dev, iface_index, &mut buf) } {
            if len >= 4 {
                parsed_info = Some(parse_hid_report_descriptor(&buf[..len]));
            }
        }
    }

    let want_kb = protocol == 0x01 || protocol == 0x03;
    let want_mouse = protocol == 0x02 || protocol == 0x03;

    if want_kb {
        if state.keyboard_count >= state.keyboards.len() {
            return Err("HID: qua nhieu ban phim.");
        }
        let kb_rid = parsed_info.and_then(|p| p.kb_report_id);
        let offset = usize::from(kb_rid.is_some()) as u8;
        state.keyboards[state.keyboard_count] = Some(HidKeyboard {
            dev_idx,
            iface_index,
            ep: Some(ep),
            report_id: kb_rid,
            modifier_byte: offset,
            keys_byte: offset + 2,
            modifier: 0,
            keys: [0; 6],
            shift: false,
            rescue_fired: false,
        });
        state.keyboard_count += 1;
    }

    if want_mouse {
        if state.mouse_count >= state.mice.len() {
            return Err("HID: qua nhieu chuot.");
        }
        let layout = parsed_info
            .map(|p| p.mouse_layout)
            .unwrap_or_else(MouseReportLayout::boot_default);
        state.mice[state.mouse_count] = Some(HidMouse {
            dev_idx,
            iface_index,
            ep: Some(ep),
            layout,
            x: state.screen_w / 2,
            y: state.screen_h / 2,
            buttons: 0,
        });
        state.mouse_count += 1;
    }

    if !want_kb && !want_mouse {
        return Err("HID: protocol khong ho tro.");
    }
    Ok(())
}

/// Giữ tương thích API cũ: đăng ký interface HID phù hợp với `protocol`.
pub fn register_device(
    state: &mut HidState,
    dev_idx: usize,
    dev: &crate::usb::UsbDevice,
    protocol: u8,
) -> Result<(), &'static str> {
    let mut chosen_iface = None;
    for i in 0..dev.interface_count {
        let itf = dev.interfaces[i];
        if itf.class == usb::USB_CLASS_HID && itf.protocol == protocol {
            chosen_iface = Some(i);
            break;
        }
    }
    let iface = chosen_iface
        .or_else(|| dev.hid_interface())
        .ok_or("HID: khong tim thay interface HID")?;
    let ep = dev
        .interrupt_in_endpoint(iface)
        .ok_or("HID: khong tim thay endpoint interrupt IN")?;

    match protocol {
        0x01 => {
            if state.keyboard_count >= state.keyboards.len() {
                return Err("HID: qua nhieu ban phim.");
            }
            state.keyboards[state.keyboard_count] = Some(HidKeyboard {
                dev_idx,
                iface_index: iface,
                ep: Some(ep),
                report_id: None,
                modifier_byte: 0,
                keys_byte: 2,
                modifier: 0,
                keys: [0; 6],
                shift: false,
                rescue_fired: false,
            });
            state.keyboard_count += 1;
        }
        0x02 => {
            if state.mouse_count >= state.mice.len() {
                return Err("HID: qua nhieu chuot.");
            }
            state.mice[state.mouse_count] = Some(HidMouse {
                dev_idx,
                iface_index: iface,
                ep: Some(ep),
                layout: MouseReportLayout::boot_default(),
                x: state.screen_w / 2,
                y: state.screen_h / 2,
                buttons: 0,
            });
            state.mouse_count += 1;
        }
        _ => return Err("HID: protocol khong ho tro."),
    }
    Ok(())
}

/// Ánh xạ chuẩn USB HID Usage Page 0x07 (Keyboard/Keypad) sang KeyEvent.
pub fn hid_usage_to_key(usage: u8, modifier: u8) -> Option<InputEvent> {
    let ctrl = (modifier & 0x11) != 0;  // Left Ctrl (bit 0) | Right Ctrl (bit 4)
    let shift = (modifier & 0x22) != 0; // Left Shift (bit 1) | Right Shift (bit 5)
    let alt = (modifier & 0x44) != 0;   // Left Alt (bit 2) | Right Alt (bit 6)

    if alt && usage == 0x2B {
        return Some(InputEvent::Key(KeyEvent::AltTab));
    }
    if alt && usage == 0x3D {
        return Some(InputEvent::Key(KeyEvent::AltF4));
    }

    match usage {
        0x28 | 0x58 => return Some(InputEvent::Key(KeyEvent::Enter)),
        0x29 => return Some(InputEvent::Key(KeyEvent::Esc)),
        0x2A => return Some(InputEvent::Key(KeyEvent::Backspace)),
        0x43 | 0xE3 | 0xE7 => return Some(InputEvent::Key(KeyEvent::SystemMenu)),
        0x4A => {
            return Some(InputEvent::Key(if ctrl {
                KeyEvent::CtrlHome
            } else {
                KeyEvent::Home
            }))
        }
        0x4B => return Some(InputEvent::Key(KeyEvent::PageUp)),
        0x4C | 0x63 => return Some(InputEvent::Key(KeyEvent::Delete)),
        0x4D => {
            return Some(InputEvent::Key(if ctrl {
                KeyEvent::CtrlEnd
            } else {
                KeyEvent::End
            }))
        }
        0x4E => return Some(InputEvent::Key(KeyEvent::PageDown)),
        0x4F => return Some(InputEvent::Key(KeyEvent::Right)),
        0x50 => return Some(InputEvent::Key(KeyEvent::Left)),
        0x51 => return Some(InputEvent::Key(KeyEvent::Down)),
        0x52 => return Some(InputEvent::Key(KeyEvent::Up)),
        _ => {}
    }

    let c = match usage {
        0x04..=0x1D => {
            let base = (b'a' + (usage - 0x04)) as char;
            if ctrl {
                return Some(InputEvent::Key(KeyEvent::Ctrl(base)));
            }
            if shift {
                base.to_ascii_uppercase()
            } else {
                base
            }
        }
        0x1E => if shift { '!' } else { '1' },
        0x1F => if shift { '@' } else { '2' },
        0x20 => if shift { '#' } else { '3' },
        0x21 => if shift { '$' } else { '4' },
        0x22 => if shift { '%' } else { '5' },
        0x23 => if shift { '^' } else { '6' },
        0x24 => if shift { '&' } else { '7' },
        0x25 => if shift { '*' } else { '8' },
        0x26 => if shift { '(' } else { '9' },
        0x27 => if shift { ')' } else { '0' },
        0x2B => '\t',
        0x2C => ' ',
        0x2D => if shift { '_' } else { '-' },
        0x2E => if shift { '+' } else { '=' },
        0x2F => if shift { '{' } else { '[' },
        0x30 => if shift { '}' } else { ']' },
        0x31 | 0x32 => if shift { '|' } else { '\\' },
        0x33 => if shift { ':' } else { ';' },
        0x34 => if shift { '"' } else { '\'' },
        0x35 => if shift { '~' } else { '`' },
        0x36 => if shift { '<' } else { ',' },
        0x37 => if shift { '>' } else { '.' },
        0x38 => if shift { '?' } else { '/' },
        0x54 => '/',
        0x55 => '*',
        0x56 => '-',
        0x57 => '+',
        0x59 => '1',
        0x5A => '2',
        0x5B => '3',
        0x5C => '4',
        0x5D => '5',
        0x5E => '6',
        0x5F => '7',
        0x60 => '8',
        0x61 => '9',
        0x62 => '0',
        _ => return None,
    };
    Some(InputEvent::Key(KeyEvent::Char(c)))
}

unsafe fn read_endpoint_report<C: UsbController>(
    controller: &mut C,
    cache: &mut SharedReportCache,
    dev_idx: usize,
    dev: &mut crate::usb::UsbDevice,
    ep: &crate::usb::UsbEndpoint,
    out: &mut [u8; MAX_HID_REPORT_BYTES],
) -> Option<usize> {
    if cache.valid && cache.dev_idx == dev_idx && cache.ep_addr == ep.addr {
        cache.valid = false;
        let n = cache.len.min(MAX_HID_REPORT_BYTES);
        out[..n].copy_from_slice(&cache.data[..n]);
        return Some(n);
    }
    match controller.poll_interrupt_in(dev, ep, out) {
        Ok(n) if n > 0 => Some(n.min(MAX_HID_REPORT_BYTES)),
        _ => None,
    }
}

/// Poll tất cả thiết bị HID đã đăng ký, trả về một `InputEvent` nếu có.
pub unsafe fn poll_hid<C: UsbController>(controller: &mut C) -> Option<InputEvent> {
    let state = hid_state();

    // Quét định kỳ cổng USB lên chậm hoặc cắm nóng (~mỗi 64 vòng lặp GUI).
    state.hotplug_div = state.hotplug_div.wrapping_add(1);
    if (state.hotplug_div & 0x3F) == 0 {
        controller.poll_hotplug();
    }

    let devices = usb::devices();

    // 1. Bàn phím USB HID
    for i in 0..state.keyboard_count {
        let Some(kb) = &mut state.keyboards[i] else { continue };
        let Some(ep) = kb.ep else { continue };
        let dev = match devices[kb.dev_idx] {
            Some(ref mut d) => d,
            None => continue,
        };
        let mut buf = [0u8; MAX_HID_REPORT_BYTES];
        let Some(n) = read_endpoint_report(
            controller,
            &mut state.shared_cache,
            kb.dev_idx,
            dev,
            &ep,
            &mut buf,
        ) else {
            continue;
        };

        if let Some(expected_rid) = kb.report_id {
            if buf[0] != expected_rid {
                // Lưu lại gói cho thiết bị khác dùng chung endpoint (ví dụ chuột không dây)
                state.shared_cache.valid = true;
                state.shared_cache.dev_idx = kb.dev_idx;
                state.shared_cache.ep_addr = ep.addr;
                state.shared_cache.len = n;
                state.shared_cache.data[..n].copy_from_slice(&buf[..n]);
                continue;
            }
        }

        let mod_off = kb.modifier_byte as usize;
        let keys_off = kb.keys_byte as usize;
        if n <= keys_off {
            continue;
        }
        if buf[keys_off] == 0x01 && n > keys_off + 1 && buf[keys_off + 1] == 0x01 {
            continue;
        }
        let modifier = buf[mod_off];
        let ctrl = (modifier & 0x11) != 0;
        let alt = (modifier & 0x44) != 0;
        let left_shift = (modifier & 0x02) != 0;
        if !ctrl || !alt || !left_shift {
            kb.rescue_fired = false;
        }

        let prev_keys = kb.keys;
        let prev_mod = kb.modifier;
        kb.shift = (modifier & 0x22) != 0;
        kb.modifier = modifier;
        kb.keys = [0; 6];
        let copy_len = (n - keys_off).min(6);
        kb.keys[..copy_len].copy_from_slice(&buf[keys_off..keys_off + copy_len]);

        if ctrl && alt && left_shift && !kb.rescue_fired && modifier != prev_mod {
            kb.rescue_fired = true;
            return Some(InputEvent::Key(KeyEvent::SystemMenuRescue));
        }

        for &k in &buf[keys_off..keys_off + copy_len] {
            if k >= 0x04 && !prev_keys.contains(&k) {
                if let Some(ev) = hid_usage_to_key(k, modifier) {
                    return Some(ev);
                }
            }
        }
    }

    // 2. Chuột USB HID (Boot Protocol & Report Protocol)
    for i in 0..state.mouse_count {
        let Some(m) = &mut state.mice[i] else { continue };
        let Some(ep) = m.ep else { continue };
        let dev = match devices[m.dev_idx] {
            Some(ref mut d) => d,
            None => continue,
        };
        let mut buf = [0u8; MAX_HID_REPORT_BYTES];
        let Some(n) = read_endpoint_report(
            controller,
            &mut state.shared_cache,
            m.dev_idx,
            dev,
            &ep,
            &mut buf,
        ) else {
            continue;
        };

        let payload: &[u8] = if let Some(expected_rid) = m.layout.report_id {
            if buf[0] != expected_rid {
                state.shared_cache.valid = true;
                state.shared_cache.dev_idx = m.dev_idx;
                state.shared_cache.ep_addr = ep.addr;
                state.shared_cache.len = n;
                state.shared_cache.data[..n].copy_from_slice(&buf[..n]);
                continue;
            }
            &buf[1..n]
        } else {
            &buf[..n]
        };

        if payload.len() < 3 {
            continue;
        }

        let buttons = extract_unsigned_bits(
            payload,
            m.layout.buttons_bit as usize,
            m.layout.buttons_len as usize,
        ) as u8;
        let dx = extract_signed_bits(
            payload,
            m.layout.x_bit as usize,
            m.layout.x_len as usize,
        )
        .clamp(-127, 127) as i16;
        let dy = extract_signed_bits(
            payload,
            m.layout.y_bit as usize,
            m.layout.y_len as usize,
        )
        .clamp(-127, 127) as i16;
        let wheel = if m.layout.wheel_len > 0 {
            extract_signed_bits(
                payload,
                m.layout.wheel_bit as usize,
                m.layout.wheel_len as usize,
            )
            .clamp(-127, 127) as i8
        } else {
            0
        };

        let prev_buttons = m.buttons;
        if buttons == prev_buttons && dx == 0 && dy == 0 && wheel == 0 {
            continue;
        }
        m.buttons = buttons;

        let max_x = state.screen_w.saturating_sub(1) as i32;
        let max_y = state.screen_h.saturating_sub(1) as i32;
        if dx != 0 || dy != 0 {
            let scale_x = if dx.abs() <= 2 { 2 } else { 3 };
            let scale_y = if dy.abs() <= 2 { 2 } else { 3 };
            m.x = (m.x as i32 + (dx as i32) * scale_x).clamp(0, max_x) as usize;
            // Chuẩn HID Mouse: dy > 0 là kéo xuống dưới (cùng chiều tọa độ Y màn hình)
            m.y = (m.y as i32 + (dy as i32) * scale_y).clamp(0, max_y) as usize;
        }

        let left_now = (buttons & 0x01) != 0;
        let left_was = (prev_buttons & 0x01) != 0;
        let right_now = (buttons & 0x02) != 0;
        let right_was = (prev_buttons & 0x02) != 0;

        if left_now && !left_was {
            return Some(InputEvent::MouseLeftClick(m.x, m.y));
        }
        if right_now && !right_was {
            return Some(InputEvent::MouseRightClick(m.x, m.y));
        }
        if !left_now && left_was {
            return Some(InputEvent::MouseLeftUp(m.x, m.y));
        }
        if wheel != 0 {
            return Some(InputEvent::MouseWheel(m.x, m.y, wheel));
        }
        if dx != 0 || dy != 0 {
            return Some(InputEvent::MouseMove(m.x, m.y));
        }
    }

    None
}

pub fn set_screen_size(w: usize, h: usize) {
    let state = hid_state();
    state.screen_w = w;
    state.screen_h = h;
    for m in state.mice.iter_mut().flatten() {
        m.x = m.x.min(state.screen_w.saturating_sub(1));
        m.y = m.y.min(state.screen_h.saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_usage_maps_arrows_punctuation_and_modifiers() {
        assert_eq!(hid_usage_to_key(0x4F, 0), Some(InputEvent::Key(KeyEvent::Right)));
        assert_eq!(hid_usage_to_key(0x50, 0), Some(InputEvent::Key(KeyEvent::Left)));
        assert_eq!(hid_usage_to_key(0x51, 0), Some(InputEvent::Key(KeyEvent::Down)));
        assert_eq!(hid_usage_to_key(0x52, 0), Some(InputEvent::Key(KeyEvent::Up)));
        assert_eq!(hid_usage_to_key(0x04, 0), Some(InputEvent::Key(KeyEvent::Char('a'))));
        assert_eq!(hid_usage_to_key(0x04, 0x02), Some(InputEvent::Key(KeyEvent::Char('A'))));
        assert_eq!(hid_usage_to_key(0x04, 0x01), Some(InputEvent::Key(KeyEvent::Ctrl('a'))));
        assert_eq!(hid_usage_to_key(0x1F, 0x20), Some(InputEvent::Key(KeyEvent::Char('@'))));
        assert_eq!(hid_usage_to_key(0x2D, 0), Some(InputEvent::Key(KeyEvent::Char('-'))));
        assert_eq!(hid_usage_to_key(0x2D, 0x02), Some(InputEvent::Key(KeyEvent::Char('_'))));
        assert_eq!(hid_usage_to_key(0x3D, 0x04), Some(InputEvent::Key(KeyEvent::AltF4)));
        assert_eq!(hid_usage_to_key(0x2B, 0x40), Some(InputEvent::Key(KeyEvent::AltTab)));
    }

    #[test]
    fn parses_mouse_report_descriptor_with_report_id_and_12bit_xy() {
        #[rustfmt::skip]
        let desc: [u8; 64] = [
            0x05, 0x01,       // Usage Page (Generic Desktop)
            0x09, 0x02,       // Usage (Mouse)
            0xA1, 0x01,       // Collection (Application)
            0x85, 0x02,       //   Report ID (2)
            0x09, 0x01,       //   Usage (Pointer)
            0xA1, 0x00,       //   Collection (Physical)
            0x05, 0x09,       //     Usage Page (Button)
            0x19, 0x01,       //     Usage Minimum (1)
            0x29, 0x05,       //     Usage Maximum (5)
            0x15, 0x00,       //     Logical Minimum (0)
            0x25, 0x01,       //     Logical Maximum (1)
            0x95, 0x05,       //     Report Count (5)
            0x75, 0x01,       //     Report Size (1)
            0x81, 0x02,       //     Input (Data, Var, Abs)
            0x95, 0x01,       //     Report Count (1)
            0x75, 0x03,       //     Report Size (3)
            0x81, 0x03,       //     Input (Const)
            0x05, 0x01,       //     Usage Page (Generic Desktop)
            0x09, 0x30,       //     Usage (X)
            0x09, 0x31,       //     Usage (Y)
            0x16, 0x01, 0xF8, //     Logical Minimum (-2047)
            0x26, 0xFF, 0x07, //     Logical Maximum (2047)
            0x75, 0x0C,       //     Report Size (12)
            0x95, 0x02,       //     Report Count (2)
            0x81, 0x06,       //     Input (Data, Var, Rel)
            0x09, 0x38,       //     Usage (Wheel)
            0x15, 0x81,       //     Logical Minimum (-127)
            0x25, 0x7F,       //     Logical Maximum (127)
            0x75, 0x08,       //     Report Size (8)
            0x95, 0x01,       //     Report Count (1)
            0x81, 0x06,       //     Input (Data, Var, Rel)
            0xC0,             //   End Collection
            0xC0,             // End Collection
        ];
        let parsed = parse_hid_report_descriptor(&desc);
        assert!(parsed.has_mouse);
        assert!(!parsed.has_keyboard);
        assert_eq!(parsed.mouse_layout.report_id, Some(2));
        assert_eq!(parsed.mouse_layout.buttons_bit, 0);
        assert_eq!(parsed.mouse_layout.buttons_len, 5);
        assert_eq!(parsed.mouse_layout.x_bit, 8);
        assert_eq!(parsed.mouse_layout.x_len, 12);
        assert_eq!(parsed.mouse_layout.y_bit, 20);
        assert_eq!(parsed.mouse_layout.y_len, 12);
        assert_eq!(parsed.mouse_layout.wheel_bit, 32);
        assert_eq!(parsed.mouse_layout.wheel_len, 8);

        // Payload sau byte Report ID: buttons = 0x01, X = +10 (0x00A), Y = -5 (0xFFB), Wheel = -1 (0xFF)
        // Byte 0 = 0x01; Byte 1 = 0x0A; Byte 2 = 0xB0; Byte 3 = 0xFF; Byte 4 = 0xFF
        let payload = [0x01, 0x0A, 0xB0, 0xFF, 0xFF];
        assert_eq!(extract_unsigned_bits(&payload, 0, 5), 1);
        assert_eq!(extract_signed_bits(&payload, 8, 12), 10);
        assert_eq!(extract_signed_bits(&payload, 20, 12), -5);
        assert_eq!(extract_signed_bits(&payload, 32, 8), -1);
    }
}

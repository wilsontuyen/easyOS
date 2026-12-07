//! USB HID (Human Interface Device): bàn phím + chuột.
//! Xây trên `usb::UsbController`, trả về `InputEvent` cùng kiểu mà PS/2 dùng,
//! sehingga vòng lặp GUI (`main.rs`) không cần biết sự kiện đến từ PS/2 hay USB.

use crate::ps2::{InputEvent, KeyEvent};
use crate::usb::{
    self, UsbController, USB_DESC_REPORT, USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, USB_TYPE_CLASS,
    USB_RECIP_INTERFACE, u16_at,
};

const REPORT_DESC_MAX: usize = 256;

#[derive(Clone, Copy, Debug)]
pub struct HidKeyboard {
    pub dev_idx: usize,
    pub ep: Option<crate::usb::UsbEndpoint>,
    pub modifier: u8,
    pub keys: [u8; 6],
    pub shift: bool,
    pub rescue_fired: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct HidMouse {
    pub dev_idx: usize,
    pub ep: Option<crate::usb::UsbEndpoint>,
    pub x: usize,
    pub y: usize,
    pub buttons: u8,
}

pub struct HidState {
    pub keyboards: [Option<HidKeyboard>; 4],
    pub keyboard_count: usize,
    pub mice: [Option<HidMouse>; 4],
    pub mouse_count: usize,
    pub screen_w: usize,
    pub screen_h: usize,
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
    // wIndex = interface number (dùng iface_index làm ước lượng cho 1 interface).
    let w_index = iface_index as u16;
    let w_length = buf.len() as u16;
    let bm_request_type = USB_DIR_IN | USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    let n = controller.control_transfer(
        dev,
        bm_request_type,
        USB_REQ_GET_DESCRIPTOR,
        (USB_DESC_REPORT as u16) << 8,
        w_index,
        w_length,
        buf,
    )?;
    Ok(n)
}

/// Heuristic nhẹ: nhận diện HID boot protocol (keyboard = usage 0x06, mouse = 0x02)
/// từ Report Descriptor. Tra về 0x01 (keyboard) hoặc 0x02 (mouse).
pub fn classify_hid_interface<C: UsbController>(
    controller: &mut C,
    dev: &mut crate::usb::UsbDevice,
    iface_index: usize,
) -> Option<u8> {
    if iface_index >= dev.interface_count {
        return None;
    }
    let itf = dev.interfaces[iface_index];
    if itf.class != usb::USB_CLASS_HID || itf.subclass != usb::USB_SUBCLASS_BOOT_INTERFACE {
        return None;
    }
    let mut buf = [0u8; REPORT_DESC_MAX];
    let len = unsafe { get_report_descriptor(controller, dev, iface_index, &mut buf).ok()? };
    if len < 4 {
        return None;
    }
    let mut usage_page = 0u16;
    let mut usage = 0u16;
    let mut i = 0usize;
    while i + 1 < len {
        let b0 = buf[i];
        let b1 = buf[i + 1];
        let size = match b0 >> 4 {
            0 => 1 + (b0 & 0x03) as usize,
            1 => 2,
            2 => 4,
            3 => 8,
            _ => 1,
        };
        let item_type = (b0 >> 2) & 0x3;
        let tag = b0 & 0xFC;
        if item_type == 1 {
            if tag == 0x04 && i + 2 + size <= len {
                usage_page = u16_at(&buf, i + 2);
            } else if tag == 0x08 && i + 2 + size <= len {
                usage = u16_at(&buf, i + 2);
            }
        }
        i += 2 + size;
    }
    if usage_page == 0x01 {
        match usage {
            0x06 => Some(0x01), // Keyboard
            0x02 => Some(0x02), // Mouse
            _ => None,
        }
    } else {
        None
    }
}

/// Đăng ký thiết bị HID đã enumerated (gọi từ xHCI/USB enumerator).
pub fn register_device(
    state: &mut HidState,
    dev_idx: usize,
    dev: &crate::usb::UsbDevice,
    protocol: u8,
) -> Result<(), &'static str> {
    let iface = dev.hid_interface().ok_or("HID: khong tim thay interface HID")?;
    let ep = dev.interrupt_in_endpoint(iface).ok_or("HID: khong tim thay endpoint interrupt IN")?;
    match protocol {
        0x01 => {
            if state.keyboard_count >= state.keyboards.len() {
                return Err("HID: qua nhieu ban phim.");
            }
            state.keyboards[state.keyboard_count] = Some(HidKeyboard {
                dev_idx,
                ep: Some(ep),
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
                ep: Some(ep),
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
        0x43 | 0xE3 | 0xE7 => return Some(InputEvent::Key(KeyEvent::SystemMenu)), // F10 or Win key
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
        // Keypad operators & digits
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

/// Poll tất cả thiết bị HID đã đăng ký, trả về một `InputEvent` nếu có.
pub unsafe fn poll_hid<C: UsbController>(controller: &mut C) -> Option<InputEvent> {
    let state = hid_state();
    let devices = usb::devices();

    // Ban phim.
    for i in 0..state.keyboard_count {
        let Some(kb) = &mut state.keyboards[i] else { continue };
        let Some(ep) = kb.ep else { continue };
        let dev = match devices[kb.dev_idx] {
            Some(ref mut d) => d,
            None => continue,
        };
        let mut buf = [0u8; 8];
        let n = match controller.poll_interrupt_in(dev, &ep, &mut buf) {
            Ok(n) if n >= 3 => n,
            _ => continue,
        };
        // Ignore Keyboard ErrorRollOver (0x01 in all key slots)
        if buf[2] == 0x01 && buf[3] == 0x01 {
            continue;
        }
        let modifier = buf[0];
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
        let copy_len = n.min(8) - 2;
        kb.keys[..copy_len].copy_from_slice(&buf[2..2 + copy_len]);

        if ctrl && alt && left_shift && !kb.rescue_fired && modifier != prev_mod {
            kb.rescue_fired = true;
            return Some(InputEvent::Key(KeyEvent::SystemMenuRescue));
        }

        // Only emit newly pressed keys (edge detection against prev_keys)
        for &k in &buf[2..2 + copy_len] {
            if k >= 0x04 && !prev_keys.contains(&k) {
                if let Some(ev) = hid_usage_to_key(k, modifier) {
                    return Some(ev);
                }
            }
        }
    }

    // Chuot.
    for i in 0..state.mouse_count {
        let Some(m) = &mut state.mice[i] else { continue };
        let Some(ep) = m.ep else { continue };
        let dev = match devices[m.dev_idx] {
            Some(ref mut d) => d,
            None => continue,
        };
        let mut buf = [0u8; 4];
        let n = match controller.poll_interrupt_in(dev, &ep, &mut buf) {
            Ok(n) if n > 0 => n,
            _ => continue,
        };
        if n < 3 {
            continue;
        }
        let buttons = buf[0];
        let dx = buf[1] as i8 as i16;
        let dy = buf[2] as i8 as i16;
        let wheel = if n >= 4 { buf[3] as i8 } else { 0 };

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
            m.y = (m.y as i32 - (dy as i32) * scale_y).clamp(0, max_y) as usize;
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
}

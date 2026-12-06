use x86_64::instructions::port::Port;
use x86_64::instructions::interrupts as x86_interrupts;

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum KeyEvent {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    CtrlHome,
    CtrlEnd,
    AltTab,
    AltF4,
    SystemMenu,
    SystemMenuRescue,
    Enter,
    Backspace,
    Delete,
    Esc,
    Char(char),
    Ctrl(char),
}

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Key(KeyEvent),
    MouseMove(usize, usize),
    MouseLeftClick(usize, usize),
    MouseRightClick(usize, usize),
    MouseLeftUp(usize, usize),
    MouseWheel(usize, usize, i8),
}

pub struct Ps2Controller {
    shift_pressed: bool,
    left_shift_pressed: bool,
    right_shift_pressed: bool,
    sysmenu_combo_fired: bool,
    ctrl_pressed: bool,
    alt_pressed: bool,
    keyboard_extended: bool,
    keyboard_pause_bytes: u8,
    num_lock: bool,
    num_lock_down: bool,
    led_stage: u8,
    led_applied: u8,
    led_target: u8,
    led_wait: u16,
    mouse_cycle: u8,
    mouse_bytes: [u8; 3],
    pub mouse_x: usize,
    pub mouse_y: usize,
    screen_w: usize,
    screen_h: usize,
    prev_left_btn: bool,
    prev_right_btn: bool,
    mouse_has_wheel: bool,
    mouse_explorer: bool,
    pending_wheel: i8,
}

/// Hàng đợi byte PS/2 đã được IRQ handler đọc sẵn.
/// Mỗi phần tử: (data byte, co phai chuot khong).
const PS2_QUEUE_SIZE: usize = 64;

static mut PS2_QUEUE: [(u8, bool); PS2_QUEUE_SIZE] = [(0, false); PS2_QUEUE_SIZE];
static mut PS2_QUEUE_HEAD: usize = 0;
static mut PS2_QUEUE_TAIL: usize = 0;
static mut PS2_QUEUE_COUNT: usize = 0;

impl Ps2Controller {
    pub fn set_screen_size(&mut self, width: usize, height: usize) {
        self.screen_w = width;
        self.screen_h = height;
        self.mouse_x = self.mouse_x.min(width.saturating_sub(1));
        self.mouse_y = self.mouse_y.min(height.saturating_sub(1));
    }
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        let mut ctrl = Self {
            shift_pressed: false,
            left_shift_pressed: false,
            right_shift_pressed: false,
            sysmenu_combo_fired: false,
            ctrl_pressed: false,
            alt_pressed: false,
            keyboard_extended: false,
            keyboard_pause_bytes: 0,
            num_lock: true,
            num_lock_down: false,
            led_stage: 0,
            led_applied: 2,
            led_target: 2,
            led_wait: 0,
            mouse_cycle: 0,
            mouse_bytes: [0; 3],
            mouse_x: screen_w / 2,
            mouse_y: screen_h / 2,
            screen_w,
            screen_h,
            prev_left_btn: false,
            prev_right_btn: false,
            mouse_has_wheel: false,
            mouse_explorer: false,
            pending_wheel: 0,
        };
        // Command replies must not be consumed by the IRQ handlers.
        x86_interrupts::without_interrupts(|| {
            ctrl.init_keyboard();
            ctrl.init_mouse();
        });
        ctrl
    }

    #[allow(dead_code)]
    pub fn is_ctrl_pressed(&self) -> bool {
        self.ctrl_pressed
    }

    #[allow(dead_code)]
    pub fn is_left_button_down(&self) -> bool {
        self.prev_left_btn
    }

    /// Use native scan code set 1, with the controller's set-2 translation off.
    fn init_keyboard(&mut self) {
        unsafe {
            let mut cmd_port = Port::<u8>::new(0x64);
            let mut data_port = Port::<u8>::new(0x60);

            self.wait_write();
            cmd_port.write(0xAD); // Disable keyboard while configuring the controller.
            self.wait_write();
            cmd_port.write(0xA7); // Disable mouse so replies cannot be mixed.
            while (cmd_port.read() & 0x01) != 0 {
                let _ = data_port.read();
            }
            PS2_QUEUE_HEAD = 0;
            PS2_QUEUE_TAIL = 0;
            PS2_QUEUE_COUNT = 0;

            self.wait_write();
            cmd_port.write(0x20); // Read controller configuration.
            let config = self.read_data();
            self.wait_write();
            cmd_port.write(0x60);
            self.wait_write();
            data_port.write((config | 0x03) & !0x40); // Enable both IRQs, no translation.
            self.wait_write();
            cmd_port.write(0xAE); // Enable keyboard clock.

            // Every byte of a keyboard command has its own ACK.
            for command in [0xF0, 0x01, 0xED, 0x02, 0xF4] {
                self.wait_write();
                data_port.write(command);
                let reply = self.read_data();
                if reply != 0xFA {
                    crate::serial_println!("[KBD] init failed: command=0x{:02X}, reply=0x{:02X}", command, reply);
                    return;
                }
            }
            crate::serial_println!("[KBD] ready: scan code set 1, translation off");
        }
    }

    /// Đẩy byte nhận từ ngắt PS/2 vào hàng đợi (được gọi từ IRQ handler).
    pub fn push_irq_byte(data: u8, is_mouse: bool) {
        unsafe {
            x86_interrupts::without_interrupts(|| {
                if PS2_QUEUE_COUNT < PS2_QUEUE_SIZE {
                    PS2_QUEUE[PS2_QUEUE_HEAD] = (data, is_mouse);
                    PS2_QUEUE_HEAD = (PS2_QUEUE_HEAD + 1) % PS2_QUEUE_SIZE;
                    PS2_QUEUE_COUNT += 1;
                }
                // Neu hang doi day, bo byte (co the nang cap sau neu can).
            });
        }
    }

    /// Lấy một byte từ hàng đợi ngắt PS/2.
    fn pop_irq_byte() -> Option<(u8, bool)> {
        unsafe {
            x86_interrupts::without_interrupts(|| {
                if PS2_QUEUE_COUNT == 0 {
                    return None;
                }
                let item = PS2_QUEUE[PS2_QUEUE_TAIL];
                PS2_QUEUE_TAIL = (PS2_QUEUE_TAIL + 1) % PS2_QUEUE_SIZE;
                PS2_QUEUE_COUNT -= 1;
                Some(item)
            })
        }
    }

    fn wait_write(&self) {
        unsafe {
            let mut port = Port::<u8>::new(0x64);
            for _ in 0..100_000 {
                if (port.read() & 0x02) == 0 {
                    return;
                }
            }
        }
    }

    fn wait_read(&self) {
        unsafe {
            let mut port = Port::<u8>::new(0x64);
            for _ in 0..100_000 {
                if (port.read() & 0x01) != 0 {
                    return;
                }
            }
        }
    }

    fn write_mouse(&self, data: u8) {
        unsafe {
            self.wait_write();
            Port::<u8>::new(0x64).write(0xD4);
            self.wait_write();
            Port::<u8>::new(0x60).write(data);
        }
    }

    fn read_data(&self) -> u8 {
        unsafe {
            self.wait_read();
            Port::<u8>::new(0x60).read()
        }
    }

    pub fn init_mouse(&mut self) {
        unsafe {
            let mut cmd_port = Port::<u8>::new(0x64);
            let mut data_port = Port::<u8>::new(0x60);

            self.wait_write();
            cmd_port.write(0xA8);

            self.write_mouse(0xF6);
            let _ = self.read_data();

            // Thiết lập độ phân giải chuột tối đa: 8 counts/mm
            self.write_mouse(0xE8);
            let _ = self.read_data();
            self.write_mouse(0x03);
            let _ = self.read_data();

            // Thiết lập Sample Rate 100 Hz để chuyển động mượt mà
            self.write_mouse(0xF3);
            let _ = self.read_data();
            self.write_mouse(100);
            let _ = self.read_data();

            // Bật chế độ IntelliMouse (bánh cuộn) bằng chuỗi sample rate "ma thuật".
            self.write_mouse(0xF3);
            let _ = self.read_data();
            self.write_mouse(200);
            let _ = self.read_data();
            self.write_mouse(0xF3);
            let _ = self.read_data();
            self.write_mouse(100);
            let _ = self.read_data();
            self.write_mouse(0xF3);
            let _ = self.read_data();
            self.write_mouse(80);
            let _ = self.read_data();
            self.write_mouse(0xF2);
            let _ = self.read_data(); // ACK (0xFA)
            let mouse_id = self.read_data();
            self.mouse_has_wheel = matches!(mouse_id, 3 | 4);
            self.mouse_explorer = mouse_id == 4;
            crate::serial_println!("[MOUSE] device={} wheel={}", mouse_id, self.mouse_has_wheel);

            self.write_mouse(0xF4);
            let _ = self.read_data();

            while (cmd_port.read() & 0x01) != 0 {
                let _ = data_port.read();
            }
        }
    }

    fn process_mouse_packet(&mut self, z: i8) -> Option<InputEvent> {
        let flags = self.mouse_bytes[0];
        if (flags & 0xC0) != 0 {
            return None;
        }
        let mut dx = self.mouse_bytes[1] as i16;
        let mut dy = self.mouse_bytes[2] as i16;
        if (flags & 0x10) != 0 {
            dx -= 256;
        }
        if (flags & 0x20) != 0 {
            dy -= 256;
        }
        let abs_dx = dx.abs() as isize;
        let abs_dy = dy.abs() as isize;
        let scale_x = if abs_dx <= 2 { 2 } else { 3 };
        let scale_y = if abs_dy <= 2 { 2 } else { 3 };
        let new_x = (self.mouse_x as isize + (dx as isize) * scale_x)
            .clamp(0, (self.screen_w.saturating_sub(1)) as isize);
        let new_y = (self.mouse_y as isize - (dy as isize) * scale_y)
            .clamp(0, (self.screen_h.saturating_sub(1)) as isize);
        let moved = new_x as usize != self.mouse_x || new_y as usize != self.mouse_y;
        self.mouse_x = new_x as usize;
        self.mouse_y = new_y as usize;
        let left_btn = (flags & 0x01) != 0;
        let right_btn = (flags & 0x02) != 0;
        let clicked = left_btn && !self.prev_left_btn;
        let right_clicked = right_btn && !self.prev_right_btn;
        let released = !left_btn && self.prev_left_btn;
        self.prev_left_btn = left_btn;
        self.prev_right_btn = right_btn;
        self.pending_wheel = z;
        if clicked {
            return Some(InputEvent::MouseLeftClick(self.mouse_x, self.mouse_y));
        } else if right_clicked {
            return Some(InputEvent::MouseRightClick(self.mouse_x, self.mouse_y));
        } else if released {
            return Some(InputEvent::MouseLeftUp(self.mouse_x, self.mouse_y));
        } else if z != 0 {
            self.pending_wheel = 0;
            return Some(InputEvent::MouseWheel(self.mouse_x, self.mouse_y, z));
        } else if moved {
            return Some(InputEvent::MouseMove(self.mouse_x, self.mouse_y));
        }
        None
    }

    /// Xử lý một byte PS/2 đã đọc (từ hàng đợi ngắt hoặc trực tiếp cổng).
    /// `is_mouse` = true nếu byte đến từ cổng dữ liệu của chuột (bit 0x20 của status port).
    fn process_byte(&mut self, data: u8, is_mouse: bool) -> Option<InputEvent> {
        if is_mouse {
            match self.mouse_cycle {
                0 => {
                    if (data & 0x08) != 0 {
                        self.mouse_bytes[0] = data;
                        self.mouse_cycle = 1;
                    }
                }
                1 => {
                    self.mouse_bytes[1] = data;
                    self.mouse_cycle = 2;
                }
                2 => {
                    self.mouse_bytes[2] = data;
                    if self.mouse_has_wheel {
                        self.mouse_cycle = 3;
                    } else {
                        self.mouse_cycle = 0;
                        return self.process_mouse_packet(0);
                    }
                }
                3 => {
                    self.mouse_cycle = 0;
                    let delta = if self.mouse_explorer { ((data << 4) as i8) >> 4 } else { data as i8 };
                    return self.process_mouse_packet(delta);
                }
                _ => self.mouse_cycle = 0,
            }
            None
        } else {
            if self.led_stage != 0 && matches!(data, 0xFA | 0xFE) {
                if data == 0xFA && self.led_stage == 2 {
                    self.led_stage = 3;
                } else {
                    self.led_applied = self.led_target;
                    self.led_stage = 0;
                }
                self.led_wait = 0;
                return None;
            }
            self.decode_key(data).map(InputEvent::Key)
        }
    }

    pub fn poll(&mut self) -> Option<InputEvent> {
        if self.pending_wheel != 0 {
            let delta = self.pending_wheel;
            self.pending_wheel = 0;
            return Some(InputEvent::MouseWheel(self.mouse_x, self.mouse_y, delta));
        }
        // LED commands share the IRQ byte stream; ACKs must not steal keyboard
        // or mouse data. Advance at most one byte without waiting for a reply.
        let desired = if self.num_lock { 2 } else { 0 };
        if self.led_stage == 0
            && self.led_applied != desired
            && !self.keyboard_extended
            && self.keyboard_pause_bytes == 0
        {
            self.led_target = desired;
            self.led_stage = 1;
            self.led_wait = 0;
        }
        if matches!(self.led_stage, 1 | 3) && unsafe { Port::<u8>::new(0x64).read() } & 2 == 0 {
            let command = if self.led_stage == 1 { 0xED } else { self.led_target };
            unsafe { Port::<u8>::new(0x60).write(command); }
            self.led_stage += 1;
        }
        if self.led_stage != 0 {
            self.led_wait += 1;
            if self.led_wait > 100 { self.led_stage = 0; self.led_applied = desired; }
        }
        // Only IRQ handlers read port 0x60 after initialization. A concurrent
        // polling read could steal a byte from an IRQ and reorder the stream.
        while let Some((data, is_mouse)) = Self::pop_irq_byte() {
            if let Some(event) = self.process_byte(data, is_mouse) {
                return Some(event);
            }
        }
        None
    }

    fn decode_key(&mut self, scancode: u8) -> Option<KeyEvent> {
        crate::serial_println!("[KBD] scancode=0x{:02X}", scancode);
        // Pause has a six-byte sequence containing apparent Ctrl/NumLock codes.
        if self.keyboard_pause_bytes > 0 {
            self.keyboard_pause_bytes -= 1;
            return None;
        }
        if scancode == 0xE1 {
            self.keyboard_pause_bytes = 5;
            self.keyboard_extended = false;
            return None;
        }
        if scancode == 0xE0 {
            self.keyboard_extended = true;
            return None;
        }
        let extended = self.keyboard_extended;
        self.keyboard_extended = false;
        // In set 1, bit 7 marks release (there is no 0xF0 break prefix).
        let released = (scancode & 0x80) != 0;
        let code = scancode & 0x7F;
        if !extended && code == 0x45 {
            if !released && !self.num_lock_down {
                self.num_lock = !self.num_lock;
                crate::serial_println!("[KBD] NumLock={}", self.num_lock);
            }
            self.num_lock_down = !released;
            return None;
        }
        if code == 0x1D {
            self.ctrl_pressed = !released;
            if !self.ctrl_pressed {
                self.sysmenu_combo_fired = false;
            } else if self.alt_pressed && self.left_shift_pressed && !self.sysmenu_combo_fired {
                self.sysmenu_combo_fired = true;
                crate::serial_println!("[KBD] Ctrl+Alt+LShift -> SystemMenuRescue");
                return Some(KeyEvent::SystemMenuRescue);
            }
            return None;
        }
        if code == 0x38 {
            self.alt_pressed = !released;
            if !self.alt_pressed {
                self.sysmenu_combo_fired = false;
            } else if self.ctrl_pressed && self.left_shift_pressed && !self.sysmenu_combo_fired {
                self.sysmenu_combo_fired = true;
                crate::serial_println!("[KBD] Ctrl+Alt+LShift -> SystemMenuRescue");
                return Some(KeyEvent::SystemMenuRescue);
            }
            return None;
        }
        if !extended && code == 0x2A {
            self.left_shift_pressed = !released;
            self.shift_pressed = self.left_shift_pressed || self.right_shift_pressed;
            if !self.left_shift_pressed {
                self.sysmenu_combo_fired = false;
            } else if self.ctrl_pressed && self.alt_pressed && !self.sysmenu_combo_fired {
                self.sysmenu_combo_fired = true;
                crate::serial_println!("[KBD] Ctrl+Alt+LShift -> SystemMenuRescue");
                return Some(KeyEvent::SystemMenuRescue);
            }
            return None;
        }
        if !extended && code == 0x36 {
            self.right_shift_pressed = !released;
            self.shift_pressed = self.left_shift_pressed || self.right_shift_pressed;
            return None;
        }
        if released {
            return None;
        }
        if self.alt_pressed && code == 0x0F { return Some(KeyEvent::AltTab); }
        if self.alt_pressed && code == 0x3E { return Some(KeyEvent::AltF4); }
        if (!extended && code == 0x44) || (extended && matches!(code, 0x5b | 0x5c)) {
            return Some(KeyEvent::SystemMenu);
        }
        if extended && code == 0x35 { return Some(KeyEvent::Char('/')); }
        if !extended {
            if let Some(c) = match code { 0x37 => Some('*'), 0x4a => Some('-'), 0x4e => Some('+'), _ => None } {
                return Some(KeyEvent::Char(c));
            }
            if self.num_lock ^ self.shift_pressed {
                let digit = match code {
                    0x47 => Some('7'), 0x48 => Some('8'), 0x49 => Some('9'),
                    0x4b => Some('4'), 0x4c => Some('5'), 0x4d => Some('6'),
                    0x4f => Some('1'), 0x50 => Some('2'), 0x51 => Some('3'),
                    0x52 => Some('0'), 0x53 => Some('.'), _ => None,
                };
                if let Some(c) = digit { return Some(KeyEvent::Char(c)); }
            }
        }
        // Dedicated navigation keys (E0 prefix), or the matching keypad keys.
        match code {
            0x47 => return Some(if self.ctrl_pressed { KeyEvent::CtrlHome } else { KeyEvent::Home }),
            0x4F => return Some(if self.ctrl_pressed { KeyEvent::CtrlEnd } else { KeyEvent::End }),
            0x49 => return Some(KeyEvent::PageUp),
            0x51 => return Some(KeyEvent::PageDown),
            0x53 => return Some(KeyEvent::Delete),
            _ => {}
        }
        if extended {
            return match code {
                0x48 => Some(KeyEvent::Up),
                0x50 => Some(KeyEvent::Down),
                0x4B => Some(KeyEvent::Left),
                0x4D => Some(KeyEvent::Right),
                0x1C => Some(KeyEvent::Enter),
                _ => None,
            };
        }
        match code {
            0x48 => Some(KeyEvent::Up),
            0x50 => Some(KeyEvent::Down),
            0x4B => Some(KeyEvent::Left),
            0x4D => Some(KeyEvent::Right),
            0x1C => Some(KeyEvent::Enter),
            0x0E => Some(KeyEvent::Backspace),
            0x01 => Some(KeyEvent::Esc),
            code => {
                let ascii = match code {
                    0x02 => if self.shift_pressed { '!' } else { '1' },
                    0x03 => if self.shift_pressed { '@' } else { '2' },
                    0x04 => if self.shift_pressed { '#' } else { '3' },
                    0x05 => if self.shift_pressed { '$' } else { '4' },
                    0x06 => if self.shift_pressed { '%' } else { '5' },
                    0x07 => if self.shift_pressed { '^' } else { '6' },
                    0x08 => if self.shift_pressed { '&' } else { '7' },
                    0x09 => if self.shift_pressed { '*' } else { '8' },
                    0x0A => if self.shift_pressed { '(' } else { '9' },
                    0x0B => if self.shift_pressed { ')' } else { '0' },
                    0x0C => if self.shift_pressed { '_' } else { '-' },
                    0x0D => if self.shift_pressed { '+' } else { '=' },
                    0x0F => '\t',
                    0x10 => 'q', 0x11 => 'w', 0x12 => 'e', 0x13 => 'r', 0x14 => 't',
                    0x15 => 'y', 0x16 => 'u', 0x17 => 'i', 0x18 => 'o', 0x19 => 'p',
                    0x1A => if self.shift_pressed { '{' } else { '[' },
                    0x1B => if self.shift_pressed { '}' } else { ']' },
                    0x1E => 'a', 0x1F => 's', 0x20 => 'd', 0x21 => 'f', 0x22 => 'g',
                    0x23 => 'h', 0x24 => 'j', 0x25 => 'k', 0x26 => 'l',
                    0x27 => if self.shift_pressed { ':' } else { ';' },
                    0x28 => if self.shift_pressed { '"' } else { '\'' },
                    0x2B => if self.shift_pressed { '|' } else { '\\' },
                    0x2C => 'z', 0x2D => 'x', 0x2E => 'c', 0x2F => 'v', 0x30 => 'b',
                    0x31 => 'n', 0x32 => 'm',
                    0x33 => if self.shift_pressed { '<' } else { ',' },
                    0x34 => if self.shift_pressed { '>' } else { '.' },
                    0x35 => if self.shift_pressed { '?' } else { '/' },
                    0x39 => ' ',
                    _ => return None,
                };
                if self.ctrl_pressed {
                    Some(KeyEvent::Ctrl(ascii.to_ascii_lowercase()))
                } else {
                    let final_char = if self.shift_pressed && ascii.is_ascii_lowercase() {
                        (ascii as u8 - 32) as char
                    } else {
                        ascii
                    };
                    Some(KeyEvent::Char(final_char))
                }
            }
        }
    }
}

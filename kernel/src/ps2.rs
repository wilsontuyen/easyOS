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
    has_i8042: bool,
    shift_pressed: bool,
    left_shift_pressed: bool,
    right_shift_pressed: bool,
    sysmenu_combo_fired: bool,
    ctrl_pressed: bool,
    alt_pressed: bool,
    keyboard_extended: bool,
    set2_mode: bool,
    set2_break: bool,
    keyboard_pause_bytes: u8,
    num_lock: bool,
    num_lock_down: bool,
    caps_lock: bool,
    caps_lock_down: bool,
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
            has_i8042: true,
            shift_pressed: false,
            left_shift_pressed: false,
            right_shift_pressed: false,
            sysmenu_combo_fired: false,
            ctrl_pressed: false,
            alt_pressed: false,
            keyboard_extended: false,
            set2_mode: false,
            set2_break: false,
            keyboard_pause_bytes: 0,
            num_lock: true,
            num_lock_down: false,
            caps_lock: false,
            caps_lock_down: false,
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

    /// Enable i8042 Set-2 -> Set-1 hardware translation (bit 6 = 0x40), which is
    /// required by real PC BIOS USB Legacy (SMM) keyboard emulation as well as
    /// standard AT/PS2 keyboards in QEMU and VirtualBox. If a controller refuses
    /// bit 0x40 or emits Set-2 0xF0 break prefixes, software translation takes over.
    fn init_keyboard(&mut self) {
        unsafe {
            let mut cmd_port = Port::<u8>::new(0x64);
            let mut data_port = Port::<u8>::new(0x60);

            // Clear any stale data from ports (UEFI firmware may leave garbage)
            for _ in 0..128 {
                let st = cmd_port.read();
                if st == 0xFF || (st & 0x01) == 0 {
                    break;
                }
                let _ = data_port.read();
            }

            // Phát hiện nhanh máy UEFI không có chip i8042 (port 0x64 luôn trả về 0xFF)
            if cmd_port.read() == 0xFF {
                self.has_i8042 = false;
                crate::serial_println!("[KBD] no i8042 controller (status=0xFF), using USB HID only");
                return;
            }

            self.wait_write();
            cmd_port.write(0xAD); // Disable keyboard while configuring the controller.
            self.wait_write();
            cmd_port.write(0xA7); // Disable mouse so replies cannot be mixed.
            for _ in 0..128 {
                let st = cmd_port.read();
                if st == 0xFF || (st & 0x01) == 0 {
                    break;
                }
                let _ = data_port.read();
            }
            PS2_QUEUE_HEAD = 0;
            PS2_QUEUE_TAIL = 0;
            PS2_QUEUE_COUNT = 0;

            self.wait_write();
            cmd_port.write(0x20); // Read controller configuration.
            let raw_cfg = self.try_read_data();
            if cmd_port.read() == 0xFF && matches!(raw_cfg, None | Some(0xFF)) {
                self.has_i8042 = false;
                crate::serial_println!("[KBD] no i8042 controller detected, skipping PS/2");
                return;
            }
            let config = raw_cfg.unwrap_or(0x47);
            let desired = (config | 0x43) & !0x30; // IRQ1 + IRQ12 + Set2->Set1 translation ON, clocks ON
            self.wait_write();
            cmd_port.write(0x60);
            self.wait_write();
            data_port.write(desired);

            self.wait_write();
            cmd_port.write(0x20);
            let actual = self.try_read_data().unwrap_or(desired);
            self.set2_mode = (actual & 0x40) == 0;

            self.wait_write();
            cmd_port.write(0xAE); // Enable keyboard clock.

            // Select standard Scan Code Set 2 (translated to Set 1 by 0x40), set LEDs, and enable scanning.
            for (cmd, arg) in [(0xF0u8, Some(0x02u8)), (0xED, Some(0x02)), (0xF4, None)] {
                for _ in 0..32 {
                    if (cmd_port.read() & 0x01) == 0 {
                        break;
                    }
                    let _ = data_port.read();
                }
                self.wait_write();
                data_port.write(cmd);
                let acked = match self.try_read_data() {
                    Some(0xFA) => true,
                    Some(reply) => {
                        crate::serial_println!(
                            "[KBD] note: command=0x{:02X}, reply=0x{:02X}",
                            cmd,
                            reply
                        );
                        false
                    }
                    None => false,
                };
                if acked {
                    if let Some(param) = arg {
                        self.wait_write();
                        data_port.write(param);
                        if let Some(reply) = self.try_read_data() {
                            if reply != 0xFA {
                                crate::serial_println!(
                                    "[KBD] note: param=0x{:02X}, reply=0x{:02X}",
                                    param,
                                    reply
                                );
                            }
                        }
                    }
                }
            }
            for _ in 0..32 {
                if (cmd_port.read() & 0x01) == 0 {
                    break;
                }
                let _ = data_port.read();
            }
            PS2_QUEUE_HEAD = 0;
            PS2_QUEUE_TAIL = 0;
            PS2_QUEUE_COUNT = 0;
            crate::serial_println!(
                "[KBD] ready: i8042 cfg=0x{:02X} sw_set2={}",
                actual,
                self.set2_mode
            );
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
            for _ in 0..50_000 {
                let st = port.read();
                if st == 0xFF || (st & 0x02) == 0 {
                    return;
                }
            }
            crate::serial_println!("[KBD] timeout waiting for write buffer empty");
        }
    }

    fn wait_read(&self) -> bool {
        unsafe {
            let mut port = Port::<u8>::new(0x64);
            for _ in 0..50_000 {
                let st = port.read();
                if st == 0xFF {
                    return false;
                }
                if (st & 0x01) != 0 {
                    return true;
                }
            }
            false
        }
    }

    fn try_read_data(&self) -> Option<u8> {
        unsafe {
            if self.wait_read() {
                let data = Port::<u8>::new(0x60).read();
                Some(data)
            } else {
                None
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
        self.try_read_data().unwrap_or(0)
    }

    pub fn init_mouse(&mut self) {
        if !self.has_i8042 {
            return;
        }
        unsafe {
            let mut cmd_port = Port::<u8>::new(0x64);
            let mut data_port = Port::<u8>::new(0x60);

            // Clear any stale data
            for _ in 0..128 {
                let st = cmd_port.read();
                if st == 0xFF || (st & 0x01) == 0 {
                    break;
                }
                let _ = data_port.read();
            }

            // Bật cổng chuột phụ (Aux port) và đảm bảo cả Aux Clock + IRQ12 đều mở trong config byte
            self.wait_write();
            cmd_port.write(0xA8);
            self.wait_write();
            cmd_port.write(0x20);
            let cfg = self.try_read_data().unwrap_or(0x47);
            let desired = (cfg | 0x43) & !0x30;
            self.wait_write();
            cmd_port.write(0x60);
            self.wait_write();
            data_port.write(desired);

            // Reset chuột/touchpad PS/2 (0xFF -> 0xFA, 0xAA, 0x00)
            self.write_mouse(0xFF);
            let ack = self.try_read_data();      // 0xFA (ACK)
            let self_test = self.try_read_data(); // 0xAA (Self-test passed)
            let device_id = self.try_read_data(); // 0x00 (Device ID)
            crate::log_info!(
                "[MOUSE] AUX init: ACK={} self_test={} device_id={} (0 = timeout, no PS/2 device responded)",
                ack.unwrap_or(0),
                self_test.unwrap_or(0),
                device_id.unwrap_or(0)
            );

            self.write_mouse(0xF6);
            let reset_reply = self.read_data();
            crate::serial_println!("[MOUSE] defaults reply=0x{:02X}", reset_reply);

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
            crate::serial_println!(
                "[MOUSE] device={} wheel={} explorer={}",
                mouse_id,
                self.mouse_has_wheel,
                self.mouse_explorer
            );

            self.write_mouse(0xF4);
            let enable_reply = self.read_data();
            crate::serial_println!("[MOUSE] enable reply=0x{:02X}", enable_reply);

            for _ in 0..64 {
                if (cmd_port.read() & 0x01) == 0 {
                    break;
                }
                let _ = data_port.read();
            }
            PS2_QUEUE_HEAD = 0;
            PS2_QUEUE_TAIL = 0;
            PS2_QUEUE_COUNT = 0;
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
        if !self.has_i8042 {
            return None;
        }
        if self.pending_wheel != 0 {
            let delta = self.pending_wheel;
            self.pending_wheel = 0;
            return Some(InputEvent::MouseWheel(self.mouse_x, self.mouse_y, delta));
        }
        // LED commands share the IRQ byte stream; ACKs must not steal keyboard
        // or mouse data. Advance at most one byte without waiting for a reply.
        let desired = (if self.num_lock { 2 } else { 0 }) | (if self.caps_lock { 4 } else { 0 });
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

        while let Some((data, is_mouse)) = Self::pop_irq_byte() {
            if let Some(event) = self.process_byte(data, is_mouse) {
                return Some(event);
            }
        }

        // Fallback an toàn trong vùng tắt ngắt: nếu firmware UEFI trên laptop định tuyến IRQ12
        // qua IOAPIC khiến ngắt chuột PS/2 không bắn về PIC, đọc trực tiếp byte đang chờ ở 0x60.
        for _ in 0..8 {
            let polled = x86_interrupts::without_interrupts(|| unsafe {
                let status = Port::<u8>::new(0x64).read();
                if status != 0xFF && (status & 0x01) != 0 {
                    let is_mouse = (status & 0x20) != 0;
                    let data = Port::<u8>::new(0x60).read();
                    Some((data, is_mouse))
                } else {
                    None
                }
            });
            let Some((data, is_mouse)) = polled else {
                break;
            };
            if let Some(event) = self.process_byte(data, is_mouse) {
                return Some(event);
            }
        }
        None
    }

    fn set2_to_set1(code: u8) -> Option<u8> {
        // Standard AT Scan Code Set 2 -> Set 1 translation table
        const MAP: [u8; 132] = [
            0x00, 0x43, 0x00, 0x3F, 0x3D, 0x3B, 0x3C, 0x58, // 00..07 (F9, F5, F3, F1, F2, F12)
            0x00, 0x44, 0x42, 0x40, 0x3E, 0x0F, 0x29, 0x00, // 08..0F (F10, F8, F6, F4, Tab, `)
            0x00, 0x38, 0x2A, 0x00, 0x1D, 0x10, 0x02, 0x00, // 10..17 (Alt, LShift, Ctrl, Q, 1)
            0x00, 0x00, 0x2C, 0x1F, 0x1E, 0x11, 0x03, 0x5B, // 18..1F (Z, S, A, W, 2, LWin)
            0x00, 0x2E, 0x2D, 0x20, 0x12, 0x05, 0x04, 0x5C, // 20..27 (C, X, D, E, 4, 3, RWin)
            0x00, 0x39, 0x2F, 0x21, 0x14, 0x13, 0x06, 0x5D, // 28..2F (Space, V, F, T, R, 5, Menu)
            0x00, 0x31, 0x30, 0x23, 0x22, 0x15, 0x07, 0x00, // 30..37 (N, B, H, G, Y, 6)
            0x00, 0x00, 0x32, 0x24, 0x16, 0x08, 0x09, 0x00, // 38..3F (M, J, U, 7, 8)
            0x00, 0x33, 0x25, 0x17, 0x18, 0x0B, 0x0A, 0x00, // 40..47 (,, K, I, O, 0, 9)
            0x00, 0x34, 0x35, 0x26, 0x27, 0x19, 0x0C, 0x00, // 48..4F (., /, L, ;, P, -)
            0x00, 0x00, 0x28, 0x00, 0x1A, 0x0D, 0x00, 0x00, // 50..57 (', [, =)
            0x3A, 0x36, 0x1C, 0x1B, 0x00, 0x2B, 0x00, 0x00, // 58..5F (Caps, RShift, Enter, ], \)
            0x00, 0x56, 0x00, 0x00, 0x00, 0x00, 0x0E, 0x00, // 60..67 (ISO\, Backspace)
            0x00, 0x4F, 0x00, 0x4B, 0x47, 0x00, 0x00, 0x00, // 68..6F (End/KP1, Left/KP4, Home/KP7)
            0x52, 0x53, 0x50, 0x4C, 0x4D, 0x48, 0x01, 0x45, // 70..77 (Ins/KP0, Del/KP., Down/KP2, KP5, Right/KP6, Up/KP8, Esc, NumLock)
            0x57, 0x4E, 0x51, 0x4A, 0x37, 0x49, 0x46, 0x00, // 78..7F (F11, KP+, PgDn/KP3, KP-, KP*, PgUp/KP9, ScrollLock)
            0x00, 0x00, 0x00, 0x41,                         // 80..83 (0x83 = F7)
        ];
        MAP.get(code as usize).copied().filter(|&v| v != 0)
    }

    fn decode_key(&mut self, mut scancode: u8) -> Option<KeyEvent> {
        // NOTE: Do NOT filter 0xAA here! In Scan Code Set 1, 0xAA == (0x2A | 0x80) is Left Shift release!
        if matches!(scancode, 0x00 | 0xFA | 0xFE | 0xEE | 0xFF) {
            self.keyboard_extended = false;
            self.set2_break = false;
            return None;
        }
        // Pause has a six-byte sequence (or eight-byte in Set 2) containing apparent Ctrl/NumLock codes.
        if self.keyboard_pause_bytes > 0 {
            self.keyboard_pause_bytes -= 1;
            return None;
        }
        if scancode == 0xE1 {
            self.keyboard_pause_bytes = if self.set2_mode { 7 } else { 5 };
            self.keyboard_extended = false;
            self.set2_break = false;
            return None;
        }
        if scancode == 0xE0 {
            self.keyboard_extended = true;
            return None;
        }
        // 0xF0 is the Scan Code Set 2 break prefix; auto-latch Set-2 translation if BIOS SMM bypassed 0x40.
        if scancode == 0xF0 {
            if !self.set2_mode {
                self.set2_mode = true;
                crate::serial_println!("[KBD] detected raw Set-2 stream (0xF0), enabling software Set2->Set1");
            }
            self.set2_break = true;
            return None;
        }
        if self.set2_mode {
            let brk = self.set2_break;
            self.set2_break = false;
            let Some(mapped) = Self::set2_to_set1(scancode) else {
                self.keyboard_extended = false;
                return None;
            };
            scancode = if brk { mapped | 0x80 } else { mapped };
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
        if !extended && code == 0x3A {
            if !released && !self.caps_lock_down {
                self.caps_lock = !self.caps_lock;
                crate::serial_println!("[KBD] CapsLock={}", self.caps_lock);
            }
            self.caps_lock_down = !released;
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
                    0x29 => if self.shift_pressed { '~' } else { '`' },
                    0x2B | 0x56 => if self.shift_pressed { '|' } else { '\\' },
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
                    let final_char = if (self.shift_pressed ^ self.caps_lock) && ascii.is_ascii_lowercase() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_ctrl() -> Ps2Controller {
        Ps2Controller {
            has_i8042: true,
            shift_pressed: false,
            left_shift_pressed: false,
            right_shift_pressed: false,
            sysmenu_combo_fired: false,
            ctrl_pressed: false,
            alt_pressed: false,
            keyboard_extended: false,
            set2_mode: false,
            set2_break: false,
            keyboard_pause_bytes: 0,
            num_lock: true,
            num_lock_down: false,
            caps_lock: false,
            caps_lock_down: false,
            led_stage: 0,
            led_applied: 2,
            led_target: 2,
            led_wait: 0,
            mouse_cycle: 0,
            mouse_bytes: [0; 3],
            mouse_x: 640,
            mouse_y: 360,
            screen_w: 1280,
            screen_h: 720,
            prev_left_btn: false,
            prev_right_btn: false,
            mouse_has_wheel: true,
            mouse_explorer: false,
            pending_wheel: 0,
        }
    }

    #[test]
    fn set1_left_shift_release_0xaa_unlatches_shift() {
        let mut c = dummy_ctrl();
        assert_eq!(c.decode_key(0x1D), None);
        assert_eq!(c.decode_key(0x38), None);
        assert_eq!(c.decode_key(0x2A), Some(KeyEvent::SystemMenuRescue));
        assert_eq!(c.decode_key(0xAA), None);
        assert_eq!(c.decode_key(0xB8), None);
        assert_eq!(c.decode_key(0x9D), None);
        assert!(!c.shift_pressed && !c.left_shift_pressed);
        assert_eq!(c.decode_key(0x04), Some(KeyEvent::Char('3')));
        assert_eq!(c.decode_key(0x84), None);
        assert_eq!(c.decode_key(0x07), Some(KeyEvent::Char('6')));
        assert_eq!(c.decode_key(0x87), None);
    }

    #[test]
    fn extended_fake_shift_0xe0_0xaa_does_not_stick_extended() {
        let mut c = dummy_ctrl();
        assert_eq!(c.decode_key(0xE0), None);
        assert_eq!(c.decode_key(0x2A), None);
        assert_eq!(c.decode_key(0xE0), None);
        assert_eq!(c.decode_key(0x48), Some(KeyEvent::Up));
        assert_eq!(c.decode_key(0xE0), None);
        assert_eq!(c.decode_key(0xC8), None);
        assert_eq!(c.decode_key(0xE0), None);
        assert_eq!(c.decode_key(0xAA), None);
        assert!(!c.keyboard_extended);
        assert_eq!(c.decode_key(0x1E), Some(KeyEvent::Char('a')));
    }

    #[test]
    fn software_set2_fallback_maps_letters_shifts_and_digits() {
        let mut c = dummy_ctrl();
        c.set2_mode = true;
        assert_eq!(c.decode_key(0x12), None);
        assert_eq!(c.decode_key(0x1C), Some(KeyEvent::Char('A')));
        assert_eq!(c.decode_key(0xF0), None);
        assert_eq!(c.decode_key(0x1C), None);
        assert_eq!(c.decode_key(0xF0), None);
        assert_eq!(c.decode_key(0x12), None);
        assert_eq!(c.decode_key(0x26), Some(KeyEvent::Char('3')));
        assert_eq!(c.decode_key(0xF0), None);
        assert_eq!(c.decode_key(0x26), None);
        assert_eq!(c.decode_key(0x5A), Some(KeyEvent::Enter));
    }
}

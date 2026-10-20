use x86_64::instructions::port::Port;

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum KeyEvent {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Backspace,
    Esc,
    Char(char),
    Ctrl(char),
}

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Key(KeyEvent),
    MouseMove(usize, usize),
    MouseLeftClick(usize, usize),
    MouseLeftUp(usize, usize),
}

pub struct Ps2Controller {
    shift_pressed: bool,
    ctrl_pressed: bool,
    mouse_cycle: u8,
    mouse_bytes: [u8; 3],
    pub mouse_x: usize,
    pub mouse_y: usize,
    screen_w: usize,
    screen_h: usize,
    prev_left_btn: bool,
}

impl Ps2Controller {
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        let mut ctrl = Self {
            shift_pressed: false,
            ctrl_pressed: false,
            mouse_cycle: 0,
            mouse_bytes: [0; 3],
            mouse_x: screen_w / 2,
            mouse_y: screen_h / 2,
            screen_w,
            screen_h,
            prev_left_btn: false,
        };
        ctrl.init_mouse();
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

            self.write_mouse(0xF4);
            let _ = self.read_data();

            while (cmd_port.read() & 0x01) != 0 {
                let _ = data_port.read();
            }
        }
    }

    pub fn poll(&mut self) -> Option<InputEvent> {
        unsafe {
            let mut status_port = Port::<u8>::new(0x64);
            let status = status_port.read();

            if (status & 0x01) == 0 {
                return None;
            }

            let mut data_port = Port::<u8>::new(0x60);
            let data = data_port.read();

            if (status & 0x20) != 0 {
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
                        self.mouse_cycle = 0;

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
                        let clicked = left_btn && !self.prev_left_btn;
                        let released = !left_btn && self.prev_left_btn;
                        self.prev_left_btn = left_btn;

                        if clicked {
                            return Some(InputEvent::MouseLeftClick(self.mouse_x, self.mouse_y));
                        } else if released {
                            return Some(InputEvent::MouseLeftUp(self.mouse_x, self.mouse_y));
                        } else if moved {
                            return Some(InputEvent::MouseMove(self.mouse_x, self.mouse_y));
                        }
                    }
                    _ => self.mouse_cycle = 0,
                }
                None
            } else {
                self.decode_key(data).map(InputEvent::Key)
            }
        }
    }

    fn decode_key(&mut self, scancode: u8) -> Option<KeyEvent> {
        match scancode {
            0x2A | 0x36 => { self.shift_pressed = true; None }
            0xAA | 0xB6 => { self.shift_pressed = false; None }
            0x1D => { self.ctrl_pressed = true; None }
            0x9D => { self.ctrl_pressed = false; None }
            0x48 => Some(KeyEvent::Up),
            0x50 => Some(KeyEvent::Down),
            0x4B => Some(KeyEvent::Left),
            0x4D => Some(KeyEvent::Right),
            0x1C => Some(KeyEvent::Enter),
            0x0E => Some(KeyEvent::Backspace),
            0x01 => Some(KeyEvent::Esc),
            code if code < 0x80 => {
                let ascii = match code {
                    0x02 => '1', 0x03 => '2', 0x04 => '3', 0x05 => '4', 0x06 => '5',
                    0x07 => '6', 0x08 => '7', 0x09 => '8', 0x0A => '9', 0x0B => '0',
                    0x0C => if self.shift_pressed { '_' } else { '-' },
                    0x0D => if self.shift_pressed { '+' } else { '=' },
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
            _ => None,
        }
    }
}

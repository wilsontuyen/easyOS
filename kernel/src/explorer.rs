use crate::canvas::GuiCanvas;
use crate::fs::{RamFileSystem, MAX_FILE_SIZE, MAX_NAME_LEN, MAX_NODES};
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum DesktopIcon {
    None,
    MyComputer,
    EasyNotepad,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum AppMode {
    Normal,
    CreatingFolder,
    CreatingFile,
    Renaming,
}

pub fn draw_button(canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, label: &str) {
    canvas.fill_rect(x, y, w, 24, (0xFF, 0xFF, 0xFF));
    canvas.draw_border(x, y, w, 24, (0x94, 0xA3, 0xB8));
    canvas.draw_text(x + 8, y + 4, label, (0x0F, 0x17, 0x2A), (0xFF, 0xFF, 0xFF));
}

fn format_file_size(size: usize, buf: &mut [u8; 16]) -> &str {
    if size == 0 {
        return "0 B";
    }
    let mut temp = [0u8; 10];
    let mut s = size;
    let mut i = 0;
    while s > 0 && i < temp.len() {
        temp[i] = b'0' + (s % 10) as u8;
        s /= 10;
        i += 1;
    }
    let mut out_len = 0;
    for j in (0..i).rev() {
        buf[out_len] = temp[j];
        out_len += 1;
    }
    buf[out_len] = b' ';
    buf[out_len + 1] = b'B';
    out_len += 2;
    core::str::from_utf8(&buf[..out_len]).unwrap_or("")
}

// Vẽ nền Desktop và 2 Icon: My Computer & Easy Notepad
pub fn draw_desktop_icons(canvas: &mut GuiCanvas, selected_icon: DesktopIcon) {
    serial_println!("[GUI] draw_desktop_icons start");
    // 1. Icon 1: My Computer tại (20, 20)
    let (bg1, border1) = if selected_icon == DesktopIcon::MyComputer {
        ((0x1E, 0x3A, 0x5F), (0x38, 0xBD, 0xF8))
    } else {
        ((0x18, 0x28, 0x38), (0x18, 0x28, 0x38))
    };
    serial_println!("[GUI] icon1 fill_rect");
    canvas.fill_rect(20, 20, 96, 84, bg1);
    if selected_icon == DesktopIcon::MyComputer {
        canvas.draw_border(20, 20, 96, 84, border1);
    }
    // Vỏ màn hình Monitor
    canvas.fill_rect(48, 28, 40, 28, (0x33, 0x41, 0x55));
    canvas.draw_border(48, 28, 40, 28, (0x64, 0x74, 0x8B));
    // Màn hình hiển thị
    canvas.fill_rect(51, 31, 34, 22, (0x02, 0x84, 0xC7));
    canvas.fill_rect(54, 34, 16, 12, (0x38, 0xBD, 0xF8));
    // Chân đế Monitor
    canvas.fill_rect(65, 56, 6, 5, (0x64, 0x74, 0x8B));
    canvas.fill_rect(58, 61, 20, 3, (0x94, 0xA3, 0xB8));
    // Tên Icon
    canvas.draw_text(24, 70, "My Computer", (0xFF, 0xFF, 0xFF), bg1);

    // 2. Icon 2: Easy Notepad tại (20, 114)
    let (bg2, border2) = if selected_icon == DesktopIcon::EasyNotepad {
        ((0x1E, 0x3A, 0x5F), (0x38, 0xBD, 0xF8))
    } else {
        ((0x18, 0x28, 0x38), (0x18, 0x28, 0x38))
    };
    serial_println!("[GUI] icon2 fill_rect");
    canvas.fill_rect(20, 114, 96, 84, bg2);
    if selected_icon == DesktopIcon::EasyNotepad {
        canvas.draw_border(20, 114, 96, 84, border2);
    }
    // Trang giấy trắng
    canvas.fill_rect(50, 120, 36, 36, (0xFF, 0xFF, 0xFF));
    canvas.draw_border(50, 120, 36, 36, (0x0F, 0x76, 0x6E));
    // Dải màu trên đầu sổ
    canvas.fill_rect(52, 122, 32, 6, (0x0F, 0x76, 0x6E));
    // Các dòng kẻ
    canvas.fill_rect(54, 134, 24, 2, (0x94, 0xA3, 0xB8));
    canvas.fill_rect(54, 140, 20, 2, (0x94, 0xA3, 0xB8));
    canvas.fill_rect(54, 146, 16, 2, (0x94, 0xA3, 0xB8));
    // Cây bút chì góc dưới
    canvas.fill_rect(76, 142, 6, 14, (0xF5, 0x9E, 0x0B));
    canvas.fill_rect(77, 154, 4, 3, (0x1E, 0x29, 0x3B));
    // Tên Icon
    canvas.draw_text(24, 164, "Easy Notepad", (0xFF, 0xFF, 0xFF), bg2);
    serial_println!("[GUI] draw_desktop_icons done");
}

// Vẽ nền Desktop và 2 Icon: My Computer & Easy Notepad
pub fn draw_desktop(
    canvas: &mut GuiCanvas,
    screen_w: usize,
    screen_h: usize,
    selected_icon: DesktopIcon,
) {
    serial_println!("[GUI] draw_desktop start");
    canvas.fill_rect(0, 0, screen_w, screen_h, (0x18, 0x28, 0x38));
    serial_println!("[GUI] fill_rect done");
    draw_desktop_icons(canvas, selected_icon);
    serial_println!("[GUI] draw_desktop_icons done");
}

// Vẽ riêng ô nhập text popup (Dirty-Rect)
pub fn render_dialog_input_only(
    canvas: &mut GuiCanvas,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
    input_buf: &[u8; MAX_NAME_LEN],
    input_len: usize,
) -> (usize, usize, usize, usize) {
    let dlg_w = 420;
    let dlg_h = 110;
    let dlg_x = win_x + (win_w - dlg_w) / 2;
    let dlg_y = win_y + (win_h - dlg_h) / 2;

    let box_x = dlg_x + 16;
    let box_y = dlg_y + 46;
    let box_w = dlg_w - 32;
    let box_h = 30;

    canvas.fill_rect(box_x, box_y, box_w, box_h, (0xF1, 0xF5, 0xF9));
    canvas.draw_border(box_x, box_y, box_w, box_h, (0x3B, 0x82, 0xF6));

    let input_str = core::str::from_utf8(&input_buf[..input_len]).unwrap_or("");
    canvas.draw_text(box_x + 8, box_y + 7, input_str, (0x00, 0x00, 0x00), (0xF1, 0xF5, 0xF9));
    canvas.draw_text(
        box_x + 8 + input_len * 9,
        box_y + 7,
        "_",
        (0x25, 0x63, 0xEB),
        (0xF1, 0xF5, 0xF9),
    );

    (box_x, box_y, box_w, box_h)
}

// ============================================================================
// TRÌNH SOẠN THẢO VĂN BẢN "EASY NOTEPAD"
// ============================================================================
#[derive(PartialEq, Clone, Copy)]
pub enum NotepadAction {
    None,
    RedrawTextOnly,
    RedrawFullWindow,
    Close,
}

pub struct EasyNotepad {
    pub file_idx: usize,
    pub title: [u8; MAX_NAME_LEN],
    pub title_len: usize,
    pub buffer: [u8; MAX_FILE_SIZE],
    pub buffer_len: usize,
    pub cursor_pos: usize,
    pub status_msg: &'static str,
    pub is_modified: bool,
    pub win_x: usize,
    pub win_y: usize,
    pub win_w: usize,
    pub win_h: usize,
}

impl EasyNotepad {
    pub fn open(
        file_idx: usize,
        fs: &RamFileSystem,
        win_x: usize,
        win_y: usize,
        win_w: usize,
        win_h: usize,
    ) -> Self {
        let node = &fs.nodes[file_idx];
        let mut title = [0u8; MAX_NAME_LEN];
        title.copy_from_slice(&node.name);

        let mut buffer = [0u8; MAX_FILE_SIZE];
        buffer.copy_from_slice(&node.content);
        let buffer_len = node.content_len.min(MAX_FILE_SIZE);

        Self {
            file_idx,
            title,
            title_len: node.name_len,
            buffer,
            buffer_len,
            cursor_pos: buffer_len,
            status_msg: "San sang. Nhan Ctrl+S de luu, [Dong]/Esc de quay lai.",
            is_modified: false,
            win_x,
            win_y,
            win_w,
            win_h,
        }
    }

    pub fn save(&mut self, fs: &mut RamFileSystem) {
        fs.nodes[self.file_idx].set_content(&self.buffer[..self.buffer_len]);
        self.is_modified = false;
        self.status_msg = "Da luu file thanh cong! (Ctrl+S)";
    }

    pub fn handle_key(&mut self, key: KeyEvent, fs: &mut RamFileSystem) -> NotepadAction {
        match key {
            KeyEvent::Ctrl('s') => {
                self.save(fs);
                NotepadAction::RedrawFullWindow
            }
            KeyEvent::Esc => NotepadAction::Close,
            KeyEvent::Left => {
                if self.cursor_pos > 0 {
                    self.cursor_pos -= 1;
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Right => {
                if self.cursor_pos < self.buffer_len {
                    self.cursor_pos += 1;
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Up => {
                let curr_line_start = self.buffer[..self.cursor_pos]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|p| p + 1)
                    .unwrap_or(0);
                let col = self.cursor_pos - curr_line_start;
                if curr_line_start > 0 {
                    let prev_line_end = curr_line_start - 1;
                    let prev_line_start = self.buffer[..prev_line_end]
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map(|p| p + 1)
                        .unwrap_or(0);
                    let prev_line_len = prev_line_end - prev_line_start;
                    self.cursor_pos = prev_line_start + col.min(prev_line_len);
                    NotepadAction::RedrawTextOnly
                } else {
                    self.cursor_pos = 0;
                    NotepadAction::RedrawTextOnly
                }
            }
            KeyEvent::Down => {
                let curr_line_start = self.buffer[..self.cursor_pos]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|p| p + 1)
                    .unwrap_or(0);
                let col = self.cursor_pos - curr_line_start;
                if let Some(nl_pos) = self.buffer[self.cursor_pos..self.buffer_len]
                    .iter()
                    .position(|&b| b == b'\n')
                {
                    let next_line_start = self.cursor_pos + nl_pos + 1;
                    let next_line_len = self.buffer[next_line_start..self.buffer_len]
                        .iter()
                        .position(|&b| b == b'\n')
                        .unwrap_or(self.buffer_len - next_line_start);
                    self.cursor_pos = next_line_start + col.min(next_line_len);
                    NotepadAction::RedrawTextOnly
                } else {
                    self.cursor_pos = self.buffer_len;
                    NotepadAction::RedrawTextOnly
                }
            }
            KeyEvent::Backspace => {
                if self.cursor_pos > 0 {
                    for i in self.cursor_pos..self.buffer_len {
                        self.buffer[i - 1] = self.buffer[i];
                    }
                    self.cursor_pos -= 1;
                    self.buffer_len -= 1;
                    self.is_modified = true;
                    self.status_msg = "Dang chinh sua...";
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Enter => {
                if self.buffer_len < MAX_FILE_SIZE {
                    for i in (self.cursor_pos..self.buffer_len).rev() {
                        self.buffer[i + 1] = self.buffer[i];
                    }
                    self.buffer[self.cursor_pos] = b'\n';
                    self.cursor_pos += 1;
                    self.buffer_len += 1;
                    self.is_modified = true;
                    self.status_msg = "Dang chinh sua...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Da dat gioi han 512 bytes!";
                    NotepadAction::RedrawTextOnly
                }
            }
            KeyEvent::Char(c) => {
                if self.buffer_len < MAX_FILE_SIZE {
                    for i in (self.cursor_pos..self.buffer_len).rev() {
                        self.buffer[i + 1] = self.buffer[i];
                    }
                    self.buffer[self.cursor_pos] = c as u8;
                    self.cursor_pos += 1;
                    self.buffer_len += 1;
                    self.is_modified = true;
                    self.status_msg = "Dang chinh sua...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Da dat gioi han 512 bytes!";
                    NotepadAction::RedrawTextOnly
                }
            }
            _ => NotepadAction::None,
        }
    }

    pub fn handle_mouse_click(
        &mut self,
        mx: usize,
        my: usize,
        fs: &mut RamFileSystem,
    ) -> NotepadAction {
        let btn_y = self.win_y + 39;
        if my >= btn_y && my <= btn_y + 24 {
            // Nút Lưu [Ctrl+S]
            if mx >= self.win_x + 14 && mx <= self.win_x + 144 {
                self.save(fs);
                return NotepadAction::RedrawFullWindow;
            }
            // Nút Đóng [Esc]
            if mx >= self.win_x + 154 && mx <= self.win_x + 264 {
                return NotepadAction::Close;
            }
        }
        NotepadAction::None
    }

    // Vẽ toàn bộ cửa sổ Notepad
    pub fn render(&self, canvas: &mut GuiCanvas) {
        let win_x = self.win_x;
        let win_y = self.win_y;
        let win_w = self.win_w;
        let win_h = self.win_h;

        canvas.fill_rect(win_x, win_y, win_w, win_h, (0xF8, 0xFA, 0xFC));
        canvas.draw_border(win_x, win_y, win_w, win_h, (0x0F, 0x76, 0x6E));

        // Thanh tiêu đề màu xanh ngọc
        canvas.fill_rect(win_x, win_y, win_w, 34, (0x0F, 0x76, 0x6E));
        let fname = core::str::from_utf8(&self.title[..self.title_len]).unwrap_or("Untitled.txt");
        let mut title_buf = [0u8; 64];
        let mut cur = 0;
        let prefix = b"Easy Notepad - ";
        title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
        cur += prefix.len();
        let fname_bytes = fname.as_bytes();
        let cp_len = fname_bytes.len().min(title_buf.len() - cur - 10);
        title_buf[cur..cur + cp_len].copy_from_slice(&fname_bytes[..cp_len]);
        cur += cp_len;
        if self.is_modified {
            let mod_tag = b" (*Chua luu)";
            title_buf[cur..cur + mod_tag.len()].copy_from_slice(mod_tag);
            cur += mod_tag.len();
        }
        let full_title = core::str::from_utf8(&title_buf[..cur]).unwrap_or("Easy Notepad");
        canvas.draw_text(win_x + 14, win_y + 9, full_title, (0xFF, 0xFF, 0xFF), (0x0F, 0x76, 0x6E));

        // Nút Close [X] màu đỏ góc trên bên phải
        let close_x = win_x + win_w - 28;
        let close_y = win_y + 5;
        canvas.fill_rect(close_x, close_y, 22, 22, (0xDC, 0x26, 0x26));
        canvas.draw_text(close_x + 6, close_y + 3, "X", (0xFF, 0xFF, 0xFF), (0xDC, 0x26, 0x26));

        // Thanh công cụ
        canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, (0xE2, 0xE8, 0xF0));
        let btn_y = win_y + 39;
        draw_button(canvas, win_x + 14, btn_y, 130, "[Luu] (Ctrl+S)");
        draw_button(canvas, win_x + 154, btn_y, 110, "[Dong] (Esc)");

        // Thông tin dung lượng file
        let mut size_buf = [0u8; 16];
        let sz_str = format_file_size(self.buffer_len, &mut size_buf);
        canvas.draw_text(win_x + 280, win_y + 44, "Dung luong: ", (0x47, 0x55, 0x69), (0xE2, 0xE8, 0xF0));
        canvas.draw_text(win_x + 368, win_y + 44, sz_str, (0x0F, 0x76, 0x6E), (0xE2, 0xE8, 0xF0));
        canvas.draw_text(win_x + 420, win_y + 44, "/ 512 B", (0x64, 0x74, 0x8B), (0xE2, 0xE8, 0xF0));

        // Vẽ nội dung văn bản và thanh trạng thái
        self.render_text_area_only(canvas);
    }

    // CHỈ vẽ lại khung soạn thảo văn bản + thanh trạng thái (Dirty-Rect)
    pub fn render_text_area_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let win_x = self.win_x;
        let win_y = self.win_y;
        let win_w = self.win_w;
        let win_h = self.win_h;

        let box_x = win_x + 14;
        let box_y = win_y + 74;
        let box_w = win_w - 28;
        let box_h = win_h - 114;

        canvas.fill_rect(box_x, box_y, box_w, box_h, (0xFF, 0xFF, 0xFF));
        canvas.draw_border(box_x, box_y, box_w, box_h, (0x94, 0xA3, 0xB8));

        let pad_x = 12;
        let pad_y = 12;
        let line_height = 20;
        let char_width = 9;
        let mut cur_x = box_x + pad_x;
        let mut cur_y = box_y + pad_y;
        let max_text_x = box_x + box_w - pad_x - 12;
        let max_text_y = box_y + box_h - pad_y - 16;

        let mut char_str = [0u8; 4];

        for i in 0..self.buffer_len {
            if i == self.cursor_pos && cur_y <= max_text_y {
                canvas.fill_rect(cur_x, cur_y + 1, 2, 16, (0x0F, 0x76, 0x6E));
            }

            let b = self.buffer[i];
            if b == b'\n' {
                cur_y += line_height;
                cur_x = box_x + pad_x;
            } else if cur_y <= max_text_y {
                char_str[0] = b;
                if let Ok(s) = core::str::from_utf8(&char_str[..1]) {
                    canvas.draw_text(cur_x, cur_y, s, (0x0F, 0x17, 0x2A), (0xFF, 0xFF, 0xFF));
                }
                cur_x += char_width;
                if cur_x >= max_text_x {
                    cur_y += line_height;
                    cur_x = box_x + pad_x;
                }
            }
        }

        if self.cursor_pos == self.buffer_len && cur_y <= max_text_y {
            canvas.fill_rect(cur_x, cur_y + 1, 2, 16, (0x0F, 0x76, 0x6E));
        }

        let status_y = win_y + win_h - 34;
        canvas.fill_rect(win_x + 2, status_y, win_w - 4, 32, (0xE2, 0xE8, 0xF0));
        canvas.draw_text(
            win_x + 14,
            status_y + 8,
            self.status_msg,
            (0x0F, 0x17, 0x2A),
            (0xE2, 0xE8, 0xF0),
        );

        (box_x, box_y, box_w, win_h - 76)
    }
}

// ============================================================================
// ỨNG DỤNG "EASY EXPLORER" (KÉO THẢ CỬA SỔ & DESKTOP ICONS)
// ============================================================================
pub fn render_easy_explorer(
    canvas: &mut GuiCanvas,
    fs: &RamFileSystem,
    current_dir: usize,
    children: &[usize],
    children_count: usize,
    selected_idx: usize,
    mode: &AppMode,
    input_buf: &[u8; MAX_NAME_LEN],
    input_len: usize,
    status_msg: &str,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
) {
    canvas.fill_rect(win_x, win_y, win_w, win_h, (0xF4, 0xF6, 0xF8));
    canvas.draw_border(win_x, win_y, win_w, win_h, (0x2B, 0x57, 0x9A));

    // Thanh tiêu đề màu xanh (có thể kéo thả)
    canvas.fill_rect(win_x, win_y, win_w, 34, (0x2B, 0x57, 0x9A));
    canvas.draw_text(
        win_x + 14,
        win_y + 9,
        "Easy Explorer v1.4 - Keo tha Cua so & Desktop",
        (0xFF, 0xFF, 0xFF),
        (0x2B, 0x57, 0x9A),
    );

    // Nút Close [X] góc trên bên phải
    let close_x = win_x + win_w - 28;
    let close_y = win_y + 5;
    canvas.fill_rect(close_x, close_y, 22, 22, (0xDC, 0x26, 0x26));
    canvas.draw_text(close_x + 6, close_y + 3, "X", (0xFF, 0xFF, 0xFF), (0xDC, 0x26, 0x26));

    // Thanh công cụ gồm 6 nút (có + File [F])
    canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, (0xE1, 0xE6, 0xEB));
    let btn_y = win_y + 39;
    draw_button(canvas, win_x + 14, btn_y, 110, "+ Thu muc [N]");
    draw_button(canvas, win_x + 128, btn_y, 100, "+ File [F]");
    draw_button(canvas, win_x + 232, btn_y, 105, "Doi ten [R]");
    draw_button(canvas, win_x + 341, btn_y, 85, "Xoa [D]");
    draw_button(canvas, win_x + 430, btn_y, 95, "Mo [Enter]");
    draw_button(canvas, win_x + 529, btn_y, 125, "< Lui [Bksp]");

    // Thanh địa chỉ
    canvas.fill_rect(win_x + 14, win_y + 74, win_w - 28, 28, (0xFF, 0xFF, 0xFF));
    canvas.draw_border(win_x + 14, win_y + 74, win_w - 28, 28, (0xCB, 0xD5, 0xE1));
    
    let cur_folder_name = fs.nodes[current_dir].get_name();
    canvas.draw_text(
        win_x + 22,
        win_y + 80,
        "Thu muc hien tai: /",
        (0x47, 0x55, 0x69),
        (0xFF, 0xFF, 0xFF),
    );
    canvas.draw_text(
        win_x + 178,
        win_y + 80,
        cur_folder_name,
        (0x0F, 0x17, 0x2A),
        (0xFF, 0xFF, 0xFF),
    );

    // Danh sách tập tin & thư mục
    let list_x = win_x + 14;
    let list_y = win_y + 112;
    let list_w = win_w - 28;
    let list_h = win_h - 160;
    canvas.fill_rect(list_x, list_y, list_w, list_h, (0xFF, 0xFF, 0xFF));
    canvas.draw_border(list_x, list_y, list_w, list_h, (0xCB, 0xD5, 0xE1));

    if children_count == 0 {
        canvas.draw_text(
            list_x + 20,
            list_y + 20,
            "(Thu muc trong - Dung nut '+ Thu muc [N]' hoac '+ File [F]')",
            (0x94, 0xA3, 0xB8),
            (0xFF, 0xFF, 0xFF),
        );
    } else {
        let mut sz_buf = [0u8; 16];
        for i in 0..children_count.min(12) {
            let node_id = children[i];
            let is_dir = fs.nodes[node_id].is_dir;
            let row_y = list_y + 8 + i * 28;
            let is_selected = i == selected_idx;

            let (row_bg, text_fg) = if is_selected {
                ((0x25, 0x63, 0xEB), (0xFF, 0xFF, 0xFF))
            } else {
                ((0xFF, 0xFF, 0xFF), (0x1E, 0x29, 0x3B))
            };

            canvas.fill_rect(list_x + 4, row_y, list_w - 8, 26, row_bg);

            if is_dir {
                let icon_bg = (0xF5, 0x9E, 0x0B);
                canvas.fill_rect(list_x + 14, row_y + 5, 18, 14, icon_bg);
                canvas.fill_rect(list_x + 14, row_y + 3, 8, 3, icon_bg);
            } else {
                let icon_bg = (0x38, 0xBD, 0xF8);
                canvas.fill_rect(list_x + 15, row_y + 3, 15, 17, icon_bg);
                canvas.fill_rect(list_x + 18, row_y + 6, 9, 2, (0xFF, 0xFF, 0xFF));
                canvas.fill_rect(list_x + 18, row_y + 10, 9, 2, (0xFF, 0xFF, 0xFF));
                canvas.fill_rect(list_x + 18, row_y + 14, 6, 2, (0xFF, 0xFF, 0xFF));
            }

            canvas.draw_text(
                list_x + 42,
                row_y + 5,
                fs.nodes[node_id].get_name(),
                text_fg,
                row_bg,
            );

            if !is_dir {
                let sz_str = format_file_size(fs.nodes[node_id].content_len, &mut sz_buf);
                let tag_fg = if is_selected { (0xBA, 0xE6, 0xFD) } else { (0x64, 0x74, 0x8B) };
                canvas.draw_text(list_x + list_w - 100, row_y + 5, sz_str, tag_fg, row_bg);
            } else {
                let tag_fg = if is_selected { (0xFE, 0xF0, 0x8A) } else { (0x94, 0xA3, 0xB8) };
                canvas.draw_text(list_x + list_w - 100, row_y + 5, "<Folder>", tag_fg, row_bg);
            }
        }
    }

    // Thanh trạng thái
    let status_y = win_y + win_h - 36;
    canvas.fill_rect(win_x + 2, status_y, win_w - 4, 34, (0xE2, 0xE8, 0xF0));
    canvas.draw_text(
        win_x + 14,
        status_y + 9,
        status_msg,
        (0x0F, 0x17, 0x2A),
        (0xE2, 0xE8, 0xF0),
    );

    // Hộp thoại Popup tạo mới / đổi tên
    if *mode != AppMode::Normal {
        let dlg_w = 420;
        let dlg_h = 110;
        let dlg_x = win_x + (win_w - dlg_w) / 2;
        let dlg_y = win_y + (win_h - dlg_h) / 2;

        canvas.fill_rect(dlg_x + 4, dlg_y + 4, dlg_w, dlg_h, (0x00, 0x00, 0x00));
        canvas.fill_rect(dlg_x, dlg_y, dlg_w, dlg_h, (0xFF, 0xFF, 0xFF));
        canvas.draw_border(dlg_x, dlg_y, dlg_w, dlg_h, (0x25, 0x63, 0xEB));

        let title = match *mode {
            AppMode::CreatingFolder => "Tao thu muc moi (Enter = Luu, Esc = Huy):",
            AppMode::CreatingFile => "Tao file van ban moi (vi du note.txt):",
            AppMode::Renaming => "Doi ten (Enter = Luu, Esc = Huy):",
            AppMode::Normal => "",
        };
        canvas.draw_text(dlg_x + 16, dlg_y + 16, title, (0x1E, 0x29, 0x3B), (0xFF, 0xFF, 0xFF));

        render_dialog_input_only(canvas, win_x, win_y, win_w, win_h, input_buf, input_len);
    }
}

pub struct EasyExplorer {
    pub current_dir: usize,
    pub selected_idx: usize,
    pub mode: AppMode,
    pub input_buf: [u8; MAX_NAME_LEN],
    pub input_len: usize,
    pub status_msg: &'static str,
    pub win_x: usize,
    pub win_y: usize,
    pub win_w: usize,
    pub win_h: usize,
    pub is_visible: bool,
    pub is_dragging: bool,
    pub drag_offset_x: usize,
    pub drag_offset_y: usize,
    pub rendered_win_x: usize,
    pub rendered_win_y: usize,
    pub has_moved: bool,
    pub needs_full_redraw: bool,
    pub screen_w: usize,
    pub screen_h: usize,
    pub selected_desktop_icon: DesktopIcon,
    pub notepad: Option<EasyNotepad>,
}

impl EasyExplorer {
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        let win_w = 760.min(screen_w.saturating_sub(40));
        let win_h = 520.min(screen_h.saturating_sub(40));
        let win_x = (screen_w - win_w) / 2;
        let win_y = (screen_h - win_h) / 2;

        Self {
            current_dir: 0,
            selected_idx: 0,
            mode: AppMode::Normal,
            input_buf: [0u8; MAX_NAME_LEN],
            input_len: 0,
            status_msg: "San sang! Keo tha thanh tieu de hoac click dup icon Desktop.",
            win_x,
            win_y,
            win_w,
            win_h,
            is_visible: true,
            is_dragging: false,
            drag_offset_x: 0,
            drag_offset_y: 0,
            rendered_win_x: win_x,
            rendered_win_y: win_y,
            has_moved: false,
            needs_full_redraw: true,
            screen_w,
            screen_h,
            selected_desktop_icon: DesktopIcon::None,
            notepad: None,
        }
    }

    #[allow(dead_code)]
    pub fn window_rect(&self) -> (usize, usize, usize, usize) {
        (self.win_x, self.win_y, self.win_w, self.win_h)
    }

    // Mở file vào Easy Notepad từ icon Desktop
    pub fn open_notepad_from_desktop(&mut self, fs: &mut RamFileSystem) {
        let mut target = None;
        for i in 1..MAX_NODES {
            if fs.nodes[i].used && !fs.nodes[i].is_dir && fs.nodes[i].parent == 0 {
                target = Some(i);
                break;
            }
        }
        let target_idx = match target {
            Some(idx) => idx,
            None => fs.create_file(0, "note.txt", b"").unwrap_or(0),
        };
        self.is_visible = true;
        self.notepad = Some(EasyNotepad::open(
            target_idx,
            fs,
            self.win_x,
            self.win_y,
            self.win_w,
            self.win_h,
        ));
    }

    pub fn handle_event(
        &mut self,
        event: InputEvent,
        fs: &mut RamFileSystem,
        need_window_redraw: &mut bool,
        need_input_only_redraw: &mut bool,
        need_cursor_redraw: &mut bool,
    ) {
        // Xử lý sự kiện kéo thả chuột (Mouse Dragging)
        match event {
            InputEvent::MouseMove(mx, my) => {
                *need_cursor_redraw = true;
                if self.is_dragging {
                    let new_x = mx.saturating_sub(self.drag_offset_x).clamp(0, self.screen_w.saturating_sub(self.win_w));
                    let new_y = my.saturating_sub(self.drag_offset_y).clamp(0, self.screen_h.saturating_sub(self.win_h));
                    if new_x != self.win_x || new_y != self.win_y {
                        self.win_x = new_x;
                        self.win_y = new_y;
                        self.has_moved = true;
                        if let Some(ref mut notepad) = self.notepad {
                            notepad.win_x = new_x;
                            notepad.win_y = new_y;
                        }
                        *need_window_redraw = true;
                    }
                }
                return;
            }
            InputEvent::MouseLeftUp(_mx, _my) => {
                self.is_dragging = false;
                return;
            }
            _ => {}
        }

        // 1. Nếu đang mở Easy Notepad: ủy quyền sự kiện cho Notepad
        if let Some(ref mut notepad) = self.notepad {
            match event {
                InputEvent::MouseLeftClick(mx, my) => {
                    // Kiểm tra nút [X] đóng Notepad
                    let close_x = self.win_x + self.win_w - 28;
                    let close_y = self.win_y + 5;
                    if mx >= close_x && mx <= close_x + 22 && my >= close_y && my <= close_y + 22 {
                        self.notepad = None;
                        self.status_msg = "Da dong Easy Notepad.";
                        *need_window_redraw = true;
                        return;
                    }

                    // Nhấn giữ thanh tiêu đề để kéo Notepad
                    if my >= self.win_y && my <= self.win_y + 34 && mx >= self.win_x && mx < close_x {
                        self.is_dragging = true;
                        self.drag_offset_x = mx.saturating_sub(self.win_x);
                        self.drag_offset_y = my.saturating_sub(self.win_y);
                        return;
                    }

                    match notepad.handle_mouse_click(mx, my, fs) {
                        NotepadAction::Close => {
                            self.notepad = None;
                            self.status_msg = "Da dong Easy Notepad, quay lai Easy Explorer.";
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawFullWindow => {
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawTextOnly => {
                            *need_input_only_redraw = true;
                        }
                        NotepadAction::None => {}
                    }
                }
                InputEvent::Key(key) => {
                    match notepad.handle_key(key, fs) {
                        NotepadAction::Close => {
                            self.notepad = None;
                            self.status_msg = "Da dong Easy Notepad, quay lai Easy Explorer.";
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawFullWindow => {
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawTextOnly => {
                            *need_input_only_redraw = true;
                        }
                        NotepadAction::None => {}
                    }
                }
                _ => {}
            }
            return;
        }

        // 2. Nếu đang ở màn hình Desktop / Easy Explorer
        let mut children = [0usize; MAX_NODES];
        let mut children_count = 0;
        for i in 1..MAX_NODES {
            if fs.nodes[i].used && fs.nodes[i].parent == self.current_dir {
                children[children_count] = i;
                children_count += 1;
            }
        }
        if self.selected_idx >= children_count && children_count > 0 {
            self.selected_idx = children_count - 1;
        }

        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                // A. Nếu cửa sổ Explorer đang mở: kiểm tra tương tác cửa sổ
                if self.is_visible {
                    let close_x = self.win_x + self.win_w - 28;
                    let close_y = self.win_y + 5;
                    // Bấm nút [X] đóng cửa sổ Explorer
                    if mx >= close_x && mx <= close_x + 22 && my >= close_y && my <= close_y + 22 {
                        self.is_visible = false;
                        self.status_msg = "Da dong cua so Easy Explorer.";
                        *need_window_redraw = true;
                        return;
                    }

                    // Nhấn giữ thanh tiêu đề màu xanh để bắt đầu KÉO THẢ CỬA SỔ
                    if my >= self.win_y && my <= self.win_y + 34 && mx >= self.win_x && mx < close_x {
                        self.is_dragging = true;
                        self.drag_offset_x = mx.saturating_sub(self.win_x);
                        self.drag_offset_y = my.saturating_sub(self.win_y);
                        return;
                    }

                    // Tương tác thanh công cụ Explorer
                    if self.mode == AppMode::Normal {
                        let btn_y = self.win_y + 39;
                        if my >= btn_y && my <= btn_y + 24 {
                            // + Thu muc [N]
                            if mx >= self.win_x + 14 && mx <= self.win_x + 124 {
                                self.mode = AppMode::CreatingFolder;
                                self.input_buf = [0; MAX_NAME_LEN];
                                self.input_len = 0;
                                self.status_msg = "Dang nhap ten thu muc moi...";
                                *need_window_redraw = true;
                                return;
                            }
                            // + File [F]
                            else if mx >= self.win_x + 128 && mx <= self.win_x + 228 {
                                self.mode = AppMode::CreatingFile;
                                self.input_buf = [0; MAX_NAME_LEN];
                                let def_name = b"note.txt";
                                self.input_buf[..def_name.len()].copy_from_slice(def_name);
                                self.input_len = def_name.len();
                                self.status_msg = "Dang nhap ten file van ban (.txt)...";
                                *need_window_redraw = true;
                                return;
                            }
                            // Doi ten [R]
                            else if mx >= self.win_x + 232 && mx <= self.win_x + 337 {
                                if children_count > 0 {
                                    self.mode = AppMode::Renaming;
                                    let target = children[self.selected_idx];
                                    self.input_buf = fs.nodes[target].name;
                                    self.input_len = fs.nodes[target].name_len;
                                    self.status_msg = "Dang doi ten...";
                                    *need_window_redraw = true;
                                }
                                return;
                            }
                            // Xoa [D]
                            else if mx >= self.win_x + 341 && mx <= self.win_x + 426 {
                                if children_count > 0 {
                                    let target = children[self.selected_idx];
                                    fs.delete_node(target);
                                    self.status_msg = "Da xoa thanh cong!";
                                    *need_window_redraw = true;
                                }
                                return;
                            }
                            // Mo [Enter]
                            else if mx >= self.win_x + 430 && mx <= self.win_x + 525 {
                                if children_count > 0 {
                                    let target = children[self.selected_idx];
                                    if fs.nodes[target].is_dir {
                                        self.current_dir = target;
                                        self.selected_idx = 0;
                                        self.status_msg = "Da mo thu muc.";
                                    } else {
                                        self.notepad = Some(EasyNotepad::open(
                                            target,
                                            fs,
                                            self.win_x,
                                            self.win_y,
                                            self.win_w,
                                            self.win_h,
                                        ));
                                    }
                                    *need_window_redraw = true;
                                }
                                return;
                            }
                            // < Lui [Bksp]
                            else if mx >= self.win_x + 529 && mx <= self.win_x + 654 {
                                if self.current_dir != 0 {
                                    self.current_dir = fs.nodes[self.current_dir].parent;
                                    self.selected_idx = 0;
                                    self.status_msg = "Da quay lai thu muc cha.";
                                    *need_window_redraw = true;
                                }
                                return;
                            }
                        }

                        // Danh sách file/thư mục trong cửa sổ
                        let list_x = self.win_x + 14;
                        let list_y = self.win_y + 112;
                        let list_w = self.win_w - 28;
                        if mx >= list_x && mx <= list_x + list_w && my >= list_y + 8 && my <= list_y + self.win_h - 160 {
                            let clicked_row = (my - (list_y + 8)) / 28;
                            if clicked_row < children_count.min(12) {
                                if self.selected_idx == clicked_row {
                                    let target = children[clicked_row];
                                    if fs.nodes[target].is_dir {
                                        self.current_dir = target;
                                        self.selected_idx = 0;
                                        self.status_msg = "Da mo thu muc (Click dup).";
                                    } else {
                                        self.notepad = Some(EasyNotepad::open(
                                            target,
                                            fs,
                                            self.win_x,
                                            self.win_y,
                                            self.win_w,
                                            self.win_h,
                                        ));
                                    }
                                } else {
                                    self.selected_idx = clicked_row;
                                    let target = children[clicked_row];
                                    if fs.nodes[target].is_dir {
                                        self.status_msg = "Da chon thu muc. Click them lan nua de mo!";
                                    } else {
                                        self.status_msg = "Da chon file .txt. Click them lan nua de mo Notepad!";
                                    }
                                }
                                *need_window_redraw = true;
                                return;
                            }
                        }
                    }
                }

                // B. Kiểm tra click vào Icon ngoài màn hình Desktop
                // Icon 1: My Computer tại (20, 20) -> w: 96, h: 84
                if mx >= 20 && mx <= 116 && my >= 20 && my <= 104 {
                    if self.selected_desktop_icon == DesktopIcon::MyComputer {
                        // CLICK ĐÚP: Mở My Computer
                        self.is_visible = true;
                        self.current_dir = 0;
                        self.selected_idx = 0;
                        self.status_msg = "Da mo My Computer (Click dup Desktop Icon)!";
                    } else {
                        self.selected_desktop_icon = DesktopIcon::MyComputer;
                    }
                    *need_window_redraw = true;
                    return;
                }
                // Icon 2: Easy Notepad tại (20, 114) -> w: 96, h: 84
                else if mx >= 20 && mx <= 116 && my >= 114 && my <= 198 {
                    if self.selected_desktop_icon == DesktopIcon::EasyNotepad {
                        // CLICK ĐÚP: Mở Easy Notepad
                        self.open_notepad_from_desktop(fs);
                    } else {
                        self.selected_desktop_icon = DesktopIcon::EasyNotepad;
                    }
                    *need_window_redraw = true;
                    return;
                }
                // Click ra vùng trống Desktop: bỏ chọn icon
                else if !self.is_visible || mx < self.win_x || mx > self.win_x + self.win_w || my < self.win_y || my > self.win_y + self.win_h {
                    if self.selected_desktop_icon != DesktopIcon::None {
                        self.selected_desktop_icon = DesktopIcon::None;
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::Key(key) => {
                if !self.is_visible {
                    if key == KeyEvent::Enter {
                        if self.selected_desktop_icon == DesktopIcon::MyComputer {
                            self.is_visible = true;
                            self.current_dir = 0;
                            self.selected_idx = 0;
                            *need_window_redraw = true;
                        } else if self.selected_desktop_icon == DesktopIcon::EasyNotepad {
                            self.open_notepad_from_desktop(fs);
                            *need_window_redraw = true;
                        }
                    }
                    return;
                }

                match self.mode {
                    AppMode::Normal => match key {
                        KeyEvent::Up => {
                            if self.selected_idx > 0 {
                                self.selected_idx -= 1;
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Down => {
                            if self.selected_idx + 1 < children_count {
                                self.selected_idx += 1;
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Enter => {
                            if children_count > 0 {
                                let target = children[self.selected_idx];
                                if fs.nodes[target].is_dir {
                                    self.current_dir = target;
                                    self.selected_idx = 0;
                                    self.status_msg = "Da mo thu muc.";
                                } else {
                                    self.notepad = Some(EasyNotepad::open(
                                        target,
                                        fs,
                                        self.win_x,
                                        self.win_y,
                                        self.win_w,
                                        self.win_h,
                                    ));
                                }
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Backspace => {
                            if self.current_dir != 0 {
                                self.current_dir = fs.nodes[self.current_dir].parent;
                                self.selected_idx = 0;
                                self.status_msg = "Da quay lai thu muc cha.";
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Char('n') | KeyEvent::Char('N') => {
                            self.mode = AppMode::CreatingFolder;
                            self.input_buf = [0; MAX_NAME_LEN];
                            self.input_len = 0;
                            self.status_msg = "Dang nhap ten thu muc moi...";
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char('f') | KeyEvent::Char('F') => {
                            self.mode = AppMode::CreatingFile;
                            self.input_buf = [0; MAX_NAME_LEN];
                            let def_name = b"note.txt";
                            self.input_buf[..def_name.len()].copy_from_slice(def_name);
                            self.input_len = def_name.len();
                            self.status_msg = "Dang nhap ten file van ban (.txt)...";
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char('r') | KeyEvent::Char('R') => {
                            if children_count > 0 {
                                self.mode = AppMode::Renaming;
                                let target = children[self.selected_idx];
                                self.input_buf = fs.nodes[target].name;
                                self.input_len = fs.nodes[target].name_len;
                                self.status_msg = "Dang doi ten...";
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Char('d') | KeyEvent::Char('D') => {
                            if children_count > 0 {
                                let target = children[self.selected_idx];
                                fs.delete_node(target);
                                self.status_msg = "Da xoa thanh cong!";
                                *need_window_redraw = true;
                            }
                        }
                        _ => {}
                    },
                    AppMode::CreatingFolder | AppMode::CreatingFile | AppMode::Renaming => match key {
                        KeyEvent::Esc => {
                            self.mode = AppMode::Normal;
                            self.status_msg = "Da huy thao tac.";
                            *need_window_redraw = true;
                        }
                        KeyEvent::Backspace => {
                            if self.input_len > 0 {
                                self.input_len -= 1;
                                *need_input_only_redraw = true;
                            }
                        }
                        KeyEvent::Enter => {
                            if self.input_len > 0 {
                                let name_str = core::str::from_utf8(&self.input_buf[..self.input_len])
                                    .unwrap_or("Untitled");
                                match self.mode {
                                    AppMode::CreatingFolder => {
                                        fs.create_folder(self.current_dir, name_str);
                                        self.status_msg = "Da tao thu muc moi thanh cong!";
                                    }
                                    AppMode::CreatingFile => {
                                        fs.create_file(self.current_dir, name_str, b"");
                                        self.status_msg = "Da tao file van ban moi thanh cong!";
                                    }
                                    AppMode::Renaming => {
                                        if children_count > 0 {
                                            let target = children[self.selected_idx];
                                            fs.nodes[target].set_name(name_str);
                                            self.status_msg = "Da cap nhat ten!";
                                        }
                                    }
                                    AppMode::Normal => {}
                                }
                            }
                            self.mode = AppMode::Normal;
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char(c) => {
                            if self.input_len < MAX_NAME_LEN - 1 {
                                self.input_buf[self.input_len] = c as u8;
                                self.input_len += 1;
                                *need_input_only_redraw = true;
                            }
                        }
                        _ => {}
                    },
                }
            }
            _ => {}
        }
    }

    // Vẽ toàn cảnh Desktop, các Icon và Cửa sổ hiện hành (Tối ưu Dirty-Rect siêu tốc)
    pub fn render_scene(&mut self, canvas: &mut GuiCanvas, fs: &RamFileSystem) -> (usize, usize, usize, usize) {
        serial_println!("[GUI] render_scene start");
        if self.needs_full_redraw || !self.has_moved {
            // Vẽ toàn bộ màn hình Desktop khi vừa khởi động, đổi trạng thái hoặc đóng mở cửa sổ
            serial_println!("[GUI] calling draw_desktop");
            draw_desktop(canvas, self.screen_w, self.screen_h, self.selected_desktop_icon);
            serial_println!("[GUI] draw_desktop done");
            self.needs_full_redraw = false;
        } else {
            // KHI KÉO THẢ: CHỈ xóa đúng vùng cửa sổ cũ trước đó bằng màu nền Desktop (SIÊU TỐC!)
            canvas.fill_rect(
                self.rendered_win_x,
                self.rendered_win_y,
                self.win_w + 10,
                self.win_h + 10,
                (0x18, 0x28, 0x38),
            );

            // Nếu vùng cửa sổ cũ hoặc mới đè lên 2 icon Desktop (x <= 120, y <= 210), vẽ lại 2 icon
            if (self.rendered_win_x <= 120 && self.rendered_win_y <= 210)
                || (self.win_x <= 120 && self.win_y <= 210)
            {
                draw_desktop_icons(canvas, self.selected_desktop_icon);
            }
        }

        // 2. Nếu Notepad đang mở
        if let Some(ref notepad) = self.notepad {
            canvas.fill_rect(self.win_x + 6, self.win_y + 6, self.win_w, self.win_h, (0x0A, 0x10, 0x18));
            notepad.render(canvas);
        }
        // 3. Nếu Easy Explorer đang hiển thị
        else if self.is_visible {
            canvas.fill_rect(self.win_x + 6, self.win_y + 6, self.win_w, self.win_h, (0x0A, 0x10, 0x18));

            let mut children = [0usize; MAX_NODES];
            let mut children_count = 0;
            for i in 1..MAX_NODES {
                if fs.nodes[i].used && fs.nodes[i].parent == self.current_dir {
                    children[children_count] = i;
                    children_count += 1;
                }
            }
            let selected = if self.selected_idx >= children_count && children_count > 0 {
                children_count - 1
            } else {
                self.selected_idx
            };

            render_easy_explorer(
                canvas,
                fs,
                self.current_dir,
                &children,
                children_count,
                selected,
                &self.mode,
                &self.input_buf,
                self.input_len,
                self.status_msg,
                self.win_x,
                self.win_y,
                self.win_w,
                self.win_h,
            );
        }

        // 4. Tính toán vùng Dirty-Rect bao quanh vị trí cũ và mới
        let dirty = if self.has_moved {
            self.has_moved = false;
            let mut x1 = self.rendered_win_x.min(self.win_x);
            let mut y1 = self.rendered_win_y.min(self.win_y);
            let x2 = (self.rendered_win_x.max(self.win_x) + self.win_w + 10).min(self.screen_w);
            let y2 = (self.rendered_win_y.max(self.win_y) + self.win_h + 10).min(self.screen_h);
            if (self.rendered_win_x <= 120 && self.rendered_win_y <= 210)
                || (self.win_x <= 120 && self.win_y <= 210)
            {
                x1 = x1.min(20);
                y1 = y1.min(20);
            }
            (x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
        } else {
            (0, 0, self.screen_w, self.screen_h)
        };

        self.rendered_win_x = self.win_x;
        self.rendered_win_y = self.win_y;

        dirty
    }

    pub fn render_dialog_input_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        if let Some(ref notepad) = self.notepad {
            return notepad.render_text_area_only(canvas);
        }

        render_dialog_input_only(
            canvas,
            self.win_x,
            self.win_y,
            self.win_w,
            self.win_h,
            &self.input_buf,
            self.input_len,
        )
    }
}

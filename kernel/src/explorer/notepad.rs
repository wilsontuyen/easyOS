use crate::canvas::GuiCanvas;
use crate::clipboard;
use crate::ps2::KeyEvent;
use crate::scrollbar;
use crate::text_navigation;
use crate::text;
use crate::vfs::{File, NAME_CAPACITY as MAX_NAME_LEN, NodeId, Vfs};
use super::draw_button;
use super::format_file_size;

const EDITOR_BUFFER_SIZE: usize = 512;
const TEXT_CHAR_WIDTH: usize = 9;
const TEXT_LINE_HEIGHT: usize = 20;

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
    pub file_idx: NodeId,
    pub title: [u8; MAX_NAME_LEN],
    pub title_len: usize,
    pub buffer: [u8; EDITOR_BUFFER_SIZE],
    pub buffer_len: usize,
    pub cursor_pos: usize,
    pub(super) scroll_row: usize,
    pub(super) scroll: crate::scrollbar::ScrollState,
    pub(super) preferred_column: Option<usize>,
    selection_anchor: Option<usize>,
    pub status_msg: &'static str,
    pub is_modified: bool,
    pub win_x: usize,
    pub win_y: usize,
    pub win_w: usize,
    pub win_h: usize,
}

impl EasyNotepad {
    pub fn open(
        file_idx: NodeId,
        fs: &mut Vfs,
        win_x: usize,
        win_y: usize,
        win_w: usize,
        win_h: usize,
    ) -> Result<Self,&'static str> {
        let node = fs.stat(file_idx)?;
        if node.is_dir{return Err("Không thể soạn thảo thư mục.");}
        if node.size>EDITOR_BUFFER_SIZE as u64{return Err("Tệp vượt bộ đệm 512 byte của Ghi chú.");}
        let mut title = [0u8; MAX_NAME_LEN];
        title[..node.name.text().len()].copy_from_slice(node.name.text().as_bytes());

        let mut buffer = [0u8; EDITOR_BUFFER_SIZE];
        let mut buffer_len = node.size as usize;
        {
            let mut file = fs.open(file_idx)?;
            let mut copied = 0;
            while copied < buffer_len {
                let n = file.read(&mut buffer[copied..buffer_len])?;
                if n == 0 {
                    return Err("Tệp kết thúc sớm khi đọc.");
                }
                copied += n;
            }
        }

        core::str::from_utf8(&buffer[..buffer_len]).map_err(|_| "Tệp không phải văn bản UTF-8 hợp lệ.")?;
        if buffer[..buffer_len].starts_with(&[0xef, 0xbb, 0xbf]) {
            buffer.copy_within(3..buffer_len, 0);
            buffer_len -= 3;
        }

        let mut editor = Self {
            file_idx,
            title,
            title_len: node.name.text().len(),
            buffer,
            buffer_len,
            cursor_pos: buffer_len,
            scroll_row: 0,
            scroll: crate::scrollbar::ScrollState::new(),
            preferred_column: None,
            selection_anchor: None,
            status_msg: "Sẵn sàng. Nhấn Ctrl+S để lưu, [Đóng]/Esc để quay lại.",
            is_modified: false,
            win_x,
            win_y,
            win_w,
            win_h,
        };
        editor.ensure_cursor_visible();
        Ok(editor)
    }

    pub fn save(&mut self, fs: &mut Vfs) {
        if !fs.stat(self.file_idx).is_ok_and(|meta|!meta.is_dir) {
            self.status_msg = "Tệp đã bị xóa/thay thế. Nội dung chưa được lưu.";
            return;
        }
        if let Err(err) = fs.write_file(self.file_idx, &self.buffer[..self.buffer_len]) {
            self.status_msg = err;
            return;
        }
        self.is_modified = false;
        self.status_msg = "Đã lưu tệp thành công! (Ctrl+S)";
    }

    pub(super) fn text_columns(&self) -> usize {
        (self.win_w.saturating_sub(52) / TEXT_CHAR_WIDTH).max(1)
    }

    pub(super) fn text_rows(&self) -> usize {
        (self.win_h.saturating_sub(138) / TEXT_LINE_HEIGHT).max(1)
    }

    fn move_cursor_rows(&mut self, up: bool, rows: usize) {
        let text = &self.buffer[..self.buffer_len];
        let columns = self.text_columns();
        let (row, column) = text_navigation::position(text, columns, self.cursor_pos);
        let column = *self.preferred_column.get_or_insert(column);
        self.cursor_pos = if up && rows > row {
            0
        } else {
            let target = if up { row - rows } else { row.saturating_add(rows) };
            text_navigation::index_at(text, columns, target, column)
        };
    }

    pub(super) fn ensure_cursor_visible(&mut self) {
        let text = &self.buffer[..self.buffer_len];
        let columns = self.text_columns();
        let visible_rows = self.text_rows();
        let row = text_navigation::position(text, columns, self.cursor_pos).0;
        if row < self.scroll_row {
            self.scroll_row = row;
        } else if row >= self.scroll_row + visible_rows {
            self.scroll_row = row + 1 - visible_rows;
        }
        let total_rows = text_navigation::position(text, columns, self.buffer_len).0 + 1;
        self.scroll_row = self.scroll_row.min(total_rows.saturating_sub(visible_rows));
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        self.selection_anchor.and_then(|anchor| {
            if anchor == self.cursor_pos { None } else {
                Some((anchor.min(self.cursor_pos), anchor.max(self.cursor_pos)))
            }
        })
    }

    fn delete_selection(&mut self) -> bool {
        let range = self.selection_range();
        self.selection_anchor = None;
        if let Some((start, end)) = range {
            self.buffer.copy_within(end..self.buffer_len, start);
            self.buffer_len -= end - start;
            self.cursor_pos = start;
            self.is_modified = true;
            self.status_msg = "Đang chỉnh sửa...";
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, fs: &mut Vfs) -> NotepadAction {
        let selection = self.selection_range();
        if matches!(key, KeyEvent::Left | KeyEvent::Right | KeyEvent::Up | KeyEvent::Down
            | KeyEvent::Home | KeyEvent::End | KeyEvent::CtrlHome | KeyEvent::CtrlEnd
            | KeyEvent::PageUp | KeyEvent::PageDown) {
            self.selection_anchor = None;
        }
        if !matches!(key, KeyEvent::Up | KeyEvent::Down | KeyEvent::PageUp | KeyEvent::PageDown) {
            self.preferred_column = None;
        }
        let action = match key {
            KeyEvent::Ctrl('a') => {
                self.selection_anchor = if self.buffer_len > 0 { Some(0) } else { None };
                self.cursor_pos = self.buffer_len;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Ctrl('s') => {
                self.save(fs);
                NotepadAction::RedrawFullWindow
            }
            KeyEvent::Ctrl('v') => crate::clipboard::with_text(|text| {
                let removed=selection.map_or(0,|(start,end)|end-start);
                if self.buffer_len-removed+text.len()>EDITOR_BUFFER_SIZE {
                    self.status_msg="Bộ nhớ tạm vượt giới hạn tệp (512 byte).";
                    return NotepadAction::RedrawFullWindow;
                }
                self.delete_selection();
                self.buffer.copy_within(self.cursor_pos..self.buffer_len,self.cursor_pos+text.len());
                self.buffer[self.cursor_pos..self.cursor_pos+text.len()].copy_from_slice(text.as_bytes());
                self.buffer_len+=text.len();self.cursor_pos+=text.len();self.is_modified=true;
                self.status_msg="Đã dán nội dung từ bộ nhớ tạm.";
                NotepadAction::RedrawTextOnly
            }),
            KeyEvent::Esc => {
                if selection.is_some() {
                    self.selection_anchor = None;
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::Close
                }
            }
            KeyEvent::Left => {
                if let Some((start, _)) = selection {
                    self.cursor_pos = start;
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos > 0 {
                    self.cursor_pos = crate::text::previous(&self.buffer[..self.buffer_len], self.cursor_pos);
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Right => {
                if let Some((_, end)) = selection {
                    self.cursor_pos = end;
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos < self.buffer_len {
                    self.cursor_pos = crate::text::next(&self.buffer[..self.buffer_len], self.cursor_pos);
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Up => {
                self.move_cursor_rows(true, 1);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Down => {
                self.move_cursor_rows(false, 1);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Home => {
                self.cursor_pos = text_navigation::line_start(&self.buffer[..self.buffer_len], self.cursor_pos);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::End => {
                self.cursor_pos = text_navigation::line_end(&self.buffer[..self.buffer_len], self.cursor_pos);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::CtrlHome => {
                self.cursor_pos = 0;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::CtrlEnd => {
                self.cursor_pos = self.buffer_len;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::PageUp => {
                let rows = self.text_rows();
                self.move_cursor_rows(true, rows);
                self.scroll_row = self.scroll_row.saturating_sub(rows);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::PageDown => {
                let rows = self.text_rows();
                self.move_cursor_rows(false, rows);
                self.scroll_row = self.scroll_row.saturating_add(rows);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Backspace => {
                if self.delete_selection() {
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos > 0 {
                    let previous = crate::text::previous(&self.buffer[..self.buffer_len], self.cursor_pos);
                    self.buffer.copy_within(self.cursor_pos..self.buffer_len, previous);
                    self.buffer_len -= self.cursor_pos - previous;
                    self.cursor_pos = previous;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Delete => {
                if self.delete_selection() {
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos < self.buffer_len {
                    let next = crate::text::next(&self.buffer[..self.buffer_len], self.cursor_pos);
                    self.buffer.copy_within(next..self.buffer_len, self.cursor_pos);
                    self.buffer_len -= next - self.cursor_pos;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Enter => {
                self.delete_selection();
                if self.buffer_len < EDITOR_BUFFER_SIZE {
                    for i in (self.cursor_pos..self.buffer_len).rev() {
                        self.buffer[i + 1] = self.buffer[i];
                    }
                    self.buffer[self.cursor_pos] = b'\n';
                    self.cursor_pos += 1;
                    self.buffer_len += 1;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Đã đạt giới hạn 512 byte!";
                    NotepadAction::RedrawTextOnly
                }
            }
            KeyEvent::Char(c) => {
                let mut encoded = [0u8; 4];
                let bytes = c.encode_utf8(&mut encoded).as_bytes();
                let removed = selection.map_or(0, |(a, b)| b - a);
                if self.buffer_len - removed + bytes.len() <= EDITOR_BUFFER_SIZE {
                    self.delete_selection();
                    self.buffer.copy_within(self.cursor_pos..self.buffer_len, self.cursor_pos + bytes.len());
                    self.buffer[self.cursor_pos..self.cursor_pos + bytes.len()].copy_from_slice(bytes);
                    self.cursor_pos += bytes.len();
                    self.buffer_len += bytes.len();
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Đã đạt giới hạn 512 byte!";
                    NotepadAction::RedrawFullWindow
                }
            }
            _ => NotepadAction::None,
        };
        self.ensure_cursor_visible();
        action
    }

    fn total_text_rows(&self) -> usize {
        text_navigation::position(&self.buffer[..self.buffer_len], self.text_columns(), self.buffer_len).0 + 1
    }

    pub fn handle_mouse_up(&mut self) {
        self.scroll.on_up();
    }

    pub fn clear_hover(&mut self) -> bool {
        self.scroll.clear_hover()
    }

    pub fn poll_hover(&mut self) -> bool {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        if let Some(next) = self.scroll.poll_hover(self.scroll_row, total, rows) {
            self.scroll_row = next;
            true
        } else {
            false
        }
    }

    pub fn handle_mouse_move(&mut self, mx: usize, my: usize) -> bool {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        let sb_x = self.win_x + self.win_w.saturating_sub(29);
        let (moved, hover_changed) = self.scroll.on_move(
            mx, my, sb_x, self.win_y + 76, self.win_h.saturating_sub(118), self.scroll_row, total, rows,
        );
        if let Some(next) = moved {
            self.scroll_row = next;
            return true;
        }
        hover_changed
    }

    pub fn handle_mouse_click(
        &mut self,
        mx: usize,
        my: usize,
        fs: &mut Vfs,
    ) -> NotepadAction {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        let sb_x = self.win_x + self.win_w.saturating_sub(29);
        if let Some(next) = self.scroll.on_click(
            mx, my, sb_x, self.win_y + 76, self.win_h.saturating_sub(118), self.scroll_row, total, rows,
        ) {
            self.scroll_row = next;
            return NotepadAction::RedrawFullWindow;
        }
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

        canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::NEUTRAL_50);
        canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::TEAL_700);

        // Thanh tiêu đề màu xanh ngọc
        canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::TEAL_700);
        let fname = core::str::from_utf8(&self.title[..self.title_len]).unwrap_or("Untitled.txt");
        let mut title_buf = [0u8; 64];
        let mut cur = 0;
        let prefix = crate::i18n::tr("Ghi chú - ").as_bytes();
        title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
        cur += prefix.len();
        let fname_bytes = fname.as_bytes();
        let cp_len = crate::text::prefix_len(fname, title_buf.len() - cur - crate::i18n::tr(" (*Chưa lưu)").len());
        title_buf[cur..cur + cp_len].copy_from_slice(&fname_bytes[..cp_len]);
        cur += cp_len;
        if self.is_modified {
            let mod_tag = crate::i18n::tr(" (*Chưa lưu)").as_bytes();
            title_buf[cur..cur + mod_tag.len()].copy_from_slice(mod_tag);
            cur += mod_tag.len();
        }
        let full_title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Ghi chú"));
        canvas.draw_text(win_x + 14, win_y + 9, full_title, crate::theme::WHITE, crate::theme::TEAL_700);

        // Nút Close [X] màu đỏ góc trên bên phải
        let close_x = win_x + win_w - 28;
        let close_y = win_y + 5;
        canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

        // Thanh công cụ
        canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::NEUTRAL_200);
        let btn_y = win_y + 39;
        draw_button(canvas, win_x + 14, btn_y, 130, crate::i18n::tr("[Lưu] (Ctrl+S)"));
        draw_button(canvas, win_x + 154, btn_y, 110, crate::i18n::tr("[Đóng] (Esc)"));

        // Thông tin dung lượng file
        let mut size_buf = [0u8; 16];
        let sz_str = format_file_size(self.buffer_len, &mut size_buf);
        canvas.draw_text(win_x + 280, win_y + 44, crate::i18n::tr("Dung lượng: "), crate::theme::NEUTRAL_600, crate::theme::NEUTRAL_200);
        canvas.draw_text(win_x + 368, win_y + 44, sz_str, crate::theme::TEAL_700, crate::theme::NEUTRAL_200);
        canvas.draw_text(win_x + 420, win_y + 44, "/ 512 B", crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_200);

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

        canvas.fill_rect(box_x, box_y, box_w, box_h, crate::theme::WHITE);
        canvas.draw_border(box_x, box_y, box_w, box_h, crate::theme::NEUTRAL_400);

        let columns = self.text_columns();
        let visible_rows = self.text_rows();
        let (mut row, mut column) = (0, 0);
        let selection = self.selection_range();
        let text = core::str::from_utf8(&self.buffer[..self.buffer_len]).unwrap_or("");
        for (i, ch) in crate::text::cell_indices(text).chain(core::iter::once((self.buffer_len, '\0'))) {
            if row >= self.scroll_row && row < self.scroll_row + visible_rows {
                let cur_x = box_x + 12 + column * TEXT_CHAR_WIDTH;
                let cur_y = box_y + 12 + (row - self.scroll_row) * TEXT_LINE_HEIGHT;
                let selected = selection.map_or(false, |(start, end)| i >= start && i < end);
                let (foreground, background) = if selected {
                    (crate::theme::WHITE, crate::theme::ACCENT)
                } else {
                    (crate::theme::NEUTRAL_900, crate::theme::WHITE)
                };
                if selected {
                    canvas.fill_rect(cur_x, cur_y, TEXT_CHAR_WIDTH, TEXT_LINE_HEIGHT, background);
                }
                if i < self.buffer_len && self.buffer[i] != b'\n' {
                    let mut encoded = [0u8; 4];
                    canvas.draw_text(cur_x, cur_y, ch.encode_utf8(&mut encoded), foreground, background);
                }
                if i == self.cursor_pos {
                    canvas.fill_rect(cur_x, cur_y + 1, 2, 16, crate::theme::TEAL_700);
                }
            }
            if i < self.buffer_len {
                if self.buffer[i] == b'\n' || column + 1 == columns {
                    row += 1;
                    column = 0;
                } else {
                    column += 1;
                }
            }
        }

        let total_rows = self.total_text_rows();
        crate::scrollbar::draw_with_state(
            canvas,
            win_x + win_w.saturating_sub(29),
            box_y + 2,
            box_h.saturating_sub(4),
            self.scroll_row,
            total_rows,
            visible_rows,
            self.scroll.hover,
        );

        let status_y = win_y + win_h - 34;
        canvas.fill_rect(win_x + 2, status_y, win_w - 4, 32, crate::theme::NEUTRAL_200);
        canvas.draw_text(
            win_x + 14,
            status_y + 8, crate::i18n::tr(self.status_msg),
            crate::theme::NEUTRAL_900,
            crate::theme::NEUTRAL_200,
        );

        (box_x, box_y, box_w, win_h - 76)
    }
}

use crate::{
    canvas::GuiCanvas,
    clipboard,
    vfs::{Vfs, NodeId, MAX_DIRECTORY_ENTRIES as MAX_NODES, PATH_CAPACITY},
    ps2::{InputEvent, KeyEvent},
};

pub enum Action {
    None,
    Consumed,
    Navigate,
}
pub struct AddressBar {
    bytes: [u8; PATH_CAPACITY],
    len: usize,
    cursor: usize,
    selected: bool,
    pub editing: bool,
}
impl AddressBar {
    pub const fn new() -> Self {
        Self {
            bytes: [0; PATH_CAPACITY],
            len: 0,
            cursor: 0,
            selected: false,
            editing: false,
        }
    }
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
    pub fn close(&mut self) {
        self.editing = false;
        self.selected = false;
    }
    fn begin(&mut self, fs: &Vfs, directory: NodeId) -> Result<(), &'static str> {
        self.len = fs.path(directory, &mut self.bytes)?.len();
        self.cursor = self.len;
        self.selected = true;
        self.editing = true;
        Ok(())
    }
    fn replace(&mut self, value: &str) -> Result<(), &'static str> {
        let removed = if self.selected { self.len } else { 0 };
        if self.len - removed + value.len() > PATH_CAPACITY {
            return Err("Đường dẫn quá dài.");
        }
        if self.selected {
            self.len = 0;
            self.cursor = 0;
            self.selected = false;
        }
        self.bytes
            .copy_within(self.cursor..self.len, self.cursor + value.len());
        self.bytes[self.cursor..self.cursor + value.len()].copy_from_slice(value.as_bytes());
        self.len += value.len();
        self.cursor += value.len();
        Ok(())
    }
    fn previous(&self) -> usize {
        self.text()[..self.cursor]
            .char_indices()
            .last()
            .map_or(0, |(i, _)| i)
    }
    fn next(&self) -> usize {
        self.text()[self.cursor..]
            .chars()
            .next()
            .map_or(self.len, |c| self.cursor + c.len_utf8())
    }
    fn copy_path(fs: &Vfs, directory: NodeId) -> Result<(), &'static str> {
        let mut path = [0; PATH_CAPACITY];
        let text = fs.path(directory, &mut path)?;
        clipboard::set(text)?;
        crate::serial_println!("[PATH] copied {}", text);
        Ok(())
    }
    pub fn handle(
        &mut self,
        event: InputEvent,
        fs: &Vfs,
        directory: NodeId,
        x: usize,
        y: usize,
        w: usize,
        status: &mut &'static str,
    ) -> Action {
        let (bx, by, bw) = Self::rect(x, y, w);
        if matches!(event,InputEvent::MouseLeftClick(mx,my) if (x+w-114..x+w-14).contains(&mx)&&(by..by+28).contains(&my))
        {
            *status = match Self::copy_path(fs, directory) {
                Ok(()) => "Đã sao chép đường dẫn. Ctrl+V để dán.",
                Err(e) => e,
            };
            return Action::Consumed;
        }
        if self.editing {
            if let InputEvent::MouseLeftClick(mx, my) = event {
                if (bx..bx + bw).contains(&mx) && (by..by + 28).contains(&my) {
                    let columns = bw.saturating_sub(16) / 7;
                    let cursor_column = self.text()[..self.cursor].chars().count();
                    let first = cursor_column.saturating_sub(columns.saturating_sub(1));
                    let column = first + (mx.saturating_sub(bx + 7) + 3) / 7;
                    self.cursor = self
                        .text()
                        .char_indices()
                        .nth(column)
                        .map_or(self.len, |(i, _)| i);
                    self.selected = false;
                    return Action::Consumed;
                }
            }
        }
        if matches!(event, InputEvent::Key(KeyEvent::Ctrl('l')))
            || matches!(event,InputEvent::MouseLeftClick(mx,my) if (bx..bx+bw).contains(&mx)&&(by..by+28).contains(&my))
        {
            if let Err(e) = self.begin(fs, directory) {
                *status = e;
            }
            return Action::Consumed;
        }
        if !self.editing {
            return Action::None;
        }
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.close();
                *status = "Đã hủy sửa đường dẫn.";
            }
            InputEvent::Key(KeyEvent::Enter) => return Action::Navigate,
            InputEvent::Key(KeyEvent::Ctrl('a')) => {
                self.selected = self.len > 0;
                self.cursor = self.len;
            }
            InputEvent::Key(KeyEvent::Ctrl('c')) => {
                if self.selected {
                    if let Err(e) = clipboard::set(self.text()) {
                        *status = e;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Ctrl('x')) => {
                if self.selected {
                    if clipboard::set(self.text()).is_ok() {
                        let _ = self.replace("");
                    }
                }
            }
            InputEvent::Key(KeyEvent::Ctrl('v')) => {
                if let Err(e) = clipboard::with_text(|text| self.replace(text)) {
                    *status = e;
                }
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                self.cursor = 0;
                self.selected = false;
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                self.cursor = self.len;
                self.selected = false;
            }
            InputEvent::Key(KeyEvent::Left) => {
                self.cursor = if self.selected { 0 } else { self.previous() };
                self.selected = false;
            }
            InputEvent::Key(KeyEvent::Right) => {
                self.cursor = if self.selected { self.len } else { self.next() };
                self.selected = false;
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                if self.selected {
                    let _ = self.replace("");
                } else if self.cursor > 0 {
                    let previous = self.previous();
                    self.bytes.copy_within(self.cursor..self.len, previous);
                    self.len -= self.cursor - previous;
                    self.cursor = previous;
                }
            }
            InputEvent::Key(KeyEvent::Delete) => {
                if self.selected {
                    let _ = self.replace("");
                } else if self.cursor < self.len {
                    let next = self.next();
                    self.bytes.copy_within(next..self.len, self.cursor);
                    self.len -= next - self.cursor;
                }
            }
            InputEvent::Key(KeyEvent::Char(c)) if !c.is_control() => {
                let mut bytes = [0; 4];
                if let Err(e) = self.replace(c.encode_utf8(&mut bytes)) {
                    *status = e;
                }
            }
            InputEvent::MouseLeftClick(_, _) | InputEvent::MouseRightClick(_, _) => {
                self.close();
                return Action::None;
            }
            InputEvent::Key(KeyEvent::AltTab | KeyEvent::AltF4 | KeyEvent::SystemMenu) => {
                self.close();
                return Action::None;
            }
            _ => {}
        }
        Action::Consumed
    }
    fn rect(x: usize, y: usize, w: usize) -> (usize, usize, usize) {
        (x + 14, y + 74, w.saturating_sub(136))
    }
    fn clipped(text: &str, characters: usize) -> &str {
        let end = text
            .char_indices()
            .nth(characters)
            .map_or(text.len(), |(i, _)| i);
        &text[..end]
    }
    fn chip(
        canvas: &mut GuiCanvas,
        x: usize,
        y: usize,
        text: &str,
        current: bool,
        available: usize,
    ) -> usize {
        if available < 24 {
            return 0;
        }
        let text = Self::clipped(text, (available - 20) / 7);
        let width = GuiCanvas::text_width(text) + 20;
        let bg = if current {
            crate::theme::ACCENT_SUBTLE
        } else {
            crate::theme::NEUTRAL_100
        };
        let fg = if current {
            crate::theme::NAVY_700
        } else {
            crate::theme::NEUTRAL_700
        };
        canvas.fill_rect(x, y, width, 22, bg);
        canvas.draw_text(x + 10, y + 3, text, fg, bg);
        width
    }
    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        fs: &Vfs,
        directory: NodeId,
        x: usize,
        y: usize,
        w: usize,
    ) {
        let (bx, by, bw) = Self::rect(x, y, w);
        let white = crate::theme::WHITE;
        let ink = crate::theme::NEUTRAL_900;
        canvas.fill_rect(bx, by, bw, 28, white);
        canvas.draw_border(
            bx,
            by,
            bw,
            28,
            if self.editing {
                crate::theme::ACCENT_LIGHT
            } else {
                crate::theme::NEUTRAL_300
            },
        );
        let cx = x + w - 114;
        canvas.fill_rect(cx, by, 100, 28, crate::theme::NEUTRAL_100);
        canvas.draw_border(cx, by, 100, 28, crate::theme::NEUTRAL_300);
        canvas.draw_text(
            cx + 18,
            by + 7,
            crate::i18n::tr("Sao chép"),
            crate::theme::NEUTRAL_700,
            crate::theme::NEUTRAL_100,
        );
        if self.editing {
            let columns = bw.saturating_sub(16) / 7;
            let cursor_column = self.text()[..self.cursor].chars().count();
            let first = cursor_column.saturating_sub(columns.saturating_sub(1));
            let start = self
                .text()
                .char_indices()
                .nth(first)
                .map_or(self.len, |(i, _)| i);
            let visible = Self::clipped(&self.text()[start..], columns);
            let (fg, bg) = if self.selected {
                (white, crate::theme::ACCENT)
            } else {
                (ink, white)
            };
            if self.selected {
                canvas.fill_rect(bx + 7, by + 5, GuiCanvas::text_width(visible), 18, bg);
            }
            canvas.draw_text(bx + 7, by + 7, visible, fg, bg);
            if !self.selected {
                let caret = bx + 7 + (cursor_column - first) * 7;
                canvas.fill_rect(caret, by + 6, 1, 16, crate::theme::ACCENT_MID);
            }
            return;
        }
        let mut path = [0; PATH_CAPACITY];
        let Ok(path) = fs.path(directory, &mut path) else {
            canvas.draw_text(bx + 8, by + 7, crate::i18n::tr("Đường dẫn không hợp lệ"), ink, white);
            return;
        };
        let mut parts = [""; MAX_NODES];
        let mut count = 0;
        let mut elided=false;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if count==parts.len(){parts[count-1]=part;elided=true;continue;}
            parts[count] = part
                .strip_prefix('<')
                .and_then(|p| p.strip_suffix('>'))
                .unwrap_or(part);
            count += 1;
        }
        let full = parts[..count]
            .iter()
            .map(|s| GuiCanvas::text_width(s) + 20)
            .sum::<usize>()
            + count.saturating_sub(1) * 18;
        let mut at = bx + 5;
        let right = bx + bw - 5;
        if (elided||full > bw.saturating_sub(10)) && count > 1 {
            let root_width = Self::chip(canvas, at, by + 3, parts[0], false, (bw / 3).max(24));
            at += root_width + 5;
            canvas.draw_text(at, by + 7, "> ... >", crate::theme::NEUTRAL_500, white);
            at += 56;
            Self::chip(
                canvas,
                at,
                by + 3,
                parts[count - 1],
                true,
                right.saturating_sub(at),
            );
        } else {
            for (i, part) in parts[..count].iter().enumerate() {
                if i > 0 {
                    if at + 18 >= right {
                        break;
                    }
                    canvas.draw_text(at + 5, by + 7, ">", crate::theme::NEUTRAL_400, white);
                    at += 18;
                }
                let width = Self::chip(
                    canvas,
                    at,
                    by + 3,
                    part,
                    i + 1 == count,
                    right.saturating_sub(at),
                );
                at += width;
                if width == 0 {
                    break;
                }
            }
        }
    }
}

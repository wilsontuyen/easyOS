use crate::{
    ata::{self, Disk},
    canvas::GuiCanvas,
    explorer::draw_button,
    fat32::Volume,
    partitions::{self, Code, Partition, CODE_LEN},
    ps2::{InputEvent, KeyEvent},
};
use core::fmt::{self, Write};
type Result<T> = core::result::Result<T, &'static str>;
const PAGE: usize = 8;
const H: usize = 56;
struct Text {
    bytes: [u8; 128],
    len: usize,
}
impl Text {
    fn new() -> Self {
        Self {
            bytes: [0; 128],
            len: 0,
        }
    }
    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}
impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(128 - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}
#[derive(Clone, Copy)]
pub struct Drive {
    pub disk: Disk,
    pub partition: Partition,
    pub code: Code,
}
pub enum Action {
    None,
    Open(Drive),
    Ram,
    Close,
    Properties(u8),
}
struct Dialog {
    device: usize,
    field: usize,
    size: [u8; 10],
    size_len: usize,
    code: [u8; CODE_LEN],
    code_len: usize,
    error: &'static str,
}
pub struct DriveManager {
    devices: [Option<Disk>; 4],
    items: [Option<Drive>; PAGE],
    pub total: usize,
    selected: usize,
    page_start: usize,
    rows: usize,
    last_click: Option<usize>,
    dialog: Option<Dialog>,
    epoch: u64,
    pub status: &'static str,
}
fn raw(
    devices: &[Option<Disk>; 4],
    mut visit: impl FnMut(Disk, Partition, Option<Code>) -> Result<()>,
) -> Result<()> {
    for disk in devices.iter().flatten() {
        let mut device = *disk;
        partitions::visit(&mut device, |d, p| {
            if matches!(p.kind, 0x0b | 0x0c) && Volume::mount(d, p.start, p.sectors).is_ok() {
                let code = partitions::read_code(d, p)?;
                visit(*disk, p, code)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
fn named(devices: &[Option<Disk>; 4], mut visit: impl FnMut(Drive) -> Result<()>) -> Result<()> {
    let mut ordinal = 0u64;
    let mut reserved = [false; 256];
    let mut reserved_base = u64::MAX;
    raw(devices, |disk, partition, code| {
        let code = if let Some(code) = code {
            code
        } else {
            loop {
                let candidate = Code::automatic(ordinal);
                let base = ordinal / 256 * 256;
                if reserved_base != base {
                    reserved.fill(false);
                    raw(devices, |_, _, code| {
                        if let Some(n) = code.and_then(|c| c.automatic_ordinal()) {
                            if n >= base && n - base < 256 {
                                reserved[(n - base) as usize] = true;
                            }
                        }
                        Ok(())
                    })?;
                    reserved_base = base;
                }
                let taken = reserved[(ordinal - base) as usize];
                ordinal = ordinal.checked_add(1).ok_or("Da het ma tu dong.")?;
                if !taken {
                    break candidate;
                }
            }
        };
        visit(Drive {
            disk,
            partition,
            code,
        })
    })
}
impl DriveManager {
    pub fn find(&self,code:Code)->Result<Drive>{
        let mut found=None;
        named(&self.devices,|drive|{if drive.code==code{if found.is_some(){return Err("Ma o dia bi trung.");}found=Some(drive);}Ok(())})?;
        found.ok_or("Khong tim thay o dia trong duong dan.")
    }
    pub fn visit_all(&self, visit: impl FnMut(Drive) -> Result<()>) -> Result<()> {
        named(&self.devices, visit)
    }
    pub fn disk_by_index(&self, index: u8) -> Option<Disk> {
        self.devices.iter().flatten().copied().find(|d| d.index == index)
    }
    pub fn sync_epoch(&mut self) {
        let now = partitions::drive_epoch();
        if self.epoch != now {
            self.devices = ata::scan();
            if let Err(e) = self.refresh() {
                self.status = e;
            }
            self.epoch = partitions::drive_epoch();
        }
    }
    pub fn new(devices: [Option<Disk>; 4], height: usize) -> Self {
        let mut this = Self {
            devices,
            items: [None; PAGE],
            total: 0,
            selected: 0,
            page_start: 0,
            rows: Self::rows(height),
            last_click: None,
            dialog: None,
            epoch: partitions::drive_epoch(),
            status: "Bam dup / Enter: Mo   N: O moi   PgUp/PgDn: Trang   R: Phan vung",
        };
        if let Err(e) = this.refresh() {
            this.status = e;
        }
        this
    }
    fn rows(height: usize) -> usize {
        (height.saturating_sub(174) / H).clamp(1, PAGE)
    }
    pub fn resize(&mut self, height: usize) {
        self.rows = Self::rows(height);
        if let Err(e) = self.refresh() {
            self.status = e;
        }
    }
    fn refresh(&mut self) -> Result<()> {
        self.items = [None; PAGE];
        self.total = 0;
        self.page_start = self.selected / self.rows * self.rows;
        let page = self.page_start;
        let mut count = 0;
        let result = named(&self.devices, |drive| {
            if count >= page && count < page + self.rows {
                self.items[count - page] = Some(drive);
            }
            count += 1;
            Ok(())
        });
        self.total = count;
        result?;
        if self.selected >= count && count > 0 {
            self.selected = count - 1;
            return self.refresh();
        }
        if count == 0 {
            self.selected = 0;
            self.page_start = 0;
        }
        Ok(())
    }
    /// Selected logical volume, including its assigned code and exact partition.
    pub(crate) fn selected_drive(&self) -> Option<Drive> {
        self.items
            .get(self.selected.saturating_sub(self.page_start))
            .copied()
            .flatten()
    }
    fn select(&mut self, index: usize) {
        self.selected = index.min(self.total.saturating_sub(1));
        self.last_click = None;
        if let Err(e) = self.refresh() {
            self.status = e;
        }
    }
    fn next_code(&self) -> Result<Code> {
        let mut base = 0u64;
        loop {
            let mut taken = [false; 256];
            named(&self.devices, |d| {
                if let Some(n) = d.code.automatic_ordinal() {
                    if n >= base && n - base < 256 {
                        taken[(n - base) as usize] = true;
                    }
                }
                Ok(())
            })?;
            if let Some(offset) = taken.iter().position(|&used| !used) {
                return Ok(Code::automatic(base + offset as u64));
            }
            base = base.checked_add(256).ok_or("Da het ma tu dong.")?;
        }
    }
    fn show_dialog(&mut self) {
        let Some(device) = self.devices.iter().position(Option::is_some) else {
            self.status = "Khong phat hien o cung IDE.";
            return;
        };
        self.dialog = Some(Dialog {
            device,
            field: 1,
            size: [0; 10],
            size_len: 0,
            code: [0; CODE_LEN],
            code_len: 0,
            error: "",
        });
        self.suggest_size();
    }
    fn suggest_size(&mut self) {
        let dialog = self.dialog.as_mut().unwrap();
        let mut disk = self.devices[dialog.device].unwrap();
        match partitions::free_space(&mut disk) {
            Ok(space) => {
                let mut line = Text::new();
                let _ = write!(line, "{}", space.maximum_mib.min(100));
                dialog.size.fill(0);
                dialog.size_len = line.len;
                dialog.size[..line.len].copy_from_slice(&line.bytes[..line.len]);
                dialog.error = "";
            }
            Err(e) => {
                dialog.size_len = 0;
                dialog.error = e;
            }
        }
    }
    pub fn modal(&self) -> bool {
        self.dialog.is_some()
    }
    fn create(&mut self) -> Result<()> {
        let dialog = self.dialog.as_ref().unwrap();
        let size = core::str::from_utf8(&dialog.size[..dialog.size_len])
            .map_err(|_| "Dung luong khong hop le.")?
            .parse::<u32>()
            .map_err(|_| "Hay nhap dung luong theo MiB.")?;
        let code = if dialog.code_len == 0 {
            self.next_code()?
        } else {
            Code::parse(
                core::str::from_utf8(&dialog.code[..dialog.code_len])
                    .map_err(|_| "Ma khong hop le.")?,
            )?
        };
        let mut duplicate = false;
        named(&self.devices, |drive| {
            duplicate |= drive.code == code;
            Ok(())
        })?;
        if duplicate {
            return Err("Ma o dia da ton tai. Hay chon ma khac.");
        }
        let mut disk = self.devices[dialog.device].unwrap();
        let p = partitions::create(&mut disk, size, code)?;
        self.epoch = partitions::drive_epoch();
        crate::crash_log::init();
        crate::serial_println!(
            "[DRIVE] created code={} disk={} start={} sectors={}",
            code.text(),
            disk.index,
            p.start,
            p.sectors
        );
        self.dialog = None;
        self.status = "Da tao phan vung FAT32 va luu ma o dia.";
        let mut index = 0;
        let mut found = 0;
        named(&self.devices, |drive| {
            if drive.disk.index == disk.index && drive.partition.start == p.start {
                found = index;
            }
            index += 1;
            Ok(())
        })?;
        self.selected = found;
        self.refresh()
    }
    fn dialog_event(&mut self, event: InputEvent, x: usize, y: usize, w: usize, h: usize) {
        let (dx, dy, dw) = Self::dialog_rect(x, y, w, h);
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.dialog = None;
            }
            InputEvent::Key(KeyEvent::Up) => {
                let d = self.dialog.as_mut().unwrap();
                d.field = (d.field + 2) % 3;
            }
            InputEvent::Key(KeyEvent::Down) => {
                let d = self.dialog.as_mut().unwrap();
                d.field = (d.field + 1) % 3;
            }
            InputEvent::Key(KeyEvent::Left | KeyEvent::Right) => {
                let d = self.dialog.as_mut().unwrap();
                if d.field == 0 {
                    let forward = matches!(event, InputEvent::Key(KeyEvent::Right));
                    loop {
                        d.device = (d.device + if forward { 1 } else { 3 }) % 4;
                        if self.devices[d.device].is_some() {
                            break;
                        }
                    }
                    self.suggest_size();
                }
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                let d = self.dialog.as_mut().unwrap();
                if d.field == 1 {
                    d.size_len = d.size_len.saturating_sub(1);
                }
                if d.field == 2 {
                    d.code_len = d.code_len.saturating_sub(1);
                }
            }
            InputEvent::Key(KeyEvent::Char(c)) => {
                let d = self.dialog.as_mut().unwrap();
                if d.field == 1 && c.is_ascii_digit() && d.size_len < 10 {
                    d.size[d.size_len] = c as u8;
                    d.size_len += 1;
                }
                if d.field == 2 && c.is_ascii_alphanumeric() && d.code_len < CODE_LEN {
                    d.code[d.code_len] = (c as u8).to_ascii_uppercase();
                    d.code_len += 1;
                }
            }
            InputEvent::Key(KeyEvent::Enter) => {
                if let Err(e) = self.create() {
                    self.dialog.as_mut().unwrap().error = e;
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if (dx + 20..dx + dw - 20).contains(&mx) {
                    for field in 0..3 {
                        if (dy + 50 + field * 48..dy + 82 + field * 48).contains(&my) {
                            self.dialog.as_mut().unwrap().field = field;
                        }
                    }
                }
                if (dy + 236..dy + 266).contains(&my) {
                    if (dx + 20..dx + 150).contains(&mx) {
                        if let Err(e) = self.create() {
                            self.dialog.as_mut().unwrap().error = e;
                        }
                    }
                    if (dx + dw - 150..dx + dw - 20).contains(&mx) {
                        self.dialog = None;
                    }
                }
            }
            _ => {}
        }
    }
    pub fn handle(&mut self, event: InputEvent, x: usize, y: usize, w: usize, h: usize) -> Action {
        if self.modal() {
            self.dialog_event(event, x, y, w, h);
            return Action::None;
        }
        match event {
            InputEvent::Key(KeyEvent::Char('n' | 'N')) => self.show_dialog(),
            InputEvent::Key(KeyEvent::Char('s' | 'S')) => {
                self.devices = ata::scan();
                partitions::bump_drive_epoch();
                self.epoch = partitions::drive_epoch();
                if let Err(e) = self.refresh() {
                    self.status = e;
                }
            }
            InputEvent::Key(KeyEvent::Up) => self.select(self.selected.saturating_sub(1)),
            InputEvent::Key(KeyEvent::Down) => self.select(self.selected.saturating_add(1)),
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => self.select(0),
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                self.select(self.total.saturating_sub(1))
            }
            InputEvent::Key(KeyEvent::PageUp) => {
                self.select(self.selected.saturating_sub(self.rows))
            }
            InputEvent::Key(KeyEvent::PageDown) => {
                self.select(self.selected.saturating_add(self.rows))
            }
            InputEvent::Key(KeyEvent::Enter) => {
                if let Some(d) = self.selected_drive() {
                    return Action::Open(d);
                }
            }
            InputEvent::Key(KeyEvent::Backspace) => return Action::Ram,
            InputEvent::Key(KeyEvent::Esc) => return Action::Close,
            InputEvent::Key(KeyEvent::Char('r' | 'R')) => {
                return Action::Properties(self.selected_drive().map_or_else(
                    || self.devices.iter().flatten().next().map_or(0, |d| d.index),
                    |d| d.disk.index,
                ))
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if (y + 39..y + 64).contains(&my) {
                    self.last_click = None;
                    if (x + 14..x + 124).contains(&mx) {
                        self.show_dialog();
                    } else if (x + 128..x + 228).contains(&mx) {
                        self.devices = ata::scan();
                        partitions::bump_drive_epoch();
                        self.epoch = partitions::drive_epoch();
                        if let Err(e) = self.refresh() {
                            self.status = e;
                        }
                    } else if (x + 232..x + 337).contains(&mx) {
                        return Action::Properties(self.selected_drive().map_or(0, |d| d.disk.index));
                    } else if (x + 341..x + 436).contains(&mx) {
                        return Action::Ram;
                    } else if (x + 470..x + 570).contains(&mx) {
                        return Action::Close;
                    }
                } else if (x + 14 + crate::directory_tree::width(w)..x + w - 14).contains(&mx) && (y + 124..y + h - 50).contains(&my)
                {
                    let row = (my - y - 124) / H;
                    let selected = self.page_start + row;
                    if row < self.rows && selected < self.total {
                        let open = self.last_click == Some(selected);
                        self.selected = selected;
                        self.last_click = Some(selected);
                        if open {
                            if let Some(d) = self.selected_drive() {
                                return Action::Open(d);
                            }
                        }
                    }
                } else {
                    self.last_click = None;
                }
            }
            _ => {}
        }
        Action::None
    }
    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        status: &str,
    ) {
        let bg = (0xF4, 0xF6, 0xF8);
        let ink = (0x0F, 0x17, 0x2A);
        let white = (255, 255, 255);
        canvas.fill_rect(x, y, w, h, bg);
        canvas.draw_border(x, y, w, h, (0x2B, 0x57, 0x9A));
        let bar = (0xE1, 0xE6, 0xEB);
        canvas.fill_rect(x + 2, y + 34, w - 4, 34, bar);
        for (offset, width, label) in [
            (14, 110, "+ O dia moi [N]"),
            (128, 100, "Quet lai [S]"),
            (232, 105, "Thuoc tinh [R]"),
            (341, 95, "< RAM [Bksp]"),
            (470, 100, "Dong [Esc]"),
        ] {
            draw_button(canvas, x + offset, y + 39, width, label);
        }
        let mut line = Text::new();
        let _ = write!(
            line,
            "{} o FAT32  |  Trang {} / {}  |  PgUp / PgDn",
            self.total,
            self.page_start / self.rows + 1,
            self.total.div_ceil(self.rows).max(1)
        );
        canvas.draw_text(x + 16, y + 82, line.text(), ink, bg);
        let mut net_buf = [0u8; 48];
        if let Some((net_txt, bound)) = crate::network::summary(&mut net_buf) {
            let nw = GuiCanvas::text_width(net_txt);
            if w > nw + 320 {
                let net_fg = if bound {
                    (0x05, 0x96, 0x69)
                } else {
                    (0x47, 0x55, 0x69)
                };
                canvas.draw_text(x + w - 16 - nw, y + 82, net_txt, net_fg, bg);
            }
        }
        let sidebar = crate::directory_tree::width(w);
        canvas.fill_rect(x + 14 + sidebar, y + 112, w - 28 - sidebar, h - 162, white);
        canvas.draw_border(x + 14 + sidebar, y + 112, w - 28 - sidebar, h - 162, (0xCB, 0xD5, 0xE1));
        if self.total == 0 {
            canvas.draw_text(
                x + 34 + sidebar,
                y + 148,
                "Chua co FAT32. Nhan N de tao o moi tu dung luong trong.",
                (0x64, 0x74, 0x8B),
                white,
            );
        }
        for (row, item) in self.items[..self.rows].iter().enumerate() {
            if let Some(d) = item {
                let ry = y + 124 + row * H;
                let selected = self.page_start + row == self.selected;
                let row_bg = if selected { (0x25, 0x63, 0xEB) } else { white };
                let fg = if selected { white } else { ink };
                canvas.fill_rect(x + 18 + sidebar, ry, w - 36 - sidebar, 52, row_bg);
                canvas.fill_rect(x + 28 + sidebar, ry + 8, 20, 16, (0xF5, 0x9E, 0x0B));
                let mut title = Text::new();
                let _ = write!(title, "<{}>  FAT32", d.code.text());
                canvas.draw_text(x + 58 + sidebar, ry + 6, title.text(), fg, row_bg);
                let mut info = Text::new();
                let _ = write!(
                    info,
                    "{} MiB  |  IDE {}  |  LBA {}",
                    d.partition.sectors / 2048,
                    d.disk.index,
                    d.partition.start
                );
                canvas.draw_text(x + 58 + sidebar, ry + 28, info.text(), fg, row_bg);
            }
        }
        canvas.fill_rect(x + 2, y + h - 36, w - 4, 34, (0xE2, 0xE8, 0xF0));
        canvas.draw_text(x + 14, y + h - 27, status, ink, (0xE2, 0xE8, 0xF0));
    }
    pub fn render_dialog(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let white = (255, 255, 255);
        if let Some(d) = &self.dialog {
            let (dx, dy, dw) = Self::dialog_rect(x, y, w, h);
            let panel = (0x0F, 0x1E, 0x34);
            canvas.fill_rect(dx + 4, dy + 4, dw, 286, (7, 14, 24));
            canvas.fill_rect(dx, dy, dw, 286, panel);
            canvas.draw_border(dx, dy, dw, 286, (0x38, 0xBD, 0xF8));
            canvas.draw_text(dx + 20, dy + 16, "Tao phan vung FAT32 moi", white, panel);
            let mut device = Text::new();
            let _ = write!(
                device,
                "O cung IDE {} (Trai/Phai de doi)",
                self.devices[d.device].unwrap().index
            );
            let size = core::str::from_utf8(&d.size[..d.size_len]).unwrap_or("");
            let code = core::str::from_utf8(&d.code[..d.code_len]).unwrap_or("");
            for (i, (label, value)) in [
                ("O cung", device.text()),
                ("MiB (>=36)", size),
                (
                    "Ma o",
                    if code.is_empty() {
                        "(trong: tu dong A1...A1000, B1...)"
                    } else {
                        code
                    },
                ),
            ]
            .iter()
            .enumerate()
            {
                let ry = dy + 50 + i * 48;
                canvas.draw_text(dx + 20, ry + 8, label, white, panel);
                let color = if i == d.field {
                    (0x38, 0xBD, 0xF8)
                } else {
                    (0x64, 0x74, 0x8B)
                };
                canvas.fill_rect(dx + 130, ry, dw - 150, 32, (0x1E, 0x29, 0x3B));
                canvas.draw_border(dx + 130, ry, dw - 150, 32, color);
                canvas.draw_text(dx + 140, ry + 8, value, white, (0x1E, 0x29, 0x3B));
            }
            canvas.draw_text(
                dx + 20,
                dy + 196,
                "Len/Xuong: chon o nhap. Enter: tao. Esc: huy.",
                white,
                panel,
            );
            let end = d.error.len().min((dw - 40) / 7);
            let error = &d.error[..end];
            canvas.draw_text(dx + 20, dy + 216, error, (0xFB, 0x71, 0x85), panel);
            draw_button(canvas, dx + 20, dy + 238, 130, "Tao [Enter]");
            draw_button(canvas, dx + dw - 150, dy + 238, 130, "Huy [Esc]");
        }
    }
    fn dialog_rect(x: usize, y: usize, w: usize, h: usize) -> (usize, usize, usize) {
        let width = 560.min(w.saturating_sub(12));
        (x + (w - width) / 2, y + h.saturating_sub(286) / 2, width)
    }
}

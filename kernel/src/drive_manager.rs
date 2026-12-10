use crate::{
    ahci::DiskSource,
    block::BlockDevice,
    canvas::GuiCanvas,
    explorer::draw_button,
    fat32::Volume,
    partitions::{self, Code, Partition, CODE_LEN},
    ps2::{InputEvent, KeyEvent},
};
use core::fmt::{self, Write};
use spin::Mutex;
type Result<T> = core::result::Result<T, &'static str>;
const PAGE: usize = 16;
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
/// Hệ thống tệp của ổ trong danh sách: FAT32 (đọc/ghi), NTFS/Btrfs/EXT
/// (chỉ đọc — đĩa cứu hộ Windows/NAS Synology/Linux).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DriveFs {
    Fat32,
    Ntfs,
    Btrfs,
    Ext,
    Hfs,
}

impl DriveFs {
    pub fn name(self) -> &'static str {
        match self {
            Self::Fat32 => "FAT32",
            Self::Ntfs => "NTFS",
            Self::Btrfs => "BTRFS",
            Self::Ext => "EXT",
            Self::Hfs => "HFS+",
        }
    }
    /// FAT32 (0x0B/0x0C), NTFS (0x07), thành viên md GPT (0xFD), Linux ext
    /// (0x83), Mac HFS+ (0xAF); loại khác mặc định về FAT32.
    pub fn from_kind(kind: u8) -> Self {
        match kind {
            0x07 => Self::Ntfs,
            0xfd => Self::Btrfs,
            0x83 => Self::Ext,
            0xaf => Self::Hfs,
            _ => Self::Fat32,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Drive {
    pub disk: DiskSource,
    pub partition: Partition,
    pub code: Code,
    pub fs: DriveFs,
}
pub enum Action {
    None,
    Open(Drive),
    Ram,
    Close,
    Properties(u8),
    ContextMenu(Drive, usize, usize),
}

/// Nhãn volume của một ổ, cache theo (đĩa, vị trí phân vùng) để không phải
/// đọc lại boot sector/MFT ở mỗi lần vẽ.
struct LabelSlot {
    disk: u8,
    start: u64,
    len: u8,
    bytes: [u8; 32],
}

/// Đọc Volume Label của ổ theo loại hệ thống tệp; None nếu không có nhãn.
fn read_volume_label(d: &mut DiskSource, drive: &Drive, out: &mut [u8]) -> Option<usize> {
    match drive.fs {
        DriveFs::Fat32 => {
            let mut boot = [0u8; 512];
            d.read(drive.partition.start as u64, &mut boot).ok()?;
            if boot[510..512] != [0x55, 0xaa] || &boot[82..90] != b"FAT32   " {
                return None;
            }
            let mut label = [0u8; 11];
            label.copy_from_slice(&boot[71..82]);
            for b in &mut label {
                if !b.is_ascii_graphic() && *b != b' ' {
                    *b = b' ';
                }
            }
            let end = label.iter().rposition(|&c| c != b' ').map_or(0, |p| p + 1);
            let n = end.min(out.len());
            out[..n].copy_from_slice(&label[..n]);
            (n > 0).then_some(n)
        }
        DriveFs::Ntfs => {
            let n = crate::install_disk::ntfs_volume_label(d, drive.partition.start, out)?;
            (n > 0).then_some(n)
        }
        DriveFs::Btrfs => {
            let n = crate::btrfs::volume_label(d, drive.partition.start as u64, out)?;
            (n > 0).then_some(n)
        }
        DriveFs::Ext => {
            // volume_label đọc superblock (magic 0xEF53 tại byte 1024) rồi lấy
            // s_volume_name — an toàn hơn đọc thô sector +2 không kiểm tra magic.
            let n = crate::ext::volume_label(d, drive.partition.start, out)?;
            (n > 0).then_some(n)
        }
        DriveFs::Hfs => {
            let n = crate::hfs::volume_label(d, drive.partition.start as u64, out)?;
            (n > 0).then_some(n)
        }
    }
}

/// Draw a 24x20 metallic hard-drive icon (silver/slate casing, cyan platter spindle,
/// dark front bay, emerald activity LED) so drives never resemble yellow folder icons.
pub fn draw_drive_icon(canvas: &mut GuiCanvas, x: usize, y: usize) {
    let frame = crate::theme::NEUTRAL_800;
    let top_plate = crate::theme::NEUTRAL_300;
    let shine = crate::theme::NEUTRAL_100;
    let platter_ring = crate::theme::NEUTRAL_500;
    let platter_disc = crate::theme::NEUTRAL_200;
    let spindle = crate::theme::ACCENT_MID;
    let screw = crate::theme::NEUTRAL_600;
    let front_bay = crate::theme::NEUTRAL_900;
    let slot_bar = crate::theme::NEUTRAL_600;
    let led_glow = crate::theme::SUCCESS_BRIGHT;
    let led_core = crate::theme::SUCCESS_LIGHT;

    // Rounded-corner outer chassis frame (24x20)
    canvas.fill_rect(x + 1, y, 22, 20, frame);
    canvas.fill_rect(x, y + 1, 24, 18, frame);

    // Brushed metallic top cover
    canvas.fill_rect(x + 1, y + 1, 22, 11, top_plate);
    canvas.fill_rect(x + 2, y + 2, 20, 2, shine);

    // Platter window & cyan spindle hub
    canvas.fill_rect(x + 7, y + 4, 10, 6, platter_ring);
    canvas.fill_rect(x + 8, y + 5, 8, 4, platter_disc);
    canvas.fill_rect(x + 11, y + 6, 2, 2, spindle);

    // Corner mounting screws
    canvas.fill_rect(x + 3, y + 3, 1, 1, screw);
    canvas.fill_rect(x + 20, y + 3, 1, 1, screw);
    canvas.fill_rect(x + 3, y + 10, 1, 1, screw);
    canvas.fill_rect(x + 20, y + 10, 1, 1, screw);

    // Dark front bezel with connector slot and emerald status LED
    canvas.fill_rect(x + 1, y + 12, 22, 7, front_bay);
    canvas.fill_rect(x + 3, y + 15, 11, 2, slot_bar);
    canvas.fill_rect(x + 18, y + 14, 3, 3, led_glow);
    canvas.fill_rect(x + 18, y + 14, 2, 2, led_core);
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
/// Cache danh sách ổ đã nhận diện trong RAM: quét đĩa vật lý (partitions::
/// visit + dò md/LVM/Btrfs) là hàng nghìn lần đọc sector ngẫu nhiên — chỉ
/// chạy khi khởi động, bấm [S] Quét lại, hoặc epoch phân vùng đổi. Click,
/// chuyển trang, tìm mã ổ chỉ đọc từ cache, không chạm đĩa vật lý.
const DRIVE_CACHE_LEN: usize = 64;

pub struct DriveManager {
    devices: [Option<DiskSource>; 4],
    items: [Option<Drive>; PAGE],
    pub total: usize,
    selected: usize,
    page_start: usize,
    rows: usize,
    last_click: Option<usize>,
    scroll: crate::scrollbar::ScrollState,
    hovered: Option<usize>,
    pane_hovered: bool,
    dialog: Option<Dialog>,
    epoch: u64,
    pub status: &'static str,
    /// Nhãn của các ổ trên trang hiện tại (song song với items).
    page_label_len: [u8; PAGE],
    page_label_bytes: [[u8; 32]; PAGE],
    labels: [Option<LabelSlot>; 32],
    label_scan: usize,
    /// Danh sách ổ đã quét (RAM): chỉ nạp lại khi quét lại có chủ đích.
    cached_drives: [Option<Drive>; DRIVE_CACHE_LEN],
    cached_count: usize,
}
/// Chữ ký NTFS hợp lệ trên sector khởi động của phân vùng (cùng kiểm tra với
/// cửa sổ phân vùng — chỉ đọc 1 sector nên an toàn khi gọi trong khi liệt kê).
fn ntfs_signature(d: &mut DiskSource, start: u64) -> bool {
    let mut boot = [0u8; 512];
    d.read(start, &mut boot).is_ok()
        && crate::install_disk::detect_fs_name(&boot) == Some("NTFS")
}
/// Cache kết quả dò volume Synology theo (số hiệu đĩa, LBA đầu phân vùng):
/// dò md+LVM/quét 1 MiB là hàng nghìn lần đọc sector ngẫu nhiên trên HDD cơ —
/// không được lặp lại mỗi lần liệt kê ổ (Explorer và trình cài đặt cùng gọi
/// liên tục). Kết quả None (không có volume) cũng được cache; lỗi đọc đĩa thì
/// không cache để thử lại. Đĩa cứu hộ chỉ đọc nên kết quả không đổi trong bo.
static VOLUME_CACHE: Mutex<[(u8, u64, Option<(u64, u64, u8)>); 12]> =
    Mutex::new([(0, 0, None); 12]);

/// Dò chuỗi đĩa NAS (Synology/Linux): md superblock → LVM tuyến tính →
/// volume Btrfs/EXT (không có LVM thì quét bước 1 MiB — xem `mdadm::
/// resolve_volume`). Trả về phân vùng mô tả vùng dữ liệu volume — `start`
/// chính là LBA đầu volume (fs_start_lba, superblock Btrfs tại +64 KiB hay
/// EXT tại byte 1024); kind 0xFD = Btrfs, 0x83 = EXT. Hàm dùng chung cho
/// danh sách ổ (Explorer) và bảng phân vùng trình cài đặt.
pub fn md_lvm_btrfs(d: &mut DiskSource, p: Partition) -> Option<Partition> {
    let key = (d.index(), p.start);
    if let Some(entry) = VOLUME_CACHE
        .lock()
        .iter()
        .find(|e| e.0 == key.0 && e.1 == key.1)
    {
        // Có cache: Some(volume) hoặc None đã dò — không dò lại.
        return entry.2.map(|(start, sectors, kind)| Partition {
            start,
            sectors,
            kind,
        });
    }
    let resolved = match crate::mdadm::resolve_volume(d, p) {
        Ok(Some(v)) => Some((v.start_lba, v.sectors, v.kind)),
        Ok(None) => None,
        Err(e) => {
            crate::serial_println!("[DRIVES] md phân vùng {}: {}", p.start, e);
            return None; // lỗi đọc đĩa: không cache, lần sau thử lại.
        }
    };
    let slot = (key.0 as usize).wrapping_add(key.1 as usize) % 12;
    VOLUME_CACHE.lock()[slot] = (key.0, key.1, resolved);
    resolved.map(|(start, sectors, kind)| Partition {
        start,
        sectors,
        kind,
    })
}
/// Magic 0xEF53 của ext nằm tại byte 1024 (sector thứ 3 của phân vùng).
fn ext_signature(d: &mut DiskSource, start: u64) -> bool {
    let mut sb = [0u8; 512];
    d.read(start + 2, &mut sb).is_ok() && u16::from_le_bytes([sb[56], sb[57]]) == 0xEF53
}
/// "H+"/"HX" của HFS+ cũng tại byte 1024 (offset 0, big-endian).
fn hfs_signature(d: &mut DiskSource, start: u64) -> bool {
    let mut sb = [0u8; 512];
    d.read(start + 2, &mut sb).is_ok()
        && matches!(u16::from_be_bytes([sb[0], sb[1]]), 0x482B | 0x4858)
}
fn raw(
    devices: &[Option<DiskSource>; 4],
    mut visit: impl FnMut(DiskSource, Partition, Option<Code>) -> Result<()>,
) -> Result<()> {
    for disk in devices.iter().flatten() {
        let mut device = *disk;
        // Lỗi của một đĩa (GPT hỏng, MBR chồng chéo...) không được chặn
        // các đĩa còn lại trong danh sách; lỗi của MỘT phân vùng (đọc sector
        // hỏng, dò volume lỗi...) cũng không được chặn các phân vùng khác
        // trên cùng đĩa — nếu không, một mục hỏng làm mất cả các ổ sau nó.
        let per_disk = partitions::visit(&mut device, |d, p| {
            let outcome = || -> Result<()> {
                if matches!(p.kind, 0x0b | 0x0c) && Volume::mount(d, p.start, p.sectors).is_ok() {
                    let code = partitions::read_code(d, p)?;
                    visit(*disk, p, code)?;
                } else if p.kind == 0x07 && ntfs_signature(d, p.start) {
                    // Ổ NTFS (cứu hộ) không mang mã Easy OS: nhận mã tự động bên dưới.
                    visit(*disk, p, None)?;
                } else if p.kind == 0x83 && ext_signature(d, p.start) {
                    // Ổ EXT (Linux): không mang mã Easy OS, chỉ đọc.
                    visit(*disk, p, None)?;
                } else if p.kind == 0xaf && hfs_signature(d, p.start) {
                    // Ổ HFS+ (Mac): không mang mã Easy OS, chỉ đọc.
                    visit(*disk, p, None)?;
                } else if let Some(lv) = md_lvm_btrfs(d, p) {
                    // Ổ Btrfs/EXT qua md/LVM hoặc trần (Synology): mã tự động, chỉ đọc.
                    visit(*disk, lv, None)?;
                }
                Ok(())
            }();
            if let Err(e) = outcome {
                crate::serial_println!("[DRIVES] bỏ qua phân vùng {} đĩa {}: {}", p.start, disk.index(), e);
            }
            Ok(())
        });
        if let Err(e) = per_disk {
            crate::serial_println!("[DRIVES] bỏ qua đĩa {}: {}", disk.index(), e);
        }
    }
    Ok(())
}
fn named(devices: &[Option<DiskSource>; 4], mut visit: impl FnMut(Drive) -> Result<()>) -> Result<()> {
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
                ordinal = ordinal.checked_add(1).ok_or("Đã hết mã tự động.")?;
                if !taken {
                    break candidate;
                }
            }
        };
        visit(Drive {
            disk,
            partition,
            code,
            fs: DriveFs::from_kind(partition.kind),
        })
    })
}
impl DriveManager {
    pub fn find(&self, code: Code) -> Result<Drive> {
        let mut found = None;
        for drive in self.cached_drives[..self.cached_count].iter().flatten() {
            if drive.code == code {
                if found.is_some() {
                    return Err("Mã ổ đĩa bị trùng.");
                }
                found = Some(*drive);
            }
        }
        found.ok_or("Không tìm thấy ổ đĩa trong đường dẫn.")
    }
    pub fn find_by_key(&self, disk_index: u8, start: u64) -> Option<Drive> {
        self.cached_drives[..self.cached_count]
            .iter()
            .flatten()
            .find(|d| d.disk.index() == disk_index && d.partition.start == start)
            .copied()
    }
    pub fn visit_all(&self, mut visit: impl FnMut(Drive) -> Result<()>) -> Result<()> {
        for drive in self.cached_drives[..self.cached_count].iter().flatten() {
            visit(*drive)?;
        }
        Ok(())
    }
    pub fn disk_by_index(&self, index: u8) -> Option<DiskSource> {
        self.devices.iter().flatten().copied().find(|d| d.index() == index)
    }
    /// Số thứ tự HIỂN THỊ của đĩa vật lý (1..N theo thứ tự quét).
    /// `DiskSource::index()` là số hiệu bus (ATA 0..3, AHCI 4+port) — dùng làm
    /// khóa nội bộ, không phù hợp để hiển thị (1 ổ vật lý sẽ thành "Ổ đĩa 4").
    fn display_ordinal(&self, disk: DiskSource) -> u8 {
        self.devices
            .iter()
            .flatten()
            .position(|d| d.index() == disk.index())
            .map_or(disk.index(), |i| (i + 1) as u8)
    }
    pub fn sync_epoch(&mut self) {
        let now = partitions::drive_epoch();
        if self.epoch != now {
            self.devices = crate::ahci::scan_disks();
            self.scan_drives();
            if let Err(e) = self.refresh() {
                self.status = e;
            }
            self.epoch = partitions::drive_epoch();
        }
    }
    pub fn new(mut devices: [Option<DiskSource>; 4], height: usize) -> Self {
        for dev in devices.iter_mut().flatten() {
            let _ = partitions::recover_tail(dev);
        }
        let mut this = Self {
            devices,
            items: [None; PAGE],
            total: 0,
            selected: 0,
            page_start: 0,
            rows: Self::rows(height),
            last_click: None,
            scroll: crate::scrollbar::ScrollState::new(),
            hovered: None,
            pane_hovered: false,
            dialog: None,
            epoch: partitions::drive_epoch(),
            status: "Nhấp đúp / Enter: Mở   N: Ổ mới   PgUp/PgDn: Trang   R: Phân vùng",
            page_label_len: [0; PAGE],
            page_label_bytes: [[0; 32]; PAGE],
            labels: [const { None }; 32],
            label_scan: 0,
            cached_drives: [const { None }; DRIVE_CACHE_LEN],
            cached_count: 0,
        };
        this.scan_drives();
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
    /// Quét toàn bộ đĩa vật lý và nạp danh sách ổ vào cache RAM. Chỉ gọi khi
    /// khởi động, bấm [S] Quét lại, hoặc `sync_epoch` thấy epoch phân vùng đổi.
    fn scan_drives(&mut self) {
        self.cached_count = 0;
        let _ = named(&self.devices, |drive| {
            if self.cached_count < self.cached_drives.len() {
                self.cached_drives[self.cached_count] = Some(drive);
            }
            self.cached_count += 1;
            Ok(())
        });
    }
    /// Dựng trang hiển thị từ cache RAM — không đọc đĩa (nhãn có cache riêng).
    fn refresh(&mut self) -> Result<()> {
        self.items = [None; PAGE];
        self.total = self.cached_count;
        let page = self.page_start;
        for i in 0..self.rows {
            self.items[i] = self.cached_drives.get(page + i).copied().flatten();
        }
        let last_start = self.cached_count.saturating_sub(self.rows);
        if self.page_start > last_start {
            self.page_start = last_start;
            return self.refresh();
        }
        if self.selected >= self.cached_count && self.cached_count > 0 {
            self.selected = self.cached_count - 1;
            return self.refresh();
        }
        if self.cached_count == 0 {
            self.selected = 0;
            self.page_start = 0;
        }
        self.load_page_labels();
        Ok(())
    }
    /// Nạp nhãn cho các ổ hiển thị trên trang (cache theo đĩa + vị trí).
    fn load_page_labels(&mut self) {
        let rows = self.items;
        for (i, item) in rows[..self.rows].iter().enumerate() {
            let filled = match item {
                Some(d) => self.cached_label(d).map_or(0, |(len, bytes)| {
                    self.page_label_bytes[i] = bytes;
                    len
                }),
                None => 0,
            };
            self.page_label_len[i] = filled;
        }
    }
    /// Nhãn của một ổ: tra cache trước, chưa có thì đọc từ đĩa rồi lưu.
    fn cached_label(&mut self, drive: &Drive) -> Option<(u8, [u8; 32])> {
        let key_disk = drive.disk.index();
        let key_start = drive.partition.start;
        if let Some(slot) = self
            .labels
            .iter()
            .flatten()
            .find(|s| s.disk == key_disk && s.start == key_start)
        {
            return (slot.len > 0).then_some((slot.len, slot.bytes));
        }
        let mut disk = drive.disk;
        let mut bytes = [0u8; 32];
        let len = read_volume_label(&mut disk, drive, &mut bytes).unwrap_or(0);
        let slot = match self.labels.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = self.label_scan % self.labels.len();
                self.label_scan = self.label_scan.wrapping_add(1);
                i
            }
        };
        self.labels[slot] = Some(LabelSlot {
            disk: key_disk,
            start: key_start,
            len: len as u8,
            bytes,
        });
        (len > 0).then_some((len as u8, bytes))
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
        if self.selected < self.page_start {
            self.page_start = self.selected;
        } else if self.selected >= self.page_start + self.rows {
            self.page_start = self.selected + 1 - self.rows;
        }
        self.last_click = None;
        if let Err(e) = self.refresh() {
            self.status = e;
        }
    }
    pub fn on_up(&mut self) {
        self.scroll.on_up();
    }
    pub fn clear_hover(&mut self) -> bool {
        let mut changed = self.scroll.clear_hover();
        if self.hovered.is_some() || self.pane_hovered {
            self.hovered = None;
            self.pane_hovered = false;
            changed = true;
        }
        changed
    }
    pub fn poll_hover(&mut self) -> bool {
        if let Some(next) = self.scroll.poll_hover(self.page_start, self.total, self.rows) {
            self.page_start = next;
            self.last_click = None;
            if let Err(e) = self.refresh() { self.status = e; }
            true
        } else {
            false
        }
    }
    pub fn pointer_move(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) -> bool {
        let sidebar = crate::directory_tree::width(w);
        let in_pane = (x + 14 + sidebar..x + w - 14).contains(&mx)
            && (y + 112..y + h - 50).contains(&my);
        let sb_x = x + w.saturating_sub(29);
        let (moved, hover_changed) = self.scroll.on_move(
            mx, my, sb_x, y + 114, h.saturating_sub(166), self.page_start, self.total, self.rows,
        );
        if let Some(start) = moved {
            self.page_start = start;
            self.pane_hovered = in_pane;
            if let Err(e) = self.refresh() { self.status = e; }
            return true;
        }
        if self.scroll.dragging {
            let pane_changed = self.pane_hovered != in_pane;
            self.pane_hovered = in_pane;
            return pane_changed || hover_changed;
        }
        let hovered = if (x + 14 + sidebar..sb_x.saturating_sub(1)).contains(&mx)
            && (y + 124..y + h - 50).contains(&my) {
            let index = self.page_start + (my - y - 124) / H;
            (index < self.total && index < self.page_start + self.rows).then_some(index)
        } else { None };
        let changed = self.hovered != hovered || self.pane_hovered != in_pane || hover_changed;
        self.hovered = hovered;
        self.pane_hovered = in_pane;
        changed
    }
    fn next_code(&self) -> Result<Code> {
        let mut base = 0u64;
        loop {
            let mut taken = [false; 256];
            for drive in self.cached_drives[..self.cached_count].iter().flatten() {
                if let Some(n) = drive.code.automatic_ordinal() {
                    if n >= base && n - base < 256 {
                        taken[(n - base) as usize] = true;
                    }
                }
            }
            if let Some(offset) = taken.iter().position(|&used| !used) {
                return Ok(Code::automatic(base + offset as u64));
            }
            base = base.checked_add(256).ok_or("Đã hết mã tự động.")?;
        }
    }
    fn show_dialog(&mut self) {
        let Some(device) = self.devices.iter().position(Option::is_some) else {
            self.status = "Không phát hiện ổ cứng IDE/SATA. Kiểm tra ổ đã gắn và nhấn [S] để quét lại.";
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
            .map_err(|_| "Dung lượng không hợp lệ.")?
            .parse::<u32>()
            .map_err(|_| "Hãy nhập dung lượng theo MiB.")?;
        let code = if dialog.code_len == 0 {
            self.next_code()?
        } else {
            Code::parse(
                core::str::from_utf8(&dialog.code[..dialog.code_len])
                    .map_err(|_| "Mã không hợp lệ.")?,
            )?
        };
        let mut duplicate = self.cached_drives[..self.cached_count]
            .iter()
            .flatten()
            .any(|drive| drive.code == code);
        if duplicate {
            return Err("Mã ổ đĩa đã tồn tại. Hãy chọn mã khác.");
        }
        let mut disk = self.devices[dialog.device].unwrap();
        let p = partitions::create(&mut disk, size, code)?;
        self.epoch = partitions::drive_epoch();
        crate::crash_log::init();
        crate::display::flush_pending_mode();
        crate::serial_println!(
            "[DRIVE] created code={} disk={} start={} sectors={}",
            code.text(),
            disk.index(),
            p.start,
            p.sectors
        );
        self.dialog = None;
        self.status = "Đã tạo phân vùng FAT32 và lưu mã ổ đĩa.";
        // Quét lại có chủ đích: bảng phân vùng vừa ghi, danh sách ổ đã đổi.
        self.scan_drives();
        let mut found = 0;
        for (index, drive) in self.cached_drives[..self.cached_count].iter().enumerate() {
            if let Some(drive) = drive {
                if drive.disk.index() == disk.index() && drive.partition.start == p.start {
                    found = index;
                }
            }
        }
        self.selected = found;
        if found < self.page_start || found >= self.page_start + self.rows {
            self.page_start = found.saturating_sub(self.rows.saturating_sub(1));
        }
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
            InputEvent::MouseLeftUp(_, _) => { self.scroll.on_up(); }
            InputEvent::MouseMove(mx, my) => {
                self.pointer_move(mx,my,x,y,w,h);
            }
            InputEvent::MouseWheel(mx, my, delta)
                if (x + 14 + crate::directory_tree::width(w)..x + w - 14).contains(&mx)
                    && (y + 112..y + h - 50).contains(&my) => {
                self.page_start = crate::scrollbar::wheel(self.page_start, delta, self.total, self.rows);
                self.last_click = None;
                self.hovered = if mx < x + w - 30 && my >= y + 124 {
                    let index = self.page_start + (my - y - 124) / H;
                    (index < self.total && index < self.page_start + self.rows).then_some(index)
                } else { None };
                if let Err(e) = self.refresh() { self.status = e; }
            }
            InputEvent::Key(KeyEvent::Char('n' | 'N')) => self.show_dialog(),
            InputEvent::Key(KeyEvent::Char('s' | 'S')) => {
                self.devices = crate::ahci::scan_disks();
                for dev in self.devices.iter_mut().flatten() {
                    let _ = partitions::recover_tail(dev);
                }
                partitions::bump_drive_epoch();
                self.epoch = partitions::drive_epoch();
                self.scan_drives();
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
                    || self.devices.iter().flatten().next().map_or(0, |d| d.index()),
                    |d| d.disk.index(),
                ))
            }
            InputEvent::MouseLeftClick(mx, my) => {
                let sb_x = x + w.saturating_sub(29);
                if let Some(start) = self.scroll.on_click(
                    mx, my, sb_x, y + 114, h.saturating_sub(166), self.page_start, self.total, self.rows,
                ) {
                    self.page_start = start;
                    self.hovered = None;
                    self.last_click = None;
                    if let Err(e) = self.refresh() { self.status = e; }
                    return Action::None;
                }
                if (y + 39..y + 64).contains(&my) {
                    self.last_click = None;
                    if (x + 14..x + 132).contains(&mx) {
                        self.show_dialog();
                    } else if (x + 136..x + 234).contains(&mx) {
                        self.devices = crate::ahci::scan_disks();
                        for dev in self.devices.iter_mut().flatten() {
                            let _ = partitions::recover_tail(dev);
                        }
                        partitions::bump_drive_epoch();
                        self.epoch = partitions::drive_epoch();
                        self.scan_drives();
                        if let Err(e) = self.refresh() {
                            self.status = e;
                        }
                    } else if (x + 238..x + 356).contains(&mx) {
                        return Action::Properties(self.selected_drive().map_or(0, |d| d.disk.index()));
                    } else if (x + 360..x + 466).contains(&mx) {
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
            InputEvent::MouseRightClick(mx, my) => {
                self.last_click = None;
                let sidebar = crate::directory_tree::width(w);
                let sb_x = x + w.saturating_sub(29);
                if (x + 14 + sidebar..sb_x).contains(&mx) && (y + 124..y + h - 50).contains(&my) {
                    let row = (my - y - 124) / H;
                    let selected = self.page_start + row;
                    if row < self.rows && selected < self.total {
                        self.selected = selected;
                        if let Some(d) = self.selected_drive() {
                            return Action::ContextMenu(d, mx, my);
                        }
                    }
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
        let bg = crate::theme::WINDOW_BG;
        let ink = crate::theme::NEUTRAL_900;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, bg);
        canvas.draw_border(x, y, w, h, crate::theme::ACCENT_DARK);
        let bar = crate::theme::TOOLBAR_BG;
        canvas.fill_rect(x + 2, y + 34, w - 4, 34, bar);
        for (offset, width, label) in [
            (14, 118, crate::i18n::tr("+ Ổ đĩa mới [N]")),
            (136, 98, crate::i18n::tr("Quét lại [S]")),
            (238, 118, crate::i18n::tr("Thuộc tính [R]")),
            (360, 106, "< RAM [Bksp]"),
            (470, 100, crate::i18n::tr("Đóng [Esc]")),
        ] {
            draw_button(canvas, x + offset, y + 39, width, label);
        }
        let total_pages = self.total.div_ceil(self.rows).max(1);
        let cur_page = if self.page_start == 0 {
            1
        } else {
            ((self.page_start + self.rows - 1) / self.rows + 1).min(total_pages)
        };
        let mut line = Text::new();
        let _ = crate::tr_write!(
            line,
            "{} ổ đĩa  |  Trang {} / {}  |  Lăn chuột / PgUp / PgDn",
            self.total,
            cur_page,
            total_pages
        );
        canvas.draw_text(x + 16, y + 82, line.text(), ink, bg);
        let mut cname_buf = [0u8; 40];
        let cname_len = crate::netwire::write_display_name(&mut cname_buf);
        let cname_txt = core::str::from_utf8(&cname_buf[..cname_len]).unwrap_or("[Easy OS]");
        if let Some((_, bound, peer_count, _)) = crate::network::status_detail() {
            let mut badge = Text::new();
            if peer_count > 0 {
                let _ = write!(badge, "{}  ({} PC)", cname_txt, peer_count);
            } else {
                let _ = write!(badge, "{}", cname_txt);
            }
            let nw = GuiCanvas::text_width(badge.text());
            if w > nw + 320 {
                let net_fg = if bound.is_some() {
                    crate::theme::SUCCESS
                } else {
                    crate::theme::NEUTRAL_600
                };
                canvas.draw_text(x + w - 16 - nw, y + 82, badge.text(), net_fg, bg);
            }
        }
        let sidebar = crate::directory_tree::width(w);
        let pane_border = if self.pane_hovered || self.scroll.active() {
            crate::theme::BLUE_500
        } else {
            crate::theme::NEUTRAL_300
        };
        canvas.fill_rect(x + 14 + sidebar, y + 112, w - 28 - sidebar, h - 162, white);
        canvas.draw_border(x + 14 + sidebar, y + 112, w - 28 - sidebar, h - 162, pane_border);
        if self.total == 0 {
            canvas.draw_text(
                x + 34 + sidebar,
                y + 148,
                crate::i18n::tr("Chưa có ổ đĩa. Nhấn N để tạo ổ mới từ dung lượng trống."),
                crate::theme::NEUTRAL_500,
                white,
            );
        }
        for (row, item) in self.items[..self.rows].iter().enumerate() {
            if let Some(d) = item {
                let ry = y + 124 + row * H;
                let selected = self.page_start + row == self.selected;
                let hovered = self.hovered == Some(self.page_start + row);
                let row_bg = if selected { crate::theme::ACCENT }
                    else if hovered { crate::theme::ACCENT_SUBTLE }
                    else { white };
                let fg = if selected { white } else { ink };
                canvas.fill_rect(x + 18 + sidebar, ry, w - 52 - sidebar, 52, row_bg);
                if hovered && !selected {
                    canvas.draw_border(x + 18 + sidebar, ry, w - 52 - sidebar, 52, crate::theme::BLUE_300);
                }
                draw_drive_icon(canvas, x + 25 + sidebar, ry + 16);
                let mut title = Text::new();
                let _ = write!(title, "<{}>  {}", d.code.text(), d.fs.name());
                if self.page_label_len.get(row).copied().unwrap_or(0) > 0 {
                    let label = core::str::from_utf8(
                        &self.page_label_bytes[row][..self.page_label_len[row] as usize],
                    )
                    .unwrap_or("");
                    let _ = write!(title, "  |  {}", label);
                }
                canvas.draw_text_clipped(
                    x + 58 + sidebar,
                    ry + 6,
                    title.text(),
                    fg,
                    row_bg,
                    w - 58 - sidebar - 36,
                );
                let mut info = Text::new();
                let _ = crate::tr_write!(
                    info,
                    "{} MiB  |  Ổ đĩa {}  |  LBA {}",
                    d.partition.sectors / 2048,
                    self.display_ordinal(d.disk),
                    d.partition.start
                );
                canvas.draw_text(x + 58 + sidebar, ry + 28, info.text(), fg, row_bg);
            }
        }
        crate::scrollbar::draw_with_state(canvas, x + w.saturating_sub(29), y + 114, h.saturating_sub(166),
            self.page_start, self.total, self.rows, self.scroll.hover);
        canvas.fill_rect(x + 2, y + h - 36, w - 4, 34, crate::theme::NEUTRAL_200);
        canvas.draw_text(x + 14, y + h - 27, crate::i18n::tr(status), ink, crate::theme::NEUTRAL_200);
    }
    pub fn render_dialog(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let white = crate::theme::WHITE;
        if let Some(d) = &self.dialog {
            let (dx, dy, dw) = Self::dialog_rect(x, y, w, h);
            let panel = crate::theme::FLYOUT_BG;
            canvas.draw_dialog_card(
                dx,
                dy,
                dw,
                286,
                crate::theme::FLYOUT_DEEP,
                white,
                panel,
                crate::theme::NEUTRAL_600,
                crate::i18n::tr("Tạo phân vùng FAT32 mới"),
                false,
            );
            let mut device = Text::new();
            let _ = crate::tr_write!(
                device,
                "Ổ cứng #{} (Trái/Phải để đổi)",
                d.device + 1
            );
            let size = core::str::from_utf8(&d.size[..d.size_len]).unwrap_or("");
            let code = core::str::from_utf8(&d.code[..d.code_len]).unwrap_or("");
            for (i, (label, value)) in [
                (crate::i18n::tr("Ổ cứng"), device.text()),
                ("MiB (>=36)", size),
                (
                    crate::i18n::tr("Mã ổ"),
                    if code.is_empty() {
                        crate::i18n::tr("(trống: tự động A1...A1000, B1...)")
                    } else {
                        code
                    },
                ),
            ]
            .iter()
            .enumerate()
            {
                let ry = dy + 50 + i * 48;
                canvas.draw_text(dx + 20, ry + 8, crate::i18n::tr(label), white, panel);
                let color = if i == d.field {
                    crate::theme::ACCENT_LIGHT
                } else {
                    crate::theme::NEUTRAL_500
                };
                canvas.fill_round_rect(dx + 130, ry, dw - 150, 32, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_800);
                canvas.stroke_round_rect(dx + 130, ry, dw - 150, 32, crate::theme::RADIUS_CONTROL, color);
                canvas.draw_text(dx + 140, ry + 8, value, white, crate::theme::NEUTRAL_800);
            }
            canvas.draw_text(
                dx + 20,
                dy + 196,
                crate::i18n::tr("Lên/Xuống: chọn ô nhập. Enter: tạo. Esc: hủy."),
                white,
                panel,
            );
            let end = d.error.len().min((dw - 40) / 7);
            let error = &d.error[..end];
            canvas.draw_text(dx + 20, dy + 216, crate::i18n::tr(error), crate::theme::ROSE_400, panel);
            draw_button(canvas, dx + 20, dy + 238, 130, crate::i18n::tr("Tạo [Enter]"));
            draw_button(canvas, dx + dw - 150, dy + 238, 130, crate::i18n::tr("Hủy [Esc]"));
        }
    }
    fn dialog_rect(x: usize, y: usize, w: usize, h: usize) -> (usize, usize, usize) {
        let width = 560.min(w.saturating_sub(12));
        (x + (w - width) / 2, y + h.saturating_sub(286) / 2, width)
    }
}

use crate::ahci::DiskSource;
use crate::block::BlockDevice;
use crate::canvas::GuiCanvas;
use crate::drive_manager::{Drive, DriveFs};
use crate::install_disk::SECTORS_PER_MIB;
use crate::log::LogLevel;
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;
use crate::ui::app::AppContext;
use crate::vfs::{NodeId, Vfs};
use core::fmt::Write;
use alloc::vec::Vec;
use super::{draw_button, DriveVolumeProperties, EasyExplorer, ExplorerView, format_drive_capacity, format_ts, PropertiesLine};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskInfo {
    pub index: u8,
    pub present: bool,
    pub sectors: u64,
    pub size_mib: u64,
    pub model: [u8; 40],
    pub serial: [u8; 20],
}

impl DiskInfo {
    pub fn empty() -> Self {
        Self {
            index: 0,
            present: false,
            sectors: 0,
            size_mib: 0,
            model: [b' '; 40],
            serial: [b' '; 20],
        }
    }
    pub fn model_text(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("").trim()
    }
    pub fn serial_text(&self) -> &str {
        core::str::from_utf8(&self.serial).unwrap_or("").trim()
    }
}


#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartitionEntry {
    /// LBA đầu phân vùng (u64 — đĩa GPT lớn có phân vùng sau mốc 2 TiB).
    pub start: u64,
    pub sectors: u64,
    pub part_type: u8,
    pub label: [u8; 11],
    pub utf8_label: [u8; crate::install_disk::DISPLAY_LABEL_CAP],
    pub utf8_label_len: u8,
    pub existing_fat32: bool,
    /// Hệ thống tệp nhận diện được từ boot sector ("NTFS", "exFAT"), rỗng nếu không nhận ra.
    pub fs_name: &'static str,
}

impl PartitionEntry {
    pub const fn empty() -> Self {
        Self {
            start: 0,
            sectors: 0,
            part_type: 0,
            label: *b"           ",
            utf8_label: [0; crate::install_disk::DISPLAY_LABEL_CAP],
            utf8_label_len: 0,
            existing_fat32: false,
            fs_name: "",
        }
    }
    pub fn size_mib(&self) -> u64 {
        self.sectors / u64::from(SECTORS_PER_MIB)
    }
    pub fn label_text(&self) -> &str {
        if self.utf8_label_len > 0 {
            let n = (self.utf8_label_len as usize).min(self.utf8_label.len());
            if let Ok(s) = core::str::from_utf8(&self.utf8_label[..n]) {
                return s.trim();
            }
        }
        core::str::from_utf8(&self.label).unwrap_or("").trim()
    }
    pub fn type_text(&self) -> &'static str {
        if !self.fs_name.is_empty() {
            self.fs_name
        } else {
            match self.part_type {
                0x0b | 0x0c => "FAT32",
                0x05 | 0x0f => crate::i18n::tr("Mở rộng"),
                0x07 => "NTFS / exFAT",
                0x83 => "Linux",
                0xef => "EFI",
                _ => crate::i18n::tr("Khác"),
            }
        }
    }
    pub fn status_text(&self) -> &'static str {
        if self.existing_fat32 || !self.fs_name.is_empty() {
            crate::i18n::tr("Đã định dạng")
        } else {
            crate::i18n::tr("Chưa định dạng")
        }
    }
}


const PART_PAGE_CAP: usize = 16;

#[derive(Clone, Copy)]
pub struct DiskPartitionPage {
    pub items: [PartitionEntry; PART_PAGE_CAP],
    pub len: usize,
    pub page_start: usize,
    pub total: usize,
    pub boot_sectors: u32,
    pub used_sectors: u64,
}


pub(super) fn disk_partition_rows(win_h: usize) -> usize {
    (win_h.saturating_sub(128 + 50 + 32) / DISK_ROW_H).clamp(1, PART_PAGE_CAP)
}

fn write_usize_ascii(mut n: usize, out: &mut [u8], pos: &mut usize) {
    let mut tmp = [0u8; 20];
    let mut len = 0;
    if n == 0 {
        tmp[0] = b'0';
        len = 1;
    } else {
        while n > 0 && len < tmp.len() {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
    }
    for i in (0..len).rev() {
        if *pos < out.len() {
            out[*pos] = tmp[i];
            *pos += 1;
        }
    }
}

pub(super) fn stream_disk_partition_page(
    disk: &mut DiskSource,
    page_start: usize,
    rows: usize,
) -> Result<DiskPartitionPage, &'static str> {
    let mut sector = [0u8; 512];
    disk.read(0, &mut sector)?;
    let mut boot_sectors = 0u32;
    if sector[510..512] == [0x55, 0xaa] {
        let t1 = sector[450];
        let s1 = u32::from_le_bytes([sector[454], sector[455], sector[456], sector[457]]);
        let n1 = u32::from_le_bytes([sector[458], sector[459], sector[460], sector[461]]);
        let t2 = sector[466];
        let s2 = u32::from_le_bytes([sector[470], sector[471], sector[472], sector[473]]);
        let n2 = u32::from_le_bytes([sector[474], sector[475], sector[476], sector[477]]);
        if t1 == 0x20 && s1 == 1 && n1 > 0 && t2 == 0x0c && s2 == s1.saturating_add(n1) && n2 > 0 {
            let end = (s2 as u64 + n2 as u64).div_ceil(SECTORS_PER_MIB as u64) * SECTORS_PER_MIB as u64;
            if end < disk.sectors() {
                boot_sectors = end as u32;
            }
        }
    }
    let cap = rows.clamp(1, PART_PAGE_CAP);
    let mut page = DiskPartitionPage {
        items: [PartitionEntry::empty(); PART_PAGE_CAP],
        len: 0,
        page_start,
        total: 0,
        boot_sectors,
        used_sectors: 0,
    };
    crate::partitions::visit(disk, |d, p| {
        let p_end = p.start as u64 + p.sectors as u64;
        if boot_sectors > 0 && p_end <= boot_sectors as u64 {
            return Ok(());
        }
        page.used_sectors = page.used_sectors.saturating_add(p.sectors as u64);
        if page.total >= page_start && page.len < cap {
            let mut existing_fat32 = false;
            let mut fs_name = "";
            let mut label = *b"RAW PART   ";
            let mut utf8_label = [0u8; crate::install_disk::DISPLAY_LABEL_CAP];
            let mut utf8_label_len = 0u8;
            if d.read(p.start as u64, &mut sector).is_ok()
                && sector[510..512] == [0x55, 0xaa]
            {
                if &sector[82..90] == b"FAT32   "
                    && u16::from_le_bytes([sector[11], sector[12]]) == 512
                {
                    existing_fat32 = true;
                    label.copy_from_slice(&sector[71..82]);
                    for b in &mut label {
                        if !b.is_ascii_graphic() && *b != b' ' {
                            *b = b' ';
                        }
                    }
                } else if let Some(name) = crate::install_disk::detect_fs_name(&sector) {
                    // NTFS/exFAT: dòng phụ đã hiển thị loại hệ thống tệp (`fs_name`),
                    // nên nhãn chỉ giữ Volume Label thật từ MFT (rỗng nếu không đặt nhãn).
                    fs_name = name;
                    label = *b"           ";
                    if name == "NTFS" {
                        if let Some(n) = crate::install_disk::ntfs_volume_label(d, p.start, &mut utf8_label) {
                            utf8_label_len = n as u8;
                        }
                    }
                }
            }
            if !existing_fat32 && fs_name.is_empty()
                && crate::ext::probe(d, p.start)
            {
                // ext2/3/4: sector đầu không có 0x55AA (vùng boot trống) — dò
                // superblock tại byte 1024 của phân vùng, lấy s_volume_name.
                fs_name = "EXT";
                label = *b"           ";
                if let Some(n) = crate::ext::volume_label(d, p.start, &mut utf8_label) {
                    utf8_label_len = n as u8;
                }
            }
            page.items[page.len] = PartitionEntry {
                start: p.start,
                sectors: p.sectors,
                part_type: p.kind,
                label,
                utf8_label,
                utf8_label_len,
                existing_fat32,
                fs_name,
            };
            page.len += 1;
        }
        page.total += 1;
        Ok(())
    })?;
    Ok(page)
}

const DISK_ROW_H: usize = 56;
const DISK_LIST_Y_OFFSET: usize = 112;

fn render_partition_row(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    w: usize,
    part: &PartitionEntry,
    is_selected: bool,
    idx: usize,
) {
    let (row_bg, text_fg) = if is_selected {
        (crate::theme::ACCENT, crate::theme::WHITE)
    } else {
        (crate::theme::WHITE, crate::theme::NEUTRAL_800)
    };
    canvas.fill_rect(x + 4, y, w - 8, DISK_ROW_H.saturating_sub(4), row_bg);

    // Icon phan vung
    let icon_x = x + 14;
    let icon_y = y + 4;
    let part_color = if part.existing_fat32 {
        crate::theme::TEAL_600
    } else if !part.fs_name.is_empty() {
        crate::theme::BLUE_500
    } else {
        crate::theme::CAUTION
    };
    canvas.fill_rect(icon_x, icon_y, 20, 16, part_color);
    canvas.fill_rect(icon_x + 6, icon_y + 4, 8, 8, crate::theme::WHITE);
    canvas.fill_rect(icon_x + 8, icon_y + 12, 4, 2, crate::theme::NEUTRAL_800);

    // Ten phan vung (ho tro so thu tu nhieu chu so: Phan vung 1 .. Phan vung 1000+)
    let mut title_buf = [0u8; 64];
    let mut cur = 0;
    let prefix = crate::i18n::tr("Phân vùng ").as_bytes();
    title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
    cur += prefix.len();
    write_usize_ascii(idx + 1, &mut title_buf, &mut cur);
    let label = part.label_text();
    if !label.is_empty() {
        title_buf[cur..cur + 2].copy_from_slice(b" [");
        cur += 2;
        let l = crate::text::prefix_len(label, title_buf.len().saturating_sub(cur + 1));
        title_buf[cur..cur + l].copy_from_slice(&label.as_bytes()[..l]);
        cur += l;
        title_buf[cur] = b']';
        cur += 1;
    }
    let title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Phân vùng"));
    canvas.draw_text(x + 44, y + 6, title, text_fg, row_bg);

    // Loai + dung luong
    let mut info_buf = [0u8; 64];
    let mut icur = 0;
    let type_str = part.type_text();
    info_buf[icur..icur + type_str.len()].copy_from_slice(type_str.as_bytes());
    icur += type_str.len();
    info_buf[icur] = b' ';
    icur += 1;
    info_buf[icur] = b'(';
    icur += 1;
    // Chuyen size_mib sang buf (khong su dung format!)
    let mut size_temp = [0u8; 12];
    let mut sz = part.size_mib();
    let mut si = 0;
    while sz > 0 && si < size_temp.len() {
        size_temp[si] = b'0' + (sz % 10) as u8;
        sz /= 10;
        si += 1;
    }
    for j in (0..si).rev() {
        info_buf[icur] = size_temp[j];
        icur += 1;
    }
    if si == 0 {
        info_buf[icur] = b'0';
        icur += 1;
    }
    let mib_str = b" MiB)";
    info_buf[icur..icur + 5].copy_from_slice(mib_str);
    icur += 5;
    let info_text = core::str::from_utf8(&info_buf[..icur]).unwrap_or("");
    canvas.draw_text(x + 44, y + 26, info_text, crate::theme::NEUTRAL_600, row_bg);

    // Trang thai
    let st = part.status_text();
    let st_color = if part.existing_fat32 {
        crate::theme::TEAL_600
    } else if !part.fs_name.is_empty() {
        crate::theme::BLUE_500
    } else {
        crate::theme::CRITICAL_DARK
    };
    canvas.draw_text(x + w - 140, y + 6, st, st_color, row_bg);
    // Bat dau phan vung (LBA)
    let mut start_buf = [0u8; 12];
    let mut start_temp = [0u8; 12];
    let mut s = part.start;
    let mut i = 0;
    while s > 0 && i < start_temp.len() {
        start_temp[i] = b'0' + (s % 10) as u8;
        s /= 10;
        i += 1;
    }
    let mut out_len = 0;
    for j in (0..i).rev() {
        start_buf[out_len] = start_temp[j];
        out_len += 1;
    }
    if out_len == 0 {
        start_buf[out_len] = b'0';
        out_len = 1;
    }
    canvas.draw_text(
        x + w - 140,
        y + 26,
        core::str::from_utf8(&start_buf[..out_len]).unwrap_or("0"),
        crate::theme::NEUTRAL_500,
        row_bg,
    );
}

pub fn render_disk_partitions(
    canvas: &mut GuiCanvas,
    disk: &DiskInfo,
    page: &DiskPartitionPage,
    selected_part: usize,
    scroll_hover: crate::scrollbar::ArrowHover,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
) {
    canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::WINDOW_BG);
    canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::ACCENT_DARK);

    // Thanh tieu de
    canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::ACCENT_DARK);
    let mut title_buf = [0u8; 64];
    let mut cur = 0;
    let prefix = crate::i18n::tr("Ổ đĩa #").as_bytes();
    title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
    cur += prefix.len();
    let mut idx_buf = [0u8; 4];
    let mut idx_pos = 0;
    write_usize_ascii(disk.index as usize, &mut idx_buf, &mut idx_pos);
    title_buf[cur..cur + idx_pos].copy_from_slice(&idx_buf[..idx_pos]);
    cur += idx_pos;
    title_buf[cur..cur + 3].copy_from_slice(b" - ");
    cur += 3;
    let model = disk.model_text();
    let suffix = crate::i18n::tr(" - Các phân vùng").as_bytes();
    let m_len = model.as_bytes().len().min(title_buf.len() - cur - suffix.len());
    title_buf[cur..cur + m_len].copy_from_slice(&model.as_bytes()[..m_len]);
    cur += m_len;
    title_buf[cur..cur + suffix.len()].copy_from_slice(suffix);
    cur += suffix.len();
    let title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Ổ đĩa"));
    canvas.draw_text(win_x + 14, win_y + 9, title, crate::theme::WHITE, crate::theme::ACCENT_DARK);

    let close_x = win_x + win_w - 28;
    let close_y = win_y + 5;
    canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
    canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

    // Thanh co so
    canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::TOOLBAR_BG);
    let btn_y = win_y + 39;
    draw_button(canvas, win_x + 14, btn_y, 118, crate::i18n::tr("Thuộc tính [R]"));
    draw_button(canvas, win_x + 136, btn_y, 106, crate::i18n::tr("Định dạng [F]"));
    draw_button(canvas, win_x + 246, btn_y, 82, crate::i18n::tr("Xóa [D]"));
    draw_button(canvas, win_x + 332, btn_y, 110, crate::i18n::tr("< Ổ đĩa [Bksp]"));
    draw_button(canvas, win_x + 446, btn_y, 100, crate::i18n::tr("Đóng [Esc]"));

    // Anh o dia duoc chon (Visual Disk Map)
    let bar_x = win_x + 14;
    let bar_y = win_y + 78;
    let bar_w = win_w.saturating_sub(28);
    let bar_h = 34;
    canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_300);
    canvas.draw_border(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_500);

    let total = disk.sectors.max(1);
    let usable_px = bar_w.saturating_sub(2);
    let mut cur_px = bar_x + 1;

    // Vung Boot (dau dia)
    if page.boot_sectors > 0 {
        let seg_w = ((page.boot_sectors as u64 * usable_px as u64) / total)
            .max(24)
            .min(usable_px as u64) as usize;
        if seg_w > 0 {
            canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, crate::theme::ACCENT_DEEP);
            if seg_w >= 44 {
                canvas.draw_text(cur_px + 6, bar_y + 8, crate::i18n::tr("Khởi động"), crate::theme::WHITE, crate::theme::ACCENT_DEEP);
            }
            cur_px += seg_w;
        }
    }

    // Cac phan vung tren trang hien tai (hoac tong quan neu nhieu trang)
    let part_count = page.total;
    if part_count == page.len {
        let min_seg = (usable_px / (page.len * 2).max(1)).clamp(4, 24) as u64;
        for i in 0..page.len {
            let p = &page.items[i];
            let seg_w = ((p.sectors as u64 * usable_px as u64) / total)
                .max(min_seg)
                .min((bar_x + 1 + usable_px).saturating_sub(cur_px) as u64) as usize;
            if seg_w == 0 {
                continue;
            }
            let (seg_color, short_lbl) = if p.start < u64::from(page.boot_sectors) {
                (crate::theme::CRITICAL, crate::i18n::tr("Xung đột"))
            } else if p.existing_fat32 {
                (crate::theme::TEAL_600, "FAT32")
            } else if p.part_type == 0x0c {
                (crate::theme::ACCENT_MID, "FAT32*")
            } else if !p.fs_name.is_empty() {
                (crate::theme::BLUE_500, p.fs_name)
            } else {
                (crate::theme::CAUTION_DARK, crate::i18n::tr("Khác"))
            };
            canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, seg_color);
            if page.page_start + i == selected_part {
                canvas.draw_border(cur_px, bar_y + 1, seg_w, bar_h - 2, crate::theme::YELLOW_300);
            } else if cur_px + seg_w < bar_x + 1 + usable_px {
                canvas.fill_rect(cur_px + seg_w - 1, bar_y + 1, 1, bar_h - 2, crate::theme::WHITE);
            }
            if seg_w >= 54 {
                canvas.draw_text(cur_px + 6, bar_y + 8, short_lbl, crate::theme::WHITE, seg_color);
            }
            cur_px += seg_w;
        }
    } else if part_count > 0 {
        let rem_px = (bar_x + 1 + usable_px).saturating_sub(cur_px);
        let used_px = ((page.used_sectors * rem_px as u64) / total).clamp(64, rem_px as u64) as usize;
        canvas.fill_rect(cur_px, bar_y + 1, used_px, bar_h - 2, crate::theme::TEAL_600);
        let mut bar_lbl = [0u8; 48];
        let mut bl = 0;
        write_usize_ascii(part_count, &mut bar_lbl, &mut bl);
        let tag = crate::i18n::tr(" phân vùng (PgUp/PgDn)").as_bytes();
        let cp = tag.len().min(bar_lbl.len() - bl);
        bar_lbl[bl..bl + cp].copy_from_slice(&tag[..cp]);
        bl += cp;
        if used_px >= 160 {
            if let Ok(s) = core::str::from_utf8(&bar_lbl[..bl]) {
                canvas.draw_text(cur_px + 8, bar_y + 8, s, crate::theme::WHITE, crate::theme::TEAL_600);
            }
        }
    }

    // Danh sach phan vung chi tiet
    let list_x = win_x + 14;
    let list_y = win_y + 128;
    let list_w = win_w - 28;
    // Height is relative to the window, independent of its desktop position.
    let list_h = win_h.saturating_sub(128 + 50);
    canvas.fill_rect(list_x, list_y, list_w, list_h, crate::theme::WHITE);
    canvas.draw_border(list_x, list_y, list_w, list_h, crate::theme::NEUTRAL_300);

    // Header cot
    let rows = disk_partition_rows(win_h);
    canvas.fill_rect(list_x + 1, list_y + 1, list_w - 2, 26, crate::theme::NEUTRAL_200);
    let mut hdr_buf = [0u8; 64];
    let mut hl = 0;
    let hprefix = crate::i18n::tr("Tên phân vùng (").as_bytes();
    hdr_buf[..hprefix.len()].copy_from_slice(hprefix);
    hl += hprefix.len();
    write_usize_ascii(part_count, &mut hdr_buf, &mut hl);
    let hmid = crate::i18n::tr(" PV - Trang ").as_bytes();
    hdr_buf[hl..hl + hmid.len()].copy_from_slice(hmid);
    hl += hmid.len();
    write_usize_ascii(page.page_start / rows + 1, &mut hdr_buf, &mut hl);
    hdr_buf[hl] = b'/';
    hl += 1;
    write_usize_ascii(part_count.div_ceil(rows).max(1), &mut hdr_buf, &mut hl);
    hdr_buf[hl] = b')';
    hl += 1;
    let hdr_text = core::str::from_utf8(&hdr_buf[..hl]).unwrap_or(crate::i18n::tr("Tên phân vùng"));
    canvas.draw_text(list_x + 12, list_y + 5, hdr_text, crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 300, list_y + 5, crate::i18n::tr("Loại"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 200, list_y + 5, crate::i18n::tr("Dung lượng"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 100, list_y + 5, crate::i18n::tr("Trạng thái"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);

    if part_count == 0 {
        canvas.draw_text(
            list_x + 20,
            list_y + 44,
            crate::i18n::tr("(Ổ đĩa chưa có phân vùng nào)"),
            crate::theme::NEUTRAL_400,
            crate::theme::WHITE,
        );
    } else {
        for i in 0..page.len {
            let row_y = list_y + 32 + i * DISK_ROW_H;
            if row_y + DISK_ROW_H > list_y + list_h {
                break;
            }
            let global_idx = page.page_start + i;
            render_partition_row(
                canvas,
                list_x,
                row_y,
                list_w.saturating_sub(14),
                &page.items[i],
                global_idx == selected_part,
                global_idx,
            );
        }
    }
    crate::scrollbar::draw_with_state(
        canvas,
        list_x + list_w.saturating_sub(15),
        list_y + 28,
        list_h.saturating_sub(30),
        page.page_start,
        part_count,
        rows,
        scroll_hover,
    );

    // Thanh trang thai
    let status_y = win_y + win_h - 36;
    canvas.fill_rect(win_x + 2, status_y, win_w - 4, 34, crate::theme::NEUTRAL_200);
    canvas.draw_text(
        win_x + 14,
        status_y + 9,
        crate::i18n::tr("Enter/Xem: Thuộc tính phân vùng   |   Nút phải: Menu chức năng   |   Backspace: Quay lại danh sách ổ đĩa"),
        crate::theme::NEUTRAL_900,
        crate::theme::NEUTRAL_200,
    );
}

impl EasyExplorer {

    pub fn begin_drive_scan(&mut self) {
        crate::drive_manager::ensure_scan();
        self.fill_disk_infos();
        self.disks_gen = crate::drive_manager::scan_generation();
        self.drives.sync_now();
    }

    pub fn poll_drive_scan(&mut self) -> bool {
        let mut dirty = self.drives.poll_scan();
        let gen = crate::drive_manager::scan_generation();
        if gen != self.disks_gen {
            self.disks_gen = gen;
            self.fill_disk_infos();
            dirty = true;
        }
        dirty
    }

    fn fill_disk_infos(&mut self) {
        let devices = crate::drive_manager::scan_devices_vec();
        let mut disks: Vec<DiskInfo> = Vec::new();
        for d in devices.iter() {
            let (model_str, serial_str) = match d {
                DiskSource::Ata(a) => (
                    core::str::from_utf8(&a.model).unwrap_or("ATA"),
                    core::str::from_utf8(&a.serial).unwrap_or(""),
                ),
                DiskSource::Ahci(a) => (a.model_text(), a.serial_text()),
                DiskSource::Usb(_) => ("USB Mass Storage", ""),
                DiskSource::Nvme(d) => (d.model_text(), d.serial_text()),
            };
            let mut model = [0u8; 40];
            let mb = model_str.as_bytes();
            model[..mb.len().min(40)].copy_from_slice(&mb[..mb.len().min(40)]);
            let mut serial = [0u8; 20];
            let sb = serial_str.as_bytes();
            serial[..sb.len().min(20)].copy_from_slice(&sb[..sb.len().min(20)]);
            disks.push(DiskInfo {
                index: d.index(),
                present: true,
                sectors: d.sectors(),
                size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                model,
                serial,
            });
        }
        self.disks = disks;
        if self.selected_disk >= self.disks.len() && !self.disks.is_empty() {
            self.selected_disk = self.disks.len() - 1;
        }
    }

    pub fn rescan_disks(&mut self, ctx: &mut AppContext) {
        self.last_disk_click = None;
        let mut disks: Vec<DiskInfo> = Vec::new();
        let all_devices = crate::ahci::scan_disks();
        for d in all_devices.iter() {
            let (model_str, serial_str) = match d {
                DiskSource::Ata(a) => (
                    core::str::from_utf8(&a.model).unwrap_or("ATA"),
                    core::str::from_utf8(&a.serial).unwrap_or(""),
                ),
                DiskSource::Ahci(a) => (a.model_text(), a.serial_text()),
                DiskSource::Usb(_) => ("USB Mass Storage", ""),
                DiskSource::Nvme(d) => (d.model_text(), d.serial_text()),
            };
            let mut model = [0u8; 40];
            let mb = model_str.as_bytes();
            model[..mb.len().min(40)].copy_from_slice(&mb[..mb.len().min(40)]);
            let mut serial = [0u8; 20];
            let sb = serial_str.as_bytes();
            serial[..sb.len().min(20)].copy_from_slice(&sb[..sb.len().min(20)]);
            disks.push(DiskInfo {
                index: d.index(),
                present: true,
                sectors: d.sectors(),
                size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                model,
                serial,
            });
        }
        self.disks = disks;
        if self.selected_disk >= self.disks.len() && !self.disks.is_empty() {
            self.selected_disk = self.disks.len() - 1;
        }
        if self.disks.is_empty() {
            self.status_msg = "Không phát hiện ổ cứng IDE/SATA nào.";
        } else {
            self.status_msg = "Đã quét lại các ổ đĩa.";
            ctx.show_toast("Đã quét lại ổ đĩa", 2);
        }
    }

    fn load_partitions_for_disk(&mut self, disk_idx: usize) {
        self.selected_partition = 0;
        crate::log_info!("Explorer: đang mở thuộc tính ổ đĩa");
        if let Some(disk_info) = self.disks.get(disk_idx) {
            serial_println!("[EXPLORER] properties disk {}", disk_info.index);
        }
        self.load_partition_page_at(disk_idx, 0);
    }

    pub(super) fn load_partition_page_at(&mut self, disk_idx: usize, page_start: usize) {
        let Some(disk_info) = self.disks.get(disk_idx) else {
            self.current_part_page = None;
            return;
        };
        let Some(mut disk) = self.drives.disk_by_index(disk_info.index) else {
            self.current_part_page = None;
            return;
        };
        let rows = disk_partition_rows(self.win_h);
        match stream_disk_partition_page(&mut disk, page_start, rows) {
            Ok(page) => {
                if self.selected_partition >= page.total && page.total > 0 {
                    self.selected_partition = page.total - 1;
                    let clamped_start = self.selected_partition / rows * rows;
                    if clamped_start != page_start {
                        if let Ok(reloaded) = stream_disk_partition_page(&mut disk, clamped_start, rows) {
                            self.current_part_page = Some(reloaded);
                            self.status_msg = "Đã đọc bảng phân vùng.";
                            return;
                        }
                    }
                }
                self.current_part_page = Some(page);
                self.status_msg = "Đã đọc bảng phân vùng.";
            }
            Err(err) => {
                self.current_part_page = None;
                self.status_msg = err;
                self.drives.status = err;
                crate::log::log_raw(LogLevel::Error, err);
            }
        }
    }

    pub(super) fn select_partition_index(&mut self, disk_idx: usize, new_idx: usize) {
        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
        if total == 0 {
            self.selected_partition = 0;
            return;
        }
        self.selected_partition = new_idx.min(total - 1);
        let rows = disk_partition_rows(self.win_h);
        let needed_start = self.selected_partition / rows * rows;
        if self.current_part_page.as_ref().map_or(true, |p| p.page_start != needed_start) {
            self.load_partition_page_at(disk_idx, needed_start);
        }
    }

    pub(super) fn mount_drive(fs: &mut Vfs, drive: Drive) -> Result<NodeId, &'static str> {
        match drive.fs {
            DriveFs::Fat32 => {
                let mut label = [0; crate::partitions::CODE_LEN + 2];
                let len = drive.code.label(&mut label);
                let label =
                    core::str::from_utf8(&label[..len]).map_err(|_| "Mã ổ đĩa không hợp lệ.")?;
                fs.mount_fat32(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    label,
                )
            }
            DriveFs::Ntfs => {
                // Tên họ "NT": VFS tự chọn NT1, NT2, ... trống cho từng phân
                // vùng (trước đây cố định NT1/NT2 nên phân vùng thứ ba báo
                // "Điểm gắn kết đã tồn tại").
                let prefix = "NT";
                fs.mount_ntfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Btrfs => {
                let prefix = "BT";
                fs.mount_btrfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Ext => {
                let prefix = "EX";
                fs.mount_ext(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Hfs => {
                let prefix = "HF";
                fs.mount_hfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::BitLocker => Err("BitLocker: phân vùng mã hóa, không hỗ trợ mở."),
        }
    }

    pub(super) fn open_drive(&mut self, drive: Drive, fs: &mut Vfs) {
        // Phân vùng BitLocker bị mã hóa bởi Windows — chỉ hiển thị trạng thái,
        // KHÔNG mount và KHÔNG giải mã.
        if drive.fs == DriveFs::BitLocker {
            let msg = "Phân vùng đang được mã hóa bằng Windows BitLocker. Easy OS chưa hỗ trợ mở trực tiếp phân vùng này.";
            crate::log_info!("[DRIVES] mở ổ BitLocker (đang khóa) start={} bị chặn: mã hóa", drive.partition.start);
            self.status_msg = msg;
            self.drives.status = msg;
            return;
        }
        // Checkpoint bền vững: treo ở bước nào sẽ còn lại trên đĩa để đọc
        // qua Nhật ký hệ thống sau khởi động lại (xem crash_log.rs).
        crate::crash_log::checkpoint(format_args!(
            "CP open_drive mount begin start={} sectors={}",
            drive.partition.start, drive.partition.sectors
        ));
        match Self::mount_drive(fs, drive) {
            Ok(root) => {
                crate::crash_log::checkpoint(format_args!(
                    "CP open_drive mount ok root={}",
                    root
                ));
                self.enter_directory(root, fs);
                if self.current_dir == root {
                    crate::crash_log::checkpoint(format_args!(
                        "CP open_drive readdir ok root={}",
                        root
                    ));
                } else {
                    crate::crash_log::checkpoint(format_args!(
                        "CP open_drive readdir failed root={}",
                        root
                    ));
                }
                self.view_type = ExplorerView::Files;
                self.status_msg = match drive.fs {
                    DriveFs::Ntfs => "NTFS chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Btrfs => "Btrfs chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Ext => "EXT chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Hfs => "HFS+ chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Fat32 => "FAT32: N tạo thư mục, F tạo tệp, Ctrl+S lưu xuống đĩa.",
                    DriveFs::BitLocker => "BitLocker: phân vùng mã hóa, không hỗ trợ mở.",
                };
            }
            Err(err) => {
                crate::crash_log::checkpoint(format_args!(
                    "CP open_drive mount failed: {}",
                    err
                ));
                // Máy thật không nối serial: lỗi gắn kết phải vào được Nhật ký
                // hệ thống ngay trong lần chạy này để chụp lại được.
                struct MountLogBuf([u8; 96], usize);
                impl core::fmt::Write for MountLogBuf {
                    fn write_str(&mut self, s: &str) -> core::fmt::Result {
                        let b = s.as_bytes();
                        let n = b.len().min(self.0.len() - self.1);
                        self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
                        self.1 += n;
                        Ok(())
                    }
                }
                let mut buf = MountLogBuf([0; 96], 0);
                let _ = core::fmt::Write::write_fmt(
                    &mut buf,
                    format_args!(
                        "[MOUNT] lỗi: {} (start={} sectors={})",
                        err, drive.partition.start, drive.partition.sectors
                    ),
                );
                let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[MOUNT] lỗi gắn kết");
                crate::log::log_raw(LogLevel::Warn, text);
                self.status_msg = err;
                self.drives.status = err;
            }
        }
    }

    fn open_disk_files(&mut self, fs: &mut Vfs) {
        self.last_disk_click = None;
        if let Some(drive) = self.drives.selected_drive() {
            self.open_drive(drive, fs);
        } else {
            self.status_msg = "Chưa chọn ổ đĩa.";
        }
    }

    fn open_readonly_partition(&mut self, disk_idx: usize, fs: &mut Vfs) {
        let Some(page) = self.current_part_page.as_ref() else {
            return;
        };
        let offset = self.selected_partition.saturating_sub(page.page_start);
        if offset >= page.len {
            return;
        }
        let part = page.items[offset];
        let Some(disk_info) = self.disks.get(disk_idx) else {
            return;
        };
        let Some(disk) = self.drives.disk_by_index(disk_info.index) else {
            self.status_msg = "Không truy cập được ổ đĩa.";
            return;
        };
        let opened = match part.fs_name {
            "NTFS" => fs
                .mount_ntfs(disk, part.start, part.sectors, "NT")
                .map(|root| (root, "NTFS chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            "BTRFS" => fs
                .mount_btrfs(disk, part.start, part.sectors, "BT")
                .map(|root| (root, "Btrfs chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            "EXT" => fs
                .mount_ext(disk, part.start, part.sectors, "EX")
                .map(|root| (root, "EXT chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            _ => {
                self.status_msg =
                    "Chỉ phân vùng NTFS/BTRFS/EXT mở được ở chế độ chỉ đọc.";
                return;
            }
        };
        match opened {
            Ok((root, msg)) => {
                self.enter_directory(root, fs);
                if self.current_dir == root {
                    self.view_type = ExplorerView::Files;
                    self.status_msg = msg;
                }
                // current_dir != root: load_directory đã báo lỗi (vd quá 64 mục).
            }
            Err(err) => self.status_msg = err,
        }
    }

    pub(super) fn render_disk_window(&mut self, canvas: &mut GuiCanvas) {
        match self.view_type {
            ExplorerView::Disks => {
                self.tree.set_active_network(self.network_view);
                if self.network_view {
                    self.render_network_window(canvas);
                } else {
                    self.drives.render(canvas,self.win_x,self.win_y,self.win_w,self.win_h,self.status_msg);
                }
            }
            ExplorerView::DiskPartitions { disk_idx } => {
                if let Some(disk) = self.disks.get(disk_idx) {
                    if let Some(page) = self.current_part_page.as_ref() {
                        render_disk_partitions(
                            canvas,
                            &disk,
                            page,
                            self.selected_partition,
                            self.part_scroll.hover,
                            self.win_x,
                            self.win_y,
                            self.win_w,
                            self.win_h,
                        );
                    } else {
                        // A failed read already set the status. Do not retry/log on
                        // every repaint; return to the drive list with that error.
                        self.view_type = ExplorerView::Disks;
                        self.drives.render(canvas,self.win_x,self.win_y,self.win_w,self.win_h,self.status_msg);
                    }
                } else {
                    self.view_type = ExplorerView::Disks;
                }
            }
            ExplorerView::Files => {}
        }
    }

    pub(super) fn handle_disk_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        ctx: &mut AppContext,
        need_window_redraw: &mut bool,
        _need_input_only_redraw: &mut bool,
    ) {
        if self.view_type==ExplorerView::Disks {
            if self.network_view {
                self.handle_network_event(event, fs, ctx, need_window_redraw);
                return;
            }
            if let InputEvent::MouseMove(mx,my) = event {
                *need_window_redraw |= self.drives.pointer_move(mx,my,self.win_x,self.win_y,self.win_w,self.win_h);
                return;
            }
            use crate::drive_manager::Action;
            let action=self.drives.handle(event,self.win_x,self.win_y,self.win_w,self.win_h);
            self.status_msg=self.drives.status;
            match action {
                Action::None=>{},
                Action::Close=>self.is_visible=false,
                Action::Ram=>{self.network_view=false;self.view_type=ExplorerView::Files;self.enter_directory(NodeId::ROOT,fs);},
                Action::Properties(index)=>{
                    if let Some(slot)=self.disks.iter().position(|d|d.index==index) {
                        self.selected_disk=slot;self.load_partitions_for_disk(slot);
                        if self.current_part_page.is_some(){self.view_type=ExplorerView::DiskPartitions{disk_idx:slot};self.disk_details_open=true;}
                    }
                },
                Action::Open(drive)=>self.open_drive(drive, fs),
                Action::ContextMenu(drive, mx, my) => self.open_drive_menu(drive, mx, my),
            }
            *need_window_redraw=true;
            return;
        }
        if matches!(event,InputEvent::Key(_)) { self.last_disk_click = None; }
        match event {
            InputEvent::MouseMove(mx, my) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                    let page_start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                    let sb_x = self.win_x + self.win_w.saturating_sub(29);
                    let (moved, hover_changed) = self.part_scroll.on_move(
                        mx, my, sb_x, self.win_y + 156, self.win_h.saturating_sub(208),
                        page_start, total, rows,
                    );
                    if let Some(start) = moved {
                        self.select_partition_index(disk_idx, start);
                        *need_window_redraw = true;
                    } else if hover_changed {
                        *need_window_redraw = true;
                    }
                }
                return;
            }
            InputEvent::MouseWheel(mx, my, delta)
                if (self.win_x + 14..self.win_x + self.win_w - 14).contains(&mx)
                    && (self.win_y + 128..self.win_y + self.win_h - 50).contains(&my) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let target = self.selected_partition.saturating_add_signed(
                        delta as isize * 3);
                    self.select_partition_index(disk_idx, target);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Esc) => {
                match self.view_type {
                    ExplorerView::DiskPartitions { .. } => {
                        self.view_type = ExplorerView::Disks;
                        *need_window_redraw = true;
                    }
                    _ => {
                        // O man hinh Disks, Esc dong cua so Explorer (giong [Dong])
                        self.is_visible = false;
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                match self.view_type {
                    ExplorerView::DiskPartitions { .. } => {
                        self.view_type = ExplorerView::Disks;
                        *need_window_redraw = true;
                        self.status_msg = "Đã quay lại danh sách ổ đĩa.";
                    }
                    _ => {}
                }
            }
            InputEvent::Key(KeyEvent::Up) => {
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                        if self.selected_partition > 0 {
                            self.select_partition_index(disk_idx, self.selected_partition - 1);
                            *need_window_redraw = true;
                        } else if total > 0 {
                            self.select_partition_index(disk_idx, total - 1);
                            *need_window_redraw = true;
                        }
                    }
                    _ => {}
                }
            }
            InputEvent::Key(KeyEvent::Down) => {
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                        if self.selected_partition + 1 < total {
                            self.select_partition_index(disk_idx, self.selected_partition + 1);
                            *need_window_redraw = true;
                        }
                    }
                    _ => {}
                }
            }
            InputEvent::Key(KeyEvent::PageUp) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    self.select_partition_index(disk_idx, self.selected_partition.saturating_sub(rows));
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::PageDown) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    self.select_partition_index(disk_idx, self.selected_partition.saturating_add(rows));
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    self.select_partition_index(disk_idx, 0);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                    if total > 0 {
                        self.select_partition_index(disk_idx, total - 1);
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Enter) => {
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { disk_idx } => {
                        if let Some(page) = self.current_part_page.as_ref() {
                            if self.selected_partition < page.total {
                                let offset = self.selected_partition.saturating_sub(page.page_start);
                                let opens = offset < page.len
                                    && matches!(
                                        page.items[offset].fs_name,
                                        "NTFS" | "BTRFS" | "EXT"
                                    );
                                if opens {
                                    self.open_readonly_partition(disk_idx, fs);
                                    *need_window_redraw = true;
                                } else {
                                    self.status_msg = "Đã chọn phân vùng - Nhấn R để tải lại.";
                                    *need_window_redraw = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            InputEvent::Key(KeyEvent::Char('s') | KeyEvent::Char('S')) => {
                if self.view_type == ExplorerView::Disks {
                    self.rescan_disks(ctx);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Char('r') | KeyEvent::Char('R')) => {
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let rows = disk_partition_rows(self.win_h);
                        let start = self.selected_partition / rows * rows;
                        self.load_partition_page_at(disk_idx, start);
                        *need_window_redraw = true;
                        self.status_msg = "Đã tải lại bảng phân vùng.";
                    }
                    _ => {}
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { .. } => {
                        // Nut dong [X]
                        let right = self.win_x + self.win_w;
                        if (right - 28..right - 4).contains(&mx)
                            && (self.win_y + 4..self.win_y + 28).contains(&my)
                        {
                            self.is_visible = false;
                            *need_window_redraw = true;
                            return;
                        }
                        // Nut [Dong] / [O dia]
                        if my >= self.win_y + 39 && my <= self.win_y + 63 {
                            if (self.win_x + 446..self.win_x + 546).contains(&mx) {
                                self.is_visible = false;
                                *need_window_redraw = true;
                                return;
                            }
                            if (self.win_x + 332..self.win_x + 442).contains(&mx) {
                                self.view_type = ExplorerView::Disks;
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        // Click thanh cuon hoac dong phan vung
                        let list_y = self.win_y + 128;
                        if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                            let rows = disk_partition_rows(self.win_h);
                            let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                            let page_start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                            let sb_x = self.win_x + self.win_w.saturating_sub(29);
                            if let Some(start) = self.part_scroll.on_click(
                                mx, my, sb_x, list_y + 28, self.win_h.saturating_sub(208),
                                page_start, total, rows,
                            ) {
                                self.select_partition_index(disk_idx, start);
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        let mx_in = mx >= self.win_x + 14 && mx <= self.win_x + self.win_w - 28;
                        if mx_in && my >= list_y + 32
                        {
                            let start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                            let vis = (my - (list_y + 32)) / DISK_ROW_H;
                            if let Some(page) = self.current_part_page.as_ref() {
                                if vis < page.len && start + vis < page.total {
                                    self.selected_partition = start + vis;
                                    *need_window_redraw = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            InputEvent::MouseRightClick(mx, my) => {
                // Chuot phai o che o dia: mo cua so Thuoc tinh o dia
                match self.view_type {
                    _ => {}
                    ExplorerView::DiskPartitions { .. } => {
                        if let Some(page) = self.current_part_page.as_ref() {
                            let offset = self.selected_partition.saturating_sub(page.page_start);
                            if offset < page.len {
                                let p = page.items[offset];
                                self.status_msg = if p.existing_fat32 {
                                    "Phân vùng FAT32 - Đã định dạng"
                                } else if p.fs_name == "NTFS" {
                                    "Phân vùng NTFS - Enter để duyệt (chỉ đọc)"
                                } else if !p.fs_name.is_empty() {
                                    "Phân vùng exFAT - Đã định dạng (Easy OS chưa đọc được exFAT)"
                                } else {
                                    "Phân vùng - Chưa định dạng"
                                };
                                *need_window_redraw = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    pub(super) fn open_drive_menu(&mut self, drive: crate::drive_manager::Drive, mx: usize, my: usize) {
        const DW: usize = 214;
        const DH: usize = 115;
        let px = mx.min((self.win_x + self.win_w).saturating_sub(DW + 6));
        let py = my.min((self.win_y + self.win_h).saturating_sub(DH + 8));
        self.item_menu = None;
        self.drive_menu = Some((px, py, drive, 0));
        serial_println!("[CTX MENU] drive code={} x={} y={}", drive.code.text(), px, py);
    }

    pub(super) fn exec_drive_menu_choice(
        &mut self,
        choice: usize,
        drive: crate::drive_manager::Drive,
        fs: &mut Vfs,
    ) {
        match choice {
            0 => {
                self.network_view = false;
                self.tree.set_active_network(false);
                self.open_drive(drive, fs);
            }
            1 => {
                if let Some(slot) = self
                    .disks
                    .iter()
                    .position(|d| d.index == drive.disk.index())
                {
                    self.network_view = false;
                    self.tree.set_active_network(false);
                    self.selected_disk = slot;
                    self.load_partitions_for_disk(slot);
                    if self.current_part_page.is_some() {
                        self.view_type = ExplorerView::DiskPartitions { disk_idx: slot };
                        self.disk_details_open = true;
                    }
                }
            }
            2 => {
                self.open_drive_properties(drive);
            }
            _ => {}
        }
    }

    pub(super) fn open_drive_properties(&mut self, drive: crate::drive_manager::Drive) {
        let mut disk = drive.disk;
        let created = crate::partitions::read_created(&mut disk, drive.partition);
        // NTFS chỉ đọc: không đo được theo FAT; Btrfs: dung lượng thật từ superblock.
        let space = match drive.fs {
            DriveFs::Fat32 => crate::fat32::Volume::mount(
                &mut disk,
                drive.partition.start,
                drive.partition.sectors,
            )
            .and_then(|vol| vol.space_usage(&mut disk)),
            DriveFs::Btrfs => crate::btrfs::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, used)| (total, used, total.saturating_sub(used), 4096u32))
                .ok_or("Btrfs: superblock hỏng (CRC)."),
            DriveFs::Ext => crate::ext::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, free)| (total, total.saturating_sub(free), free, 4096u32))
                .ok_or("Không phải phân vùng EXT hợp lệ."),
            DriveFs::Hfs => crate::hfs::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, free)| (total, total.saturating_sub(free), free, 4096u32))
                .ok_or("Không phải phân vùng HFS+ hợp lệ."),
            DriveFs::Ntfs => Err("NTFS chỉ đọc"),
            DriveFs::BitLocker => Err("BitLocker: phân vùng mã hóa, không đo được dung lượng."),
        };
        serial_println!(
            "[DRIVE] properties code={} created={} space_ok={}",
            drive.code.text(),
            created,
            space.is_ok()
        );
        self.properties = None;
        self.disk_details_open = false;
        self.drive_properties = Some(DriveVolumeProperties {
            drive,
            created,
            space,
        });
        self.status_msg = "Đang xem thuộc tính ổ đĩa.";
    }

    pub(super) fn render_drive_properties_dialog(&self, canvas: &mut GuiCanvas) {
        let Some(dp) = self.drive_properties.as_ref() else {
            return;
        };
        let (x, y, w, h) = self.properties_rect();
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        let sub = crate::theme::NEUTRAL_600;

        let mut hdr = PropertiesLine::new();
        let _ = crate::tr_write!(hdr, "Thuộc tính ổ đĩa <{}>", dp.drive.code.text());
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            hdr.as_str(),
            true,
        );

        // Drive icon + header summary
        crate::drive_manager::draw_drive_icon(canvas, x + 18, y + 48);
        let mut top1 = PropertiesLine::new();
        let _ = crate::tr_write!(
            top1,
            "Ổ đĩa: <{}>   |   Hệ thống tệp: {}",
            dp.drive.code.text(),
            dp.drive.fs.name()
        );
        canvas.draw_text_clipped(x + 52, y + 45, top1.as_str(), ink, bg, w.saturating_sub(70));

        let mut top2 = PropertiesLine::new();
        let model = dp.drive.disk.model_text();
        if model.is_empty() {
            let bus = bus_prefix(dp.drive.disk.index());
            let _ = crate::tr_write!(
                top2,
                "Thiết bị: {} {}  |  LBA bắt đầu: {}",
                bus, dp.drive.disk.index(), dp.drive.partition.start
            );
        } else {
            let bus = bus_prefix(dp.drive.disk.index());
            let _ = write!(
                top2,
                "{} {} ({})  |  LBA: {}",
                bus, dp.drive.disk.index(), model, dp.drive.partition.start
            );
        }
        canvas.draw_text_clipped(x + 52, y + 63, top2.as_str(), sub, bg, w.saturating_sub(70));
        canvas.fill_rect(x + 18, y + 85, w.saturating_sub(36), 1, crate::theme::NEUTRAL_300);

        let val_x = x + 156;
        let val_w = w.saturating_sub(174);

        let mut ts_buf = [0u8; 32];
        canvas.draw_text(x + 18, y + 96, crate::i18n::tr("Ngày giờ tạo:"), sub, bg);
        canvas.draw_text_clipped(
            val_x,
            y + 96,
            format_ts(dp.created, &mut ts_buf),
            ink,
            bg,
            val_w,
        );

        match dp.space {
            Ok((total, used, free, cluster_bytes)) => {
                let mut total_line = PropertiesLine::new();
                format_drive_capacity(total, &mut total_line);
                canvas.draw_text(x + 18, y + 122, crate::i18n::tr("Dung lượng tổng:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 122, total_line.as_str(), ink, bg, val_w);

                let used_tenths = if total == 0 || used == 0 {
                    0
                } else if used >= total {
                    1000
                } else {
                    ((used.saturating_mul(1000)) / total).clamp(1, 999)
                };
                let free_tenths = 1000u64.saturating_sub(used_tenths);

                let used_color = if used_tenths >= 900 {
                    crate::theme::CRITICAL
                } else {
                    crate::theme::ACCENT
                };
                canvas.fill_rect(x + 18, y + 151, 10, 10, used_color);
                canvas.draw_text(x + 34, y + 148, crate::i18n::tr("Đã sử dụng:"), sub, bg);
                let mut used_line = PropertiesLine::new();
                format_drive_capacity(used, &mut used_line);
                let _ = write!(
                    used_line,
                    " - {}.{}%",
                    used_tenths / 10,
                    used_tenths % 10
                );
                canvas.draw_text_clipped(val_x, y + 148, used_line.as_str(), ink, bg, val_w);

                canvas.fill_rect(x + 18, y + 177, 10, 10, crate::theme::SUCCESS_BRIGHT);
                canvas.draw_text(x + 34, y + 174, crate::i18n::tr("Còn lại:"), sub, bg);
                let mut free_line = PropertiesLine::new();
                format_drive_capacity(free, &mut free_line);
                let _ = write!(
                    free_line,
                    " - {}.{}%",
                    free_tenths / 10,
                    free_tenths % 10
                );
                canvas.draw_text_clipped(val_x, y + 174, free_line.as_str(), ink, bg, val_w);

                // Visual usage bar
                let bar_w = w.saturating_sub(36);
                let bar_y = y + 202;
                canvas.fill_round_rect(x + 18, bar_y, bar_w, 16, 4, crate::theme::NEUTRAL_200);
                canvas.stroke_round_rect(x + 18, bar_y, bar_w, 16, 4, crate::theme::NEUTRAL_300);
                let inner_w = bar_w.saturating_sub(2);
                if used > 0 && total > 0 && inner_w > 0 {
                    let fill = (((used as u128 * inner_w as u128) / total as u128) as usize)
                        .clamp(4, inner_w);
                    canvas.fill_round_rect(x + 19, bar_y + 1, fill, 14, 3, used_color);
                }

                let mut part_line = PropertiesLine::new();
                let _ = write!(
                    part_line,
                    "{} MiB ({} sector)  |  Cluster: {} B",
                    dp.drive.partition.sectors / 2048,
                    dp.drive.partition.sectors,
                    cluster_bytes
                );
                canvas.draw_text(x + 18, y + 228, crate::i18n::tr("Phân vùng:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 228, part_line.as_str(), ink, bg, val_w);

                canvas.draw_text(x + 18, y + 254, crate::i18n::tr("Trạng thái:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 254,
                    if dp.drive.fs == DriveFs::Fat32 {
                        crate::i18n::tr("Sẵn sàng (Đọc / Ghi)")
                    } else {
                        crate::i18n::tr("Chỉ đọc (đĩa cứu hộ)")
                    },
                    crate::theme::SUCCESS,
                    bg,
                    val_w,
                );
            }
            Err(err) => {
                if dp.drive.fs != DriveFs::Fat32 {
                    // Ổ chỉ đọc (NTFS/Btrfs cứu hộ): dung lượng không đo được.
                    canvas.draw_text(x + 18, y + 122, crate::i18n::tr("Dung lượng:"), sub, bg);
                    let mut un = PropertiesLine::new();
                    let _ = crate::tr_write!(
                        un,
                        "Không khả dụng ({} chỉ đọc)",
                        dp.drive.fs.name()
                    );
                    canvas.draw_text_clipped(val_x, y + 122, un.as_str(), ink, bg, val_w);
                    canvas.draw_text(x + 18, y + 254, crate::i18n::tr("Trạng thái:"), sub, bg);
                    canvas.draw_text_clipped(
                        val_x,
                        y + 254,
                        crate::i18n::tr("Chỉ đọc (đĩa cứu hộ)"),
                        crate::theme::SUCCESS,
                        bg,
                        val_w,
                    );
                } else {
                    canvas.draw_text(x + 18, y + 128, crate::i18n::tr("Dung lượng:"), sub, bg);
                    canvas.draw_text_clipped(val_x, y + 128, crate::i18n::tr(err), crate::theme::CRITICAL, bg, val_w);
                }
            }
        }

        canvas.draw_primary_button(x + w - 148, y + h - 44, 130, 30, "Đóng [Esc]");
    }

    pub(super) fn render_disk_details(&self, canvas: &mut GuiCanvas) {
        let Some(disk) = self.disks.get(self.selected_disk) else {return;};
        let (x,y,w,h) = self.properties_rect();
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            crate::i18n::tr("Thuộc tính ổ đĩa"),
            true,
        );
        let mut line = PropertiesLine::new();
        let bus = bus_prefix(disk.index);
        let _ = crate::tr_write!(line,"Thiết bị: Ổ đĩa {}  |  {}  |  512 byte/sector",disk.index,bus);
        canvas.draw_text_clipped(x+18,y+48,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Mẫu thiết bị: {}",disk.model_text());
        canvas.draw_text_clipped(x+18,y+76,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Số sê-ri: {}",disk.serial_text());
        canvas.draw_text_clipped(x+18,y+104,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Dung lượng: {} MiB ({} byte)",disk.size_mib,disk.sectors*512);
        canvas.draw_text_clipped(x+18,y+132,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Tổng sector: {}",disk.sectors);
        canvas.draw_text_clipped(x+18,y+160,line.as_str(),ink,bg,w-36);
        if let Some(page) = &self.current_part_page {
            line.len=0; let _=crate::tr_write!(line,"Số phân vùng: {}  |  Đã chia: {} MiB",page.total,page.used_sectors/2048);
            canvas.draw_text_clipped(x+18,y+188,line.as_str(),ink,bg,w-36);
            line.len=0; let _=crate::tr_write!(line,"Chưa chia phân vùng: {} MiB",disk.sectors.saturating_sub(page.used_sectors+page.boot_sectors as u64)/2048);
            canvas.draw_text_clipped(x+18,y+216,line.as_str(),ink,bg,w-36);
        }
        canvas.draw_text(x+18,y+244,crate::i18n::tr("Đóng để xem danh sách phân vùng."),ink,bg);
        canvas.draw_primary_button(x+w-148,y+h-44,130,30,"Đóng [Esc]");
    }

}


/// Tiền tố hiển thị bus theo `DiskSource::index()`: ATA 0..4, AHCI 4..0x40,
/// NVMe 0x40..0x80, USB 0x80.. .
fn bus_prefix(index: u8) -> &'static str {
    if index < 4 {
        "IDE / ATA LBA28"
    } else if index < 0x40 {
        "SATA / AHCI LBA48"
    } else if index < 0x80 {
        "NVMe PCIe"
    } else {
        "USB Mass Storage"
    }
}

//! Interactive Windows Setup-style disk & partition manager GUI for Easy OS.
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use crate::ahci::DiskSource;
use crate::block::BlockDevice;
use crate::canvas::GuiCanvas;
use crate::remote::desktop;
use crate::install_disk::{
    Job, PartitionPlan, Phase, RowKind, UserPartition, WipeTarget, DEFAULT_BOOT_SECTORS,
    DISPLAY_LABEL_CAP, MAX_ROWS, MIN_FAT32_MIB, SECTORS_PER_MIB, wipe_mbr, wipe_whole_disk,
};
use crate::installer_lang::{self, confirm_phrase, ilt, ConfirmKind, InstallLang};
use crate::log::LogLevel;
use crate::power::Action;
use crate::ps2::KeyEvent;

static INSTALLER_IMAGE: Mutex<Option<&'static [u8]>> = Mutex::new(None);
static SETUP_COMPLETED_HIDDEN: AtomicBool = AtomicBool::new(false);
static LANGUAGE_PICKED: AtomicBool = AtomicBool::new(false);
static mut SETUP_SINGLETON: DiskSetup = DiskSetup::empty();

/// Bảng chỉ xem của đĩa GPT: phân vùng RAW của NAS Synology (thường type
/// 0x07/0xFD) bọc md superblock 1.2 → LVM2 → volume Btrfs/EXT trước khi tới
/// hệ tệp. Dò chuỗi đó (không có LVM thì quét bước 1 MiB) để hàng phân vùng
/// hiển thị volume đúng vị trí/kích thước 64 bit kèm nhãn, thay vì
/// "RAW PART". Chỉ đọc, không ghi.
fn resolve_gpt_synology_volume(disk: &mut DiskSource, plan: &mut PartitionPlan) {
    for idx in 0..plan.count {
        let p = plan.partitions[idx];
        // Chỉ dò phân vùng chưa nhận diện được ở offset 0 ("RAW PART"):
        // FAT32/NTFS/EXT nhận diện trực tiếp đã có fs_name.
        if !p.fs_name.is_empty() || p.existing_fat32 || p.needs_format {
            continue;
        }
        let member = crate::partitions::Partition {
            start: p.start,
            sectors: p.sectors,
            kind: p.part_type,
        };
        let Some(lv) = crate::drive_manager::md_lvm_btrfs(disk, member) else {
            continue;
        };
        let mut utf8_label = [0u8; DISPLAY_LABEL_CAP];
        let (fs_name, label_len) = match lv.kind {
            0xfd => (
                "BTRFS",
                crate::btrfs::volume_label(disk, lv.start, &mut utf8_label).unwrap_or(0),
            ),
            _ => (
                "EXT",
                crate::ext::volume_label(disk, lv.start, &mut utf8_label).unwrap_or(0),
            ),
        };
        crate::log_info!(
            "[SETUP] GPT md/LVM volume: member_start={} start={} sectors={} {} label_len={}",
            p.start,
            lv.start,
            lv.sectors,
            fs_name,
            label_len
        );
        plan.partitions[idx] = UserPartition {
            start: lv.start,
            sectors: lv.sectors,
            part_type: lv.kind,
            needs_format: false,
            existing_fat32: false,
            fs_name,
            label: *b"           ",
            utf8_label,
            utf8_label_len: label_len as u8,
        };
    }
}

pub fn open_singleton() {
    unsafe {
        let setup = &mut *core::ptr::addr_of_mut!(SETUP_SINGLETON);
        // Đóng rồi mở lại Setup coi như bắt đầu lại từ đầu: bảng chọn ngôn ngữ
        // LUÔN hiện lại sau khi quét xong (poll_scan đọc cờ này).
        LANGUAGE_PICKED.store(false, Ordering::Relaxed);
        setup.selected_disk = 0;
        setup.selected_row = 0;
        setup.backup_plan = None;
        setup.input_len = 0;
        setup.job = None;
        setup.menu = None;
        setup.menu_hover = None;
        setup.hover_lang = None;
        // Lựa chọn mặc định trên bảng: Tiếng Việt (Enter/Esc đều vào tiếng Việt).
        setup.lang_sel = true;
        // Quét ổ dùng CHUNG với Explorer (một lõi trong drive_manager). Khi
        // ĐANG quét: bảng chọn ngôn ngữ TẮT, chỉ có lớp phủ "Đang quét ổ k/x"
        // trên màn hình chính; quét XONG poll_scan mới chuyển sang
        // SelectLanguage. Nếu quét đã xong từ trước (Explorer mở trước) thì
        // bảng ngôn ngữ hiện ngay.
        // Mở lại Setup (lần 2 trở đi): DÙNG LUÔN cache kết quả quét sẵn có —
        // tuyệt đối KHÔNG bắt đầu phiên quét mới ở đây (quét lại làm giao
        // diện khựng; chỉ bấm [S] Quét lại mới quét lại). Chỉ lần ĐẦU TIÊN
        // sau boot (lõi chưa từng chạy) mới khởi động quét.
        if !crate::drive_manager::scan_started() {
            crate::drive_manager::ensure_scan();
        }
        let mut disks_arr = [None; MAX_SETUP_DISKS];
        for (i, d) in crate::drive_manager::scan_devices_vec().into_iter().enumerate().take(MAX_SETUP_DISKS) {
            disks_arr[i] = Some(d);
        }
        setup.disks = disks_arr;
        // GIỮ cache bảng phân vùng đã dựng từ các lần mở trước: mở lại cửa
        // sổ phải hiện NGAY từ cache, không đọc lại đĩa (dựng lại bảng đĩa
        // Synology md/LVM/Btrfs rất nặng — đây chính là chỗ khựng). Cache chỉ
        // bị xóa khi nó thuộc phiên quét KHÁC generation hiện tại (có phiên
        // quét mới chạy trong lúc cửa sổ đóng) — so `plans_gen` dưới đây.
        setup.scan_gen = crate::drive_manager::scan_generation();
        let gen = setup.scan_gen;
        if setup.plans_gen != gen {
            setup.plans = [const { None }; MAX_SETUP_DISKS];
            setup.plans_built = 0;
            setup.plans_gen = gen;
        }
        let already_done = matches!(
            crate::drive_manager::scan_state(),
            crate::drive_manager::ScanState::Done { .. }
        );
        setup.scanning = !already_done;
        if already_done {
            // Bảng chọn ngôn ngữ ngay (đóng rồi mở lại Setup coi như bắt đầu
            // lại từ đầu); kết quả có sẵn: chọn đĩa đầu tiên, bảng phân vùng
            // từng đĩa được dựng tiếp diễn từ cache chung ở các khung sau.
            setup.mode = Mode::SelectLanguage;
            setup.finish_scan_select();
        } else {
            setup.mode = Mode::Browse;
        }
        let disk_count = setup.disks.iter().flatten().count();
        crate::log_info!("[SETUP] opened disks={} language_picked={}", disk_count, LANGUAGE_PICKED.load(Ordering::Relaxed));
        crate::log_info!("Trình cài đặt Easy OS đã mở");
    }
}

pub fn singleton_mut() -> &'static mut DiskSetup {
    unsafe { &mut *core::ptr::addr_of_mut!(SETUP_SINGLETON) }
}

pub fn singleton_ref() -> &'static DiskSetup {
    unsafe { &*core::ptr::addr_of!(SETUP_SINGLETON) }
}

pub fn set_installer_image(image: Option<&'static [u8]>) {
    SETUP_COMPLETED_HIDDEN.store(false, Ordering::Relaxed);
    *INSTALLER_IMAGE.lock() = image;
    match image {
        Some(bytes) => {
            crate::log_info!("[SETUP] payload ready bytes={}", bytes.len());
            crate::log_info!("Setup payload ESSETUP1 đã sẵn sàng trong ramdisk");
        }
        None => {
            crate::log_info!("[SETUP] no payload (disk boot) - setup hidden");
        }
    }
}

pub fn installer_image() -> Option<&'static [u8]> {
    *INSTALLER_IMAGE.lock()
}

pub fn is_setup_available() -> bool {
    installer_image().is_some() && !SETUP_COMPLETED_HIDDEN.load(Ordering::Relaxed)
}

struct Line {
    bytes: [u8; 128],
    len: usize,
}

impl Line {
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

impl Write for Line {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let avail = self.bytes.len().saturating_sub(self.len);
        let take = value
            .char_indices()
            .take_while(|&(i, ch)| i + ch.len_utf8() <= avail)
            .last()
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        self.bytes[self.len..self.len + take].copy_from_slice(&value.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

/// Tách dòng đầu tiên của `text` sao cho vừa `max_w` px (ưu tiên cắt tại dấu
/// cách; nếu một từ dài hơn max_w thì cắt cứng theo biên ký tự).
/// Trả về (dòng đầu, phần còn lại).
fn take_line(text: &str, max_w: usize) -> (&str, &str) {
    if GuiCanvas::text_width(text) <= max_w {
        return (text, "");
    }
    // Ưu tiên ngắt sau dấu phẩy để không cắt giữa một cụm từ (vd "Xóa toàn bộ ổ [X]");
    // nếu không có dấu phẩy nào vừa thì lùi về ngắt tại dấu cách, rồi cắt cứng.
    let mut cut_comma = 0usize;
    let mut cut_space = 0usize;
    for (i, b) in text.as_bytes().iter().enumerate() {
        if *b != b' ' || i == 0 {
            continue;
        }
        if GuiCanvas::text_width(&text[..i]) > max_w {
            break;
        }
        if text.as_bytes()[i - 1] == b',' {
            cut_comma = i + 1;
        } else {
            cut_space = i + 1;
        }
    }
    let cut = if cut_comma > 0 { cut_comma } else { cut_space };
    if cut == 0 {
        let mut end = text.len();
        while end > 0
            && (!text.is_char_boundary(end) || GuiCanvas::text_width(&text[..end]) > max_w)
        {
            end -= 1;
        }
        return (&text[..end], &text[end..]);
    }
    (&text[..cut], &text[cut..])
}

/// Thao tác trong menu chuột phải của màn hình chính Setup (chế độ Browse).
#[derive(Clone, Copy, PartialEq)]
enum MenuAction {
    New,
    Delete,
    Format,
    Undo,
    Rescan,
    WipeMbr,
    WipeQuick,
    WipeAll,
    Install,
    /// Hỗ trợ từ xa (Easy Remote Desktop) — khởi tạo ID + mật khẩu phiên.
    RemoteDesktop,
}

/// Bố cục menu: None = vạch kẻ ngăn cách các nhóm thao tác.
const MENU_ACTIONS: [Option<MenuAction>; 14] = [
    Some(MenuAction::New),
    Some(MenuAction::Delete),
    Some(MenuAction::Format),
    Some(MenuAction::Undo),
    None,
    Some(MenuAction::Rescan),
    None,
    Some(MenuAction::WipeMbr),
    Some(MenuAction::WipeQuick),
    Some(MenuAction::WipeAll),
    None,
    Some(MenuAction::Install),
    None,
    Some(MenuAction::RemoteDesktop),
];

const MENU_W: usize = 252;
const MENU_ROW_H: usize = 26;
const MENU_SEP_H: usize = 10;
const MENU_PAD: usize = 5;

fn menu_height() -> usize {
    // MENU_PAD trên đầu và cuối menu: render() và menu_item_at() đều bắt đầu từ
    // menu_y + MENU_PAD, nên tổng chiều cao phải tính cả đệm trên/dưới.
    MENU_PAD * 2
        + MENU_ACTIONS
            .iter()
            .map(|a| if a.is_some() { MENU_ROW_H } else { MENU_SEP_H })
            .sum::<usize>()
}

/// Tên mục menu (key tiếng Việt, tra bản dịch qua ilt khi vẽ).
fn menu_label(action: MenuAction) -> &'static str {
    match action {
        MenuAction::New => "Tạo mới [N]",
        MenuAction::Delete => "Xóa [D]",
        MenuAction::Format => "Định dạng [F]",
        MenuAction::Undo => "Hoàn tác [R]",
        MenuAction::Rescan => "Quét lại [S]",
        MenuAction::WipeMbr => "Xóa MBR [W]",
        MenuAction::WipeQuick => "Xóa nhanh [Q]",
        MenuAction::WipeAll => "Xóa toàn bộ ổ [X]",
        MenuAction::Install => "Cài đặt Easy OS [Enter]",
        MenuAction::RemoteDesktop => "Hỗ trợ từ xa [H]",
    }
}

/// Index của mục menu tại tọa độ dọc tuyệt đối `my` (menu đặt tại menu_y).
/// Trả về None nếu trúng vạch kẻ hoặc ngoài vùng menu.
fn menu_item_at(menu_y: usize, my: usize) -> Option<usize> {
    let mut y = menu_y + MENU_PAD;
    for (i, a) in MENU_ACTIONS.iter().enumerate() {
        let h = if a.is_some() { MENU_ROW_H } else { MENU_SEP_H };
        if (y..y + h).contains(&my) {
            return a.is_some().then_some(i);
        }
        y += h;
    }
    None
}

/// Dòng hướng dẫn phím tắt — trạng thái "hạ cánh" hiển thị sau khi đã chọn
/// ngôn ngữ xong (dịch theo ngôn ngữ installer hiện tại).
fn shortcut_guide() -> &'static str {
    ilt("Chọn phân vùng hoặc Vùng trống, chuột phải để Tạo mới, Xóa, Định dạng, Xóa MBR, Xóa nhanh, Xóa toàn bộ ổ. Cài đặt [Enter].")
}

/// Chia `text` thành tối đa `out.len()` dòng, mỗi dòng vừa `max_w` px.
/// Nếu vẫn còn chữ sau dòng cuối, phần thừa được ghép vào dòng cuối
/// (caller vẽ bằng draw_text_clipped để không tràn). Trả về số dòng đã dùng.
fn wrap_lines<'a>(text: &'a str, max_w: usize, out: &mut [&'a str]) -> usize {
    for slot in out.iter_mut() {
        *slot = "";
    }
    let mut rest = text;
    let mut n = 0;
    while !rest.is_empty() && n < out.len() {
        let (line, next) = take_line(rest, max_w);
        out[n] = line;
        n += 1;
        if next.is_empty() {
            break;
        }
        if n == out.len() {
            out[n - 1] = next;
        } else {
            rest = next;
        }
    }
    n
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    SelectLanguage,
    Browse,
    CreateSize {
        start: u64,
        sectors: u64,
        max_mib: u32,
        replace_on_type: bool,
    },
    ConfirmErase {
        target_part: usize,
    },
    ConfirmWipe {
        target: WipeTarget,
    },
    Wiping {
        target: WipeTarget,
        sector: u64,
        total: u64,
        targets: [u64; 32],
        target_count: usize,
    },
    Installing,
    Done,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SetupOutcome {
    Continue,
    Close,
    Power(Action),
}

/// Số lượng đĩa tối đa Installer quản lý cùng lúc (mảng cố định vì
/// SETUP_SINGLETON là static mut, không thể dùng Vec).
const MAX_SETUP_DISKS: usize = 16;

pub struct DiskSetup {
    disks: [Option<DiskSource>; MAX_SETUP_DISKS],
    selected_disk: usize,
    plan: PartitionPlan,
    plan_error: Option<&'static str>,
    selected_row: usize,
    mode: Mode,
    backup_plan: Option<PartitionPlan>,
    input: [u8; 16],
    input_len: usize,
    status: &'static str,
    job: Option<Job>,
    /// Nút ngôn ngữ đang được rê chuột trong dialog SelectLanguage: Some(true) = nút 1, Some(false) = nút 2.
    hover_lang: Option<bool>,
    /// Ngôn ngữ đang chọn bằng bàn phím/mũi tên trong dialog: true = Tiếng Việt (mặc định), false = English.
    lang_sel: bool,
    /// Menu chuột phải đang mở (chế độ Browse): tọa độ tuyệt đối góc trên trái.
    menu: Option<(usize, usize)>,
    /// Mục menu đang được rê chuột: index trong MENU_ACTIONS.
    menu_hover: Option<usize>,
    /// Bảng phân vùng đã dựng cho từng đĩa (từ kết quả quét nền dùng chung
    /// với Explorer — mỗi khung hình dựng một đĩa sau khi lõi quét xong nó).
    plans: [Option<PartitionPlan>; MAX_SETUP_DISKS],
    /// Đang quét nền (lõi dùng chung đang chạy, lớp phủ tiến độ đang hiện).
    scanning: bool,
    /// Số slot đĩa của lõi quét dùng chung đã dựng xong bảng phân vùng.
    plans_built: usize,
    /// Generation của lõi quét mà cache `plans` được dựng cho: khác generation
    /// hiện tại nghĩa là cache lỗi thời (có phiên quét mới trong lúc cửa sổ
    /// đóng) → mở lại phải xóa cache để dựng lại từ kết quả quét mới.
    plans_gen: u64,
    /// Bộ đếm phiên quét của lõi dùng chung lúc lần đồng bộ cuối — đổi giá
    /// trị nghĩa là có phiên quét mới (bắt đầu hoặc vừa kết thúc).
    scan_gen: u64,
    // KHÔNG có hộp thoại tổng kết "Máy bạn có x ổ và y phân vùng" ở Installer:
    // luồng mở là quét nền (lớp phủ) → xong mới hiện bảng chọn ngôn ngữ →
    // Browse (thông tin ổ/phân vùng có sẵn trên bảng chính). Explorer giữ
    // hộp thoại tổng kết riêng trong DriveManager.
}

impl DiskSetup {
    pub const fn empty() -> Self {
        Self {
            disks: [None; MAX_SETUP_DISKS],
            selected_disk: 0,
            plan: PartitionPlan::empty(),
            plan_error: None,
            selected_row: 0,
            mode: Mode::Browse,
            backup_plan: None,
            input: [0; 16],
            input_len: 0,
            status: "Chọn phân vùng hoặc Vùng trống, chuột phải để Tạo mới, Xóa, Định dạng, Xóa MBR, Xóa nhanh, Xóa toàn bộ ổ. Cài đặt [Enter].",
            job: None,
            hover_lang: None,
            lang_sel: true,
            menu: None,
            menu_hover: None,
            plans: [const { None }; MAX_SETUP_DISKS],
            scanning: false,
            plans_built: 0,
            plans_gen: 0,
            scan_gen: 0,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.mode, Mode::Installing | Mode::Wiping { .. })
    }

    /// Áp dụng ngôn ngữ cho installer và hệ thống, rồi vào màn hình chính
    /// (`english` = true: English, false: Tiếng Việt).
    fn apply_language(&mut self, english: bool) {
        let (install_lang, system_lang) = if english {
            (InstallLang::English, crate::i18n::Language::English)
        } else {
            (InstallLang::Vietnamese, crate::i18n::Language::Vietnamese)
        };
        installer_lang::set_lang(install_lang);
        crate::i18n::set_language(system_lang);
        LANGUAGE_PICKED.store(true, Ordering::Relaxed);
        self.mode = Mode::Browse;
        self.hover_lang = None;
        self.status = shortcut_guide();
        if self.scanning {
            // Quét nền (bắt đầu từ lúc mở Setup) vẫn chạy: giao diện chính hiện
            // ngay với lớp phủ tiến độ; xong sẽ có hộp thoại tổng kết (poll_scan).
        } else {
            // Quét đã xong từ trước: nạp bảng phân vùng của đĩa đang chọn từ cache.
            self.finish_scan_select();
        }
    }

    fn current_disk(&self) -> Option<DiskSource> {
        self.disks.get(self.selected_disk).and_then(|&d| d)
    }

    /// Quét lại (nút [S] / menu chuột phải): bắt đầu lại phiên quét trên lõi
    /// dùng chung (Explorer cũng thấy kết quả mới), dựng lại cache bảng phân
    /// vùng từng đĩa — hiện lớp phủ tiến độ thay vì đứng hình.
    fn rescan_disks(&mut self) {
        crate::drive_manager::begin_rescan();
        let mut disks_arr = [None; MAX_SETUP_DISKS];
        for (i, d) in crate::drive_manager::scan_devices_vec().into_iter().enumerate().take(MAX_SETUP_DISKS) {
            disks_arr[i] = Some(d);
        }
        self.disks = disks_arr;
        if self.disks[self.selected_disk].is_none() {
            if let Some(first) = self.disks.iter().position(Option::is_some) {
                self.selected_disk = first;
            }
        }
        self.plans = [const { None }; MAX_SETUP_DISKS];
        self.plans_built = 0;
        self.plans_gen = crate::drive_manager::scan_generation();
        self.scan_gen = crate::drive_manager::scan_generation();
        self.scanning = true;
    }

    /// Quét nền dùng lõi CHUNG với Explorer: mỗi lần gọi bước tiếp MỘT đĩa
    /// trên lõi (partitions::visit — nặng), rồi dựng bảng phân vùng cho MỘT
    /// đĩa lõi vừa quét xong (đọc bảng GPT/MBR + dò volume md/LVM — nhẹ).
    /// Xong hết các đĩa thì hiện bảng chọn ngôn ngữ (nếu chưa chọn).
    fn poll_scan(&mut self) -> bool {
        // KHÔNG tự bắt đầu phiên quét mới khi epoch phân vùng đổi (tạo/xóa ở
        // Explorer...): Setup chỉ quét lần đầu sau boot hoặc khi bấm [S] —
        // mở lại cửa sổ phải dùng ngay cache, không quét lại.
        if !crate::drive_manager::scan_started() {
            crate::drive_manager::ensure_scan();
        }
        let mut dirty = crate::drive_manager::scan_step();
        // Dựng cache bảng phân vùng cho đúng một đĩa lõi quét đã xong (kèm dò
        // volume md/LVM trên GPT) — một đĩa mỗi khung, không chặn vẽ.
        let next_slot = crate::drive_manager::scan_next_slot().min(self.disks.len());
        if self.plans_built < next_slot {
            let idx = self.plans_built;
            self.plans_built += 1;
            if let Some(mut disk) = self.disks[idx] {
                let img_len = installer_image().map(|b| b.len());
                match PartitionPlan::read_from_disk(&mut disk, img_len) {
                    Ok(mut plan) => {
                        if plan.gpt_readonly {
                            resolve_gpt_synology_volume(&mut disk, &mut plan);
                        }
                        self.plans[idx] = Some(plan);
                        crate::log_info!(
                            "[SETUP] scanned disk {} parts={} gpt_readonly={}",
                            idx + 1,
                            plan.count,
                            plan.gpt_readonly
                        );
                    }
                    Err(err) => {
                        self.plans[idx] = None;
                        crate::log_info!("[SETUP] scan disk {} failed: {}", idx + 1, err);
                    }
                }
                if idx == self.selected_disk {
                    // Cache của đĩa đang chọn vừa sẵn sàng: nạp lên bảng (không
                    // đọc lại đĩa).
                    self.load_selected_from_cache();
                }
            }
            dirty = true;
        }
        // Đổi phiên quét trên lõi dùng chung (bộ đếm gen tăng khi bắt đầu một
        // phiên mới — tạo/xóa phân vùng ở Explorer hoặc Quét lại — và khi kết
        // thúc): vừa kết thúc thì MỚI hiện bảng chọn ngôn ngữ (nếu chưa chọn),
        // bắt đầu phiên mới thì dựng cache lại.
        let gen = crate::drive_manager::scan_generation();
        if gen != self.scan_gen {
            self.scan_gen = gen;
            match crate::drive_manager::scan_state() {
                crate::drive_manager::ScanState::Done {
                    disks, partitions, ..
                } => {
                    self.scanning = false;
                    self.plans_gen = gen;
                    // Quét xong: người dùng chưa chọn ngôn ngữ → hiện bảng chọn
                    // NGAY (trong lúc quét chỉ có lớp phủ); đã chọn rồi (quét
                    // lại sau thao tác) thì ở lại Browse với bảng mới.
                    if !LANGUAGE_PICKED.load(Ordering::Relaxed) {
                        self.mode = Mode::SelectLanguage;
                        self.hover_lang = None;
                        self.lang_sel = true;
                    }
                    self.finish_scan_select();
                    crate::log_info!("[SETUP] scan done disks={} parts={}", disks, partitions);
                }
                _ => {
                    let mut disks_arr = [None; MAX_SETUP_DISKS];
                    for (i, d) in crate::drive_manager::scan_devices_vec().into_iter().enumerate().take(MAX_SETUP_DISKS) {
                        disks_arr[i] = Some(d);
                    }
                    self.disks = disks_arr;
                    self.plans = [const { None }; MAX_SETUP_DISKS];
                    self.plans_built = 0;
                    self.plans_gen = gen;
                    self.scanning = true;
                }
            }
            dirty = true;
        }
        dirty
    }

    /// Sau khi quét xong: chọn đĩa có mặt đầu tiên (nếu đĩa đang chọn trống)
    /// và dựng bảng phân vùng của nó từ cache — không đọc lại đĩa.
    fn finish_scan_select(&mut self) {
        if self.disks.get(self.selected_disk).and_then(|&d| d).is_none() {
            if let Some(first) = self.disks.iter().position(Option::is_some) {
                self.selected_disk = first;
            }
        }
        self.load_selected_from_cache();
    }

    /// Dựng bảng phân vùng đang chọn từ cache quét; chưa có cache mà vòng
    /// dựng cache còn chưa tới đĩa này thì chờ (poll_scan sẽ nạp khi tới),
    /// chỉ đọc trực tiếp như cách cũ khi vòng dựng đã chạy hết (đĩa mới gắn
    /// sau khi quét, lỗi đọc lúc quét).
    fn load_selected_from_cache(&mut self) {
        if let Some(plan) = self.plans.get(self.selected_disk).copied().flatten() {
            self.plan = plan;
            self.plan_error = None;
            if let Some(disk) = self.current_disk() {
                // Log cùng định dạng reload_selected_disk để kiểm thử (ahci_probe)
                // nhận biết đĩa được chọn bất kể bảng đến từ cache hay đọc trực tiếp.
                crate::log_info!(
                    "[SETUP] disk={} model={} sectors={} parts={} boot_installed={}",
                    disk.index(),
                    disk.model_text(),
                    disk.sectors(),
                    self.plan.count,
                    self.plan.boot_installed
                );
            }
            let mut rows = [RowKind::BootReserved {
                installed: false,
                sectors: DEFAULT_BOOT_SECTORS,
            }; MAX_ROWS];
            let count = self.plan.rows(&mut rows);
            self.selected_row = if count > 1 { 1 } else { 0 };
            self.status = if plan.gpt_readonly {
                ilt("Ổ đĩa GPT trên 2 TiB chỉ hỗ trợ đọc cứu hộ trong Explorer, không hỗ trợ cài đặt trực tiếp.")
            } else {
                shortcut_guide()
            };
            return;
        }
        let building = self.plans_built < crate::drive_manager::scan_next_slot();
        if building && self.current_disk().is_some() {
            return;
        }
        self.reload_selected_disk();
    }

    fn reload_selected_disk(&mut self) {
        self.backup_plan = None;
        self.mode = Mode::Browse;
        let Some(mut disk) = self.current_disk() else {
            self.plan = PartitionPlan::empty();
            self.plan_error = Some("Không tìm thấy ổ IDE/SATA được hỗ trợ.");
            self.selected_row = 0;
            self.status = ilt("Không phát hiện ổ cứng IDE/SATA. Nhấn [S] để quét lại.");
            return;
        };
        let img_len = installer_image().map(|b| b.len());
        match PartitionPlan::read_from_disk(&mut disk, img_len) {
            Ok(mut plan) => {
                if plan.gpt_readonly {
                    resolve_gpt_synology_volume(&mut disk, &mut plan);
                }
                // Ghi tiếp vào cache quét để chuyển đĩa/khởi động lại không đọc nữa.
                self.plans[self.selected_disk] = Some(plan);
                self.plan = plan;
                self.plan_error = None;
                let mut rows = [RowKind::BootReserved {
                    installed: false,
                    sectors: DEFAULT_BOOT_SECTORS,
                }; MAX_ROWS];
                let count = self.plan.rows(&mut rows);
                self.selected_row = if count > 1 { 1 } else { 0 };
                self.status = if plan.gpt_readonly {
                    ilt("Ổ đĩa GPT trên 2 TiB chỉ hỗ trợ đọc cứu hộ trong Explorer, không hỗ trợ cài đặt trực tiếp.")
                } else {
                    shortcut_guide()
                };
                crate::log_info!(
                    "[SETUP] disk={} model={} sectors={} parts={} boot_installed={}",
                    disk.index(),
                    disk.model_text(),
                    disk.sectors(),
                    self.plan.count,
                    self.plan.boot_installed
                );
            }
            Err(err) => {
                self.plans[self.selected_disk] = None;
                self.plan = PartitionPlan::empty();
                self.plan_error = Some(err);
                self.selected_row = 0;
                self.status = err;
            }
        }
    }

    fn cycle_disk(&mut self, forward: bool) {
        if self.is_busy() || self.scanning {
            return;
        }
        for step in 1..=MAX_SETUP_DISKS {
            let idx = if forward {
                (self.selected_disk + step) % MAX_SETUP_DISKS
            } else {
                (self.selected_disk + MAX_SETUP_DISKS - step) % MAX_SETUP_DISKS
            };
            if self.disks[idx].is_some() {
                if idx != self.selected_disk {
                    self.selected_disk = idx;
                    // Chuyển đĩa dùng bảng đã quét trong cache — không đọc lại đĩa.
                    self.load_selected_from_cache();
                }
                return;
            }
        }
    }

    fn visible_rows(h: usize) -> usize {
        // Vùng bảng giờ cao h-262 (tiêu đề nhóm chiếm 22 px phía trên).
        (h.saturating_sub(262 + 34) / 28).max(1)
    }

    fn page_start(selected_row: usize, max_vis: usize) -> usize {
        selected_row / max_vis * max_vis
    }

    fn fill_rows(&self, rows: &mut [RowKind; MAX_ROWS]) -> usize {
        if self.plan_error.is_some() || self.current_disk().is_none() {
            return 0;
        }
        self.plan.rows(rows)
    }

    fn clamp_selection(&mut self) {
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if len == 0 {
            self.selected_row = 0;
        } else if self.selected_row >= len {
            self.selected_row = len - 1;
        }
    }

    fn open_create_dialog(&mut self) {
        if self.block_gpt_mutation() {
            return;
        }
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Unallocated { start, sectors } = rows[self.selected_row] else {
            self.status = ilt("Hãy chọn dòng 'Vùng trống (Chưa phân bổ)' để tạo phân vùng mới.");
            return;
        };
        let max_mib = self.plan.max_new_mib(start, sectors);
        if max_mib < MIN_FAT32_MIB {
            self.status = ilt("Vùng trống nhỏ hơn 36 MiB hoặc đã đạt tối đa 32 phân vùng.");
            return;
        }
        let mut line = Line::new();
        let _ = write!(line, "{}", max_mib);
        self.input.fill(0);
        let bytes = line.text().as_bytes();
        self.input[..bytes.len()].copy_from_slice(bytes);
        self.input_len = bytes.len();
        self.mode = Mode::CreateSize {
            start,
            sectors,
            max_mib,
            replace_on_type: true,
        };
        self.status = ilt("Nhập dung lượng MiB và nhấn Enter để tạo phân vùng FAT32.");
    }

    fn confirm_create_dialog(&mut self) {
        let Mode::CreateSize { start, sectors, .. } = self.mode else {
            return;
        };
        let text = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
        let Ok(size_mib) = text.trim().parse::<u32>() else {
            self.status = ilt("Dung lượng nhập vào không hợp lệ.");
            return;
        };
        match self.plan.create_partition(start, sectors, size_mib) {
            Ok(part_idx) => {
                self.mode = Mode::Browse;
                let mut rows = [RowKind::BootReserved {
                    installed: false,
                    sectors: DEFAULT_BOOT_SECTORS,
                }; MAX_ROWS];
                let len = self.fill_rows(&mut rows);
                if let Some(pos) = rows[..len]
                    .iter()
                    .position(|&r| r == RowKind::Partition { index: part_idx })
                {
                    self.selected_row = pos;
                }
                let p = &self.plan.partitions[part_idx];
                crate::log_info!(
                    "[SETUP] created part={} start={} sectors={} mib={}",
                    part_idx,
                    p.start,
                    p.sectors,
                    p.size_mib()
                );
                self.status = ilt("Đã tạo phân vùng FAT32 mới (chưa ghi xuống ổ cho đến khi Cài đặt).");
            }
            Err(err) => {
                self.status = err;
            }
        }
    }

    fn delete_selected(&mut self) {
        if self.block_gpt_mutation() {
            return;
        }
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Partition { index } = rows[self.selected_row] else {
            self.status = ilt("Chỉ có thể Xóa một phân vùng đang chọn.");
            return;
        };
        let deleted_lba = self.plan.partitions[index].start;
        match self.plan.delete_partition(index) {
            Ok(()) => {
                crate::log_info!("[SETUP] deleted part={}", index);
                let new_len = self.fill_rows(&mut rows);
                if let Some(pos) = rows[..new_len].iter().position(|&r| match r {
                    RowKind::Unallocated { start, sectors } => {
                        deleted_lba >= start && deleted_lba < start.saturating_add(sectors)
                    }
                    _ => false,
                }) {
                    self.selected_row = pos;
                } else {
                    self.clamp_selection();
                }
                self.status = ilt("Đã xóa phân vùng thành vùng trống (chưa ghi xuống ổ).");
            }
            Err(err) => self.status = err,
        }
    }

    /// Đĩa GPT chỉ xem: chặn Tạo/Xóa/Định dạng/Cài/Xóa ổ, giải thích vì sao.
    /// Trả về true khi đã chặn (status đã đặt).
    fn block_gpt_mutation(&mut self) -> bool {
        if !self.plan.gpt_readonly {
            return false;
        }
        self.status = ilt("Ổ đĩa GPT trên 2 TiB chỉ hỗ trợ đọc cứu hộ trong Explorer, không hỗ trợ cài đặt trực tiếp.");
        true
    }

    fn format_selected(&mut self) {
        if self.block_gpt_mutation() {
            return;
        }
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Partition { index } = rows[self.selected_row] else {
            self.status = ilt("Hãy chọn một phân vùng để đánh dấu Định dạng FAT32.");
            return;
        };
        match self.plan.format_partition(index) {
            Ok(()) => {
                crate::log_info!("[SETUP] format_marked part={}", index);
                self.status = ilt("Đã đánh dấu định dạng nhanh FAT32 cho phân vùng.");
            }
            Err(err) => self.status = err,
        }
    }

    fn begin_confirm_install(&mut self) {
        if self.block_gpt_mutation() {
            return;
        }
        if installer_image().is_none() {
            self.status = ilt("Hệ thống đang chạy từ ổ cứng. Hãy khởi động từ ISO để cài đặt.");
            return;
        }
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let selected = rows[self.selected_row];
        // Bấm "Cài đặt" trên dòng "Vùng trống" = tạo phân vùng mới từ vùng trống đó rồi cài luôn.
        let just_created = matches!(selected, RowKind::Unallocated { .. });
        self.backup_plan = Some(self.plan);
        match self.plan.prepare_install(selected) {
            Ok(target_part) => {
                if let Err(err) = self.plan.validate_for_commit() {
                    if let Some(prev) = self.backup_plan.take() {
                        self.plan = prev;
                    }
                    crate::log_error!("[SETUP] begin_confirm_install: validate_for_commit lỗi: {}", err);
                    self.status = err;
                    return;
                }
                let new_len = self.fill_rows(&mut rows);
                if let Some(pos) = rows[..new_len]
                    .iter()
                    .position(|&r| r == RowKind::Partition { index: target_part })
                {
                    self.selected_row = pos;
                }
                // Phân vùng vừa tạo mới từ vùng trống (chưa có dữ liệu trên đĩa) → cài luôn,
                // không cần hộp thoại xác nhận XÓA BỎ.
                // Phân vùng cũ — kể cả NTFS/EXT/Btrfs/RAW có dữ liệu
                // (existing_fat32 == false) — phải qua bước xác nhận trước khi ghi đè.
                if just_created {
                    self.input.fill(0);
                    self.input_len = 0;
                    // backup_plan giữ nguyên cho đến khi Job::new thành công (xem start_install_now).
                    self.start_install_now(target_part);
                    return;
                }
                self.input.fill(0);
                self.input_len = 0;
                self.mode = Mode::ConfirmErase { target_part };
                self.status = ilt("Kiểm tra kỹ thông tin và gõ XOA BO để bắt đầu ghi xuống ổ đĩa.");
                if let Some(disk) = self.current_disk() {
                    crate::log_info!(
                        "[SETUP] confirm target_disk={} target_part={}",
                        disk.index(),
                        target_part
                    );
                }
            }
            Err(err) => {
                if let Some(prev) = self.backup_plan.take() {
                    self.plan = prev;
                }
                self.status = err;
            }
        }
    }

    /// Bắt đầu ghi cài đặt ngay lập tức (dùng khi phân vùng đích vừa tạo mới, không mất dữ liệu).
    /// `backup_plan` chỉ bị xóa sau khi `Job::new` trả `Ok`; nếu `Err`, `self.plan` (đã bị
    /// `prepare_install` sửa) được khôi phục từ bản sao lưu trước đó.
    fn start_install_now(&mut self, target_part: usize) {
        let Some(image) = installer_image() else {
            self.status = ilt("Không tìm thấy payload cài đặt ESSETUP1.");
            crate::log_error!("[SETUP] start_install_now: không tìm thấy payload ESSETUP1.");
            return;
        };
        let Some(disk) = self.current_disk() else {
            self.status = ilt("Ổ đĩa đã ngắt kết nối.");
            crate::log_error!("[SETUP] start_install_now: ổ đĩa đã ngắt kết nối.");
            return;
        };
        match Job::new(image, self.plan, target_part) {
            Ok(job) => {
                crate::log_info!(
                    "[SETUP] install started disk={} target_part={} parts={}",
                    disk.index(),
                    target_part,
                    self.plan.count
                );
                crate::log_info!("Bắt đầu cài Easy OS xuống ổ đĩa");
                self.backup_plan = None;
                self.job = Some(job);
                self.mode = Mode::Installing;
                self.status = ilt("Đang cài đặt Easy OS... Vui lòng không tắt máy.");
            }
            Err(err) => {
                if let Some(prev) = self.backup_plan.take() {
                    self.plan = prev;
                }
                crate::log_error!("[SETUP] start_install_now: Job::new lỗi: {}", err);
                self.status = err;
            }
        }
    }

    fn cancel_confirm(&mut self) {
        if let Some(prev) = self.backup_plan.take() {
            self.plan = prev;
            self.clamp_selection();
        }
        self.mode = Mode::Browse;
        self.input_len = 0;
        self.status = ilt("Đã hủy xác nhận. Không có byte nào bị ghi xuống ổ đĩa.");
        crate::log_info!("[SETUP] canceled");
    }

    fn confirm_wipe(&mut self, target: WipeTarget) {
        if self.is_busy() || self.block_gpt_mutation() {
            return;
        }
        let Some(disk) = self.current_disk() else {
            self.status = ilt("Không tìm thấy ổ đĩa.");
            return;
        };
        let mib = disk.sectors() / SECTORS_PER_MIB as u64;
        self.backup_plan = Some(self.plan);
        self.mode = Mode::ConfirmWipe { target };
        self.input.fill(0);
        self.input_len = 0;
        match target {
            WipeTarget::Mbr => {
                self.status = ilt("XÓA MBR: xóa sector 0 (bảng phân vùng + bộ nạp BIOS). Dữ liệu phân vùng còn lại nhưng ổ không khởi động. Gõ XOA MBR để xác nhận.");
                crate::log_info!("[SETUP] confirm wipe_mbr disk={} {} MiB", disk.index(), mib);
            }
            WipeTarget::Quick => {
                self.status = ilt("XÓA NHANH: xóa MBR và sector boot của mỗi phân vùng. Dữ liệu cũ vẫn còn trong ổ (có thể khôi phục). Gõ XOA NHANH để xác nhận.");
                crate::log_info!("[SETUP] confirm wipe_quick disk={} {} MiB", disk.index(), mib);
            }
            WipeTarget::WholeDisk => {
                self.status = ilt("XÓA TOÀN BỘ Ổ: ghi 0 vào mọi sector. KHÔNG thể khôi phục dữ liệu. Gõ XOA TAT CA để xác nhận.");
                crate::log_info!("[SETUP] confirm wipe_whole_disk disk={} {} MiB", disk.index(), mib);
            }
        }
    }

    fn start_wipe(&mut self) {
        let Mode::ConfirmWipe { target } = self.mode else {
            return;
        };
        let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
        let required = match target {
            WipeTarget::Mbr => confirm_phrase(ConfirmKind::MbrWipe),
            WipeTarget::Quick => confirm_phrase(ConfirmKind::QuickWipe),
            WipeTarget::WholeDisk => confirm_phrase(ConfirmKind::WipeAll),
        };
        if typed != required {
            self.status = ilt("Bạn phải gõ đúng cụm từ xác nhận.");
            return;
        }
        let Some(disk) = self.current_disk() else {
            self.status = "Ổ đĩa đã ngắt kết nối.";
            return;
        };
        self.backup_plan = None;
        self.input_len = 0;
        match target {
            WipeTarget::Mbr => {
                self.mode = Mode::Wiping {
                    target,
                    sector: 0,
                    total: 1,
                    targets: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                    target_count: 1,
                };
                self.status = ilt("Đang xóa MBR / bộ nạp BIOS...");
                crate::log_info!("[SETUP] wipe started disk={} target={:?} total=1", disk.index(), target);
            }
            WipeTarget::Quick => {
                let mut targets = [0u64; 32];
                targets[0] = 0; // MBR
                let mut count = 1usize;
                for i in 0..self.plan.count {
                    if count >= targets.len() {
                        break;
                    }
                    targets[count] = self.plan.partitions[i].start as u64;
                    count += 1;
                }
                self.mode = Mode::Wiping {
                    target,
                    sector: 0,
                    total: count as u64,
                    targets,
                    target_count: count,
                };
                self.status = ilt("Đang xóa MBR và sector boot của các phân vùng...");
                crate::log_info!(
                    "[SETUP] wipe started disk={} target={:?} total={}",
                    disk.index(),
                    target,
                    count
                );
            }
            WipeTarget::WholeDisk => {
                let total = disk.sectors();
                self.mode = Mode::Wiping {
                    target,
                    sector: 0,
                    total,
                    targets: [0; 32],
                    target_count: 0,
                };
                self.status = ilt("Đang xóa toàn bộ ổ đĩa...");
                crate::log_info!(
                    "[SETUP] wipe started disk={} target={:?} total={}",
                    disk.index(),
                    target,
                    total
                );
            }
        }
    }

    fn start_install_job(&mut self) {
        let Mode::ConfirmErase { target_part } = self.mode else {
            return;
        };
        let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
        if typed != confirm_phrase(ConfirmKind::Install) {
            self.status = ilt("Bạn phải gõ đúng cụm từ xác nhận.");
            return;
        }
        self.start_install_now(target_part);
    }

    pub fn poll(&mut self) -> bool {
        match self.mode {
            Mode::Installing => {}
            Mode::Wiping { .. } => return self.poll_wipe(),
            Mode::Done => return false,
            // Các chế độ chờ (kể cả bảng ngôn ngữ): quét nền dùng chung với
            // Explorer + dựng cache bảng phân vùng chạy tiếp; gần như miễn
            // phí khi đã xong hết.
            _ => return self.poll_scan(),
        }
        let Some(mut disk) = self.current_disk() else {
            self.job = None;
            self.mode = Mode::Browse;
            self.status = ilt("Lỗi: Không truy cập được ổ đĩa đích.");
            crate::log_error!("Cài đặt mất I/O ổ đích");
            return true;
        };
        let Some(ref mut job) = self.job else {
            self.mode = Mode::Browse;
            return true;
        };
        match job.step(&mut disk) {
            Ok(()) => {
                if job.phase == Phase::Done {
                    crate::partitions::bump_drive_epoch();
                    crate::crash_log::init();
                    crate::display::flush_pending_mode();
                    let target_part = job.target_index;
                    self.plan = job.plan;
                    self.job = None;
                    self.mode = Mode::Done;
                    self.status = ilt("Cài đặt thành công! Hãy tháo đĩa ISO và khởi động lại.");
                    crate::log_info!(
                        "[SETUP] install complete disk={} target_part={} parts={}",
                        disk.index(),
                        target_part,
                        self.plan.count
                    );
                    crate::log_info!("Cài Easy OS và FAT32 hoàn tất");
                }
                true
            }
            Err(err) => {
                let job = self.job.as_ref().unwrap();
                crate::log_error!(
                    "[SETUP] install error: phase={} cursor={} completed={}/total={} err={}",
                    job.phase,
                    job.cursor,
                    job.completed,
                    job.total,
                    err
                );
                crate::log::log_raw(LogLevel::Error, err);
                self.job = None;
                self.mode = Mode::Browse;
                self.status = err;
                true
            }
        }
    }

    /// Xóa ổ đĩa tăng dần: ghi từng sector (Quick/Mbr) hoặc 1024 sector (WholeDisk) mỗi lần poll(), không treo GUI.
    fn poll_wipe(&mut self) -> bool {
        let (target, mut sector, total, targets, target_count) = match self.mode {
            Mode::Wiping {
                target,
                sector,
                total,
                targets,
                target_count,
            } => (target, sector, total, targets, target_count),
            _ => return true,
        };
        let Some(mut disk) = self.current_disk() else {
            self.mode = Mode::Browse;
            self.status = ilt("Lỗi: Không truy cập được ổ đĩa đích.");
            crate::log_error!("Xóa mất I/O ổ đích");
            return true;
        };
        let mut buf = [0u8; 512];
        let mut io_err = false;

        // Quick/Mbr: xóa từng sector theo danh sách targets (ít sector, xong ngay).
        // WholeDisk: xóa 1024 sector/lần theo LBA trực tiếp.
        if target_count > 0 {
            if sector < target_count as u64 {
                let lba = targets[sector as usize];
                if disk.write(lba, &buf).is_err() {
                    io_err = true;
                }
                sector += 1;
            }
        } else {
            let end = sector.saturating_add(1024).min(total);
            while sector < end {
                if disk.write(sector as u64, &buf).is_err() {
                    io_err = true;
                    break;
                }
                sector += 1;
            }
            if sector % 1024 == 0 || sector >= total {
                let _ = disk.flush();
            }
        }

        if io_err {
            self.mode = Mode::Browse;
            self.status = ilt("Lỗi ghi ổ đĩa khi xóa.");
            return true;
        }
        if sector >= total {
            self.mode = Mode::Browse;
            match target {
                WipeTarget::Mbr => self.status = ilt("Đã xóa MBR / bộ nạp BIOS (sector 0)."),
                WipeTarget::Quick => self.status = ilt("Đã xóa MBR và sector boot của các phân vùng (xóa nhanh)."),
                WipeTarget::WholeDisk => self.status = ilt("Đã xóa toàn bộ ổ đĩa (mọi sector = 0)."),
            }
            self.reload_selected_disk();
            crate::log_info!("[SETUP] wipe complete target={:?}", target);
            return true;
        }
        self.mode = Mode::Wiping {
            target,
            sector,
            total,
            targets,
            target_count,
        };
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent, h: usize) -> SetupOutcome {
        // Đang quét nền: lớp phủ tiến độ đang hiện, bảng chọn ngôn ngữ chưa
        // lên (chỉ hiện sau khi quét xong) — chờ đợi, không nhận phím.
        if self.scanning {
            return SetupOutcome::Continue;
        }
        match self.mode {
            Mode::SelectLanguage => {
                match key {
                    // Mũi tên trái/phải: chuyển qua lại giữa ngôn ngữ 1 và 2
                    // (chỉ đổi lựa chọn, chưa áp dụng — Enter mới xác nhận).
                    KeyEvent::Left | KeyEvent::Right => {
                        self.lang_sel = !self.lang_sel;
                    }
                    // Enter xác nhận ngôn ngữ đang chọn; mặc định là Tiếng Việt
                    // nên Enter ngay từ đầu cũng vào tiếng Việt.
                    KeyEvent::Enter => self.apply_language(!self.lang_sel),
                    KeyEvent::Char('1') | KeyEvent::Char('V') | KeyEvent::Char('v') => {
                        self.lang_sel = true;
                        self.apply_language(false);
                    }
                    KeyEvent::Char('2') | KeyEvent::Char('E') | KeyEvent::Char('e') => {
                        self.lang_sel = false;
                        self.apply_language(true);
                    }
                    // Esc luôn dùng mặc định tiếng Việt, bất kể đang chọn gì.
                    KeyEvent::Esc => self.apply_language(false),
                    _ => {}
                }
                SetupOutcome::Continue
            }
            Mode::Installing | Mode::Wiping { .. } => SetupOutcome::Continue,
            Mode::Done => match key {
                KeyEvent::Enter => {
                    SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                    SetupOutcome::Power(Action::Restart)
                }
                KeyEvent::Esc => {
                    SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                    crate::log_info!("[SETUP] removed after install");
                    SetupOutcome::Close
                }
                _ => SetupOutcome::Continue,
            },
            Mode::CreateSize {
                start,
                sectors,
                max_mib,
                replace_on_type,
            } => {
                match key {
                    KeyEvent::Esc => {
                        self.mode = Mode::Browse;
                        self.status = "Đã hủy tạo phân vùng mới.";
                    }
                    KeyEvent::Enter => self.confirm_create_dialog(),
                    KeyEvent::Backspace => {
                        if replace_on_type {
                            self.input_len = 0;
                            self.mode = Mode::CreateSize {
                                start,
                                sectors,
                                max_mib,
                                replace_on_type: false,
                            };
                        } else if self.input_len > 0 {
                            self.input_len -= 1;
                        }
                    }
                    KeyEvent::Char(ch) if ch.is_ascii_digit() => {
                        if replace_on_type {
                            self.input_len = 0;
                            self.mode = Mode::CreateSize {
                                start,
                                sectors,
                                max_mib,
                                replace_on_type: false,
                            };
                        }
                        if self.input_len < 7 {
                            self.input[self.input_len] = ch as u8;
                            self.input_len += 1;
                        }
                    }
                    _ => {}
                }
                SetupOutcome::Continue
            }
            Mode::ConfirmErase { .. } => {
                match key {
                    KeyEvent::Esc => self.cancel_confirm(),
                    KeyEvent::Enter => self.start_install_job(),
                    KeyEvent::Backspace => {
                        if self.input_len > 0 {
                            self.input_len -= 1;
                        }
                    }
                    KeyEvent::Char(ch) if ch.is_ascii_alphabetic() || ch == ' ' => {
                        if self.input_len < 12 {
                            self.input[self.input_len] = ch.to_ascii_uppercase() as u8;
                            self.input_len += 1;
                        }
                    }
                    _ => {}
                }
                SetupOutcome::Continue
            }
            Mode::ConfirmWipe { .. } => {
                match key {
                    KeyEvent::Esc => {
                        if let Some(prev) = self.backup_plan.take() {
                            self.plan = prev;
                        }
                        self.mode = Mode::Browse;
                        self.input_len = 0;
                        self.status = "Đã hủy xóa ổ. Không có byte nào bị ghi xuống ổ đĩa.";
                        crate::log_info!("[SETUP] canceled wipe");
                    }
                    KeyEvent::Enter => self.start_wipe(),
                    KeyEvent::Backspace => {
                        if self.input_len > 0 {
                            self.input_len -= 1;
                        }
                    }
                    KeyEvent::Char(ch) if ch.is_ascii_alphabetic() || ch == ' ' => {
                        if self.input_len < 12 {
                            self.input[self.input_len] = ch.to_ascii_uppercase() as u8;
                            self.input_len += 1;
                        }
                    }
                    _ => {}
                }
                SetupOutcome::Continue
            }
            Mode::Browse => {
                // Esc khi menu chuột phải đang mở: chỉ đóng menu, giữ cửa sổ.
                if matches!(key, KeyEvent::Esc) && self.menu.take().is_some() {
                    self.menu_hover = None;
                    return SetupOutcome::Continue;
                }
                self.menu = None;
                self.menu_hover = None;
                let mut rows = [RowKind::BootReserved {
                    installed: false,
                    sectors: DEFAULT_BOOT_SECTORS,
                }; MAX_ROWS];
                let len = self.fill_rows(&mut rows);
                let page = Self::visible_rows(h);
                match key {
                    KeyEvent::Esc => return SetupOutcome::Close,
                    KeyEvent::Up => {
                        if self.selected_row > 0 {
                            self.selected_row -= 1;
                        }
                    }
                    KeyEvent::Down => {
                        if self.selected_row + 1 < len {
                            self.selected_row += 1;
                        }
                    }
                    KeyEvent::PageUp => {
                        self.selected_row = self.selected_row.saturating_sub(page);
                    }
                    KeyEvent::PageDown => {
                        if len > 0 {
                            self.selected_row = (self.selected_row + page).min(len - 1);
                        }
                    }
                    KeyEvent::Home | KeyEvent::CtrlHome => self.selected_row = 0,
                    KeyEvent::End | KeyEvent::CtrlEnd => {
                        if len > 0 {
                            self.selected_row = len - 1;
                        }
                    }
                    KeyEvent::Left => self.cycle_disk(false),
                    KeyEvent::Right => self.cycle_disk(true),
                    KeyEvent::Char('s') | KeyEvent::Char('S') => self.rescan_disks(),
                    KeyEvent::Char('n') | KeyEvent::Char('N') => self.open_create_dialog(),
                    KeyEvent::Char('d') | KeyEvent::Char('D') | KeyEvent::Delete => {
                        self.delete_selected()
                    }
                    KeyEvent::Char('f') | KeyEvent::Char('F') => self.format_selected(),
                    KeyEvent::Char('r') | KeyEvent::Char('R') => self.reload_selected_disk(),
                    KeyEvent::Char('w') | KeyEvent::Char('W') => {
                        self.confirm_wipe(WipeTarget::Mbr)
                    }
                    KeyEvent::Char('q') | KeyEvent::Char('Q') => {
                        self.confirm_wipe(WipeTarget::Quick)
                    }
                    KeyEvent::Char('x') | KeyEvent::Char('X') => {
                        self.confirm_wipe(WipeTarget::WholeDisk)
                    }
                    KeyEvent::Enter | KeyEvent::Char('i') | KeyEvent::Char('I') => {
                        self.begin_confirm_install()
                    }
                    _ => {}
                }
                SetupOutcome::Continue
            }
        }
    }

    pub fn handle_click(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) -> SetupOutcome {
        if mx < x || my < y || mx >= x + w || my >= y + h {
            return SetupOutcome::Continue;
        }
        // Đang quét nền: lớp phủ tiến độ đang hiện, bảng chọn ngôn ngữ chưa
        // lên (chỉ hiện sau khi quét xong) — chờ đợi, không nhận click.
        if self.scanning {
            return SetupOutcome::Continue;
        }

        // Menu chuột phải đang mở: click vào mục thì thực thi, click ra ngoài thì đóng.
        if let Some((mx0, my0)) = self.menu {
            self.menu = None;
            self.menu_hover = None;
            if mx >= mx0
                && mx < mx0 + MENU_W
                && my >= my0
                && my < my0 + menu_height()
            {
                if let Some(i) = menu_item_at(my0, my) {
                    if let Some(action) = MENU_ACTIONS[i] {
                        if self.menu_enabled(action) {
                            self.run_menu_action(action);
                        }
                    }
                }
            }
            return SetupOutcome::Continue;
        }
        let (rx, ry) = (mx - x, my - y);

        match self.mode {
            Mode::SelectLanguage => {
                // Dialog chọn ngôn ngữ: hai nút dưới dạng (dx+20, dy+96, w=250) và (dx+290, dy+96, w=250), cao 28.
                // mx, my là tọa độ toàn màn hình; dx, dy cũng là tọa độ toàn màn hình vì x, y là toạ độ cửa sổ.
                let (dw, dh) = (560, 200);
                let (dx, dy) = (x + w.saturating_sub(dw) / 2, y + h.saturating_sub(dh) / 2);
                let btn_y_top = dy + 96;
                let btn_y_bottom = btn_y_top + 28;
                if (btn_y_top..btn_y_bottom).contains(&my) {
                    if (dx + 20..dx + 270).contains(&mx) {
                        // Nút 1: Tiếng Việt
                        self.lang_sel = true;
                        self.apply_language(false);
                        return SetupOutcome::Continue;
                    } else if (dx + 290..dx + 540).contains(&mx) {
                        // Nút 2: English
                        self.lang_sel = false;
                        self.apply_language(true);
                        return SetupOutcome::Continue;
                    }
                }
                SetupOutcome::Continue
            }
            Mode::Installing | Mode::Wiping { .. } => {
                return SetupOutcome::Continue;
            }
            Mode::Done => {
                let (dx, dy) = ((w.saturating_sub(480)) / 2, (h.saturating_sub(216)) / 2);
                if (dy + 158..dy + 190).contains(&ry) {
                    if (dx + 20..dx + 224).contains(&rx) {
                        SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                        crate::log_info!("[SETUP] removed after install");
                        return SetupOutcome::Close;
                    } else if (dx + 246..dx + 460).contains(&rx) {
                        SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                        return SetupOutcome::Power(Action::Restart);
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::CreateSize { .. } => {
                let (dx, dy) = ((w.saturating_sub(440)) / 2, (h.saturating_sub(186)) / 2);
                if (dy + 136..dy + 168).contains(&ry) {
                    if (dx + 20..dx + 200).contains(&rx) {
                        self.mode = Mode::Browse;
                        self.status = "Đã hủy tạo phân vùng mới.";
                    } else if (dx + 220..dx + 420).contains(&rx) {
                        self.confirm_create_dialog();
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::ConfirmErase { .. } => {
                let (dx, dy) = ((w.saturating_sub(520)) / 2, (h.saturating_sub(248)) / 2);
                if (dy + 196..dy + 228).contains(&ry) {
                    if (dx + 20..dx + 226).contains(&rx) {
                        self.cancel_confirm();
                    } else if (dx + 246..dx + 480).contains(&rx) {
                        self.start_install_job();
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::ConfirmWipe { .. } => {
                let (dx, dy) = ((w.saturating_sub(560)) / 2, (h.saturating_sub(248)) / 2);
                if (dy + 196..dy + 228).contains(&ry) {
                    if (dx + 20..dx + 220).contains(&rx) {
                        if let Some(prev) = self.backup_plan.take() {
                            self.plan = prev;
                        }
                        self.mode = Mode::Browse;
                        self.input_len = 0;
                        self.status = "Đã hủy xóa ổ. Không có byte nào bị ghi xuống ổ đĩa.";
                    } else if (dx + 250..dx + 540).contains(&rx) {
                        self.start_wipe();
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::Browse => SetupOutcome::Continue,
        };

        // Top disk bar controls: [< O truoc] [O tiep >] [Quet lai [S]]
        if (42..68).contains(&ry) {
            if (14..96).contains(&rx) {
                self.cycle_disk(false);
                return SetupOutcome::Continue;
            } else if (102..184).contains(&rx) {
                self.cycle_disk(true);
                return SetupOutcome::Continue;
            } else if (192..308).contains(&rx) {
                self.rescan_disks();
                return SetupOutcome::Continue;
            }
        }

        // Partition table rows (bảng bắt đầu ở y+172, hàng đầu ở y+204).
        let table_top = 204;
        let table_bottom = h.saturating_sub(92);
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if (14..w.saturating_sub(14)).contains(&rx) && (table_top..table_bottom).contains(&ry) {
            let max_vis = Self::visible_rows(h);
            let start = Self::page_start(self.selected_row, max_vis);
            let vis = (ry - table_top) / 28;
            if vis < max_vis && start + vis < len {
                self.selected_row = start + vis;
            }
            return SetupOutcome::Continue;
        }

        // Action toolbar: chỉ còn nút Cài đặt chính; các thao tác khác nằm trong
        // menu chuột phải.
        let btn_top = h.saturating_sub(78);
        if (btn_top..btn_top + 28).contains(&ry)
            && (w.saturating_sub(226)..w.saturating_sub(14)).contains(&rx)
        {
            self.begin_confirm_install();
        }

        SetupOutcome::Continue
    }

    /// Mục menu có thể thực thi với dòng đang chọn hiện tại không?
    fn menu_enabled(&self, action: MenuAction) -> bool {
        // Đĩa GPT chỉ xem: chỉ cho Quét lại / Hoàn tác.
        if self.plan.gpt_readonly {
            return matches!(action, MenuAction::Rescan | MenuAction::Undo);
        }
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        let sel = if self.selected_row < len {
            Some(rows[self.selected_row])
        } else {
            None
        };
        match action {
            MenuAction::New => {
                matches!(sel, Some(RowKind::Unallocated { start, sectors })
                    if self.plan.max_new_mib(start, sectors) >= MIN_FAT32_MIB)
            }
            MenuAction::Delete => matches!(sel, Some(RowKind::Partition { .. })),
            MenuAction::Format => {
                matches!(sel, Some(RowKind::Partition { index })
                    if self.plan.partitions[index].start >= u64::from(self.plan.boot_sectors))
            }
            MenuAction::Undo | MenuAction::Rescan => self.current_disk().is_some(),
            MenuAction::WipeMbr | MenuAction::WipeQuick | MenuAction::WipeAll => {
                self.current_disk().is_some()
            }
            MenuAction::Install => {
                installer_image().is_some()
                    && !self.plan.has_boot_conflict()
                    && (matches!(sel, Some(RowKind::Unallocated { start, sectors })
                        if self.plan.max_new_mib(start, sectors) >= MIN_FAT32_MIB)
                        || matches!(sel, Some(RowKind::Partition { index })
                            if self.plan.partitions[index].start >= u64::from(self.plan.boot_sectors)))
            }
            MenuAction::RemoteDesktop => self.current_disk().is_some(),
        }
    }

    fn run_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::New => self.open_create_dialog(),
            MenuAction::Delete => self.delete_selected(),
            MenuAction::Format => self.format_selected(),
            MenuAction::Undo => self.reload_selected_disk(),
            MenuAction::Rescan => self.rescan_disks(),
            MenuAction::WipeMbr => self.confirm_wipe(WipeTarget::Mbr),
            MenuAction::WipeQuick => self.confirm_wipe(WipeTarget::Quick),
            MenuAction::WipeAll => self.confirm_wipe(WipeTarget::WholeDisk),
            MenuAction::Install => self.begin_confirm_install(),
            MenuAction::RemoteDesktop => {
                // Chỉ khởi tạo phiên khi chưa có (không tạo lại ID/mật khẩu
                // khi cửa sổ đang thu nhỏ hoặc đang mở).
                if !desktop::is_initialized() {
                    desktop::init();
                }
                desktop::show();
                self.status = "Hỗ trợ từ xa: ID và mật khẩu hiển thị trên cửa sổ.";
            }
        }
    }

    /// Chuột phải trên cửa sổ Setup: mở menu thao tác tại con trỏ (chỉ chế độ Browse).
    pub fn handle_right_click(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) {
        self.menu_hover = None;
        // Đang quét: không mở menu chuột phải.
        if self.scanning {
            self.menu = None;
            return;
        }
        if mx < x || my < y || mx >= x + w || my >= y + h || !matches!(self.mode, Mode::Browse) {
            self.menu = None;
            return;
        }
        let mh = menu_height();
        let mx0 = mx.min(x + w.saturating_sub(MENU_W + 8)).max(x + 4);
        let my0 = my.min(y + h.saturating_sub(mh + 8)).max(y + 4);
        self.menu = Some((mx0, my0));
    }

    /// Cập nhật trạng thái rê chuột: mục menu chuột phải, hoặc hai nút ngôn ngữ
    /// trong dialog SelectLanguage.
    pub fn handle_hover(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) {
        if let Some((mx0, my0)) = self.menu {
            self.menu_hover = if mx >= mx0
                && mx < mx0 + MENU_W
                && my >= my0
                && my < my0 + menu_height()
            {
                menu_item_at(my0, my)
            } else {
                None
            };
            return;
        }
        if !matches!(self.mode, Mode::SelectLanguage) {
            return;
        }
        let (dw, dh) = (560, 200);
        let (dx, dy) = (x + w.saturating_sub(dw) / 2, y + h.saturating_sub(dh) / 2);
        let btn_y_top = dy + 96;
        let btn_y_bottom = btn_y_top + 28;
        let new_hover = if (btn_y_top..btn_y_bottom).contains(&my) {
            if (dx + 20..dx + 270).contains(&mx) {
                Some(true)
            } else if (dx + 290..dx + 540).contains(&mx) {
                Some(false)
            } else {
                None
            }
        } else {
            None
        };
        self.hover_lang = new_hover;
    }

    pub fn render(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let bg = crate::theme::NEUTRAL_100;
        let white = crate::theme::WHITE;
        let ink = crate::theme::NEUTRAL_900;
        let muted = crate::theme::NEUTRAL_600;

        canvas.fill_rect(x, y, w, h, bg);
        canvas.draw_border(x, y, w, h, crate::theme::ACCENT_STRONG);

        // Top disk bar
        canvas.fill_rect(x + 2, y + 34, w - 4, 66, crate::theme::NEUTRAL_200);
        Self::draw_btn(canvas, x + 14, y + 42, 82, ilt("< Ổ trước"), true, false);
        Self::draw_btn(canvas, x + 102, y + 42, 82, ilt("Ổ tiếp >"), true, false);
        Self::draw_btn(canvas, x + 192, y + 42, 116, ilt("Quét lại [S]"), true, false);

        let has_iso = installer_image().is_some();
        let (badge_bg, badge_txt) = if has_iso {
            (crate::theme::SUCCESS, ilt("ISO CÀI ĐẶT: SẴN SÀNG"))
        } else {
            (crate::theme::NEUTRAL_600, ilt("CHẾ ĐỘ XEM (Ổ CỨNG)"))
        };
        let badge_w = 216;
        canvas.fill_rect(x + w - badge_w - 14, y + 42, badge_w, 24, badge_bg);
        canvas.draw_text(x + w - badge_w - 4, y + 46, badge_txt, white, badge_bg);

        let mut line = Line::new();
        if let Some(disk) = self.current_disk() {
            let mib = disk.sectors() / SECTORS_PER_MIB as u64;
            let channel = match disk.index() {
                0 => "IDE0 Master",
                1 => "IDE0 Slave",
                2 => "IDE1 Master",
                3 => "IDE1 Slave",
                idx if idx < 0x40 => "SATA / AHCI LBA48",
                idx if idx < 0x80 => "NVMe PCIe",
                _ => "USB Mass Storage",
            };
            let channel_tag = match disk {
                DiskSource::Nvme(_) => " [NVMe]",
                DiskSource::Ahci(_) => " [SATA]",
                _ => "",
            };
            let _ = crate::tr_write!(
                line,
                "Ổ đĩa #{} ({}){} | {} | SN: {} | {} MiB",
                disk.index(),
                channel,
                channel_tag,
                disk.model_text(),
                disk.serial_text(),
                mib
            );
        } else {
            let _ = core::write!(
                line,
                "{}",
                crate::i18n::tr("Chưa phát hiện ổ cứng IDE/SATA (hỗ trợ ATA PIO và SATA/AHCI).")
            );
        }
        canvas.draw_text(x + 14, y + 73, line.text(), ink, crate::theme::NEUTRAL_200);

        // Visual Disk Map Bar (Windows Disk Management style)
        let bar_x = x + 14;
        let bar_y = y + 108;
        let bar_w = w.saturating_sub(28);
        let bar_h = 32;
        canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_300);
        canvas.draw_border(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_500);

        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let row_count = self.fill_rows(&mut rows);
        let max_vis = Self::visible_rows(h);
        if row_count > max_vis {
            let mut pg = Line::new();
            let _ = crate::tr_write!(
                pg,
                "Trang {}/{} [PgUp/PgDn]",
                self.selected_row / max_vis + 1,
                row_count.div_ceil(max_vis)
            );
            let pw = GuiCanvas::text_width(pg.text());
            if w > pw + 32 {
                canvas.draw_text(x + w - 14 - pw, y + 73, pg.text(), muted, crate::theme::NEUTRAL_200);
            }
        }
        if row_count > 0 && self.plan.disk_sectors > 0 {
            let mut cur_px = bar_x + 1;
            let usable_px = bar_w.saturating_sub(2);
            let min_seg = (usable_px / (row_count * 2).max(1)).clamp(4, 24) as u64;
            for i in 0..row_count {
                let row_sectors: u64 = match rows[i] {
                    RowKind::BootReserved { sectors, .. } => u64::from(sectors),
                    RowKind::Partition { index } => self.plan.partitions[index].sectors,
                    RowKind::Unallocated { sectors, .. } => sectors,
                };
                let seg_w = if i + 1 == row_count {
                    (bar_x + 1 + usable_px).saturating_sub(cur_px)
                } else {
                    ((row_sectors * usable_px as u64) / self.plan.disk_sectors)
                        .max(min_seg)
                        .min((bar_x + 1 + usable_px).saturating_sub(cur_px) as u64)
                        as usize
                };
                if seg_w == 0 {
                    continue;
                }
                let (seg_color, short_lbl) = match rows[i] {
                    RowKind::BootReserved { .. } => (crate::theme::ACCENT_DEEP, ilt("Khởi động")),
                    RowKind::Partition { index } => {
                        let p = &self.plan.partitions[index];
                        if p.start < u64::from(self.plan.boot_sectors) {
                            (crate::theme::CRITICAL, ilt("Xung đột"))
                        } else if p.needs_format {
                            (crate::theme::ACCENT_MID, "FAT32*")
                        } else if p.existing_fat32 {
                            (crate::theme::TEAL_600, "FAT32")
                        } else if !p.fs_name.is_empty() {
                            (crate::theme::BLUE_500, p.fs_name)
                        } else {
                            (crate::theme::CAUTION_DARK, ilt("Khác"))
                        }
                    }
                    RowKind::Unallocated { .. } => (crate::theme::NEUTRAL_500, ilt("Trống")),
                };
                canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, seg_color);
                if i == self.selected_row {
                    canvas.draw_border(cur_px, bar_y + 1, seg_w, bar_h - 2, crate::theme::YELLOW_300);
                } else if cur_px + seg_w < bar_x + 1 + usable_px {
                    canvas.fill_rect(cur_px + seg_w - 1, bar_y + 1, 1, bar_h - 2, white);
                }
                if seg_w >= 54 {
                    canvas.draw_text(cur_px + 6, bar_y + 8, short_lbl, white, seg_color);
                }
                cur_px += seg_w;
            }
        }

        // Partition Table Header + Rows
        // Tiêu đề nhóm nằm ngoài bảng, phía trên; bảng hạ xuống để chừa chỗ.
        canvas.draw_text(
            x + 14,
            y + 148,
            ilt("Bạn muốn cài Easy OS ở đâu?"),
            ink,
            crate::theme::NEUTRAL_200,
        );
        let tbl_x = x + 14;
        let tbl_y = y + 172;
        let tbl_w = w.saturating_sub(28);
        let tbl_h = h.saturating_sub(262);
        canvas.fill_rect(tbl_x, tbl_y, tbl_w, tbl_h, white);
        canvas.draw_border(tbl_x, tbl_y, tbl_w, tbl_h, crate::theme::NEUTRAL_400);
        canvas.fill_rect(tbl_x + 1, tbl_y + 1, tbl_w - 2, 28, crate::theme::NEUTRAL_200);
        let lbl_col_x = (tbl_x + 124).max(tbl_x + tbl_w.saturating_sub(476));
        let fmt_col_x = tbl_x + tbl_w - 330;
        let lbl_col_w = fmt_col_x.saturating_sub(lbl_col_x + 8);
        canvas.draw_text(
            tbl_x + 12,
            tbl_y + 6,
            ilt("Phân vùng"),
            ink,
            crate::theme::NEUTRAL_200,
        );
        canvas.draw_text(
            lbl_col_x,
            tbl_y + 6,
            ilt("Nhãn"),
            ink,
            crate::theme::NEUTRAL_200,
        );
        canvas.draw_text(
            tbl_x + tbl_w - 330,
            tbl_y + 6,
            ilt("Định dạng"),
            ink,
            crate::theme::NEUTRAL_200,
        );
        canvas.draw_text(
            tbl_x + tbl_w - 226,
            tbl_y + 6,
            ilt("Dung lượng"),
            ink,
            crate::theme::NEUTRAL_200,
        );
        canvas.draw_text(
            tbl_x + tbl_w - 122,
            tbl_y + 6,
            ilt("Trạng thái"),
            ink,
            crate::theme::NEUTRAL_200,
        );

        if let Some(err) = self.plan_error {
            canvas.draw_text(tbl_x + 16, tbl_y + 44, ilt(err), crate::theme::CRITICAL_DARK, white);
        } else {
            let start = Self::page_start(self.selected_row, max_vis);
            for i in start..row_count.min(start + max_vis) {
                let ry = tbl_y + 32 + (i - start) * 28;
                let selected = i == self.selected_row;
                let (row_bg, fg, sub_fg) = if selected {
                    (crate::theme::ACCENT, white, crate::theme::ACCENT_TINT)
                } else if i % 2 == 0 {
                    (crate::theme::NEUTRAL_50, ink, muted)
                } else {
                    (white, ink, muted)
                };
                canvas.fill_rect(tbl_x + 2, ry, tbl_w - 4, 26, row_bg);

                match rows[i] {
                    RowKind::BootReserved { installed, sectors } => {
                        canvas.draw_text(
                            tbl_x + 12,
                            ry + 5,
                            ilt("Vùng khởi động BIOS (Hệ thống)"),
                            fg,
                            row_bg,
                        );
                        canvas.draw_text(tbl_x + tbl_w - 330, ry + 5, "BIOS/MBR", sub_fg, row_bg);
                        line.len = 0;
                        let _ = write!(line, "{} MiB", sectors / SECTORS_PER_MIB);
                        canvas.draw_text(tbl_x + tbl_w - 226, ry + 5, line.text(), fg, row_bg);
                        canvas.draw_text(
                            tbl_x + tbl_w - 122,
                            ry + 5,
                            if installed { ilt("Đã có bộ nạp") } else { ilt("Dành riêng") },
                            sub_fg,
                            row_bg,
                        );
                    }
                    RowKind::Partition { index } => {
                        let p = &self.plan.partitions[index];
                        line.len = 0;
                        let _ = crate::tr_write!(line, "Phân vùng {}", index + 1);
                        canvas.draw_text(tbl_x + 12, ry + 5, line.text(), fg, row_bg);

                        // Cột Nhãn: volume label đọc từ boot sector/FAT32 BPB
                        // hoặc MFT ($VOLUME_NAME 0x60 của NTFS); cắt vừa độ rộng cột.
                        let lbl = p.label_text();
                        if !lbl.is_empty() && lbl_col_w > 14 {
                            canvas.draw_text_clipped(
                                lbl_col_x,
                                ry + 5,
                                lbl,
                                fg,
                                row_bg,
                                lbl_col_w,
                            );
                        }

                        line.len = 0;
                        if p.is_fat32_type() || p.existing_fat32 || p.needs_format {
                            let _ = write!(line, "FAT32");
                        } else if !p.fs_name.is_empty() {
                            let _ = write!(line, "{}", p.fs_name);
                        } else {
                            let _ = write!(line, "0x{:02X}", p.part_type);
                        }
                        canvas.draw_text(tbl_x + tbl_w - 330, ry + 5, line.text(), sub_fg, row_bg);

                        line.len = 0;
                        let _ = write!(line, "{} MiB", p.size_mib());
                        canvas.draw_text(tbl_x + tbl_w - 226, ry + 5, line.text(), fg, row_bg);

                        let st = if p.start < u64::from(self.plan.boot_sectors) {
                            ilt("Cần Xóa [D]")
                        } else if p.needs_format {
                            ilt("Sẽ định dạng")
                        } else if p.existing_fat32 {
                            ilt("Giữ dữ liệu")
                        } else {
                            ilt("Chưa định dạng")
                        };
                        canvas.draw_text(tbl_x + tbl_w - 122, ry + 5, st, sub_fg, row_bg);
                    }
                    RowKind::Unallocated { sectors, .. } => {
                        canvas.draw_text(
                            tbl_x + 12,
                            ry + 5,
                            ilt("Vùng trống chưa phân bổ"),
                            fg,
                            row_bg,
                        );
                        canvas.draw_text(tbl_x + tbl_w - 330, ry + 5, ilt("Trống"), sub_fg, row_bg);
                        line.len = 0;
                        let _ = write!(line, "{} MiB", sectors / u64::from(SECTORS_PER_MIB));
                        canvas.draw_text(tbl_x + tbl_w - 226, ry + 5, line.text(), fg, row_bg);
                        canvas.draw_text(tbl_x + tbl_w - 122, ry + 5, ilt("Sẵn sàng"), sub_fg, row_bg);
                    }
                }
            }
        }

        // Action Toolbar (Windows Setup partition buttons)
        let sel = if self.selected_row < row_count {
            Some(rows[self.selected_row])
        } else {
            None
        };
        let can_new = matches!(
            sel,
            Some(RowKind::Unallocated { start, sectors }) if self.plan.max_new_mib(start, sectors) >= MIN_FAT32_MIB
        );
        let can_fmt = matches!(
            sel,
            Some(RowKind::Partition { index }) if self.plan.partitions[index].start >= u64::from(self.plan.boot_sectors)
        );
        let can_install = has_iso
            && !self.plan.gpt_readonly
            && !self.plan.has_boot_conflict()
            && (can_new || can_fmt);

        let btn_y = y + h.saturating_sub(78);
        Self::draw_btn(
            canvas,
            x + w.saturating_sub(226),
            btn_y,
            212,
            ilt("Cài đặt Easy OS [Enter]"),
            can_install,
            true,
        );

        // Status bar (wrap tối đa 2 dòng trong thanh cao 34px).
        // Khi đang chọn ngôn ngữ: không hiện hướng dẫn phím tắt, chỉ hiện gợi ý
        // theo nút ngôn ngữ đang được rê chuột.
        let status_y = y + h.saturating_sub(36);
        canvas.fill_rect(x + 2, status_y, w - 4, 34, crate::theme::NEUTRAL_200);
        let status_text = if self.mode == Mode::SelectLanguage {
            match self.hover_lang {
                Some(true) => "Chọn ngôn ngữ giao diện Cài đặt là tiếng Việt",
                Some(false) => "Set the installer interface language to English",
                None => "",
            }
        } else {
            ilt(self.status)
        };
        let status_w = w.saturating_sub(28);
        let mut slines = ["", ""];
        if wrap_lines(status_text, status_w, &mut slines) > 1 {
            canvas.draw_text(x + 14, status_y + 1, slines[0], ink, crate::theme::NEUTRAL_200);
            canvas.draw_text_clipped(
                x + 14,
                status_y + 17,
                slines[1],
                ink,
                crate::theme::NEUTRAL_200,
                status_w,
            );
        } else {
            canvas.draw_text(x + 14, status_y + 9, slines[0], ink, crate::theme::NEUTRAL_200);
        }

        // Modal overlays
        match self.mode {
            Mode::Browse => {}
            Mode::CreateSize { max_mib, .. } => {
                let (dw, dh) = (440, 186);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::ACCENT_STRONG,
                    white,
                    white,
                    crate::theme::ACCENT,
                    ilt("Tạo phân vùng FAT32 mới"),
                    false,
                );
                let mut hint = Line::new();
                let _ = crate::tr_write!(
                    hint,
                    "Dung lượng (MiB) - Tối thiểu {} MiB, Tối đa {} MiB:",
                    MIN_FAT32_MIB, max_mib
                );
                canvas.draw_text(dx + 16, dy + 48, hint.text(), ink, white);
                canvas.fill_round_rect(dx + 16, dy + 78, dw - 32, 34, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_50);
                canvas.stroke_round_rect(dx + 16, dy + 78, dw - 32, 34, crate::theme::RADIUS_CONTROL, crate::theme::ACCENT);
                let val = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
                canvas.draw_text(dx + 26, dy + 87, val, ink, crate::theme::NEUTRAL_50);
                canvas.draw_text(
                    dx + 26 + GuiCanvas::text_width(val),
                    dy + 87,
                    "_ MiB",
                    crate::theme::ACCENT,
                    crate::theme::NEUTRAL_50,
                );
                Self::draw_btn(canvas, dx + 20, dy + 136, 180, ilt("Hủy"), true, false);
                Self::draw_btn(canvas, dx + 220, dy + 136, 200, ilt("Áp dụng [Enter]"), true, true);
            }
            Mode::ConfirmErase { target_part } => {
                let (dw, dh) = (520, 248);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::CRITICAL_DARK,
                    white,
                    white,
                    crate::theme::CRITICAL,
                    ilt("XÁC NHẬN GHI VÀ ĐỊNH DẠNG FAT32"),
                    false,
                );

                let mut line1 = Line::new();
                if let Some(disk) = self.current_disk() {
                    let _ = crate::tr_write!(
                        line1,
                        "Ổ đích: Ổ đĩa #{} - {} ({} MiB)",
                        disk.index(),
                        disk.model_text(),
                        disk.sectors() / SECTORS_PER_MIB as u64
                    );
                }
                canvas.draw_text_clipped(dx + 16, dy + 46, line1.text(), ink, white, dw - 32);

                let fmt_count = self.plan.partitions[..self.plan.count]
                    .iter()
                    .filter(|p| p.needs_format)
                    .count();
                let keep_count = self.plan.count.saturating_sub(fmt_count);
                let mut line2 = Line::new();
                let _ = crate::tr_write!(
                    line2,
                    "Cài vào Phân vùng {} ({} MiB) | Định dạng: {} PV | Giữ nguyên: {} PV",
                    target_part + 1,
                    self.plan.partitions[target_part].size_mib(),
                    fmt_count,
                    keep_count
                );
                canvas.draw_text_clipped(dx + 16, dy + 72, line2.text(), muted, white, dw - 32);
                canvas.draw_text(
                    dx + 16,
                    dy + 98,
                    ilt("Gõ chính xác cụm từ XOA BO để xác nhận ghi xuống ổ đĩa:"),
                    crate::theme::CRITICAL_DARK,
                    white,
                );

                canvas.fill_round_rect(dx + 16, dy + 126, dw - 32, 36, crate::theme::RADIUS_CONTROL, crate::theme::CRITICAL_BG);
                canvas.stroke_round_rect(dx + 16, dy + 126, dw - 32, 36, crate::theme::RADIUS_CONTROL, crate::theme::CRITICAL);
                let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
                canvas.draw_text(dx + 28, dy + 136, typed, ink, crate::theme::CRITICAL_BG);
                canvas.draw_text(
                    dx + 28 + GuiCanvas::text_width(typed),
                    dy + 136,
                    "_",
                    crate::theme::CRITICAL,
                    crate::theme::CRITICAL_BG,
                );

                Self::draw_btn(canvas, dx + 20, dy + 196, 206, ilt("Hủy bỏ [Esc]"), true, false);
                Self::draw_btn(
                    canvas,
                    dx + 246,
                    dy + 196,
                    234,
                    ilt("Xác nhận Cài đặt [Enter]"),
                    typed == confirm_phrase(ConfirmKind::Install),
                    true,
                );
            }
            Mode::ConfirmWipe { target } => {
                let (dw, dh) = (560, 248);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                let (title, hint, required) = match target {
                    WipeTarget::Mbr => (
                        ilt("XÓA MBR / BỘ NẬP BIOS"),
                        ilt("Sector 0 (bảng phân vùng + bộ nạp BIOS) sẽ bị xóa. Dữ liệu phân vùng còn lại nhưng ổ sẽ không khởi động cho đến khi tạo bảng mới."),
                        confirm_phrase(ConfirmKind::MbrWipe),
                    ),
                    WipeTarget::Quick => (
                        ilt("XÓA NHANH (QUICK WIPE)"),
                        ilt("Xóa MBR và sector boot (sector đầu) của mỗi phân vùng. Dữ liệu cũ VẪN CÒN trong ổ, có thể khôi phục bằng công cụ chuyên dụng. Nhanh, không đợi hàng giờ."),
                        confirm_phrase(ConfirmKind::QuickWipe),
                    ),
                    WipeTarget::WholeDisk => (
                        ilt("XÓA TOÀN BỘ Ổ ĐĨA"),
                        ilt("MỌI sector trên ổ sẽ được ghi 0. DỮ LIỆU KHÔNG THỂ KHÔI PHỤC."),
                        confirm_phrase(ConfirmKind::WipeAll),
                    ),
                };
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::CRITICAL_DARK,
                    white,
                    white,
                    crate::theme::CRITICAL,
                    title,
                    false,
                );

                let mut line1 = Line::new();
                if let Some(disk) = self.current_disk() {
                    let _ = crate::tr_write!(
                        line1,
                        "Ổ đích: Ổ đĩa #{} - {} ({} MiB)",
                        disk.index(),
                        disk.model_text(),
                        disk.sectors() / SECTORS_PER_MIB as u64
                    );
                }
                canvas.draw_text_clipped(dx + 16, dy + 46, line1.text(), ink, white, dw - 32);

                let mut hint_lines = ["", "", ""];
                let hn = wrap_lines(hint, dw - 32, &mut hint_lines);
                for (i, hl) in hint_lines[..hn].iter().enumerate() {
                    canvas.draw_text_clipped(dx + 16, dy + 56 + i * 16, hl, muted, white, dw - 32);
                }

                canvas.draw_text(
                    dx + 16,
                    dy + 108,
                    ilt("Gõ chính xác cụm từ dưới đây để xác nhận:"),
                    crate::theme::CRITICAL_DARK,
                    white,
                );
                canvas.draw_text(dx + 16, dy + 126, required, crate::theme::CRITICAL, white);

                canvas.fill_round_rect(dx + 16, dy + 142, dw - 32, 36, crate::theme::RADIUS_CONTROL, crate::theme::CRITICAL_BG);
                canvas.stroke_round_rect(dx + 16, dy + 142, dw - 32, 36, crate::theme::RADIUS_CONTROL, crate::theme::CRITICAL);
                let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
                canvas.draw_text(dx + 28, dy + 152, typed, ink, crate::theme::CRITICAL_BG);
                canvas.draw_text(
                    dx + 28 + GuiCanvas::text_width(typed),
                    dy + 152,
                    "_",
                    crate::theme::CRITICAL,
                    crate::theme::CRITICAL_BG,
                );

                Self::draw_btn(canvas, dx + 20, dy + 196, 220, ilt("Hủy bỏ [Esc]"), true, false);
                Self::draw_btn(
                    canvas,
                    dx + 250,
                    dy + 196,
                    290,
                    ilt("Xác nhận xóa [Enter]"),
                    typed == required,
                    true,
                );
            }
            Mode::SelectLanguage => {
                let (dw, dh) = (560, 200);
                let (dx, dy) = (x + w.saturating_sub(dw) / 2, y + h.saturating_sub(dh) / 2);
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::ACCENT_STRONG,
                    white,
                    white,
                    crate::theme::ACCENT,
                    ilt("Chọn ngôn ngữ giao diện"),
                    false,
                );
                canvas.draw_text(
                    dx + 16,
                    dy + 56,
                    ilt("Chọn ngôn ngữ trước khi cài đặt Easy OS:"),
                    ink,
                    white,
                );
                let hover1 = self.hover_lang == Some(true);
                let hover2 = self.hover_lang == Some(false);
                // Nút của ngôn ngữ đang chọn (mũi tên trái/phải) vẽ kiểu nút chính;
                // nút đang rê chuột cũng nhấp nổi để xem trước.
                Self::draw_btn(
                    canvas,
                    dx + 20,
                    dy + 96,
                    250,
                    ilt("1. Tiếng Việt"),
                    true,
                    hover1 || self.lang_sel,
                );
                Self::draw_btn(
                    canvas,
                    dx + 290,
                    dy + 96,
                    250,
                    ilt("2. English"),
                    true,
                    hover2 || !self.lang_sel,
                );
                canvas.draw_text(
                    dx + 16,
                    dy + 140,
                    ilt("Mũi tên trái/phải để chọn, [Enter] tiếp tục, [Esc] dùng Tiếng Việt."),
                    muted,
                    white,
                );
            }
            Mode::Wiping { target, sector, total, .. } => {
                let (dw, dh) = (480, 190);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                let title = match target {
                    WipeTarget::Mbr => ilt("Đang xóa MBR / bộ nạp BIOS..."),
                    WipeTarget::Quick => ilt("Đang xóa nhanh..."),
                    WipeTarget::WholeDisk => ilt("Đang xóa toàn bộ ổ đĩa..."),
                };
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::CRITICAL_DARK,
                    white,
                    white,
                    crate::theme::CRITICAL,
                    title,
                    false,
                );
                let pct = if total == 0 { 0 } else { (sector * 100 / total) as usize };
                let label = match target {
                    WipeTarget::Mbr => ilt("Đang xóa sector 0 (MBR)..."),
                    WipeTarget::Quick => ilt("Đang xóa MBR và sector boot của các phân vùng..."),
                    WipeTarget::WholeDisk => ilt("Đang ghi 0 vào mọi sector..."),
                };
                canvas.draw_text(dx + 20, dy + 56, label, ink, white);
                canvas.fill_round_rect(dx + 20, dy + 94, dw - 40, 28, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_200);
                canvas.stroke_round_rect(dx + 20, dy + 94, dw - 40, 28, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_400);
                let fill_w = ((dw - 44) * pct) / 100;
                if fill_w > 0 {
                    canvas.fill_round_rect(dx + 22, dy + 96, fill_w, 24, 3, crate::theme::CRITICAL);
                }
                let mut pct_line = Line::new();
                let _ = crate::tr_write!(
                    pct_line,
                    "Tiến độ: {}%  ({} / {} sector)",
                    pct,
                    sector,
                    total
                );
                canvas.draw_text(dx + 20, dy + 136, pct_line.text(), muted, white);
            }
            Mode::Installing => {
                let (dw, dh) = (480, 190);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::ACCENT_STRONG,
                    white,
                    white,
                    crate::theme::ACCENT,
                    ilt("Đang cài đặt Easy OS..."),
                    false,
                );
                let (pct, label) = self
                    .job
                    .as_ref()
                    .map_or((0, ilt("Đang chuẩn bị...")), |j| (j.percent(), j.label()));
                canvas.draw_text(dx + 20, dy + 56, ilt(label), ink, white);
                canvas.fill_round_rect(dx + 20, dy + 94, dw - 40, 28, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_200);
                canvas.stroke_round_rect(dx + 20, dy + 94, dw - 40, 28, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_400);
                let fill_w = ((dw - 44) * pct) / 100;
                if fill_w > 0 {
                    canvas.fill_round_rect(dx + 22, dy + 96, fill_w, 24, 3, crate::theme::ACCENT_MID);
                }
                let mut pct_line = Line::new();
                let _ = crate::tr_write!(pct_line, "Tiến độ: {}%", pct);
                canvas.draw_text(dx + 20, dy + 136, pct_line.text(), muted, white);
            }
            Mode::Done => {
                let (dw, dh) = (480, 216);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::SUCCESS,
                    white,
                    white,
                    crate::theme::SUCCESS,
                    ilt("CÀI ĐẶT EASY OS THÀNH CÔNG!"),
                    false,
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 52,
                    ilt("Bộ nạp khởi động BIOS và các phân vùng FAT32 đã được"),
                    ink,
                    white,
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 76,
                    ilt("ghi và kiểm tra thành công trên ổ đĩa."),
                    ink,
                    white,
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 110,
                    ilt("Lưu ý: Tháo đĩa ISO trước khi khởi động từ ổ cứng."),
                    crate::theme::CAUTION_DEEP,
                    white,
                );
                Self::draw_btn(
                    canvas,
                    dx + 20,
                    dy + 158,
                    204,
                    ilt("Hoàn tất & Đóng [Esc]"),
                    true,
                    false,
                );
                Self::draw_btn(
                    canvas,
                    dx + 246,
                    dy + 158,
                    214,
                    ilt("Khởi động lại ngay [Enter]"),
                    true,
                    true,
                );
            }
        }

        // Menu chuột phải (vẽ sau cùng để nằm trên mọi overlay; chỉ có ở chế độ Browse).
        if let (Some((mx0, my0)), true) = (self.menu, matches!(self.mode, Mode::Browse)) {
            let mh = menu_height();
            canvas.fill_round_rect(mx0, my0, MENU_W, mh, crate::theme::RADIUS_CONTROL, crate::theme::WHITE);
            canvas.stroke_round_rect(mx0, my0, MENU_W, mh, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_400);
            let mut ry = my0 + MENU_PAD;
            for (i, action) in MENU_ACTIONS.iter().enumerate() {
                match action {
                    None => {
                        canvas.fill_rect(
                            mx0 + 8,
                            ry + MENU_SEP_H / 2,
                            MENU_W - 16,
                            1,
                            crate::theme::NEUTRAL_300,
                        );
                        ry += MENU_SEP_H;
                    }
                    Some(action) => {
                        let enabled = self.menu_enabled(*action);
                        let hovered = enabled && self.menu_hover == Some(i);
                        let (bg, fg) = if hovered {
                            (crate::theme::ACCENT_TINT, crate::theme::NEUTRAL_900)
                        } else if enabled {
                            (crate::theme::WHITE, crate::theme::NEUTRAL_900)
                        } else {
                            (crate::theme::WHITE, crate::theme::NEUTRAL_400)
                        };
                        if hovered {
                            canvas.fill_rect(mx0 + 4, ry, MENU_W - 8, MENU_ROW_H, bg);
                        }
                        canvas.draw_text(mx0 + 12, ry + 5, ilt(menu_label(*action)), fg, bg);
                        ry += MENU_ROW_H;
                    }
                }
            }
        }

        // Lớp phủ tiến độ quét (vẽ sau cùng, đè mọi nội dung): CHỈ hiện khi
        // đang quét — lúc này bảng chọn ngôn ngữ còn bị tắt; quét xong mới
        // chuyển sang SelectLanguage (xem poll_scan).
        if self.scanning {
            self.render_scan_status(canvas, x, y, w, h);
        }
    }

    /// Lớp phủ giữa cửa sổ khi quét nền từng đĩa (số liệu từ lõi quét dùng
    /// chung với Explorer). Installer KHÔNG có hộp thoại tổng kết: quét xong
    /// chuyển sang bảng chọn ngôn ngữ (xem poll_scan/open_singleton).
    fn render_scan_status(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let white = crate::theme::WHITE;
        if self.scanning {
            if let crate::drive_manager::ScanState::Scanning { disk, total, part_done, part_total } =
                crate::drive_manager::scan_state()
            {
                let bw = 460.min(w.saturating_sub(40));
                // Lớp phủ gọn đúng MỘT dòng chữ (cao 36px = font 16 + viền 10):
                // chỉ dòng tiến độ giữa thẻ, không tiêu đề, không dòng phụ.
                let bh = crate::text::FONT_HEIGHT + 20;
                let bx = x + (w.saturating_sub(bw)) / 2;
                let by = y + (h.saturating_sub(bh)) / 2;
                canvas.draw_flat_card(bx, by, bw, bh, white, crate::theme::ACCENT);
                let mut line = Line::new();
                let pct = if part_total > 0 { (part_done * 100) / part_total } else { 0 };
                // Dòng có số động dùng tr_write (bảng ngôn ngữ hệ thống —
                // installer đặt cùng ngôn ngữ khi chọn); ilt_write chỉ nhận
                // chuỗi tĩnh.
                let _ = crate::tr_write!(
                    line,
                    "Đang quét ổ {}/{}... {}% Vui lòng đợi!",
                    disk, total, pct
                );
                let tw = GuiCanvas::text_width(line.text());
                let ty = by + bh.saturating_sub(crate::text::FONT_HEIGHT) / 2;
                canvas.draw_text(
                    bx + (bw.saturating_sub(tw)) / 2,
                    ty,
                    line.text(),
                    crate::theme::NEUTRAL_900,
                    white,
                );
            }
        }
    }

    fn draw_btn(
        canvas: &mut GuiCanvas,
        x: usize,
        y: usize,
        w: usize,
        label: &str,
        enabled: bool,
        primary: bool,
    ) {
        let (bg, fg, border) = if !enabled {
            (crate::theme::NEUTRAL_200, crate::theme::NEUTRAL_400, crate::theme::NEUTRAL_300)
        } else if primary {
            (crate::theme::ACCENT, crate::theme::WHITE, crate::theme::ACCENT_STRONG)
        } else {
            (crate::theme::WHITE, crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_500)
        };
        canvas.fill_round_rect(x, y, w, 28, crate::theme::RADIUS_CONTROL, bg);
        canvas.stroke_round_rect(x, y, w, 28, crate::theme::RADIUS_CONTROL, border);
        canvas.draw_text_clipped(x + 8, y + 6, ilt(label), fg, bg, w.saturating_sub(16));
    }
}

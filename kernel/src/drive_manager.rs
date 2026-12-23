use crate::{
    ahci::DiskSource,
    block::BlockDevice,
    canvas::GuiCanvas,
    explorer::draw_button,
    fat32::Volume,
    partitions::{self, Code, Partition, CODE_LEN},
    ps2::{InputEvent, KeyEvent},
    usb_msd,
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
pub const DRIVE_CACHE_LEN: usize = 64;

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
    pub status: &'static str,
    /// Nhãn của các ổ trên trang hiện tại (song song với items).
    page_label_len: [u8; PAGE],
    page_label_bytes: [[u8; 32]; PAGE],
    labels: [Option<LabelSlot>; 32],
    label_scan: usize,
    /// Danh sách ổ đã quét (RAM): chỉ nạp lại khi quét lại có chủ đích.
    cached_drives: [Option<Drive>; DRIVE_CACHE_LEN],
    cached_count: usize,
    /// Thế hệ kết quả quét toàn cục mà cửa sổ đã nạp; `poll_scan` so sánh với
    /// `scan_generation()` để nhận biết phiên quét mới bắt đầu / hoàn tất.
    seen_gen: u64,
    /// Thế hệ mà cửa sổ đã bấm Xác nhận hộp thoại tổng kết quét.
    ack_gen: u64,
    /// Cửa sổ đã được xem hộp thoại tổng kết (hoặc mở khi quét đã xong từ
    /// trước): các phiên quét lại sau này chỉ làm mới danh sách, không popup
    /// chèn thêm — hộp thoại thuộc về luồng "mở app → quét → báo kết quả".
    summary_seen: bool,
    /// Ổ cần chọn khi phiên quét hiện hành xong (sau khi tạo phân vùng mới).
    pending_select: Option<(u8, u64)>,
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
static VOLUME_CACHE: Mutex<[(u8, u64, Option<(u64, u64, u8)>); 32]> =
    Mutex::new([(0, 0, None); 32]);

/// Kiểm tra xem phân vùng `p` có siêu khối mdadm (bất kỳ mức RAID) hay không.
/// Dùng để phân biệt EXT trần (ngoài md) vs EXT nằm bên trong phân vùng thành
/// viên md của Synology — khi md đã được phát hiện nhưng không tìm volume
/// (LVM thiếu/lỗi, quét mù 2048 MiB thất bại), ta KHÔNG nhận nhầm siêu khối
/// mdadm làm superblock EXT4.
fn md_superblock_detected(d: &mut DiskSource, p: Partition) -> bool {
    matches!(
        crate::mdadm::data_area(d, p),
        Ok(crate::mdadm::MdCheck::Ok(_)) | Ok(crate::mdadm::MdCheck::Unsupported { .. })
    )
}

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
    let slot = {
        let mut cache = VOLUME_CACHE.lock();
        // Cùng (đĩa, phân vùng) → cập nhật đúng slot của nó; chưa có thì chiếm
        // slot TRỐNG trước. Chỉ khi đầy hết mới thay bằng hash — trước đây luôn
        // hash nên hai phân vùng khác nhau va chạm slot, đè kết quả của nhau
        // → dò md/LVM/quét 2048 MiB lặp lại vô ích ở mỗi lần liệt kê ổ.
        match cache.iter().position(|e| (e.0, e.1) == key) {
            Some(i) => i,
            None => match cache.iter().position(|e| e.2.is_none()) {
                Some(i) => i,
                None => (key.0 as usize).wrapping_add(key.1 as usize) % 32,
            },
        }
    };
    VOLUME_CACHE.lock()[slot] = (key.0, key.1, resolved);
    resolved.map(|(start, sectors, kind)| Partition {
        start,
        sectors,
        kind,
    })
}

// ============================================================================
// QUÉT Ổ NỀN (progressive scan) — dùng chung cho mọi cửa sổ Explorer
// ============================================================================
/// Trạng thái quét toàn cục mà giao diện đọc để vẽ lớp phủ tiến độ / hộp thoại
/// tổng kết: "Đang quét ổ k/x... Vui lòng đợi!" rồi "Máy bạn có x ổ và y phân
/// vùng". `drives` là số ổ logic nhận diện được (FAT32/NTFS/Btrfs/EXT/HFS).
pub enum ScanState {
    /// Chưa có cửa sổ nào yêu cầu danh sách ổ.
    Idle,
    /// Đang quét đĩa vật lý thứ `disk` / tổng `total` (hiển thị 1-based).
    /// `part_done` / `part_total` = số phân vùng đã quét / tổng phân vùng trên đĩa hiện tại.
    Scanning { disk: usize, total: usize, part_done: usize, part_total: usize },
    /// Quét xong: `disks` ổ vật lý, `drives` ổ logic, `partitions` phân vùng.
    Done {
        disks: usize,
        drives: usize,
        partitions: usize,
    },
}

/// Lõi quét dùng chung: liệt kê đĩa vật lý một lần (nhanh), rồi quét TỪNG ĐĨA
/// (partitions::visit + dò FAT32/NTFS/md-LVM-Btrfs/EXT/HFS — hàng nghìn lần
/// đọc sector ngẫu nhiên) qua các lần `scan_step()` xen kẽ khung hình GUI.
/// Nhờ vậy cửa sổ mở lên NGAY với lớp phủ tiến độ thay vì đứng hình chục giây.
/// Kết quả dùng chung cho mọi cửa sổ; mã tự động được gán sau khi quét đủ mọi
/// đĩa (thuần RAM, cho kết quả như thuật toán quét đồng bộ cũ).
struct ScanCore {
    started: bool,
    done: bool,
    /// Tăng mỗi khi bắt đầu lại hoặc kết thúc một phiên quét; cửa sổ so sánh
    /// để nạp kết quả mới và hiện hộp thoại tổng kết đúng một lần.
    gen: u64,
    /// Bỏ qua lần scan_step đầu tiên sau khi bắt đầu: khung hình đầu tiên chỉ
    /// vẽ lớp phủ "Đang quét ổ 1/x" lên màn hình, đĩa đầu tiên quét ở khung sau.
    yield_one_frame: bool,
    devices: [Option<DiskSource>; 4],
    drives: [Option<Drive>; DRIVE_CACHE_LEN],
    count: usize,
    /// Tổng số phân vùng nhìn thấy trên mọi đĩa (mọi loại, gồm cả EFI/mở rộng).
    partitions_total: usize,
    /// Ổ chưa có mã (NTFS/Btrfs/EXT/HFS và FAT32 trống mã) — gán mã tự động
    /// sau khi quét xong hết các đĩa, theo đúng thứ tự quét.
    pending: [Option<(DiskSource, Partition)>; DRIVE_CACHE_LEN],
    pending_count: usize,
    /// Chỉ số devices của đĩa kế tiếp cần quét.
    next_disk: usize,
    /// Đĩa đang được quét hiện tại (1-based, 0 = chưa bắt đầu đĩa nào).
    current_disk: usize,
    disk_total: usize,
    epoch: u64,
    /// Tổng số phân vùng đã quét (toàn bộ các đĩa) — cho % mượt.
    part_done: usize,
    /// Tổng số phân vùng trên TẤT CẢ các đĩa — mẫu số cho % mượt.
    part_total: usize,
    /// Cache phân vùng của đĩa hiện tại để xử lý từng cái một (tránh quét tất cả trong 1 frame).
    current_disk_partitions: [Option<Partition>; 64],
    current_disk_part_count: usize,
    current_disk_part_index: usize,
    current_disk_src: Option<DiskSource>,
}

static SCAN: Mutex<ScanCore> = Mutex::new(ScanCore {
    started: false,
    done: false,
    gen: 0,
    yield_one_frame: false,
    devices: [None; 4],
    drives: [const { None }; DRIVE_CACHE_LEN],
    count: 0,
    partitions_total: 0,
    pending: [const { None }; DRIVE_CACHE_LEN],
    pending_count: 0,
    next_disk: 0,
    current_disk: 0,
    disk_total: 0,
    epoch: 0,
    part_done: 0,
    part_total: 0,
    current_disk_partitions: [const { None }; 64],
    current_disk_part_count: 0,
    current_disk_part_index: 0,
    current_disk_src: None,
});

fn start_locked(scan: &mut ScanCore, epoch: u64) {
    let mut devices = crate::ahci::scan_disks();
    for dev in devices.iter_mut().flatten() {
        let _ = partitions::recover_tail(dev);
    }

    // Pre-count total partitions across ALL disks for smooth overall progress %
    let mut total_parts = 0usize;
    for dev in &mut devices {
        if let Some(d) = dev {
            let _ = partitions::visit(d, |_, _| {
                total_parts = total_parts.saturating_add(1);
                Ok(())
            });
        }
    }

    scan.started = true;
    scan.done = false;
    scan.gen = scan.gen.wrapping_add(1);
    scan.yield_one_frame = true;
    scan.devices = devices;
    scan.drives = [const { None }; DRIVE_CACHE_LEN];
    scan.count = 0;
    scan.partitions_total = 0;
    scan.pending = [const { None }; DRIVE_CACHE_LEN];
    scan.pending_count = 0;
    scan.next_disk = 0;
    scan.current_disk = 0;
    scan.disk_total = scan.devices.iter().flatten().count();
    scan.epoch = epoch;
    scan.part_done = 0;
    scan.part_total = total_parts;
    scan.current_disk_partitions = [const { None }; 64];
    scan.current_disk_part_count = 0;
    scan.current_disk_part_index = 0;
    scan.current_disk_src = None;
    // Reset mdadm scan_volume log deduplication state for new scan session.
    crate::mdadm::scan_volume_log_reset();
    crate::serial_println!("[DRIVES] scan begin disks={} total_parts={}", scan.disk_total, total_parts);

    // Quet hot-plug xHCI de nhan USB cam sau khi boot, truoc khi dang ky USB MSD.
    // Su dung so buoc dong dap theo tong so port cac controller (toi thieu 32 lan de du qua het port).
    if let Some(xhci) = crate::xhci::xhci_mut() {
        use crate::usb::UsbController;
        let steps = xhci.total_ports().max(1);
        for _ in 0..steps {
            xhci.poll_hotplug();
        }
        xhci.log_connected_ports();
        // Dang ky the mang USB moi (ASIX AX88772 / CDC-ECM) khi quet o USB (runtime / hot-plug).
        crate::usb_net::poll_and_register(xhci);
    }

    // Dang ky cac thiet bi USB Mass Storage moi (o USB FAT32 duoc them vao danh sach pending).
    // Chay SAU khi scan.pending da duoc reset de trang bi khong bi xoa.
    usb_msd::poll_and_register();
    let mut usb_disk_count = 0usize;
    let mut usb_part_count = 0usize;
    for i in 0..usb_msd::disk_count() {
        let Some(disk_ref) = usb_msd::disk_at_mut(i) else { continue };
        if !disk_ref.is_initialized() { continue; }
        let mut disk = *disk_ref; // Copy ra gia tri (UsbMsdDisk la Copy)
        let mut usb_src = DiskSource::Usb(disk);
        // Collect partition truoc de tranh borrow conflict (visit muon &mut usb_src,
        // cung nhu process_one_partition cung muon &mut usb_src).
        let mut parts: [Option<(u64, u64, u8)>; 64] = [None; 64];
        let mut part_idx = 0usize;
        let mut found_part = false;
        let _ = partitions::visit(&mut usb_src, |_, p| {
            found_part = true;
            if part_idx < 64 {
                parts[part_idx] = Some((p.start, p.sectors, p.kind));
                part_idx += 1;
            }
            Ok(())
        });
        for part_opt in parts.iter_mut().flatten() {
            let (start, sectors, kind) = *part_opt;
            let p = Partition { start, sectors, kind };
            crate::log_info!(
                "[USB-MSD] part start={} sec={} kind={:#04x}",
                p.start,
                p.sectors,
                p.kind
            );
            process_one_partition(&mut usb_src, p, scan);
            usb_part_count = usb_part_count.saturating_add(1);
        }
        if !found_part {
            // Fallback superfloppy: mount toan bo o tu LBA 0
            let sectors = disk.sectors();
            if crate::fat32::Volume::mount(&mut disk, 0, sectors).is_ok() {
                let part = Partition {
                    start: 0,
                    sectors,
                    kind: 0x0c, // FAT32
                };
                push_pending(scan, usb_src, part);
                usb_part_count = usb_part_count.saturating_add(1);
            }
        }
        usb_disk_count = usb_disk_count.saturating_add(1);
    }
    crate::log_info!(
        "[USB-MSD] scan: usb_devs={} msd_disks={} init={} parts={}",
        crate::usb::device_count(),
        usb_msd::disk_count(),
        usb_disk_count,
        usb_part_count
    );
}

/// Đảm bảo có dữ liệu ổ dùng chung: chưa từng quét, quét xong nhưng epoch phân
/// vùng đã đổi (tạo/xóa/ghi bảng) hoặc đang quét mà epoch đổi → bắt đầu phiên
/// quét mới; đang quét hoặc đã xong đúng epoch thì giữ nguyên kết quả.
pub fn ensure_scan() {
    let mut scan = SCAN.lock();
    let epoch = partitions::drive_epoch();
    if scan.started && scan.epoch == epoch {
        return;
    }
    start_locked(&mut scan, epoch);
}

/// Quét lại có chủ đích (nút [S] Quét lại, sau khi tạo phân vùng): luôn bắt
/// đầu một phiên quét mới từ đĩa đầu tiên.
pub fn begin_rescan() {
    let mut scan = SCAN.lock();
    start_locked(&mut scan, partitions::drive_epoch());
}

pub fn scan_started() -> bool {
    SCAN.lock().started
}

pub fn scan_generation() -> u64 {
    SCAN.lock().gen
}

pub fn scan_epoch() -> u64 {
    SCAN.lock().epoch
}

pub fn scan_state() -> ScanState {
    let scan = SCAN.lock();
    if !scan.started {
        ScanState::Idle
    } else if !scan.done {
        // current_disk là đĩa đang được quét (1-based), 0 = chưa bắt đầu
        let disk = if scan.current_disk > 0 { scan.current_disk } else { 1 };
        ScanState::Scanning {
            disk: disk.max(1),
            total: scan.disk_total.max(1),
            part_done: scan.part_done,
            part_total: scan.part_total,
        }
    } else {
        ScanState::Done {
            disks: scan.disk_total,
            drives: scan.count,
            partitions: scan.partitions_total,
        }
    }
}

/// Chép danh sách ổ đã quét vào bộ đệm của người gọi; trả về số ổ đếm được
/// (có thể lớn hơn độ dài bộ đệm nếu vượt 64 — bộ đệm giữ 64 ổ đầu).
pub fn scan_drives_snapshot(dest: &mut [Option<Drive>; DRIVE_CACHE_LEN]) -> usize {
    let scan = SCAN.lock();
    dest.copy_from_slice(&scan.drives);
    scan.count
}

pub fn scan_devices_snapshot() -> [Option<DiskSource>; 4] {
    SCAN.lock().devices
}

/// Số slot đĩa đã quét xong (chỉ số `next_disk` trong `devices`) — Installer
/// dựng cache bảng phân vùng cho đúng các đĩa này, mỗi khung hình một đĩa.
pub fn scan_next_slot() -> usize {
    SCAN.lock().next_disk
}

/// Quét tiếp MỘT phân vùng (gọi xen kẽ khung hình GUI).
/// Trả true khi có bước tiến (một phân vùng quét xong hoặc phiên hoàn tất) — cần vẽ lại lớp phủ.
pub fn scan_step() -> bool {
    let mut guard = SCAN.lock();
    let scan = &mut *guard;
    if !scan.started || scan.done {
        return false;
    }
    if scan.yield_one_frame {
        // Nhường một khung: lớp phủ "Đang quét ổ 1/x" phải kịp hiển thị trước
        // khi bắt tay đọc đĩa đầu tiên (có thể mất hàng giây trên HDD).
        scan.yield_one_frame = false;
        return false;
    }

    // Nếu chưa có cache phân vùng cho đĩa hiện tại, load nó
    if scan.current_disk_part_count == 0 {
        // Tìm đĩa tiếp theo cần quét
        while scan.next_disk < scan.devices.len() && scan.devices[scan.next_disk].is_none() {
            scan.next_disk += 1;
        }
        if scan.next_disk >= scan.devices.len() {
            finish_scan(scan);
            return true;
        }
        let ordinal = scan.next_disk;
        let mut device = scan.devices[ordinal].unwrap();

        // Load all partitions of this disk into cache
        let mut part_count = 0usize;
        let src = device;
        let _ = partitions::visit(&mut device, |_, p| {
            if part_count < 64 {
                scan.current_disk_partitions[part_count] = Some(p);
                part_count += 1;
            }
            Ok(())
        });
        scan.current_disk_part_count = part_count;
        scan.current_disk_part_index = 0;
        scan.current_disk_src = Some(src);
        scan.current_disk = ordinal + 1; // 1-based disk number being scanned
        // part_total already set globally in start_locked; don't overwrite
        crate::serial_println!("[DRIVES] scanning disk {} (bus {}) parts={} (global {}/{})", ordinal + 1, src.index(), part_count, scan.part_done, scan.part_total);
    }

    // Process ONE partition from the cached list
    if scan.current_disk_part_index < scan.current_disk_part_count {
        if let Some(p) = scan.current_disk_partitions[scan.current_disk_part_index] {
            // Take the disk source temporarily to avoid borrow conflict
            if let Some(mut src) = scan.current_disk_src.take() {
                process_one_partition(&mut src, p, scan);
                scan.current_disk_src = Some(src);
            }
        }
        scan.current_disk_part_index += 1;
        scan.part_done = scan.part_done.saturating_add(1);
        return true;
    }

    // Current disk done, move to next
    scan.current_disk_part_count = 0;
    scan.current_disk_part_index = 0;
    scan.current_disk_partitions = [const { None }; 64];
    scan.current_disk_src = None;
    scan.next_disk += 1;

    // Check if all disks done
    while scan.next_disk < scan.devices.len() && scan.devices[scan.next_disk].is_none() {
        scan.next_disk += 1;
    }
    if scan.next_disk >= scan.devices.len() {
        finish_scan(scan);
        return true;
    }

    // Next disk will be loaded on next scan_step call
    true
}

/// Xử lý MỘT phân vùng đơn lẻ (được gọi từ scan_step cho từng partition).
fn process_one_partition(src: &mut DiskSource, p: Partition, scan: &mut ScanCore) {
    scan.partitions_total = scan.partitions_total.saturating_add(1);
    let outcome = || -> Result<()> {
        if matches!(p.kind, 0x0b | 0x0c) && Volume::mount(src, p.start, p.sectors).is_ok() {
            let code = partitions::read_code(src, p)?;
            if let Some(code) = code {
                push_final(
                    scan,
                    Drive {
                        disk: *src,
                        partition: p,
                        code,
                        fs: DriveFs::from_kind(p.kind),
                    },
                );
            } else {
                // Ổ FAT32 không mang mã Easy OS: gán tự động như ổ không mã.
                push_pending(scan, *src, p);
            }
        } else if p.kind == 0x07 && ntfs_signature(src, p.start) {
            // Ổ NTFS (cứu hộ) không mang mã Easy OS: nhận mã tự động ở bước cuối.
            push_pending(scan, *src, p);
        } else if let Some(lv) = md_lvm_btrfs(src, p) {
            // Giải chuỗi md/LVM TRƯỚC nhánh EXT: phân vùng bọc md của Synology
            // mang type 0xFD hoặc 0x83, và start_lba thật của volume nằm trong
            // vùng dữ liệu md (+12864 KiB v.v.) — nhận nhầm nhánh EXT sẽ mount
            // sai đầu volume. Trượt md (phân vùng EXT trần) thì kết quả None,
            // rơi xuống nhánh EXT bên dưới; lần dò đầu được cache nên không quét lại.
            push_pending(scan, *src, lv);
        } else if p.kind == 0x83
            && !md_superblock_detected(src, p)
            && ext_signature(src, p.start)
        {
            // Ổ EXT (Linux) KHÔNG bọc md: không mang mã Easy OS, chỉ đọc.
            // Phân vùng thành viên md của Synology (md_superblock_detected =
            // true) bị loại ở trên — tránh đọc nhầm siêu khối mdadm làm
            // superblock EXT4 trên đầu phân vùng md.
            push_pending(scan, *src, p);
        } else if p.kind == 0xaf && hfs_signature(src, p.start) {
            // Ổ HFS+ (Mac): không mang mã Easy OS, chỉ đọc.
            push_pending(scan, *src, p);
        }
        Ok(())
    }();
    if let Err(e) = outcome {
        crate::serial_println!(
            "[DRIVES] bỏ qua phân vùng {} đĩa {}: {}",
            p.start,
            src.index(),
            e
        );
    }
}

fn push_pending(scan: &mut ScanCore, disk: DiskSource, partition: Partition) {
    if scan.pending_count < scan.pending.len() {
        scan.pending[scan.pending_count] = Some((disk, partition));
        scan.pending_count += 1;
    }
}

fn push_final(scan: &mut ScanCore, drive: Drive) {
    if scan.count < scan.drives.len() {
        scan.drives[scan.count] = Some(drive);
    }
    scan.count += 1;
}

/// Kết thúc phiên quét: gán mã tự động cho các ổ chưa có mã theo thứ tự quét,
/// bỏ qua các mã tự động đã bị các ổ FAT32 chiếm — cùng kết quả với vòng lặp
/// `named()` cũ nhưng tính thuần RAM trên danh sách đã quét, không đọc lại đĩa.
fn finish_scan(scan: &mut ScanCore) {
    let mut taken = [None; DRIVE_CACHE_LEN];
    let mut taken_len = 0usize;
    for drive in scan.drives[..scan.count.min(scan.drives.len())].iter().flatten() {
        if let Some(n) = drive.code.automatic_ordinal() {
            if taken_len < taken.len() {
                taken[taken_len] = Some(n);
                taken_len += 1;
            }
        }
    }
    let mut ordinal = 0u64;
    for i in 0..scan.pending_count.min(scan.pending.len()) {
        let Some((disk, partition)) = scan.pending[i].take() else {
            continue;
        };
        while taken[..taken_len].iter().flatten().any(|&n| n == ordinal) {
            let Some(next) = ordinal.checked_add(1) else {
                break; // hết mã tự động (thực tế không xảy ra với <64 ổ)
            };
            ordinal = next;
        }
        let code = Code::automatic(ordinal);
        ordinal = ordinal.saturating_add(1);
        push_final(
            scan,
            Drive {
                disk,
                partition,
                code,
                fs: DriveFs::from_kind(partition.kind),
            },
        );
    }
    scan.pending = [const { None }; DRIVE_CACHE_LEN];
    scan.pending_count = 0;
    scan.done = true;
    scan.current_disk = 0; // Reset current disk when scan completes
    scan.gen = scan.gen.wrapping_add(1);
    // Log kết thúc phiên ở MỌI đường kết thúc (đĩa cuối quét xong ở nhánh đuôi
    // của scan_step hay máy không có đĩa nào ở nhánh đầu) — smoke test đợi
    // marker này để xác nhận hộp thoại tổng kết.
    crate::serial_println!(
        "[DRIVES] scan done disks={} drives={} parts={}",
        scan.disk_total,
        scan.count,
        scan.partitions_total
    );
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
impl DriveManager {
    pub fn find(&self, code: Code) -> Result<Drive> {
        let mut found = None;
        for drive in self.cached_drives[..self.cached_drives.len().min(self.cached_count)].iter().flatten() {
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
        self.cached_drives[..self.cached_drives.len().min(self.cached_count)]
            .iter()
            .flatten()
            .find(|d| d.disk.index() == disk_index && d.partition.start == start)
            .copied()
    }
    pub fn visit_all(&self, mut visit: impl FnMut(Drive) -> Result<()>) -> Result<()> {
        for drive in self.cached_drives[..self.cached_drives.len().min(self.cached_count)].iter().flatten() {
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
    /// Epoch phân vùng đổi (tạo/xóa/ghi bảng bởi cửa sổ khác) → bắt đầu phiên
    /// quét mới; kết quả và lớp phủ tiến độ được cập nhật qua `poll_scan`.
    pub fn sync_epoch(&mut self) {
        if scan_epoch() != partitions::drive_epoch() {
            ensure_scan();
        }
    }
    pub fn new(devices: [Option<DiskSource>; 4], height: usize) -> Self {
        // Không quét tại đây — cửa sổ phải hiện lên NGAY. Lõi quét dùng chung
        // chạy nền từng đĩa qua `poll_scan()`; `devices` do `sync_from_scan`
        // nạp từ lõi quét khi cửa sổ gọi begin/sync (xem EasyExplorer).
        let gen = scan_generation();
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
            status: "Nhấp đúp / Enter: Mở   N: Ổ mới   PgUp/PgDn: Trang   R: Phân vùng",
            page_label_len: [0; PAGE],
            page_label_bytes: [[0; 32]; PAGE],
            labels: [const { None }; 32],
            label_scan: 0,
            cached_drives: [const { None }; DRIVE_CACHE_LEN],
            cached_count: 0,
            seen_gen: gen,
            ack_gen: gen,
            // Mở cửa sổ khi quét đã xong từ trước: không hiện tổng kết nữa.
            summary_seen: matches!(scan_state(), ScanState::Done { .. }),
            pending_select: None,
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
    /// Nạp kết quả quét toàn cục hiện có vào cửa sổ (không chạy bước quét mới):
    /// dùng khi mở cửa sổ giữa/nếu quét đã xong — danh sách hiện ngay.
    pub fn sync_now(&mut self) {
        self.seen_gen = scan_generation();
        self.sync_from_scan();
    }
    /// Chép kết quả của phiên quét hiện hành vào bộ đệm của cửa sổ và dựng lại
    /// trang hiển thị (kèm nhãn ổ) — không chạm đĩa ngoài phần nhãn mới.
    fn sync_from_scan(&mut self) {
        self.devices = scan_devices_snapshot();
        self.cached_count = scan_drives_snapshot(&mut self.cached_drives);
        if let Err(e) = self.refresh() {
            self.status = e;
        }
    }
    /// Một bước quét nền mỗi lần gọi (quét thêm MỘT đĩa vật lý hoặc hoàn tất
    /// phiên) rồi đồng bộ kết quả vào cửa sổ; trả true khi cần vẽ lại.
    pub fn poll_scan(&mut self) -> bool {
        if !scan_started() {
            // Cửa sổ đầu tiên yêu cầu danh sách ổ: khởi động phiên quét (chỉ
            // liệt kê bus, nhanh) và chờ khung sau mới đọc đĩa để lớp phủ
            // "Đang quét ổ 1/x" kịp vẽ lên màn hình trước.
            ensure_scan();
            self.sync_now();
            return true;
        }
        let stepped = scan_step();
        let gen = scan_generation();
        if gen != self.seen_gen {
            self.seen_gen = gen;
            self.sync_from_scan();
            if let Some((disk_index, start)) = self.pending_select.take() {
                let limit = self.cached_drives.len().min(self.cached_count);
                let mut found = None;
                for (index, drive) in self.cached_drives[..limit].iter().enumerate() {
                    if let Some(drive) = drive {
                        if drive.disk.index() == disk_index && drive.partition.start == start {
                            found = Some(index);
                        }
                    }
                }
                if let Some(found) = found {
                    self.selected = found;
                    if found < self.page_start || found >= self.page_start + self.rows {
                        self.page_start = found.saturating_sub(self.rows.saturating_sub(1));
                    }
                    let _ = self.refresh();
                }
            }
            return true;
        }
        stepped
    }
    /// Hộp thoại tổng kết quét đang chờ cửa sổ này xác nhận: chỉ khi cửa sổ
    /// TỪNG chứng kiến một phiên quét chạy dở rồi hoàn tất (luồng "mở app →
    /// quét → báo kết quả"), và chỉ một lần — các phiên quét lại về sau chỉ
    /// làm mới danh sách.
    fn scan_summary_open(&self) -> bool {
        !self.summary_seen
            && matches!(scan_state(), ScanState::Done { .. })
            && scan_generation() != self.ack_gen
    }
    /// Đang quét hoặc chờ xác nhận tổng kết — chặn tương tác danh sách ổ.
    pub fn scan_busy(&self) -> bool {
        matches!(scan_state(), ScanState::Scanning { .. }) || self.scan_summary_open()
    }
    fn ack_scan_summary(&mut self) {
        self.ack_gen = scan_generation();
        self.summary_seen = true;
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
            for drive in self.cached_drives[..self.cached_drives.len().min(self.cached_count)].iter().flatten() {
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
        let mut duplicate = self.cached_drives[..self.cached_drives.len().min(self.cached_count)]
            .iter()
            .flatten()
            .any(|drive| drive.code == code);
        if duplicate {
            return Err("Mã ổ đĩa đã tồn tại. Hãy chọn mã khác.");
        }
        let mut disk = self.devices[dialog.device].unwrap();
        let p = partitions::create(&mut disk, size, code)?;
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
        // Quét lại có chủ đích qua nền (lớp phủ tiến độ): bảng phân vùng vừa
        // ghi, danh sách ổ đã đổi; ổ mới được chọn khi phiên quét hoàn tất.
        self.pending_select = Some((disk.index(), p.start));
        begin_rescan();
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
        // Đang quét nền: danh sách ổ chưa đủ — chờ đợi (Esc vẫn đóng cửa sổ).
        if matches!(scan_state(), ScanState::Scanning { .. }) {
            if matches!(event, InputEvent::Key(KeyEvent::Esc)) {
                return Action::Close;
            }
            return Action::None;
        }
        // Hộp thoại tổng kết quét: chỉ nhận Xác nhận (nút / Enter / Esc).
        if self.scan_summary_open() {
            match event {
                InputEvent::Key(KeyEvent::Enter | KeyEvent::Esc) => self.ack_scan_summary(),
                InputEvent::MouseLeftClick(mx, my) => {
                    let (dx, dy, dw) = Self::summary_rect(x, y, w, h);
                    if (dy + 126..dy + 150).contains(&my)
                        && (dx + dw.saturating_sub(150)..dx + dw.saturating_sub(20)).contains(&mx)
                    {
                        self.ack_scan_summary();
                    }
                }
                _ => {}
            }
            return Action::None;
        }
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
                // Quét lại có chủ đích qua nền: lớp phủ tiến độ hiện giữa cửa sổ.
                begin_rescan();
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
                        // Quét lại có chủ đích qua nền: lớp phủ tiến độ hiện giữa cửa sổ.
                        begin_rescan();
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
            draw_button(canvas, dx + dw - 150, dy + 238, 130, crate::i18n::tr("Hủy"));
        }
    }
    fn dialog_rect(x: usize, y: usize, w: usize, h: usize) -> (usize, usize, usize) {
        let width = 560.min(w.saturating_sub(12));
        (x + (w - width) / 2, y + h.saturating_sub(286) / 2, width)
    }

    /// Hộp thoại tổng kết quét: giữa cửa sổ (cửa sổ vốn nằm giữa màn hình).
    fn summary_rect(x: usize, y: usize, w: usize, h: usize) -> (usize, usize, usize) {
        const SUMMARY_H: usize = 170;
        let width = 460.min(w.saturating_sub(12));
        (x + (w - width) / 2, y + h.saturating_sub(SUMMARY_H) / 2, width)
    }

    /// Lớp phủ tiến độ quét / hộp thoại tổng kết vẽ giữa cửa sổ, trên mọi chế
    /// độ xem của Explorer (gọi cuối `render_window` để đè lên menu/hộp khác).
    pub fn render_scan_status(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let white = crate::theme::WHITE;
        let panel = crate::theme::FLYOUT_BG;
        match scan_state() {
            ScanState::Scanning { disk, total, part_done, part_total } => {
                let bw = 460.min(w.saturating_sub(40));
                // Lớp phủ gọn đúng MỘT dòng chữ (cao 36px = font 16 + viền 10):
                // chỉ dòng tiến độ giữa thẻ, không tiêu đề, không dòng phụ.
                let bh = crate::text::FONT_HEIGHT + 20;
                let bx = x + (w.saturating_sub(bw)) / 2;
                let by = y + (h.saturating_sub(bh)) / 2;
                canvas.draw_flat_card(bx, by, bw, bh, panel, crate::theme::NEUTRAL_600);
                let mut line = Text::new();
                let pct = if part_total > 0 {
                    (part_done * 100) / part_total
                } else {
                    0
                };
                let _ = crate::tr_write!(
                    line,
                    "Đang quét ổ {}/{}... {}% Vui lòng đợi!",
                    disk,
                    total,
                    pct
                );
                let tw = GuiCanvas::text_width(line.text());
                let ty = by + bh.saturating_sub(crate::text::FONT_HEIGHT) / 2;
                canvas.draw_text(bx + (bw.saturating_sub(tw)) / 2, ty, line.text(), white, panel);
            }
            ScanState::Done { disks, partitions, .. } if self.scan_summary_open() => {
                let (dx, dy, dw) = Self::summary_rect(x, y, w, h);
                let dh = 170;
                canvas.draw_dialog_card(
                    dx,
                    dy,
                    dw,
                    dh,
                    crate::theme::FLYOUT_DEEP,
                    white,
                    panel,
                    crate::theme::NEUTRAL_600,
                    crate::i18n::tr("Quét ổ đĩa hoàn tất"),
                    false,
                );
                let mut line = Text::new();
                let _ = crate::tr_write!(
                    line,
                    "Máy bạn có {} ổ và {} phân vùng",
                    disks,
                    partitions
                );
                canvas.draw_text(dx + 20, dy + 62, line.text(), white, panel);
                draw_button(canvas, dx + dw.saturating_sub(150), dy + 126, 130, crate::i18n::tr("Xác nhận"));
            }
            _ => {}
        }
    }
}

//! Interactive Windows Setup-style disk & partition manager GUI for Easy OS.
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

use crate::ahci::DiskSource;
use crate::block::BlockDevice;
use crate::canvas::GuiCanvas;
use crate::install_disk::{
    Job, PartitionPlan, Phase, RowKind, DEFAULT_BOOT_SECTORS, MAX_ROWS, MIN_FAT32_MIB,
    SECTORS_PER_MIB,
};
use crate::log::{log_error, log_info};
use crate::power::Action;
use crate::ps2::KeyEvent;
use crate::serial_println;

static INSTALLER_IMAGE: Mutex<Option<&'static [u8]>> = Mutex::new(None);
static SETUP_COMPLETED_HIDDEN: AtomicBool = AtomicBool::new(false);
static mut SETUP_SINGLETON: DiskSetup = DiskSetup::empty();

pub fn open_singleton() {
    unsafe {
        let setup = &mut *core::ptr::addr_of_mut!(SETUP_SINGLETON);
        setup.selected_disk = 0;
        setup.selected_row = 0;
        setup.mode = Mode::Browse;
        setup.backup_plan = None;
        setup.input_len = 0;
        setup.job = None;
        setup.rescan_disks();
        let disk_count = setup.disks.iter().flatten().count();
        serial_println!("[SETUP] opened disks={}", disk_count);
        log_info("Easy OS Setup opened");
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
            serial_println!("[SETUP] payload ready bytes={}", bytes.len());
            log_info("Setup payload ESSETUP1 san sang trong ramdisk");
        }
        None => {
            serial_println!("[SETUP] no payload (disk boot) - setup hidden");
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

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Browse,
    CreateSize {
        start: u32,
        sectors: u32,
        max_mib: u32,
        replace_on_type: bool,
    },
    ConfirmErase {
        target_part: usize,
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

pub struct DiskSetup {
    disks: [Option<DiskSource>; 4],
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
}

impl DiskSetup {
    pub const fn empty() -> Self {
        Self {
            disks: [None; 4],
            selected_disk: 0,
            plan: PartitionPlan::empty(),
            plan_error: None,
            selected_row: 0,
            mode: Mode::Browse,
            backup_plan: None,
            input: [0; 16],
            input_len: 0,
            status: "Chon phan vung hoac Vung trong de Tao moi [N], Xoa [D], Format [F], Cai dat [Enter].",
            job: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.mode, Mode::Installing)
    }

    fn current_disk(&self) -> Option<DiskSource> {
        self.disks.get(self.selected_disk).and_then(|&d| d)
    }

    fn rescan_disks(&mut self) {
        self.disks = crate::ahci::scan_disks();
        if self.disks[self.selected_disk].is_none() {
            if let Some(first) = self.disks.iter().position(Option::is_some) {
                self.selected_disk = first;
            }
        }
        self.reload_selected_disk();
    }

    fn reload_selected_disk(&mut self) {
        self.backup_plan = None;
        self.mode = Mode::Browse;
        let Some(mut disk) = self.current_disk() else {
            self.plan = PartitionPlan::empty();
            self.plan_error = Some("Khong tim thay o IDE/SATA duoc ho tro.");
            self.selected_row = 0;
            self.status = "Khong phat hien o cung IDE/SATA. Nhan [S] de quet lai.";
            return;
        };
        let img_len = installer_image().map(|b| b.len());
        match PartitionPlan::read_from_disk(&mut disk, img_len) {
            Ok(plan) => {
                self.plan = plan;
                self.plan_error = None;
                let mut rows = [RowKind::BootReserved {
                    installed: false,
                    sectors: DEFAULT_BOOT_SECTORS,
                }; MAX_ROWS];
                let count = self.plan.rows(&mut rows);
                self.selected_row = if count > 1 { 1 } else { 0 };
                self.status = "San sang. Moi thay doi chi luu nhap cho den khi xac nhan XOA BO.";
                serial_println!(
                    "[SETUP] disk={} model={} sectors={} parts={} boot_installed={}",
                    disk.index(),
                    disk.model_text(),
                    disk.sectors(),
                    self.plan.count,
                    self.plan.boot_installed
                );
            }
            Err(err) => {
                self.plan = PartitionPlan::empty();
                self.plan_error = Some(err);
                self.selected_row = 0;
                self.status = err;
            }
        }
    }

    fn cycle_disk(&mut self, forward: bool) {
        if self.is_busy() {
            return;
        }
        for step in 1..=4 {
            let idx = if forward {
                (self.selected_disk + step) % 4
            } else {
                (self.selected_disk + 4 - step) % 4
            };
            if self.disks[idx].is_some() {
                if idx != self.selected_disk {
                    self.selected_disk = idx;
                    self.reload_selected_disk();
                }
                return;
            }
        }
    }

    fn visible_rows(h: usize) -> usize {
        (h.saturating_sub(240 + 34) / 28).max(1)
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
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Unallocated { start, sectors } = rows[self.selected_row] else {
            self.status = "Hay chon dong 'Vung trong (Unallocated)' de tao phan vung moi.";
            return;
        };
        let max_mib = self.plan.max_new_mib(start, sectors);
        if max_mib < MIN_FAT32_MIB {
            self.status = "Vung trong nho hon 36 MiB hoac da dat toi da 32 phan vung.";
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
        self.status = "Nhap dung luong MiB va nhan Enter de tao phan vung FAT32.";
    }

    fn confirm_create_dialog(&mut self) {
        let Mode::CreateSize { start, sectors, .. } = self.mode else {
            return;
        };
        let text = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
        let Ok(size_mib) = text.trim().parse::<u32>() else {
            self.status = "Dung luong nhap vao khong hop le.";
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
                serial_println!(
                    "[SETUP] created part={} start={} sectors={} mib={}",
                    part_idx,
                    p.start,
                    p.sectors,
                    p.size_mib()
                );
                self.status = "Da tao phan vung FAT32 moi (chua ghi xuong o cho den khi Cai dat).";
            }
            Err(err) => {
                self.status = err;
            }
        }
    }

    fn delete_selected(&mut self) {
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Partition { index } = rows[self.selected_row] else {
            self.status = "Chi co the Xoa mot phan vung dang chon.";
            return;
        };
        let deleted_lba = self.plan.partitions[index].start;
        match self.plan.delete_partition(index) {
            Ok(()) => {
                serial_println!("[SETUP] deleted part={}", index);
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
                self.status = "Da xoa phan vung thanh Vung trong (chua ghi xuong o).";
            }
            Err(err) => self.status = err,
        }
    }

    fn format_selected(&mut self) {
        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let len = self.fill_rows(&mut rows);
        if self.selected_row >= len {
            return;
        }
        let RowKind::Partition { index } = rows[self.selected_row] else {
            self.status = "Hay chon mot phan vung de danh dau Dinh dang FAT32.";
            return;
        };
        match self.plan.format_partition(index) {
            Ok(()) => {
                serial_println!("[SETUP] format_marked part={}", index);
                self.status = "Da danh dau dinh dang nhanh FAT32 cho phan vung.";
            }
            Err(err) => self.status = err,
        }
    }

    fn begin_confirm_install(&mut self) {
        if installer_image().is_none() {
            self.status = "He thong dang chay tu o cung. Hay boot tu ISO de cai dat.";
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
        self.backup_plan = Some(self.plan);
        match self.plan.prepare_install(selected) {
            Ok(target_part) => {
                if let Err(err) = self.plan.validate_for_commit() {
                    if let Some(prev) = self.backup_plan.take() {
                        self.plan = prev;
                    }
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
                self.input.fill(0);
                self.input_len = 0;
                self.mode = Mode::ConfirmErase { target_part };
                self.status = "Kiem tra ky thong tin va go XOA BO de bat dau ghi xuong o dia.";
                if let Some(disk) = self.current_disk() {
                    serial_println!(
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

    fn cancel_confirm(&mut self) {
        if let Some(prev) = self.backup_plan.take() {
            self.plan = prev;
            self.clamp_selection();
        }
        self.mode = Mode::Browse;
        self.input_len = 0;
        self.status = "Da huy xac nhan. Khong co byte nao bi ghi xuong o dia.";
        serial_println!("[SETUP] canceled");
    }

    fn start_install_job(&mut self) {
        let Mode::ConfirmErase { target_part } = self.mode else {
            return;
        };
        let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
        if typed != "XOA BO" {
            self.status = "Ban phai go dung cum tu XOA BO de xac nhan.";
            return;
        }
        let Some(image) = installer_image() else {
            self.status = "Khong tim thay payload cai dat ESSETUP1.";
            return;
        };
        let Some(disk) = self.current_disk() else {
            self.status = "O dia da ngat ket noi.";
            return;
        };
        match Job::new(image, self.plan, target_part) {
            Ok(job) => {
                serial_println!(
                    "[SETUP] install started disk={} target_part={} parts={}",
                    disk.index(),
                    target_part,
                    self.plan.count
                );
                log_info("Bat dau cai dat Easy OS xuong o dia");
                self.backup_plan = None;
                self.job = Some(job);
                self.mode = Mode::Installing;
                self.status = "Dang cai dat Easy OS... Vui long khong tat may.";
            }
            Err(err) => {
                self.status = err;
            }
        }
    }

    pub fn poll(&mut self) -> bool {
        if self.mode != Mode::Installing {
            return false;
        }
        let Some(mut disk) = self.current_disk() else {
            self.job = None;
            self.mode = Mode::Browse;
            self.status = "Loi: Khong truy cap duoc o dia dich.";
            log_error("Setup I/O lost target disk");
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
                    self.status = "Cai dat thanh cong! Hay thao dia ISO va khoi dong lai.";
                    serial_println!(
                        "[SETUP] install complete disk={} target_part={} parts={}",
                        disk.index(),
                        target_part,
                        self.plan.count
                    );
                    log_info("Cai dat Easy OS va FAT32 hoan tat");
                }
                true
            }
            Err(err) => {
                serial_println!("[SETUP] install error: {}", err);
                log_error(err);
                self.job = None;
                self.mode = Mode::Browse;
                self.status = err;
                true
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, h: usize) -> SetupOutcome {
        match self.mode {
            Mode::Installing => SetupOutcome::Continue,
            Mode::Done => match key {
                KeyEvent::Enter => {
                    SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                    SetupOutcome::Power(Action::Restart)
                }
                KeyEvent::Esc => {
                    SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                    serial_println!("[SETUP] removed after install");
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
                        self.status = "Da huy tao phan vung moi.";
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
            Mode::Browse => {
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
        let (rx, ry) = (mx - x, my - y);

        match self.mode {
            Mode::Installing => return SetupOutcome::Continue,
            Mode::Done => {
                let (dx, dy) = ((w.saturating_sub(480)) / 2, (h.saturating_sub(216)) / 2);
                if (dy + 158..dy + 190).contains(&ry) {
                    if (dx + 20..dx + 224).contains(&rx) {
                        SETUP_COMPLETED_HIDDEN.store(true, Ordering::Relaxed);
                        serial_println!("[SETUP] removed after install");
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
                        self.status = "Da huy tao phan vung moi.";
                    } else if (dx + 220..dx + 420).contains(&rx) {
                        self.confirm_create_dialog();
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::ConfirmErase { .. } => {
                let (dx, dy) = ((w.saturating_sub(500)) / 2, (h.saturating_sub(248)) / 2);
                if (dy + 196..dy + 228).contains(&ry) {
                    if (dx + 20..dx + 226).contains(&rx) {
                        self.cancel_confirm();
                    } else if (dx + 246..dx + 480).contains(&rx) {
                        self.start_install_job();
                    }
                }
                return SetupOutcome::Continue;
            }
            Mode::Browse => {}
        }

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

        // Partition table rows
        let table_top = 182;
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

        // Action toolbar buttons at y + h - 78 .. y + h - 50
        let btn_top = h.saturating_sub(78);
        if (btn_top..btn_top + 28).contains(&ry) {
            if (14..136).contains(&rx) {
                self.open_create_dialog();
            } else if (144..242).contains(&rx) {
                self.delete_selected();
            } else if (250..374).contains(&rx) {
                self.format_selected();
            } else if (382..498).contains(&rx) {
                self.reload_selected_disk();
            } else if (w.saturating_sub(226)..w.saturating_sub(14)).contains(&rx) {
                self.begin_confirm_install();
            }
        }

        SetupOutcome::Continue
    }

    pub fn render(&self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let bg = (0xF1, 0xF5, 0xF9);
        let white = (0xFF, 0xFF, 0xFF);
        let ink = (0x0F, 0x17, 0x2A);
        let muted = (0x47, 0x55, 0x69);

        canvas.fill_rect(x, y, w, h, bg);
        canvas.draw_border(x, y, w, h, (0x1D, 0x4E, 0xD8));

        // Top disk bar
        canvas.fill_rect(x + 2, y + 34, w - 4, 66, (0xE2, 0xE8, 0xF0));
        Self::draw_btn(canvas, x + 14, y + 42, 82, "< O truoc", true, false);
        Self::draw_btn(canvas, x + 102, y + 42, 82, "O tiep >", true, false);
        Self::draw_btn(canvas, x + 192, y + 42, 116, "Quet lai [S]", true, false);

        let has_iso = installer_image().is_some();
        let (badge_bg, badge_txt) = if has_iso {
            ((0x05, 0x96, 0x69), "ISO CAI DAT: SAN SANG")
        } else {
            ((0x47, 0x55, 0x69), "CHE DO XEM (BOOT O CUNG)")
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
                _ => "SATA/AHCI",
            };
            let ahci_tag = match disk {
                DiskSource::Ahci(_) => " [SATA]",
                _ => "",
            };
            let _ = write!(
                line,
                "Disk #{} ({}){} | {} | SN: {} | {} MiB",
                disk.index(),
                channel,
                ahci_tag,
                disk.model_text(),
                disk.serial_text(),
                mib
            );
        } else {
            let _ = write!(
                line,
                "Chua phat hien o cung IDE/SATA (chi ho tro ATA PIO LBA28 va SATA/AHCI)."
            );
        }
        canvas.draw_text(x + 14, y + 73, line.text(), ink, (0xE2, 0xE8, 0xF0));

        // Visual Disk Map Bar (Windows Disk Management style)
        let bar_x = x + 14;
        let bar_y = y + 108;
        let bar_w = w.saturating_sub(28);
        let bar_h = 32;
        canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, (0xCB, 0xD5, 0xE1));
        canvas.draw_border(bar_x, bar_y, bar_w, bar_h, (0x64, 0x74, 0x8B));

        let mut rows = [RowKind::BootReserved {
            installed: false,
            sectors: DEFAULT_BOOT_SECTORS,
        }; MAX_ROWS];
        let row_count = self.fill_rows(&mut rows);
        let max_vis = Self::visible_rows(h);
        if row_count > max_vis {
            let mut pg = Line::new();
            let _ = write!(
                pg,
                "Trang {}/{} [PgUp/PgDn]",
                self.selected_row / max_vis + 1,
                row_count.div_ceil(max_vis)
            );
            let pw = GuiCanvas::text_width(pg.text());
            if w > pw + 32 {
                canvas.draw_text(x + w - 14 - pw, y + 73, pg.text(), muted, (0xE2, 0xE8, 0xF0));
            }
        }
        if row_count > 0 && self.plan.disk_sectors > 0 {
            let mut cur_px = bar_x + 1;
            let usable_px = bar_w.saturating_sub(2);
            let min_seg = (usable_px / (row_count * 2).max(1)).clamp(4, 24) as u64;
            for i in 0..row_count {
                let row_sectors = match rows[i] {
                    RowKind::BootReserved { sectors, .. } => sectors,
                    RowKind::Partition { index } => self.plan.partitions[index].sectors,
                    RowKind::Unallocated { sectors, .. } => sectors,
                };
                let seg_w = if i + 1 == row_count {
                    (bar_x + 1 + usable_px).saturating_sub(cur_px)
                } else {
                    ((row_sectors as u64 * usable_px as u64) / self.plan.disk_sectors as u64)
                        .max(min_seg)
                        .min((bar_x + 1 + usable_px).saturating_sub(cur_px) as u64)
                        as usize
                };
                if seg_w == 0 {
                    continue;
                }
                let (seg_color, short_lbl) = match rows[i] {
                    RowKind::BootReserved { .. } => ((0x1E, 0x3A, 0x8A), "Boot"),
                    RowKind::Partition { index } => {
                        let p = &self.plan.partitions[index];
                        if p.start < self.plan.boot_sectors {
                            ((0xDC, 0x26, 0x26), "Xung dot")
                        } else if p.needs_format {
                            ((0x02, 0x84, 0xC7), "FAT32*")
                        } else if p.existing_fat32 {
                            ((0x0D, 0x94, 0x88), "FAT32")
                        } else {
                            ((0xD9, 0x77, 0x06), "Khac")
                        }
                    }
                    RowKind::Unallocated { .. } => ((0x64, 0x74, 0x8B), "Trong"),
                };
                canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, seg_color);
                if i == self.selected_row {
                    canvas.draw_border(cur_px, bar_y + 1, seg_w, bar_h - 2, (0xFD, 0xE0, 0x47));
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
        let tbl_x = x + 14;
        let tbl_y = y + 150;
        let tbl_w = w.saturating_sub(28);
        let tbl_h = h.saturating_sub(240);
        canvas.fill_rect(tbl_x, tbl_y, tbl_w, tbl_h, white);
        canvas.draw_border(tbl_x, tbl_y, tbl_w, tbl_h, (0x94, 0xA3, 0xB8));
        canvas.fill_rect(tbl_x + 1, tbl_y + 1, tbl_w - 2, 28, (0xE2, 0xE8, 0xF0));
        canvas.draw_text(
            tbl_x + 12,
            tbl_y + 6,
            "Ban muon cai Easy OS vao dau? (Ten phan vung)",
            ink,
            (0xE2, 0xE8, 0xF0),
        );
        canvas.draw_text(
            tbl_x + tbl_w - 330,
            tbl_y + 6,
            "Dinh dang",
            ink,
            (0xE2, 0xE8, 0xF0),
        );
        canvas.draw_text(
            tbl_x + tbl_w - 226,
            tbl_y + 6,
            "Dung luong",
            ink,
            (0xE2, 0xE8, 0xF0),
        );
        canvas.draw_text(
            tbl_x + tbl_w - 122,
            tbl_y + 6,
            "Trang thai",
            ink,
            (0xE2, 0xE8, 0xF0),
        );

        if let Some(err) = self.plan_error {
            canvas.draw_text(tbl_x + 16, tbl_y + 44, err, (0xB9, 0x1C, 0x1C), white);
        } else {
            let start = Self::page_start(self.selected_row, max_vis);
            for i in start..row_count.min(start + max_vis) {
                let ry = tbl_y + 32 + (i - start) * 28;
                let selected = i == self.selected_row;
                let (row_bg, fg, sub_fg) = if selected {
                    ((0x25, 0x63, 0xEB), white, (0xE0, 0xF2, 0xFE))
                } else if i % 2 == 0 {
                    ((0xF8, 0xFA, 0xFC), ink, muted)
                } else {
                    (white, ink, muted)
                };
                canvas.fill_rect(tbl_x + 2, ry, tbl_w - 4, 26, row_bg);

                match rows[i] {
                    RowKind::BootReserved { installed, sectors } => {
                        canvas.draw_text(
                            tbl_x + 12,
                            ry + 5,
                            "Vung Khoi Dong BIOS (He thong)",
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
                            if installed { "Da co Boot" } else { "Danh rieng" },
                            sub_fg,
                            row_bg,
                        );
                    }
                    RowKind::Partition { index } => {
                        let p = &self.plan.partitions[index];
                        let lbl = p.label_text();
                        line.len = 0;
                        if lbl.is_empty() {
                            let _ = write!(line, "Phan vung {}", index + 1);
                        } else {
                            let _ = write!(line, "Phan vung {} [{}]", index + 1, lbl);
                        }
                        canvas.draw_text(tbl_x + 12, ry + 5, line.text(), fg, row_bg);

                        line.len = 0;
                        if p.is_fat32_type() || p.existing_fat32 || p.needs_format {
                            let _ = write!(line, "FAT32");
                        } else {
                            let _ = write!(line, "0x{:02X}", p.part_type);
                        }
                        canvas.draw_text(tbl_x + tbl_w - 330, ry + 5, line.text(), sub_fg, row_bg);

                        line.len = 0;
                        let _ = write!(line, "{} MiB", p.size_mib());
                        canvas.draw_text(tbl_x + tbl_w - 226, ry + 5, line.text(), fg, row_bg);

                        let st = if p.start < self.plan.boot_sectors {
                            "Can Xoa [D]"
                        } else if p.needs_format {
                            "Se Format"
                        } else if p.existing_fat32 {
                            "Giu du lieu"
                        } else {
                            "Chua Format"
                        };
                        canvas.draw_text(tbl_x + tbl_w - 122, ry + 5, st, sub_fg, row_bg);
                    }
                    RowKind::Unallocated { sectors, .. } => {
                        canvas.draw_text(
                            tbl_x + 12,
                            ry + 5,
                            "Vung trong chua phan bo (Unallocated)",
                            fg,
                            row_bg,
                        );
                        canvas.draw_text(tbl_x + tbl_w - 330, ry + 5, "Trong", sub_fg, row_bg);
                        line.len = 0;
                        let _ = write!(line, "{} MiB", sectors / SECTORS_PER_MIB);
                        canvas.draw_text(tbl_x + tbl_w - 226, ry + 5, line.text(), fg, row_bg);
                        canvas.draw_text(tbl_x + tbl_w - 122, ry + 5, "San sang", sub_fg, row_bg);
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
        let can_del = matches!(sel, Some(RowKind::Partition { .. }));
        let can_fmt = matches!(
            sel,
            Some(RowKind::Partition { index }) if self.plan.partitions[index].start >= self.plan.boot_sectors
        );
        let can_install = has_iso
            && !self.plan.has_boot_conflict()
            && (can_new || can_fmt);

        let btn_y = y + h.saturating_sub(78);
        Self::draw_btn(canvas, x + 14, btn_y, 122, "+ Tao moi [N]", can_new, false);
        Self::draw_btn(canvas, x + 144, btn_y, 98, "Xoa [D]", can_del, false);
        Self::draw_btn(canvas, x + 250, btn_y, 124, "Format [F]", can_fmt, false);
        Self::draw_btn(
            canvas,
            x + 382,
            btn_y,
            116,
            "Hoan tac [R]",
            self.current_disk().is_some(),
            false,
        );
        Self::draw_btn(
            canvas,
            x + w.saturating_sub(226),
            btn_y,
            212,
            "Cai dat Easy OS [Enter]",
            can_install,
            true,
        );

        // Status bar
        let status_y = y + h.saturating_sub(36);
        canvas.fill_rect(x + 2, status_y, w - 4, 34, (0xE2, 0xE8, 0xF0));
        canvas.draw_text(x + 14, status_y + 9, self.status, ink, (0xE2, 0xE8, 0xF0));

        // Modal overlays
        match self.mode {
            Mode::Browse => {}
            Mode::CreateSize { max_mib, .. } => {
                let (dw, dh) = (440, 186);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.fill_rect(dx + 6, dy + 6, dw, dh, (0x0F, 0x17, 0x2A));
                canvas.fill_rect(dx, dy, dw, dh, white);
                canvas.draw_border(dx, dy, dw, dh, (0x25, 0x63, 0xEB));
                canvas.fill_rect(dx + 1, dy + 1, dw - 2, 32, (0x1D, 0x4E, 0xD8));
                canvas.draw_text(
                    dx + 14,
                    dy + 8,
                    "Tao phan vung FAT32 moi",
                    white,
                    (0x1D, 0x4E, 0xD8),
                );
                let mut hint = Line::new();
                let _ = write!(
                    hint,
                    "Dung luong (MiB) - Toi thieu {} MiB, Toi da {} MiB:",
                    MIN_FAT32_MIB, max_mib
                );
                canvas.draw_text(dx + 16, dy + 48, hint.text(), ink, white);
                canvas.fill_rect(dx + 16, dy + 78, dw - 32, 34, (0xF8, 0xFA, 0xFC));
                canvas.draw_border(dx + 16, dy + 78, dw - 32, 34, (0x25, 0x63, 0xEB));
                let val = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
                canvas.draw_text(dx + 26, dy + 87, val, ink, (0xF8, 0xFA, 0xFC));
                canvas.draw_text(
                    dx + 26 + GuiCanvas::text_width(val),
                    dy + 87,
                    "_ MiB",
                    (0x25, 0x63, 0xEB),
                    (0xF8, 0xFA, 0xFC),
                );
                Self::draw_btn(canvas, dx + 20, dy + 136, 180, "Huy [Esc]", true, false);
                Self::draw_btn(canvas, dx + 220, dy + 136, 200, "Ap dung [Enter]", true, true);
            }
            Mode::ConfirmErase { target_part } => {
                let (dw, dh) = (500, 248);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.fill_rect(dx + 6, dy + 6, dw, dh, (0x0F, 0x17, 0x2A));
                canvas.fill_rect(dx, dy, dw, dh, white);
                canvas.draw_border(dx, dy, dw, dh, (0xDC, 0x26, 0x26));
                canvas.fill_rect(dx + 1, dy + 1, dw - 2, 32, (0xB9, 0x1C, 0x1C));
                canvas.draw_text(
                    dx + 14,
                    dy + 8,
                    "XAC NHAN GHI VA DINH DANG FAT32",
                    white,
                    (0xB9, 0x1C, 0x1C),
                );

                let mut line1 = Line::new();
                if let Some(disk) = self.current_disk() {
                    let _ = write!(
                        line1,
                        "O dich: Disk #{} - {} ({} MiB)",
                        disk.index(),
                        disk.model_text(),
                        disk.sectors() / SECTORS_PER_MIB as u64
                    );
                }
                canvas.draw_text(dx + 16, dy + 46, line1.text(), ink, white);

                let fmt_count = self.plan.partitions[..self.plan.count]
                    .iter()
                    .filter(|p| p.needs_format)
                    .count();
                let keep_count = self.plan.count.saturating_sub(fmt_count);
                let mut line2 = Line::new();
                let _ = write!(
                    line2,
                    "Cai vao Phan vung {} ({} MiB) | Format: {} PV | Giu nguyen: {} PV",
                    target_part + 1,
                    self.plan.partitions[target_part].size_mib(),
                    fmt_count,
                    keep_count
                );
                canvas.draw_text(dx + 16, dy + 72, line2.text(), muted, white);
                canvas.draw_text(
                    dx + 16,
                    dy + 98,
                    "Go chinh xac cum tu XOA BO de xac nhan ghi xuong o dia:",
                    (0xB9, 0x1C, 0x1C),
                    white,
                );

                canvas.fill_rect(dx + 16, dy + 126, dw - 32, 36, (0xFE, 0xF2, 0xF2));
                canvas.draw_border(dx + 16, dy + 126, dw - 32, 36, (0xDC, 0x26, 0x26));
                let typed = core::str::from_utf8(&self.input[..self.input_len]).unwrap_or("");
                canvas.draw_text(dx + 28, dy + 136, typed, ink, (0xFE, 0xF2, 0xF2));
                canvas.draw_text(
                    dx + 28 + GuiCanvas::text_width(typed),
                    dy + 136,
                    "_",
                    (0xDC, 0x26, 0x26),
                    (0xFE, 0xF2, 0xF2),
                );

                Self::draw_btn(canvas, dx + 20, dy + 196, 206, "Huy bo [Esc]", true, false);
                Self::draw_btn(
                    canvas,
                    dx + 246,
                    dy + 196,
                    234,
                    "Xac nhan Cai dat [Enter]",
                    typed == "XOA BO",
                    true,
                );
            }
            Mode::Installing => {
                let (dw, dh) = (480, 190);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.fill_rect(dx + 6, dy + 6, dw, dh, (0x0F, 0x17, 0x2A));
                canvas.fill_rect(dx, dy, dw, dh, white);
                canvas.draw_border(dx, dy, dw, dh, (0x25, 0x63, 0xEB));
                canvas.fill_rect(dx + 1, dy + 1, dw - 2, 32, (0x1D, 0x4E, 0xD8));
                canvas.draw_text(
                    dx + 14,
                    dy + 8,
                    "Dang cai dat Easy OS...",
                    white,
                    (0x1D, 0x4E, 0xD8),
                );
                let (pct, label) = self
                    .job
                    .as_ref()
                    .map_or((0, "Dang chuan bi..."), |j| (j.percent(), j.label()));
                canvas.draw_text(dx + 20, dy + 56, label, ink, white);
                canvas.fill_rect(dx + 20, dy + 94, dw - 40, 28, (0xE2, 0xE8, 0xF0));
                canvas.draw_border(dx + 20, dy + 94, dw - 40, 28, (0x94, 0xA3, 0xB8));
                let fill_w = ((dw - 44) * pct) / 100;
                if fill_w > 0 {
                    canvas.fill_rect(dx + 22, dy + 96, fill_w, 24, (0x02, 0x84, 0xC7));
                }
                let mut pct_line = Line::new();
                let _ = write!(pct_line, "Tien do: {}%", pct);
                canvas.draw_text(dx + 20, dy + 136, pct_line.text(), muted, white);
            }
            Mode::Done => {
                let (dw, dh) = (480, 216);
                let (dx, dy) = (x + (w - dw) / 2, y + (h - dh) / 2);
                canvas.fill_rect(dx + 6, dy + 6, dw, dh, (0x0F, 0x17, 0x2A));
                canvas.fill_rect(dx, dy, dw, dh, white);
                canvas.draw_border(dx, dy, dw, dh, (0x05, 0x96, 0x69));
                canvas.fill_rect(dx + 1, dy + 1, dw - 2, 32, (0x05, 0x96, 0x69));
                canvas.draw_text(
                    dx + 14,
                    dy + 8,
                    "CAI DAT EASY OS THANH CONG!",
                    white,
                    (0x05, 0x96, 0x69),
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 52,
                    "Bootloader BIOS va cac phan vung FAT32 da duoc",
                    ink,
                    white,
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 76,
                    "ghi va kiem tra thanh cong tren o dia.",
                    ink,
                    white,
                );
                canvas.draw_text(
                    dx + 20,
                    dy + 110,
                    "Luu y: Thao dia ISO truoc khi boot tu o cung.",
                    (0xB4, 0x53, 0x09),
                    white,
                );
                Self::draw_btn(
                    canvas,
                    dx + 20,
                    dy + 158,
                    204,
                    "Hoan tat & Dong [Esc]",
                    true,
                    false,
                );
                Self::draw_btn(
                    canvas,
                    dx + 246,
                    dy + 158,
                    214,
                    "Restart ngay [Enter]",
                    true,
                    true,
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
            ((0xE2, 0xE8, 0xF0), (0x94, 0xA3, 0xB8), (0xCB, 0xD5, 0xE1))
        } else if primary {
            ((0x25, 0x63, 0xEB), (0xFF, 0xFF, 0xFF), (0x1D, 0x4E, 0xD8))
        } else {
            ((0xFF, 0xFF, 0xFF), (0x0F, 0x17, 0x2A), (0x64, 0x74, 0x8B))
        };
        canvas.fill_rect(x, y, w, 28, bg);
        canvas.draw_border(x, y, w, 28, border);
        canvas.draw_text(x + 8, y + 6, label, fg, bg);
    }
}

//! USB Mass Storage (Bulk-Only Transport) - doc/ghi o USB FAT32 qua xHCI.
//! Khong co alloc -> tat ca cau truc co kich thuoc co dinh.
//! Giai thich BOT: xem usb.org "USB Mass Storage Class Bulk-Only Transport".

use crate::block::{BlockDevice, Sector};
use crate::usb::{
    self, UsbController, USB_CLASS_MASS_STORAGE, USB_PROTOCOL_BOT, USB_SUBCLASS_SCSI,
};
use crate::xhci::XhciController;
use core::sync::atomic::{AtomicU32, Ordering};

const MAX_MSD_DISKS: usize = 4;
const CBW_SIZE: usize = 31;
const CSW_SIZE: usize = 13;
const CBW_SIGNATURE: u32 = 0x43425355; // "USBC"
const CSW_SIGNATURE: u32 = 0x53425355; // "USBS"

// Lenh SCSI can thiet.
const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_READ_CAPACITY10: u8 = 0x25;
const SCSI_READ10: u8 = 0x28;
const SCSI_WRITE10: u8 = 0x2A;

/// Endpoint Bulk cua mot thiet bi MSD.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BulkEp {
    addr: u8,
    max_packet: u16,
}

/// Mot o USB Mass Storage (mot LU / partition toan bo o).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct UsbMsdDisk {
    dev_idx: usize,       // chi so trong usb::DEVICES
    hw_slot: u8,          // xHCI hardware slot
    lun: u8,              // Logical Unit Number (thuong la 0)
    bulk_in: Option<BulkEp>,
    bulk_out: Option<BulkEp>,
    sector_size: u32,     // thuong 512
    total_sectors: u64,
    initialized: bool,
    disconnected: bool,   // xHCI bao thiet bi da rut/slot khong hoat dong
}

static mut DISKS: [Option<UsbMsdDisk>; MAX_MSD_DISKS] = [None; MAX_MSD_DISKS];
static mut DISK_COUNT: usize = 0;
static CBW_TAG: AtomicU32 = AtomicU32::new(1);

/// Bo dem doc trua 16 KiB (32 sector x 512 byte) cho USB Mass Storage.
/// Luu o .bss, KHONG dat tren stack. Chi mot entry toan cuc:
/// valid, hw_slot, start_lba, sector_count.
static mut READ_CACHE_BUF: [u8; 16384] = [0; 16384];
static mut READ_CACHE_VALID: bool = false;
static mut READ_CACHE_HW_SLOT: u8 = 0;
static mut READ_CACHE_START_LBA: u64 = 0;
static mut READ_CACHE_SECTOR_COUNT: usize = 0;

pub fn disk_count() -> usize {
    unsafe { DISK_COUNT }
}

/// Tra ve mutable ref den o thu i (dung cho drive_manager mount).
pub fn disk_at_mut(i: usize) -> Option<&'static mut UsbMsdDisk> {
    unsafe { DISKS.get_mut(i).and_then(|d| d.as_mut()) }
}

impl UsbMsdDisk {
    fn xhci() -> Option<&'static mut XhciController> {
        crate::xhci::xhci_mut()
    }

    fn dev_mut(&mut self) -> Result<&'static mut usb::UsbDevice, &'static str> {
        let devs = usb::devices();
        devs[self.dev_idx]
            .as_mut()
            .ok_or("MSD: thiết bị USB không còn trong bảng.")
    }

    /// Gui CBW qua Bulk OUT endpoint.
    fn send_cbw(&mut self, tag: u32, lun: u8, cb: &[u8], transfer_len: u32, is_in: bool) -> Result<(), &'static str> {
        let mut cbw_buf = [0u8; CBW_SIZE];
        cbw_buf[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw_buf[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw_buf[8..12].copy_from_slice(&transfer_len.to_le_bytes());
        cbw_buf[12] = if is_in { 0x80 } else { 0x00 };
        cbw_buf[13] = lun;
        cbw_buf[14] = cb.len() as u8;
        cbw_buf[15..15 + cb.len()].copy_from_slice(cb);

        let Some(bulk_out) = self.bulk_out else {
            return Err("MSD: không có Bulk OUT endpoint.");
        };

        let mut dev = self.dev_mut()?;
        let xhci = Self::xhci().ok_or("MSD: xHCI chua khoi tao.")?;
        let n = unsafe {
            xhci.bulk_transfer(&mut dev, bulk_out.addr, &mut cbw_buf, false)
        }?;
        if n != CBW_SIZE {
            return Err("MSD: CBW khong gui du.");
        }
        Ok(())
    }

    /// Nhan CSW qua Bulk IN endpoint, kiem tra tag khop va status.
    fn recv_csw(&mut self, expect_tag: u32) -> Result<(), &'static str> {
        let Some(bulk_in) = self.bulk_in else {
            return Err("MSD: không có Bulk IN endpoint.");
        };
        let mut dev = self.dev_mut()?;
        let xhci = Self::xhci().ok_or("MSD: xHCI chua khoi tao.")?;
        let mut csw_buf = [0u8; CSW_SIZE];
        let n = unsafe { xhci.bulk_transfer(&mut dev, bulk_in.addr, &mut csw_buf, true) }?;
        if n < CSW_SIZE {
            return Err("MSD: CSW qua ngan.");
        }
        let sig = u32::from_le_bytes([csw_buf[0], csw_buf[1], csw_buf[2], csw_buf[3]]);
        if sig != CSW_SIGNATURE {
            return Err("MSD: CSW signature khong hop le.");
        }
        let tag = u32::from_le_bytes([csw_buf[4], csw_buf[5], csw_buf[6], csw_buf[7]]);
        if tag != expect_tag {
            return Err("MSD: CSW tag khong khop CBW.");
        }
        let status = csw_buf[12];
        if status != 0 {
            crate::log_warn!("[USB-MSD] CSW status={} tag={}", status, expect_tag);
            return Err("MSD: lenh SCSI that bai (phase error).");
        }
        Ok(())
    }

    /// Gui mot lenh SCSI qua BOT: CBW -> (data stage tuong ung) -> CSW.
    /// Tra ve so byte da doc/ghi trong data stage.
    fn scsi_cmd(
        &mut self,
        cb: &[u8],
        data: &mut [u8],
        is_in: bool,
    ) -> Result<usize, &'static str> {
        let transfer_len = data.len() as u32; // Ca doc va ghi deu can biet do dai data stage
        let tag = CBW_TAG.fetch_add(1, Ordering::Relaxed);
        self.send_cbw(tag, self.lun, cb, transfer_len, is_in)?;

        let mut transferred = 0usize;
        if transfer_len > 0 {
            let mut dev = self.dev_mut()?;
            let xhci = Self::xhci().ok_or("MSD: xHCI chua khoi tao.")?;
            // Doc/ghi theo khoi toi da 4096 byte (1 trang) de tranh het trang DMA.
            let mut offset = 0usize;
            while offset < data.len() {
                let end = (offset + 4096).min(data.len());
                let chunk = &mut data[offset..end];
                let ep_addr = if is_in {
                    self.bulk_in.ok_or("MSD: không có Bulk IN endpoint.")?.addr
                } else {
                    self.bulk_out.ok_or("MSD: không có Bulk OUT endpoint.")?.addr
                };
                let n = unsafe { xhci.bulk_transfer(&mut dev, ep_addr, chunk, is_in) }?;
                if n == 0 {
                    break;
                }
                offset += n;
                transferred += n;
                if is_in && n < chunk.len() {
                    break; // short packet chi break o chieu doc
                }
            }
        }

        self.recv_csw(tag)?;
        Ok(transferred)
    }

    /// TEST UNIT READY - kiem tra o san sang.
    fn test_unit_ready(&mut self) -> Result<(), &'static str> {
        let mut cb = [0u8; 6];
        cb[0] = SCSI_TEST_UNIT_READY;
        cb[1] = self.lun << 5;
        let _ = self.scsi_cmd(&cb, &mut [], false)?;
        Ok(())
    }

    /// REQUEST SENSE - doc ma loi cua thiet bi (18 byte).
    fn request_sense(&mut self) -> Result<[u8; 18], &'static str> {
        let mut cb = [0u8; 6];
        cb[0] = SCSI_REQUEST_SENSE;
        cb[1] = self.lun << 5;
        cb[4] = 18;
        let mut buf = [0u8; 18];
        self.scsi_cmd(&cb, &mut buf, true)?;
        Ok(buf)
    }

    /// INQUIRY - lay thong tin thiet bi (36 byte du lieu).
    fn inquiry(&mut self) -> Result<[u8; 36], &'static str> {
        let mut cb = [0u8; 6];
        cb[0] = SCSI_INQUIRY;
        cb[1] = self.lun << 5;
        cb[4] = 36;
        let mut buf = [0u8; 36];
        self.scsi_cmd(&cb, &mut buf, true)?;
        Ok(buf)
    }

    /// READ CAPACITY(10) - tra ve (so byte cua sector, tong so sector).
    fn read_capacity(&mut self) -> Result<(u32, u64), &'static str> {
        let mut cb = [0u8; 10];
        cb[0] = SCSI_READ_CAPACITY10;
        cb[1] = self.lun << 5;
        let mut buf = [0u8; 8];
        self.scsi_cmd(&cb, &mut buf, true)?;
        let last_lba = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64;
        let blen = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        Ok((blen, last_lba + 1))
    }

    /// READ(10) - doc `sectors` sector tu LBA vao buf (phai dai du sectors * sector_size).
    /// Tra ve so byte thuc duoc doc.
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<usize, &'static str> {
        let sector_count = (buf.len() / self.sector_size.max(512) as usize) as u16;
        let mut cb = [0u8; 10];
        cb[0] = SCSI_READ10;
        cb[1] = self.lun << 5;
        cb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
        cb[7] = (sector_count >> 8) as u8;
        cb[8] = (sector_count & 0xFF) as u8;
        cb[9] = 0; // Control
        let transferred = self.scsi_cmd(&cb, buf, true)?;
        if transferred == 0 {
            // Doc 0 byte -> invalidate cache de lan sau khong doc du lieu cu
            unsafe { READ_CACHE_VALID = false; }
        }
        Ok(transferred)
    }

    /// WRITE(10) - ghi `sectors` sector tu buf vao LBA.
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), &'static str> {
        let sector_count = (buf.len() / self.sector_size.max(512) as usize) as u16;
        let mut cb = [0u8; 10];
        cb[0] = SCSI_WRITE10;
        cb[1] = self.lun << 5;
        cb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
        cb[7] = (sector_count >> 8) as u8;
        cb[8] = (sector_count & 0xFF) as u8;
        cb[9] = 0; // Control
        let mut buf_copy = [0u8; 512];
        let n = buf.len().min(512);
        buf_copy[..n].copy_from_slice(&buf[..n]);
        self.scsi_cmd(&cb, &mut buf_copy, false)?;
        Ok(())
    }

    /// Khoi tao mot o MSD tu thiet bi USB da enumerate (da co interface/endpoint).
    /// Tra ve true neu thanh cong.
    pub fn register(dev_idx: usize, ctrl_idx: usize, hw_slot: u8, dev: &usb::UsbDevice) -> Result<usize, &'static str> {
        if unsafe { DISK_COUNT } >= MAX_MSD_DISKS {
            return Err("MSD: da het slot o.");
        }

        // Tim interface Mass Storage (class 0x08, subclass 0x06, protocol 0x50).
        let mut iface_idx = None;
        for i in 0..dev.interface_count {
            let itf = dev.interfaces[i];
            if itf.class == USB_CLASS_MASS_STORAGE
                && itf.subclass == USB_SUBCLASS_SCSI
                && itf.protocol == USB_PROTOCOL_BOT
            {
                iface_idx = Some(i);
                break;
            }
        }
        let Some(iface_idx) = iface_idx else {
            return Err("MSD: không tìm thấy interface Mass Storage.");
        };
        let itf = dev.interfaces[iface_idx];

        // Tim endpoint Bulk IN va Bulk OUT.
        let mut bulk_in: Option<BulkEp> = None;
        let mut bulk_out: Option<BulkEp> = None;
        for ep in itf.endpoints.iter().take(itf.endpoint_count) {
            let is_in = (ep.addr & 0x80) != 0;
            let is_bulk = (ep.attr & 0x03) == 2;
            if !is_bulk {
                continue;
            }
            if is_in && bulk_in.is_none() {
                bulk_in = Some(BulkEp { addr: ep.addr, max_packet: ep.max_packet });
            } else if !is_in && bulk_out.is_none() {
                bulk_out = Some(BulkEp { addr: ep.addr, max_packet: ep.max_packet });
            }
        }
        let Some(bulk_in) = bulk_in else {
            return Err("MSD: không tìm thấy Bulk IN endpoint.");
        };
        let Some(bulk_out) = bulk_out else {
            return Err("MSD: không tìm thấy Bulk OUT endpoint.");
        };

        // Cau hinh cac endpoint Bulk trong xHCI.
        let xhci = Self::xhci().ok_or("MSD: xHCI chua khoi tao.")?;
        let mut dev = usb::devices()[dev_idx]
            .as_mut()
            .ok_or("MSD: thiết bị không còn trong bảng.")?;
        unsafe {
            xhci.ensure_bulk_endpoint(ctrl_idx, hw_slot, bulk_in.addr, bulk_in.max_packet)?;
            xhci.ensure_bulk_endpoint(ctrl_idx, hw_slot, bulk_out.addr, bulk_out.max_packet)?;
        }

        let disk = UsbMsdDisk {
            dev_idx,
            hw_slot,
            lun: 0,
            bulk_in: Some(bulk_in),
            bulk_out: Some(bulk_out),
            sector_size: 512,
            total_sectors: 0,
            initialized: false,
            disconnected: false,
        };
        let idx = unsafe { DISK_COUNT };
        unsafe { DISKS[idx] = Some(disk); DISK_COUNT += 1; }
        Ok(idx)
    }

    /// Tra ve true neu o da khoi tao (doc duoc capacity).
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Tra ve so sector (neu da khoi tao).
    pub fn total_sectors(&self) -> u64 {
        self.total_sectors
    }

    /// Tra ve xHCI hardware slot.
    pub fn hw_slot(&self) -> u8 {
        self.hw_slot
    }

    /// Khoi tao o (TEST UNIT READY + READ CAPACITY). Goi mot lan sau khi register.
    pub fn init_disk(&mut self) -> Result<(), &'static str> {
        if self.initialized {
            return Ok(());
        }
        // Thử TEST UNIT READY (toà da 8 lan) de cho o thoi gian spin-up va xoa Unit Attention.
        for _ in 0..8 {
            match self.test_unit_ready() {
                Ok(()) => break,
                Err(_) => {
                    let _ = self.request_sense();
                    // Doi ngan (~50ms) bang vong tre nho khong khoa ngat
                    for _ in 0..50_000 {
                        core::hint::spin_loop();
                    }
                }
            }
        }
        // Doc capacity (thu 2 lan neu that bai dau tien, xoa Unit Attention giua cac lan thu)
        let (blen, total) = match self.read_capacity() {
            Ok(r) => r,
            Err(_) => {
                let _ = self.request_sense();
                self.read_capacity()?
            }
        };
        self.sector_size = blen;
        self.total_sectors = total;
        self.initialized = true;
        crate::log_info!(
            "[USB-MSD] o slot {}: sector={}B total={} sectors ({} MiB)",
            self.hw_slot,
            self.sector_size,
            self.total_sectors,
            self.total_sectors * self.sector_size as u64 / 1024 / 1024,
        );
        Ok(())
    }
}

impl BlockDevice for UsbMsdDisk {
    fn sectors(&self) -> u64 {
        self.total_sectors
    }

    fn read(&mut self, lba: u64, buffer: &mut Sector) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("MSD: chua khoi tai.");
        }
        if lba >= self.total_sectors {
            return Err("MSD: LBA vuot qua dung luong.");
        }
        if self.disconnected {
            return Err("MSD: thiet bi da bi rut.");
        }

        // Cache hit: copy truc tiep 512 byte tu bo dem doc trua.
        // Tat ca truy cap static mut duoc bao trong mot unsafe block duy one (khong lon nested).
        unsafe {
            if READ_CACHE_VALID
                && READ_CACHE_HW_SLOT == self.hw_slot
                && lba >= READ_CACHE_START_LBA
                && lba < READ_CACHE_START_LBA + READ_CACHE_SECTOR_COUNT as u64
            {
                let offset = ((lba - READ_CACHE_START_LBA) as usize) * 512;
                buffer.copy_from_slice(&READ_CACHE_BUF[offset..offset + 512]);
                return Ok(());
            }
        }

        // Cache miss: chi su dung read-ahead 32 sector neu sector_size == 512.
        if self.sector_size == 512 {
            let count = ((self.total_sectors - lba).min(32)) as usize;
            match self.read_sectors(lba, unsafe { &mut READ_CACHE_BUF[..count * 512] }) {
                Ok(transferred) => {
                    let cached_sectors = transferred / 512;
                    if cached_sectors == 0 {
                        unsafe { READ_CACHE_VALID = false; }
                        return Err("MSD: doc 0 byte, bo dem doc trua bi huy.");
                    }
                    unsafe {
                        READ_CACHE_VALID = true;
                        READ_CACHE_HW_SLOT = self.hw_slot;
                        READ_CACHE_START_LBA = lba;
                        READ_CACHE_SECTOR_COUNT = cached_sectors;
                        buffer.copy_from_slice(&READ_CACHE_BUF[0..512]);
                    }
                    Ok(())
                }
                Err(e) => {
                    // Neu loi la mat ket noi / slot khong hoat dong: danh dau disconnected,
                    // invalidate cache va tra loi ngay (khong fallback doc 1 sector).
                    // Voi loi khac (STALL, CSW status=1, USB ken kich thuoc 32 sector...):
                    // giu disconnected = false, invalidate cache va fallback doc 1 sector.
                    let is_disconnect_err = e == crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối.")
                        || e == "xHCI: thiết bị USB đã ngắt kết nối."
                        || e == "xHCI: slot không hoạt động.";
                    if is_disconnect_err {
                        self.disconnected = true;
                        unsafe { READ_CACHE_VALID = false; }
                        Err(e)
                    } else {
                        unsafe { READ_CACHE_VALID = false; }
                        self.read_sectors(lba, buffer).map(|_| ())
                    }
                }
            }
        } else {
            // sector_size khac 512: doc thang 1 sector khong qua bo dem doc trua.
            self.read_sectors(lba, buffer).map(|_| ())
        }
    }

    fn write(&mut self, lba: u64, buffer: &Sector) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("MSD: chua khoi tai.");
        }
        if lba >= self.total_sectors {
            return Err("MSD: LBA vuot qua dung luong.");
        }
        if self.disconnected {
            return Err("MSD: thiet bi da bi rut.");
        }
        // Ghi -> invalidate cache bo dem doc trua cua slot nay.
        unsafe { READ_CACHE_VALID = false; }
        self.write_sectors(lba, buffer)
    }

    fn flush(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
}

impl BlockDevice for &mut UsbMsdDisk {
    fn sectors(&self) -> u64 {
        (**self).sectors()
    }

    fn read(&mut self, lba: u64, buffer: &mut Sector) -> Result<(), &'static str> {
        (**self).read(lba, buffer)
    }

    fn write(&mut self, lba: u64, buffer: &Sector) -> Result<(), &'static str> {
        (**self).write(lba, buffer)
    }

    fn flush(&mut self) -> Result<(), &'static str> {
        (**self).flush()
    }
}

/// Quet bang thiet bi USB da enumerate, dang ky cac thiet bi MSD moi phat hien.
/// Duoc goi dinh ky (tu drive_manager hoac GUI loop).
pub fn poll_and_register() {
    let devs = usb::devices();
    for i in 0..devs.len() {
        let Some(dev) = devs[i].as_ref() else {
            continue;
        };
        // Bo qua dongle mang SR9700/DM9601 (composite: o CD-ROM ao 128 MiB + interface mang).
        // Khong probe MSD len chip nay de tranh lam treo USB 1.1 cua no (Bulk OUT timeout, EP0 cc=4).
        if dev.vendor_id == 0x0FE6
            && matches!(dev.product_id, 0x9702 | 0x9700 | 0x8101)
        {
            static mut SKIPPED_SR9700: bool = false;
            unsafe {
                if !SKIPPED_SR9700 {
                    SKIPPED_SR9700 = true;
                    crate::log_info!(
                        "[USB-MSD] bo qua o CD-ROM ao cua SR9700 slot={}",
                        dev.slot
                    );
                }
            }
            continue;
        }
        // Kiem tra da duoc dang ky chua (theo dev_idx).
        let already_idx = unsafe {
            DISKS[..unsafe { DISK_COUNT }]
                .iter()
                .position(|d| d.as_ref().map_or(false, |d| d.dev_idx == i))
        };
        if let Some(idx) = already_idx {
            // Neu da co entry ma chua initialized, thu lai init_disk
            if let Some(d) = unsafe { DISKS.get_mut(idx).and_then(|d| d.as_mut()) } {
                if !d.is_initialized() {
                    match d.init_disk() {
                        Ok(()) => {
                            crate::log_info!(
                                "[USB-MSD] o dev_idx={} da khoi tao sau lap lai: hw_slot={} sector={}B total={} sectors",
                                i,
                                d.hw_slot(),
                                d.sector_size,
                                d.sectors()
                            );
                            continue;
                        }
                        Err(e) => {
                            crate::log_warn!(
                                "[USB-MSD] o dev_idx={} init_disk lap lai that bai: {}",
                                i, e
                            );
                            continue;
                        }
                    }
                }
            }
            continue; // Da initialized, bo qua
        }
        let has_msd = dev.interface_count > 0
            && (0..dev.interface_count).any(|idx| {
                let itf = dev.interfaces[idx];
                itf.class == USB_CLASS_MASS_STORAGE
                    && itf.subclass == USB_SUBCLASS_SCSI
                    && itf.protocol == USB_PROTOCOL_BOT
            });
        if !has_msd {
            continue;
        }
        // Can biet hw_slot. UsbDevice.luu `slot` (virt slot), khong phai hw_slot.
        // xHCI slot_map anh xa virt slot -> hw_slot. Lay tu XHCI.
        let xhci = match crate::xhci::xhci_mut() {
            Some(x) => x,
            None => continue,
        };
        let virt_slot = dev.slot as usize;
        let slot_info = xhci.hw_slot_for(virt_slot);
        let Some((_ctrl_idx, hw_slot)) = slot_info else {
            continue;
        };
        crate::log_info!(
            "[USB-MSD] phat thiet bi MSD: dev_idx={} ctrl_idx={} hw_slot={}",
            i,
            _ctrl_idx,
            hw_slot,
        );
        if let Err(e) = UsbMsdDisk::register(i, _ctrl_idx as usize, hw_slot, dev) {
            crate::log_warn!("[USB-MSD] register dev_idx={} lỗi: {}", i, e);
            continue;
        }
        let disk_idx = unsafe { DISK_COUNT.saturating_sub(1) };
        if let Some(d) = unsafe { DISKS.get_mut(disk_idx).and_then(|d| d.as_mut()) } {
            if let Err(e) = d.init_disk() {
                crate::log_warn!("[USB-MSD] init dev_idx={} lỗi: {}", i, e);
            } else {
                crate::log_info!("[USB-MSD] đã đăng ký ở USB dev_idx={} hw_slot={}", i, hw_slot);
            }
        }
    }
}

/// Tra ve danh sach cac o MSD da khoi tao (dung cho drive_manager).
pub fn initialized_disks() -> [Option<usize>; MAX_MSD_DISKS] {
    unsafe {
        let mut out = [None; MAX_MSD_DISKS];
        for i in 0..DISK_COUNT {
            if let Some(d) = DISKS[i].as_ref() {
                if d.initialized {
                    out[i] = Some(i);
                }
            }
        }
        out
    }
}

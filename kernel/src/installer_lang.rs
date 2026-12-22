//! Gói ngôn ngữ riêng cho trình cài đặt Easy OS (installer).
//! Mỗi entry là (tiếng Việt, tiếng Anh). Sorted theo tiếng Việt để binary_search.
//! Sinh bởi tay từ các chuỗi trong installer_gui.rs.
use core::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InstallLang {
    Vietnamese = 0,
    English = 1,
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn lang() -> InstallLang {
    if CURRENT.load(Ordering::Relaxed) == 1 {
        InstallLang::English
    } else {
        InstallLang::Vietnamese
    }
}

pub fn set_lang(lang: InstallLang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Tra bản dịch theo ngôn ngữ hiện tại. Nếu không tìm thấy, trả về key (tiếng Việt).
pub fn ilt(key: &str) -> &str {
    if lang() == InstallLang::Vietnamese {
        return key;
    }
    ENGLISH.binary_search_by_key(&key, |&(k, _)| k)
        .map_or(key, |i| ENGLISH[i].1)
}

/// Cụm từ xác nhận theo ngôn ngữ hiện tại.
pub fn confirm_phrase(kind: ConfirmKind) -> &'static str {
    match kind {
        ConfirmKind::Install => match lang() {
            InstallLang::Vietnamese => "XOA BO",
            InstallLang::English => "ERASE",
        },
        ConfirmKind::MbrWipe => match lang() {
            InstallLang::Vietnamese => "XOA MBR",
            InstallLang::English => "ERASE MBR",
        },
        ConfirmKind::WipeAll => match lang() {
            InstallLang::Vietnamese => "XOA TAT CA",
            InstallLang::English => "ERASE ALL",
        },
        ConfirmKind::QuickWipe => match lang() {
            InstallLang::Vietnamese => "XOA NHANH",
            InstallLang::English => "QUICK ERASE",
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmKind {
    Install,
    /// Xóa MBR (sector 0): cụm từ xác nhận riêng "XOA MBR", khác với cài đặt ("XOA BO").
    MbrWipe,
    WipeAll,
    QuickWipe,
}

pub static ENGLISH: &[(&str, &str)] = &[
    ("+ Tạo mới [N]", "+ New [N]"),
    ("1. Tiếng Việt", "1. Vietnamese"),
    ("2. English", "2. English"),
    ("< Ổ trước", "< Prev disk"),
    ("Bạn muốn cài Easy OS ở đâu?", "Where do you want to install Easy OS?"),
    ("Bạn phải gõ đúng cụm từ xác nhận.", "You must type the exact confirmation phrase."),
    ("Bảng phân vùng mở rộng EBR đọc lại không khớp.", "Extended partition table (EBR) readback mismatch."),
    ("Bộ nạp khởi động BIOS và các phân vùng FAT32 đã được", "The BIOS bootloader and FAT32 partitions have been"),
    ("CHẾ ĐỘ XEM (Ổ CỨNG)", "VIEW MODE (HARD DISK)"),
    ("Chưa có phân vùng nào để cài đặt.", "No partition to install to yet."),
    ("Chưa phát hiện ổ cứng IDE/SATA (hỗ trợ ATA PIO và SATA/AHCI).", "No IDE/SATA disk detected (ATA PIO and SATA/AHCI supported)."),
    ("Chưa định dạng", "Not formatted"),
    ("Chỉ có thể Xóa một phân vùng đang chọn.", "Select a partition before deleting it."),
    ("Chọn ngôn ngữ giao diện", "Choose display language"),
    ("Chọn ngôn ngữ trước khi cài đặt Easy OS:", "Choose language before installing Easy OS:"),
    ("Chọn phân vùng hoặc Vùng trống, chuột phải để Tạo mới, Xóa, Định dạng, Xóa MBR, Xóa nhanh, Xóa toàn bộ ổ. Cài đặt [Enter].", "Select a partition or free space, right-click for New, Delete, Format, Wipe MBR, Quick erase, Wipe all. Install [Enter]."),
    ("CÀI ĐẶT EASY OS THÀNH CÔNG!", "EASY OS INSTALLED SUCCESSFULLY!"),
    ("Cài vào Phân vùng {} ({} MiB) | Định dạng: {} PV | Giữ nguyên: {} PV", "Install to partition {} ({} MiB) | Format: {} | Keep: {}"),
    ("Cài đặt Easy OS [Enter]", "Install Easy OS [Enter]"),
    ("Cài đặt hoàn tất! Hãy tháo ISO và khởi động lại.", "Installation complete! Remove the ISO and restart."),
    ("Cài đặt thành công! Hãy tháo đĩa ISO và khởi động lại.", "Installation successful! Remove the ISO and restart."),
    ("Các phân vùng bị chồng lấn nhau.", "The partitions overlap each other."),
    ("Có phân vùng cũ chồng lên vùng khởi động đầu đĩa. Hãy Xóa [D] trước.", "An old partition overlaps the start-of-disk boot area. Delete [D] it first."),
    ("Cần Xóa [D]", "Delete [D] first"),
    ("Cần xóa và tạo lại phân vùng 2 để chia trên 2 phân vùng (MBR/EBR).", "Delete and recreate partition 2 to split beyond 2 partitions (MBR/EBR)."),
    ("Dung lượng", "Capacity"),
    ("Dung lượng (MiB) - Tối thiểu {} MiB, Tối đa {} MiB:", "Size (MiB) - Minimum {} MiB, maximum {} MiB:"),
    ("Dung lượng nhập vào không hợp lệ.", "Invalid capacity entered."),
    ("Dung lượng phân vùng FAT32 tối thiểu là 36 MiB.", "FAT32 partition size must be at least 36 MiB."),
    ("Dung lượng ổ đĩa đã thay đổi trong lúc ghi.", "Disk size changed while writing."),
    ("Dành riêng", "Reserved"),
    ("Dữ liệu FAT32 đọc kiểm tra không khớp.", "FAT32 data verification mismatch."),
    ("Dữ liệu vùng khởi động đọc lại không khớp.", "Boot area readback mismatch."),
    ("Giữ dữ liệu", "Keep data"),
    ("Gõ chính xác cụm từ XOA BO để xác nhận ghi xuống ổ đĩa:", "Type ERASE exactly to confirm writing to disk:"),
    ("Gõ chính xác cụm từ dưới đây để xác nhận:", "Type the exact phrase below to confirm:"),
    ("Hoàn tác [R]", "Undo [R]"),
    ("Hoàn tất & Đóng [Esc]", "Finish & Close [Esc]"),
    ("Hãy chọn dòng 'Vùng trống (Chưa phân bổ)' để tạo phân vùng mới.", "Select an 'Unallocated' row to create a partition."),
    ("Hãy chọn một phân vùng để cài đặt.", "Select a partition to install to."),
    ("Hãy chọn một phân vùng để đánh dấu Định dạng FAT32.", "Select a partition to mark for FAT32 formatting."),
    ("Hãy xóa phân vùng cũ đè lên vùng khởi động đầu đĩa trước.", "Delete the old partition overlapping the start-of-disk boot area first."),
    ("Hệ thống đang chạy từ ổ cứng. Hãy khởi động từ ISO để cài đặt.", "Running from disk. Boot from the ISO to install."),
    ("Hủy", "Cancel [Esc]"),
    ("Hủy bỏ [Esc]", "Cancel [Esc]"),
    ("Hỗ trợ từ xa", "Remote support"),
    ("Hỗ trợ từ xa [H]", "Remote support [H]"),
    ("ISO CÀI ĐẶT: SẴN SÀNG", "INSTALL ISO: READY"),
    ("Khác", "Other"),
    ("Không phát hiện ổ cứng IDE/SATA. Nhấn [S] để quét lại.", "No IDE/SATA disk detected. Press [S] to rescan."),
    ("Không tìm thấy payload cài đặt ESSETUP1.", "Installation payload ESSETUP1 not found."),
    ("Không tìm thấy ổ IDE/SATA được hỗ trợ.", "No supported IDE/SATA disk found."),
    ("Không tìm thấy ổ đĩa.", "Disk not found."),
    ("Không đủ không gian tạo phân vùng.", "Not enough space to create the partition."),
    ("Khởi động", "Boot"),
    ("Khởi động lại ngay [Enter]", "Restart now [Enter]"),
    ("Kiểm tra kỹ thông tin và gõ XOA BO để bắt đầu ghi xuống ổ đĩa.", "Review details and type ERASE to start writing to disk."),
    ("Lưu ý: Tháo đĩa ISO trước khi khởi động từ ổ cứng.", "Note: Remove the ISO before booting from disk."),
    ("Lỗi ghi ổ đĩa khi xóa.", "Error writing to disk during wipe."),
    ("Lỗi: Không truy cập được ổ đĩa đích.", "Error: Cannot access destination disk."),
    ("MBR đọc kiểm tra lại không khớp.", "MBR verification mismatch."),
    ("Máy bạn có {} ổ và {} phân vùng", "Your machine has {} drives and {} partitions"),
    ("Mũi tên trái/phải để chọn, [Enter] tiếp tục, [Esc] dùng Tiếng Việt.", "Left/Right arrows to choose, [Enter] to continue, [Esc] for Vietnamese."),
    ("MỌI sector trên ổ sẽ được ghi 0. DỮ LIỆU KHÔNG THỂ KHÔI PHỤC.", "EVERY sector on the disk will be written with zeros. DATA CANNOT BE RECOVERED."),
    ("Nhãn", "Label"),
    ("Nhập dung lượng MiB và nhấn Enter để tạo phân vùng FAT32.", "Enter size in MiB and press Enter to create a FAT32 partition."),
    ("Phân vùng", "Partition"),
    ("Phân vùng FAT32 cần tối thiểu 36 MiB.", "FAT32 partition needs at least 36 MiB."),
    ("Phân vùng chọn nằm trong vùng khởi động đầu đĩa.", "The selected partition is inside the start-of-disk boot area."),
    ("Phân vùng chồng lên vùng khởi động BIOS.", "The partition overlaps the BIOS boot area."),
    ("Phân vùng cài đặt không hợp lệ.", "Invalid install partition."),
    ("Phân vùng không tồn tại.", "The partition does not exist."),
    ("Phân vùng nay chồng lên vùng khởi động. Hãy Xóa [D] và Tạo mới [N].", "This partition overlaps the boot area. Delete [D] it and create [N] a new one."),
    ("Phân vùng quá nhỏ cho bảng FAT32.", "Partition too small for a FAT32 structure."),
    ("Phân vùng vượt quá giới hạn ổ đĩa.", "The partition exceeds the disk limit."),
    ("Phân vùng {}", "Partition {}"),
    ("Phân vùng {} [{}]", "Partition {} [{}]"),
    ("Phân vùng đã chọn không hợp lệ.", "The selected partition is invalid."),
    ("Phân vùng ảnh cài đặt không hợp lệ.", "Invalid partitions in the install image."),
    ("Quét lại [S]", "Rescan [S]"),
    ("Quét ổ đĩa", "Drive scan"),
    ("Quét ổ đĩa hoàn tất", "Drive scan complete"),
    ("Sector 0 (bảng phân vùng + bộ nạp BIOS) sẽ bị xóa. Dữ liệu phân vùng còn lại nhưng ổ sẽ không khởi động cho đến khi tạo bảng mới.", "Sector 0 (partition table + BIOS bootloader) will be erased. Partition data remains but the disk won't boot until a new table is created."),
    ("Sẵn sàng", "Ready"),
    ("Sẵn sàng. Mọi thay đổi chỉ lưu nháp cho đến khi xác nhận XOA BO.", "Ready. Changes remain a draft until you confirm with ERASE."),
    ("Sẽ định dạng", "Will format"),
    ("Số cluster nằm ngoài giới hạn chuẩn FAT32.", "Cluster count outside standard FAT32 limits."),
    ("Thiếu khoảng EBR 1 MiB cho phân vùng mở rộng.", "Missing the 1 MiB EBR gap for the extended partition."),
    ("Tiến độ: {}%  ({} / {} sector)", "Progress: {}%  ({} / {} sector)"),
    ("Trang {}/{} [PgUp/PgDn]", "Page {}/{} [PgUp/PgDn]"),
    ("Trên 32 phân vùng: hãy dùng Trình quản lý tệp. Trình cài đặt không sửa bảng này.", "More than 32 partitions: use File Manager. The installer cannot edit this table."),
    ("Trạng thái", "Status"),
    ("Trống", "Free"),
    ("Tạo mới [N]", "New [N]"),
    ("Tạo phân vùng FAT32 mới", "Create FAT32 partition"),
    ("Tối đa 32 phân vùng trên 1 ổ đĩa.", "At most 32 partitions per disk."),
    ("Vùng khởi động BIOS (Hệ thống)", "BIOS boot area (System)"),
    ("Vùng khởi động nhỏ hơn kích thước ảnh cài đặt.", "Boot area smaller than the install image."),
    ("Vùng trống chưa phân bổ", "Unallocated space"),
    ("Vùng trống không đủ 36 MiB để tạo phân vùng FAT32.", "Free space under 36 MiB for a FAT32 partition."),
    ("Vùng trống nhỏ hơn 36 MiB hoặc đã đạt tối đa 32 phân vùng.", "Free space below 36 MiB or 32-partition limit reached."),
    ("Xung đột", "Conflict"),
    ("XÁC NHẬN GHI VÀ ĐỊNH DẠNG FAT32", "CONFIRM WRITE & FAT32 FORMAT"),
    ("XÓA MBR / BỘ NẬP BIOS", "WIPE MBR / BOOTLOADER"),
    ("XÓA MBR: xóa sector 0 (bảng phân vùng + bộ nạp BIOS). Dữ liệu phân vùng còn lại nhưng ổ không khởi động. Gõ XOA MBR để xác nhận.", "WIPE MBR: wipes sector 0 (partition table + bootloader). Partition data remains but disk won't boot. Type ERASE MBR to confirm."),
    ("XÓA NHANH (QUICK WIPE)", "QUICK ERASE"),
    ("XÓA NHANH: xóa MBR và sector boot của mỗi phân vùng. Dữ liệu cũ vẫn còn trong ổ (có thể khôi phục). Gõ XOA NHANH để xác nhận.", "QUICK ERASE: wipes MBR and boot sector of each partition. Old data remains on disk (can be recovered). Type QUICK ERASE to confirm."),
    ("XÓA TOÀN BỘ Ổ ĐĨA", "WIPE ENTIRE DISK"),
    ("XÓA TOÀN BỘ Ổ: ghi 0 vào mọi sector. KHÔNG thể khôi phục dữ liệu. Gõ XOA TAT CA để xác nhận.", "WIPE ENTIRE DISK: writes zeros to every sector. Data CANNOT be recovered. Type ERASE ALL to confirm."),
    ("Xác nhận", "Confirm"),
    ("Xác nhận Cài đặt [Enter]", "Confirm Install [Enter]"),
    ("Xác nhận xóa [Enter]", "Confirm erase [Enter]"),
    ("Xóa MBR [W]", "Wipe MBR [W]"),
    ("Xóa MBR và sector boot (sector đầu) của mỗi phân vùng. Dữ liệu cũ VẪN CÒN trong ổ, có thể khôi phục bằng công cụ chuyên dụng. Nhanh, không đợi hàng giờ.", "Wipes the MBR and boot sector (first sector) of each partition. Old data REMAINS on disk and can be recovered with specialized tools. Fast, no hours-long wait."),
    ("Xóa [D]", "Delete [D]"),
    ("Xóa nhanh [Q]", "Quick erase [Q]"),
    ("Xóa toàn bộ ổ [X]", "Wipe entire disk [X]"),
    ("ghi và kiểm tra thành công trên ổ đĩa.", "written and verified successfully on disk."),
    ("Áp dụng [Enter]", "Apply [Enter]"),
    ("Đang chuẩn bị...", "Preparing..."),
    ("Đang chép Easy OS và bộ nạp khởi động BIOS...", "Copying Easy OS and the BIOS bootloader..."),
    ("Đang cài đặt Easy OS...", "Installing Easy OS..."),
    ("Đang cài đặt Easy OS... Vui lòng không tắt máy.", "Installing Easy OS... Do not turn off the computer."),
    ("Đang cập nhật cấu trúc phân vùng...", "Updating the partition layout..."),
    ("Đang ghi 0 vào mọi sector...", "Writing zeros to all sectors..."),
    ("Đang ghi bảng phân vùng MBR và kích hoạt khởi động...", "Writing the MBR partition table and enabling boot..."),
    ("Đang quét ổ {}/{}... Vui lòng đợi!", "Scanning drive {}/{}... Please wait!"),
    ("Đang xóa MBR / bộ nạp BIOS...", "Wiping MBR / bootloader..."),
    ("Đang xóa MBR và sector boot của các phân vùng...", "Wiping MBR and partition boot sectors..."),
    ("Đang xóa nhanh...", "Quick erasing..."),
    ("Đang xóa sector 0 (MBR)...", "Wiping sector 0 (MBR)..."),
    ("Đang xóa toàn bộ ổ đĩa...", "Erasing entire disk..."),
    ("Đang định dạng nhanh phân vùng FAT32...", "Quick-formatting the FAT32 partition..."),
    ("Đang đọc kiểm tra dữ liệu trên ổ đĩa...", "Verifying data on disk..."),
    ("Đây là vùng khởi động BIOS. Hãy chọn Phân vùng hoặc Vùng trống bên dưới.", "This is the BIOS boot area. Select a Partition or Free space below."),
    ("Đã có bộ nạp", "Bootloader present"),
    ("Đã hủy tạo phân vùng mới.", "New partition creation canceled."),
    ("Đã hủy xác nhận. Không có byte nào bị ghi xuống ổ đĩa.", "Confirmation canceled. No bytes were written to disk."),
    ("Đã hủy xóa ổ. Không có byte nào bị ghi xuống ổ đĩa.", "Wipe canceled. No bytes were written to disk."),
    ("Đã tạo phân vùng FAT32 mới (chưa ghi xuống ổ cho đến khi Cài đặt).", "FAT32 partition created (not written to disk until Install)."),
    ("Đã xóa MBR / bộ nạp BIOS (sector 0).", "Wiped MBR / bootloader (sector 0)."),
    ("Đã xóa MBR và sector boot của các phân vùng (xóa nhanh).", "Wiped MBR and partition boot sectors (quick erase)."),
    ("Đã xóa phân vùng thành vùng trống (chưa ghi xuống ổ).", "Partition deleted to free space (not yet written to disk)."),
    ("Đã xóa toàn bộ ổ đĩa (mọi sector = 0).", "Erased entire disk (all sectors = 0)."),
    ("Đã đánh dấu định dạng nhanh FAT32 cho phân vùng.", "Partition marked for FAT32 quick format."),
    ("Định dạng", "Format"),
    ("Định dạng [F]", "Format [F]"),
    ("Ảnh cài đặt bị cắt ngắn.", "Install image is truncated."),
    ("Ảnh cài đặt không hợp lệ.", "Invalid install image."),
    ("Ảnh cài đặt quá lớn.", "Install image too large."),
    ("Ổ tiếp >", "Next disk >"),
    ("Ổ đích: Ổ đĩa #{} - {} ({} MiB)", "Target: Disk #{} - {} ({} MiB)"),
    ("Ổ đĩa #{} ({}){} | {} | SN: {} | {} MiB", "Disk #{} ({}){} | {} | SN: {} | {} MiB"),
    ("Ổ đĩa GPT trên 2 TiB chỉ hỗ trợ đọc cứu hộ trong Explorer, không hỗ trợ cài đặt trực tiếp.", "GPT disks over 2 TiB are supported read-only for rescue in Explorer; direct installation is not supported."),
    ("Ổ đĩa quá nhỏ (dưới 64 MiB) hoặc quá lớn cho bảng MBR (trên 2 TiB).", "Disk too small (under 64 MiB) or too large for an MBR table (over 2 TiB)."),
    ("Ổ đĩa quá nhỏ cho vùng khởi động và FAT32.", "Disk too small for the boot area and FAT32."),
    ("Ổ đĩa đã ngắt kết nối.", "The disk has been disconnected."),

];

#[macro_export]
macro_rules! ilt_write {
    ($out:expr, $key:expr $(, $args:expr)* $(,)?) => {
        match $crate::installer_lang::lang() {
            $crate::installer_lang::InstallLang::Vietnamese => core::write!($out, $key $(, $args)*),
            $crate::installer_lang::InstallLang::English => {
                let translated = $crate::installer_lang::ENGLISH.binary_search_by_key(&$key, |&(k, _)| k)
                    .map_or($key, |i| $crate::installer_lang::ENGLISH[i].1);
                core::write!($out, translated $(, $args)*)
            }
        }
    };
}

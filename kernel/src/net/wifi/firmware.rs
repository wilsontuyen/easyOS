//! Bộ phân giải mờ (Fuzzy Silicon -> Firmware) và nạp tệp vi mã (`.ucode` / `.bin`)
//! từ hệ thống tệp `Vfs` (phân vùng FAT32 / ISO / RAMFS) vào bộ đệm DMA tĩnh.
//!
//! Tuân thủ ràng buộc Easy OS:
//! - `#![no_std]`, không dùng `alloc`.
//! - Đọc theo từng khối 512 byte để an toàn tuyệt đối trên stack 16 KiB của GUI/syscall.
//! - Mọi tên tệp ứng viên đều dài `<= 32` byte (tương thích giới hạn `vfs::NAME_CAPACITY = 32`).

#![allow(dead_code)]

/// Các thư mục chuẩn trên mỗi ổ đĩa gắn trong `Vfs` được quét tự động để tìm firmware Wi-Fi.
pub const FIRMWARE_SEARCH_DIRS: [&str; 3] = [
    "firmware/wifi",
    "System/Drivers/wifi",
    "wifi",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FirmwareError {
    /// Không tìm thấy bất kỳ tệp firmware ứng viên nào trên các ổ đĩa đã mount.
    NotFound,
    /// Tệp firmware rỗng (0 byte).
    EmptyFile,
    /// Kích thước tệp vượt quá dung lượng vùng đệm DMA tĩnh được cấp.
    TooLarge { file_size: u64, buffer_capacity: usize },
    /// Lỗi đọc I/O từ hệ thống tệp bên dưới.
    IoError(&'static str),
}

/// Thế hệ DMA của dòng chip Intel Wireless (`iwlwifi`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntelDmaGen {
    /// Thế hệ 1 — FH (Fetch Handler) 16/20-queue DMA (dòng AC 7260, 7265, 8260, 8265, 9260).
    Gen1Fh,
    /// Thế hệ 2 — TFH / Context Info 64-bit DMA (dòng 9560 CNVi, Wi-Fi 6 AX200/AX201).
    Gen2Tfh,
    /// Thế hệ 3 — Context Info Gen 3 / IML + PNVM + PRPH scratch DMA (Wi-Fi 6E AX210/AX211 / 22560+).
    Gen3,
}

/// Phân họ mờ (Fuzzy) silicon Intel Wireless dựa trên thanh ghi MMIO `CSR_HW_REV` (`BAR0 + 0x028`),
/// không phụ thuộc vào hàng trăm mã PCI Subsystem/Device ID riêng lẻ của từng hãng laptop OEM.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntelSiliconFamily {
    Iwl7260,
    Iwl7265,
    Iwl8260,
    Iwl8265,
    Iwl9260,
    IwlQuZ9560Ax201,
    IwlAx200Cc,
    IwlAx210Ty,
    IwlAx211So,
}

impl IntelSiliconFamily {
    /// Giải mã họ silicon từ giá trị thanh ghi `CSR_HW_REV` (`BAR0 + 0x028`).
    /// Theo `iwl-csr.h`: `CSR_HW_REV_TYPE(val) = ((val) & 0x000F_FFF0) >> 4`.
    pub const fn from_csr_hw_rev(hw_rev: u32) -> Option<Self> {
        if hw_rev == 0 || hw_rev == 0xFFFF_FFFF {
            return None;
        }
        let rev_type = (hw_rev & 0x000F_FFF0) >> 4;
        match rev_type {
            // 7000 series: 7260 (0x13), 3160 (0x10), 7265 (0x15), 7265D (0x21)
            0x10 | 0x13 => Some(Self::Iwl7260),
            0x15 | 0x21 => Some(Self::Iwl7265),
            // 8000 series: 8260 (0x20), 8265 Windstorm Peak (0x23 / 0x24 / 0x200)
            0x20 => Some(Self::Iwl8260),
            0x23 | 0x24 | 0x200 => Some(Self::Iwl8265),
            // 9000 discrete PCIe: 9260 Thunder Peak (0x2B / 0x2C)
            0x2B | 0x2C => Some(Self::Iwl9260),
            // 9560 / AX201 CNVi (Jefferson Peak / Qu / QuZ: 0x30..0x33, 0x35)
            0x30 | 0x31 | 0x32 | 0x33 | 0x35 => Some(Self::IwlQuZ9560Ax201),
            // AX200 Cyclone Peak discrete Wi-Fi 6 (0x34)
            0x34 => Some(Self::IwlAx200Cc),
            // AX210 Typhoon Peak discrete Wi-Fi 6E (0x42)
            0x42 => Some(Self::IwlAx210Ty),
            // AX211 / AX411 So / SnJ CNVi Wi-Fi 6E (0x37, 0x43, 0x44)
            0x37 | 0x43 | 0x44 => Some(Self::IwlAx211So),
            _ => None,
        }
    }

    /// Nhận diện ưu tiên theo PCI Device ID kết hợp fallback mờ sang `CSR_HW_REV` (giúp tách chính xác
    /// AC 8265 `0x24FD` khỏi AC 8260 `0x24F3/0x24F4` khi cả hai cùng chia sẻ nhân 8000-series).
    pub const fn resolve_fuzzy(device_id: u16, hw_rev: u32) -> Option<Self> {
        if let Some(exact) = Self::fallback_from_device_id(device_id) {
            return Some(exact);
        }
        Self::from_csr_hw_rev(hw_rev)
    }

    /// Dự phòng nhận diện mờ theo dải PCI Device ID khi chưa đọc hoặc trước khi bật clock BAR0.
    pub const fn fallback_from_device_id(device_id: u16) -> Option<Self> {
        match device_id {
            0x08B1..=0x08B4 => Some(Self::Iwl7260),
            0x095A | 0x095B | 0x3165 | 0x3166 => Some(Self::Iwl7265),
            0x24F3 | 0x24F4 => Some(Self::Iwl8260),
            0x24FD | 0x24FB => Some(Self::Iwl8265),
            0x2526 => Some(Self::Iwl9260),
            0x2723 => Some(Self::IwlAx200Cc),
            0x2725 | 0x272B => Some(Self::IwlAx210Ty),
            // Dòng tích hợp chipset PCH CNVi (9560 / AX201) qua các thế hệ CPU Intel Gen 8 -> Gen 13
            0x9DF0 | 0xA370 | 0x02F0 | 0x06F0 | 0x34F0 | 0x3DF0 | 0x43F0 | 0x4DF0 | 0xA0F0 => {
                Some(Self::IwlQuZ9560Ax201)
            }
            // Dòng CNVi Wi-Fi 6E AX211 trên Intel Gen 12 / 13 / 14
            0x51F0 | 0x51F1 | 0x54F0 | 0x7A70 | 0x7AF0 | 0x7E40 => Some(Self::IwlAx211So),
            _ => None,
        }
    }

    pub const fn dma_gen(self) -> IntelDmaGen {
        match self {
            Self::Iwl7260 | Self::Iwl7265 | Self::Iwl8260 | Self::Iwl8265 | Self::Iwl9260 => {
                IntelDmaGen::Gen1Fh
            }
            Self::IwlQuZ9560Ax201 | Self::IwlAx200Cc => IntelDmaGen::Gen2Tfh,
            Self::IwlAx210Ty | Self::IwlAx211So => IntelDmaGen::Gen3,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Iwl7260 => "Intel Wireless 7260",
            Self::Iwl7265 => "Intel Wireless-AC 7265",
            Self::Iwl8260 => "Intel Wireless-AC 8260",
            Self::Iwl8265 => "Intel Dual Band Wireless-AC 8265",
            Self::Iwl9260 => "Intel Wireless-AC 9260",
            Self::IwlQuZ9560Ax201 => "Intel Wireless-AC 9560 / Wi-Fi 6 AX201",
            Self::IwlAx200Cc => "Intel Wi-Fi 6 AX200",
            Self::IwlAx210Ty => "Intel Wi-Fi 6E AX210",
            Self::IwlAx211So => "Intel Wi-Fi 6E AX211",
        }
    }

    /// Có sử dụng cơ chế thanh ghi trạng thái nạp 2-CPU (`FH_UCODE_LOAD_STATUS` + `LMPM_CHICK`)
    /// của dòng 8000 / 9000 (AC 8260 / AC 8265 / AC 9260) hay không.
    pub const fn uses_8000_dual_cpu_loader(self) -> bool {
        matches!(self, Self::Iwl8260 | Self::Iwl8265 | Self::Iwl9260)
    }

    /// Danh sách tệp `.ucode` ứng viên theo thứ tự ưu tiên từ mới xuống ổn định + tên rút gọn.
    /// Tất cả tên tệp đều `<= 32` byte để tương thích hoàn toàn với `vfs::NAME_CAPACITY`.
    pub const fn firmware_candidates(self) -> &'static [&'static str] {
        match self {
            Self::Iwl7260 => &["iwlwifi-7260-17.ucode", "iwl-7260.ucode"],
            Self::Iwl7265 => &[
                "iwlwifi-7265D-29.ucode",
                "iwlwifi-7265-17.ucode",
                "iwl-7265.ucode",
            ],
            Self::Iwl8260 => &[
                "iwlwifi-8000C-36.ucode",
                "iwlwifi-8000C-34.ucode",
                "iwl-8260.ucode",
            ],
            Self::Iwl8265 => &[
                "iwlwifi-8265-36.ucode",
                "iwlwifi-8265-34.ucode",
                "iwlwifi-8265-22.ucode",
                "iwlwifi-8000C-36.ucode",
                "iwl-8265.ucode",
                "iwl8265.ucd",
            ],
            Self::Iwl9260 => &["iwl-9260-46.ucode", "iwl-9260.ucode"],
            Self::IwlQuZ9560Ax201 => &[
                // AC 9560 đời đầu (PCI ID 0x9DF0 / 0xA370): tên rút gọn <= 32 byte cho VFS.
                "iwl-9000-pu-b0-jf-b0-46.ucode",
                "iwlwifi-QuZ-a0-hr-b0-77.ucode",
                "iwlwifi-QuZ-a0-jf-b0-77.ucode",
                "iwl-ax201.ucode",
            ],
            Self::IwlAx200Cc => &[
                "iwlwifi-cc-a0-77.ucode",
                "iwlwifi-cc-a0-72.ucode",
                "iwl-ax200.ucode",
            ],
            Self::IwlAx210Ty => &[
                // iwlwifi-ty-a0-gf-a0-77.ucode không có sẵn trên kernel.org (404);
                // bản gần nhất có sẵn là -78.ucode (tải từ lumag/linux-firmware).
                "iwlwifi-ty-a0-gf-a0-78.ucode",
                "iwlwifi-ty-a0-gf-a0-77.ucode",
                "iwlwifi-ty-a0-gf-a0-89.ucode",
                "iwl-ax210.ucode",
            ],
            Self::IwlAx211So => &[
                "iwlwifi-so-a0-gf-a0-89.ucode",
                "iwlwifi-so-a0-hr-b0-89.ucode",
                "iwl-ax211.ucode",
            ],
        }
    }

    /// Danh sách firmware ứng viên nhận biết cả `device_id` PCI:
    /// Với AX201 (`device_id == 0x06F0`), chỉ thử `hr-b0` — KHÔNG fallback sang `jf-b0`
    /// (vốn dành cho AC 9560 `0x9DF0`/`0xA370` và gây `SW_ERR/HW_ERR` trên AX201).
    pub const fn firmware_candidates_with_device(self, device_id: u16) -> &'static [&'static str] {
        match (self, device_id) {
            (Self::IwlQuZ9560Ax201, 0x06F0) => &["iwlwifi-QuZ-a0-hr-b0-77.ucode"],
            _ => self.firmware_candidates(),
        }
    }

    /// Tên tệp PNVM (Platform NVM) tương ứng với họ silicon này, nếu có.
    /// Trả `None` cho các dòng cũ không dùng PNVM riêng (QuZ/AX201 và 이전).
    pub const fn pnvm_candidate(self) -> Option<&'static str> {
        match self {
            Self::IwlAx210Ty => Some("iwlwifi-ty-a0-gf-a0.pnvm"),
            Self::IwlAx211So => Some("iwlwifi-so-a0-gf-a0.pnvm"),
            _ => None,
        }
    }
}

/// Phân họ mờ (Fuzzy) silicon Realtek Wireless PCIe (`rtw88` / `rtw89`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RealtekSiliconFamily {
    Rtw8723d,
    Rtw8821c,
    Rtw8822b,
    Rtw8822c,
    Rtw8852a,
    Rtw8852b,
    Rtw8852c,
}

impl RealtekSiliconFamily {
    /// Nhận diện mờ theo PCI Device ID họ Realtek 802.11ac (`rtw88`) & Wi-Fi 6 (`rtw89`).
    pub const fn from_device_id(device_id: u16) -> Option<Self> {
        match device_id {
            0xD723 => Some(Self::Rtw8723d),
            0xB821 | 0xC821 => Some(Self::Rtw8821c),
            0xB822 => Some(Self::Rtw8822b),
            0xC822 | 0xC82F => Some(Self::Rtw8822c),
            0x8852 | 0xA85A => Some(Self::Rtw8852a),
            0xB852 | 0xB85B => Some(Self::Rtw8852b),
            0xC852 => Some(Self::Rtw8852c),
            _ => None,
        }
    }

    pub const fn firmware_candidates(self) -> &'static [&'static str] {
        match self {
            Self::Rtw8723d => &["rtw8723d_fw.bin"],
            Self::Rtw8821c => &["rtw8821c_fw.bin"],
            Self::Rtw8822b => &["rtw8822b_fw.bin"],
            Self::Rtw8822c => &["rtw8822c_fw.bin"],
            Self::Rtw8852a => &["rtw8852a_fw.bin"],
            Self::Rtw8852b => &["rtw8852b_fw.bin"],
            Self::Rtw8852c => &["rtw8852c_fw.bin"],
        }
    }
}

/// Giao diện đọc tệp trừu tượng theo từng chunk nhỏ (giúp tách unit test khỏi toàn bộ `Vfs` vật lý).
pub trait FirmwareBlobSource {
    /// Mở và sao chép toàn bộ nội dung của `(dir, filename)` vào `dst`.
    /// Trả về `Ok(Some(bytes_len))` nếu tìm thấy và nạp xong, `Ok(None)` nếu tệp chưa tồn tại.
    fn try_read_firmware(
        &mut self,
        dir: &str,
        filename: &str,
        dst: &mut [u8],
    ) -> Result<Option<usize>, FirmwareError>;
}

/// Tìm và nạp tệp firmware đầu tiên khớp trong `candidates` trên mọi thư mục chuẩn `FIRMWARE_SEARCH_DIRS`.
/// Trả về `(số_byte_đã_nạp, chỉ_số_ứng_viên_khớp)`.
pub fn load_first_matching_firmware<S: FirmwareBlobSource>(
    source: &mut S,
    candidates: &[&str],
    dst: &mut [u8],
) -> Result<(usize, usize), FirmwareError> {
    for (idx, &filename) in candidates.iter().enumerate() {
        if filename.is_empty() || filename.len() > 32 {
            continue;
        }
        for &dir in &FIRMWARE_SEARCH_DIRS {
            if let Some(len) = source.try_read_firmware(dir, filename, dst)? {
                return Ok((len, idx));
            }
        }
    }
    Err(FirmwareError::NotFound)
}

#[cfg(not(test))]
impl FirmwareBlobSource for crate::vfs::Vfs {
    fn try_read_firmware(
        &mut self,
        dir: &str,
        filename: &str,
        dst: &mut [u8],
    ) -> Result<Option<usize>, FirmwareError> {
        use crate::vfs::{File, NodeId};

        let mut roots = [NodeId::ROOT; 9];
        let root_count = self.active_mount_roots(&mut roots);

        for &mount_root in &roots[..root_count] {
            let Ok(dir_node) = self.lookup_path(mount_root, dir) else {
                continue;
            };
            let Ok(file_node) = self.lookup_path(dir_node, filename) else {
                continue;
            };
            let meta = self.stat(file_node).map_err(FirmwareError::IoError)?;
            if meta.is_dir {
                continue;
            }
            if meta.size == 0 {
                return Err(FirmwareError::EmptyFile);
            }
            if meta.size > dst.len() as u64 {
                return Err(FirmwareError::TooLarge {
                    file_size: meta.size,
                    buffer_capacity: dst.len(),
                });
            }

            let expected = meta.size as usize;
            let mut file = self.open(file_node).map_err(FirmwareError::IoError)?;
            let mut offset = 0usize;
            let mut chunk = [0u8; 512];

            while offset < expected {
                let want = (expected - offset).min(chunk.len());
                let n = file
                    .read(&mut chunk[..want])
                    .map_err(FirmwareError::IoError)?;
                if n == 0 {
                    break;
                }
                dst[offset..offset + n].copy_from_slice(&chunk[..n]);
                offset += n;
            }

            if offset == 0 {
                return Err(FirmwareError::EmptyFile);
            }
            return Ok(Some(offset));
        }
        Ok(None)
    }
}

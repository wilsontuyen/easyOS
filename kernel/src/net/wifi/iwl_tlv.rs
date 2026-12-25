//! Bộ phân tích tệp vi mã TLV (`.ucode`) của Intel Wireless (`iwlwifi`) thuần `#![no_std]`, không `alloc`.
//!
//! Hỗ trợ đầy đủ cấu trúc `.ucode` của dòng **Intel Dual Band Wireless-AC 8265** (`iwlwifi-8265-36.ucode`)
//! cũng như toàn bộ họ Gen 1 / Gen 2 (`7260`, `7265D`, `8260`, `8265`, `9260`, `9560`, `AX200`, `AX210`):
//! - Xác minh chữ ký `0x0000_0000` + `"IWL\n"` (`0x0A4C_5749`), trích xuất chuỗi phiên bản human-readable,
//!   số lượng CPU (`NUM_OF_CPU`: CPU1 LMAC + CPU2 UMAC trên AC 8265) và cấu hình `PHY_SKU`.
//! - Bóc tách không sao chép (zero-copy offsets) cho cả nhánh `SECURE_SEC_RT`/`SECURE_SEC_INIT` (26/27,
//!   dùng trên AC 8265 có Boot ROM Inspector) lẫn `SEC_RT`/`SEC_INIT` (19/20) và `INST`/`DATA` cổ điển (1..4).
//! - Nhận diện vạch ngăn `CPU1_CPU2_SEPARATOR_SECTION` (`0xFFFF_FFFE`) và `PAGING_SEPARATOR_SECTION` (`0xFFFF_FFFD`).

#![allow(dead_code)]

pub const IWL_TLV_UCODE_MAGIC: u32 = 0x0A4C_5749; // "IWL\n" (little-endian)
pub const IWL_TLV_HEADER_LEN: usize = 88;
/// Số section tối đa trong một tập firmware. Firmware Gen 2 (`-77.ucode`) có
/// tới 18 section RT, nên 32 (giới hạn cũ của Gen 1) không đủ.
pub const MAX_FW_SECTIONS: usize = 96;

/// Mã dấu phân tách đặc biệt trong trường `sram_offset` của các section `TLV_SEC_RT` / `TLV_SEC_INIT`:
/// - Trên firmware thực tế của Intel (`iwlwifi-8265-36.ucode`), vạch ngăn CPU1/CPU2 là `0xFFFF_CCCC`
///   và vạch ngăn UMAC DRAM Paging là `0xAAAA_BBBB`.
/// - Chấp nhận đồng thời cả hằng số tượng trưng `0xFFFF_FFFE` / `0xFFFF_FFFD` trong các vector thử nghiệm.
pub const CPU1_CPU2_SEPARATOR_SECTION: u32 = 0xFFFF_CCCC;
pub const PAGING_SEPARATOR_SECTION: u32 = 0xAAAA_BBBB;
const ALT_CPU_SEPARATOR: u32 = 0xFFFF_FFFE;
const ALT_PAGING_SEPARATOR: u32 = 0xFFFF_FFFD;

/// Địa chỉ SRAM mặc định cho định dạng TLV cổ điển (`TLV_INST` / `TLV_DATA`).
pub const LEGACY_INST_SRAM_OFFSET: u32 = 0x0000_0000;
pub const LEGACY_DATA_SRAM_OFFSET: u32 = 0x0080_0000;

// Các mã loại bản ghi TLV (`enum iwl_ucode_tlv_type` chuẩn trong `drivers/net/wireless/intel/iwlwifi/fw/file.h`).
const TLV_INST: u32 = 1;
const TLV_DATA: u32 = 2;
const TLV_INIT: u32 = 3;
const TLV_INIT_DATA: u32 = 4;
const TLV_FLAGS: u32 = 18;
const TLV_SEC_RT: u32 = 19;
const TLV_SEC_INIT: u32 = 20;
const TLV_SEC_WOWLAN: u32 = 21;
const TLV_DEF_CALIB: u32 = 22;
const TLV_PHY_SKU: u32 = 23;
const TLV_SECURE_SEC_RT: u32 = 26;
const TLV_NUM_OF_CPU: u32 = 27;
const TLV_API_CHANGES_SET: u32 = 29;
const TLV_ENABLED_CAPA: u32 = 30;
const TLV_N_SCAN_CHANNELS: u32 = 31;
const TLV_IML: u32 = 52;
const TLV_CMD_VERSIONS: u32 = 48;
const CAPA_DQA_SUPPORT_BIT: u32 = 1 << 12;
pub const DEFAULT_N_SCAN_CHANNELS: u8 = 40;
pub const MAX_N_SCAN_CHANNELS: u8 = 64;

// Các cờ `TLV_API_CHANGES_SET (29)` dùng cho dòng 7000/8000/9000 (`if_iwmreg.h`)
pub const IWL_API_WIFI_MCC_UPDATE: usize = 9;
pub const IWL_API_LQ_SS_PARAMS: usize = 18;
pub const IWL_API_EXT_SCAN_PRIORITY: usize = 24;
pub const IWL_API_STA_TYPE: usize = 30;
pub const IWL_API_ADAPTIVE_DWELL: usize = 32;
pub const IWL_API_QUOTA_LOW_LATENCY: usize = 38;
pub const IWL_API_ADAPTIVE_DWELL_V2: usize = 42;
pub const IWL_API_SCAN_EXT_CHAN_VER: usize = 58;

// Các cờ `TLV_ENABLED_CAPA (30)` dùng cho dòng 7000/8000/9000 (`if_iwmreg.h`)
pub const IWL_CAPA_LAR_SUPPORT: usize = 1;
pub const IWL_CAPA_UMAC_SCAN: usize = 2;
pub const IWL_CAPA_DS_PARAM_SET_IE: usize = 9;
pub const IWL_CAPA_WFA_TPC_REP_IE: usize = 10;
pub const IWL_CAPA_DQA_SUPPORT: usize = 12;
pub const IWL_CAPA_LAR_MULTI_MCC: usize = 29;
pub const IWL_CAPA_SOC_LATENCY_SUPPORT: usize = 37;
pub const IWL_CAPA_BINDING_CDB_SUPPORT: usize = 39;
pub const IWL_CAPA_CDB_SUPPORT: usize = 40;
pub const IWL_CAPA_ULTRA_HB_CHANNELS: usize = 48;
pub const IWL_CAPA_MULTI_QUEUE_RX: usize = 68;
pub const IWL_CAPA_LAR_SUPPORT_V3: usize = 73;
pub const IWL_CAPA_CT_KILL_BY_FW: usize = 74;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TlvParseError {
    /// Tệp ngắn hơn header chuẩn 88 byte.
    BufferTooShort,
    /// Không khớp magic `0x0000_0000` + `"IWL\n"` (`0x0A4C_5749`).
    BadMagic,
    /// Một bản ghi TLV khai báo độ dài vượt quá cuối tệp (tệp bị cắt cụt / hỏng).
    TruncatedTlv { offset: usize, tlv_type: u32, tlv_len: u32 },
    /// Bản ghi `SEC_*` có độ dài `< 4` byte (thiếu trường `sram_offset`).
    MalformedSection { offset: usize, tlv_type: u32 },
    /// Số lượng section vượt quá giới hạn tĩnh `MAX_FW_SECTIONS`.
    TooManySections,
    /// Tệp `.ucode` không chứa bất kỳ section thực thi Runtime nào.
    MissingRuntimeImage,
}

/// Mô tả một phân đoạn bộ nhớ (section) của ảnh vi mã trỏ trực tiếp vào buffer gốc (`blob[data_offset..data_offset+data_len]`).
///
/// `data_offset` / `data_len` dùng `u32` (không phải `usize`) để giữ `FwSection` nhỏ (16 byte),
/// giúp `FwSectionSet` với `MAX_FW_SECTIONS = 96` (~1,5 KiB) vẫn an toàn trên stack 16 KiB của syscall/GUI.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FwSection {
    /// Địa chỉ đích trong SRAM thiết bị (hoặc địa chỉ header Boot ROM Inspector trên 8000/8265).
    pub sram_offset: u32,
    /// Vị trí bắt đầu payload nhị phân bên trong buffer `.ucode`.
    pub data_offset: u32,
    /// Độ dài payload nhị phân (byte).
    pub data_len: u32,
    /// Chỉ số vi xử lý nội bộ trên card Wi-Fi: `0` = CPU1 (LMAC), `1` = CPU2 (UMAC trên AC 8265).
    pub cpu_index: u8,
    /// `true` nếu đây là phân đoạn nằm sau `PAGING_SEPARATOR_SECTION` (giữ trong DRAM host cho UMAC paging).
    pub is_paging: bool,
}

impl FwSection {
    pub const EMPTY: Self = Self {
        sram_offset: 0,
        data_offset: 0,
        data_len: 0,
        cpu_index: 0,
        is_paging: false,
    };

    #[inline]
    pub fn slice<'a>(&self, blob: &'a [u8]) -> &'a [u8] {
        let start = self.data_offset as usize;
        let end = start + self.data_len as usize;
        &blob[start..end]
    }
}

/// Tập hợp các section của một pha nạp (`INIT` hiệu chuẩn RF ban đầu, hoặc `RT` vận hành chính).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FwSectionSet {
    pub sections: [FwSection; MAX_FW_SECTIONS],
    pub count: usize,
    /// `true` nếu tập section đến từ `TLV_SECURE_SEC_*` (có chữ ký RSA cho Boot ROM Inspector 8000/8265+).
    pub is_secured: bool,
    cpu_cursor: u8,
    paging_mode: bool,
}

impl FwSectionSet {
    pub const EMPTY: Self = Self {
        sections: [FwSection::EMPTY; MAX_FW_SECTIONS],
        count: 0,
        is_secured: false,
        cpu_cursor: 0,
        paging_mode: false,
    };

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn active_sections(&self) -> &[FwSection] {
        &self.sections[..self.count]
    }

    fn reset_for_secure_override(&mut self) {
        *self = Self::EMPTY;
        self.is_secured = true;
    }

    fn push_raw(
        &mut self,
        sram_offset: u32,
        data_offset: u32,
        data_len: u32,
    ) -> Result<(), TlvParseError> {
        if sram_offset == CPU1_CPU2_SEPARATOR_SECTION || sram_offset == ALT_CPU_SEPARATOR {
            self.cpu_cursor = self.cpu_cursor.saturating_add(1);
            self.paging_mode = false;
            return Ok(());
        }
        if sram_offset == PAGING_SEPARATOR_SECTION || sram_offset == ALT_PAGING_SEPARATOR {
            self.paging_mode = true;
            return Ok(());
        }
        if self.count >= MAX_FW_SECTIONS {
            return Err(TlvParseError::TooManySections);
        }
        self.sections[self.count] = FwSection {
            sram_offset,
            data_offset,
            data_len,
            cpu_index: self.cpu_cursor,
            is_paging: self.paging_mode,
        };
        self.count += 1;
        Ok(())
    }
}

/// Một bản ghi phiên bản lệnh firmware (`struct iwx_fw_cmd_version` trong if_iwxreg.h).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IwxFwCmdVersion {
    pub cmd: u8,
    pub group: u8,
    pub cmd_ver: u8,
    pub notif_ver: u8,
}

const MAX_CMD_VERSIONS: usize = 256;

impl IwxFwCmdVersion {
    pub const EMPTY: Self = Self {
        cmd: 0,
        group: 0,
        cmd_ver: 0,
        notif_ver: 0,
    };
}

/// Kết quả bóc tách hoàn chỉnh một tệp `.ucode` của Intel Wireless.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ParsedIwlFirmware {
    pub human_readable: [u8; 64],
    pub human_len: usize,
    pub raw_ver: u32,
    pub build: u32,
    pub num_cpus: u8,
    pub flags: u32,
    pub phy_sku: u32,
    pub dqa_supported: bool,
    pub n_scan_channels: u8,
    pub api_flags: [u32; 4],
    pub capa_flags: [u32; 4],
    pub init_calib_flow: u32,
    pub init_calib_event: u32,
    pub rt_calib_flow: u32,
    pub rt_calib_event: u32,
    /// Offset và độ dài của ảnh Image Loader (IML, TLV type 52) trong buffer blob gốc.
    /// Chỉ có giá trị khi firmware chứa section IML (phổ biến trên Gen 3 / AX210+).
    pub iml_offset: u32,
    pub iml_len: u32,
    pub cmd_versions: [IwxFwCmdVersion; MAX_CMD_VERSIONS],
    pub cmd_versions_count: usize,
    pub init_img: FwSectionSet,
    pub rt_img: FwSectionSet,
}

impl ParsedIwlFirmware {
    pub fn version_str(&self) -> &str {
        core::str::from_utf8(&self.human_readable[..self.human_len]).unwrap_or("unknown")
    }

    #[inline]
    pub const fn has_api(&self, bit: usize) -> bool {
        let word = bit / 32;
        let shift = bit % 32;
        word < 4 && ((self.api_flags[word] >> shift) & 1) != 0
    }

    #[inline]
    pub const fn has_capa(&self, bit: usize) -> bool {
        let word = bit / 32;
        let shift = bit % 32;
        word < 4 && ((self.capa_flags[word] >> shift) & 1) != 0
    }

    /// Tra cứu phiên bản lệnh firmware (`cmd_ver`) cho cặp (group, cmd) từ TLV_CMD_VERSIONS.
    /// Trả về `None` nếu không có bản ghi phù hợp.
    #[inline]
    pub fn lookup_cmd_ver(&self, group: u8, cmd: u8) -> Option<u8> {
        let mut i = 0;
        while i < self.cmd_versions_count {
            let entry = self.cmd_versions[i];
            if entry.group == group && entry.cmd == cmd {
                return Some(entry.cmd_ver);
            }
            i += 1;
        }
        None
    }

    /// Tra cứu phiên bản thông báo (`notif_ver`) cho cặp (group, cmd) từ TLV_CMD_VERSIONS.
    /// Dùng để biết phiên bản phản hồi của lệnh (ví dụ `TX_CMD` để chọn định dạng rate_n_flags).
    #[inline]
    pub fn lookup_notif_ver(&self, group: u8, cmd: u8) -> Option<u8> {
        let mut i = 0;
        while i < self.cmd_versions_count {
            let entry = self.cmd_versions[i];
            if entry.group == group && entry.cmd == cmd {
                return Some(entry.notif_ver);
            }
            i += 1;
        }
        None
    }

    /// Trả về slice zero-copy của ảnh Image Loader (IML) trong buffer `.ucode` gốc,
    /// hoặc `None` nếu tệp không chứa section IML (iml_len == 0).
    #[inline]
    pub fn iml_slice<'a>(&self, blob: &'a [u8]) -> Option<&'a [u8]> {
        if self.iml_len == 0 {
            return None;
        }
        let start = self.iml_offset as usize;
        let end = start.checked_add(self.iml_len as usize)?;
        if end > blob.len() {
            return None;
        }
        Some(&blob[start..end])
    }
}

/// Phân tích toàn bộ tệp `.ucode` trong `blob` mà không cấp phát động hay sao chép payload.
pub fn parse_iwl_ucode(blob: &[u8]) -> Result<ParsedIwlFirmware, TlvParseError> {
    if blob.len() < IWL_TLV_HEADER_LEN {
        return Err(TlvParseError::BufferTooShort);
    }

    let zero = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]);
    let magic = u32::from_le_bytes([blob[4], blob[5], blob[6], blob[7]]);
    if zero != 0 || magic != IWL_TLV_UCODE_MAGIC {
        return Err(TlvParseError::BadMagic);
    }

    let mut human = [0u8; 64];
    human.copy_from_slice(&blob[8..72]);
    let mut human_len = human
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(64);
    while human_len > 0 && matches!(human[human_len - 1], b' ' | b'\n' | b'\r' | b'\t') {
        human_len -= 1;
    }

    let raw_ver = u32::from_le_bytes([blob[72], blob[73], blob[74], blob[75]]);
    let build = u32::from_le_bytes([blob[76], blob[77], blob[78], blob[79]]);

    let mut parsed = ParsedIwlFirmware {
        human_readable: human,
        human_len,
        raw_ver,
        build,
        num_cpus: 1,
        flags: 0,
        phy_sku: 0,
        dqa_supported: false,
        n_scan_channels: DEFAULT_N_SCAN_CHANNELS,
        api_flags: [0; 4],
        capa_flags: [0; 4],
        init_calib_flow: 0,
        init_calib_event: 0,
        rt_calib_flow: 0,
        rt_calib_event: 0,
        iml_offset: 0,
        iml_len: 0,
        cmd_versions: [IwxFwCmdVersion::EMPTY; MAX_CMD_VERSIONS],
        cmd_versions_count: 0,
        init_img: FwSectionSet::EMPTY,
        rt_img: FwSectionSet::EMPTY,
    };

    // Legacy INST/DATA (cố định tối đa 2 mục: INST + DATA) để tránh tốn stack
    // với FwSectionSet đầy đủ khi xử lý firmware Gen 1 cũ chỉ có INST/DATA.
    let mut legacy_rt: [FwSection; 2] = [FwSection::EMPTY; 2];
    let mut legacy_rt_count: usize = 0;
    let mut legacy_init: [FwSection; 2] = [FwSection::EMPTY; 2];
    let mut legacy_init_count: usize = 0;

    let mut pos = IWL_TLV_HEADER_LEN;
    while pos < blob.len() {
        if blob.len() - pos < 8 {
            return Err(TlvParseError::TruncatedTlv {
                offset: pos,
                tlv_type: 0,
                tlv_len: (blob.len() - pos) as u32,
            });
        }

        let tlv_type = u32::from_le_bytes([blob[pos], blob[pos + 1], blob[pos + 2], blob[pos + 3]]);
        let tlv_len =
            u32::from_le_bytes([blob[pos + 4], blob[pos + 5], blob[pos + 6], blob[pos + 7]]);
        let val_start = pos + 8;
        let val_end = val_start
            .checked_add(tlv_len as usize)
            .ok_or(TlvParseError::TruncatedTlv {
                offset: pos,
                tlv_type,
                tlv_len,
            })?;

        if val_end > blob.len() {
            return Err(TlvParseError::TruncatedTlv {
                offset: pos,
                tlv_type,
                tlv_len,
            });
        }

        let val = &blob[val_start..val_end];

        match tlv_type {
            TLV_INST => {
                if legacy_rt_count < 2 {
                    legacy_rt[legacy_rt_count] = FwSection {
                        sram_offset: LEGACY_INST_SRAM_OFFSET,
                        data_offset: val_start as u32,
                        data_len: val.len() as u32,
                        cpu_index: 0,
                        is_paging: false,
                    };
                    legacy_rt_count += 1;
                }
            }
            TLV_DATA => {
                if legacy_rt_count < 2 {
                    legacy_rt[legacy_rt_count] = FwSection {
                        sram_offset: LEGACY_DATA_SRAM_OFFSET,
                        data_offset: val_start as u32,
                        data_len: val.len() as u32,
                        cpu_index: 0,
                        is_paging: false,
                    };
                    legacy_rt_count += 1;
                }
            }
            TLV_INIT => {
                if legacy_init_count < 2 {
                    legacy_init[legacy_init_count] = FwSection {
                        sram_offset: LEGACY_INST_SRAM_OFFSET,
                        data_offset: val_start as u32,
                        data_len: val.len() as u32,
                        cpu_index: 0,
                        is_paging: false,
                    };
                    legacy_init_count += 1;
                }
            }
            TLV_INIT_DATA => {
                if legacy_init_count < 2 {
                    legacy_init[legacy_init_count] = FwSection {
                        sram_offset: LEGACY_DATA_SRAM_OFFSET,
                        data_offset: val_start as u32,
                        data_len: val.len() as u32,
                        cpu_index: 0,
                        is_paging: false,
                    };
                    legacy_init_count += 1;
                }
            }
            TLV_SEC_RT => {
                if !parsed.rt_img.is_secured {
                    parse_sec_record(&mut parsed.rt_img, pos, tlv_type, val_start, val)?;
                }
            }
            TLV_SEC_INIT => {
                if !parsed.init_img.is_secured {
                    parse_sec_record(&mut parsed.init_img, pos, tlv_type, val_start, val)?;
                }
            }
            TLV_SECURE_SEC_RT => {
                if !parsed.rt_img.is_secured {
                    parsed.rt_img.reset_for_secure_override();
                }
                parse_sec_record(&mut parsed.rt_img, pos, tlv_type, val_start, val)?;
            }
            TLV_NUM_OF_CPU if val.len() >= 4 => {
                let cpus = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                parsed.num_cpus = cpus.clamp(1, 2) as u8;
            }
            TLV_FLAGS if val.len() >= 4 => {
                parsed.flags = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
            }
            TLV_PHY_SKU if val.len() >= 4 => {
                parsed.phy_sku = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
            }
            TLV_DEF_CALIB if val.len() >= 12 => {
                let ucode_type = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                let flow = u32::from_le_bytes([val[4], val[5], val[6], val[7]]);
                let event = u32::from_le_bytes([val[8], val[9], val[10], val[11]]);
                if ucode_type == 0 {
                    parsed.rt_calib_flow = flow;
                    parsed.rt_calib_event = event;
                } else if ucode_type == 1 {
                    parsed.init_calib_flow = flow;
                    parsed.init_calib_event = event;
                }
            }
            TLV_API_CHANGES_SET if val.len() >= 8 => {
                let idx = u32::from_le_bytes([val[0], val[1], val[2], val[3]]) as usize;
                let api = u32::from_le_bytes([val[4], val[5], val[6], val[7]]);
                if idx < parsed.api_flags.len() {
                    parsed.api_flags[idx] |= api;
                }
            }
            TLV_ENABLED_CAPA if val.len() >= 8 => {
                let idx = u32::from_le_bytes([val[0], val[1], val[2], val[3]]) as usize;
                let capa = u32::from_le_bytes([val[4], val[5], val[6], val[7]]);
                if idx < parsed.capa_flags.len() {
                    parsed.capa_flags[idx] |= capa;
                }
                if idx == 0 && (capa & CAPA_DQA_SUPPORT_BIT) != 0 {
                    parsed.dqa_supported = true;
                }
            }
            TLV_N_SCAN_CHANNELS if val.len() >= 4 => {
                let n = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
                parsed.n_scan_channels = n.clamp(1, MAX_N_SCAN_CHANNELS as u32) as u8;
            }
            TLV_IML => {
                // Payload của TLV_IML (type 52) chính là toàn bộ ảnh nhị phân IML
                // (Image Loader), KHÔNG có 8-byte header offset/len ở đầu.
                parsed.iml_offset = val_start as u32;
                parsed.iml_len = val.len() as u32;
            }
            TLV_CMD_VERSIONS => {
                // Mỗi entry là 4 byte (cmd, group, cmd_ver, notif_ver).
                let n = val.len() / 4;
                let limit = parsed.cmd_versions.len().min(n);
                for i in 0..limit {
                    let off = i * 4;
                    parsed.cmd_versions[i] = IwxFwCmdVersion {
                        cmd: val[off],
                        group: val[off + 1],
                        cmd_ver: val[off + 2],
                        notif_ver: val[off + 3],
                    };
                }
                parsed.cmd_versions_count = limit;
            }
            TLV_SEC_WOWLAN | _ => {
                // Bỏ qua an toàn các bản ghi WoWLAN hoặc metadata mở rộng khác.
            }
        }

        let aligned_len = ((tlv_len as usize) + 3) & !3;
        pos = val_start.saturating_add(aligned_len);
    }

    if parsed.rt_img.is_empty() && legacy_rt_count > 0 {
        for i in 0..legacy_rt_count {
            parsed.rt_img.sections[i] = legacy_rt[i];
        }
        parsed.rt_img.count = legacy_rt_count;
    }
    if parsed.init_img.is_empty() && legacy_init_count > 0 {
        for i in 0..legacy_init_count {
            parsed.init_img.sections[i] = legacy_init[i];
        }
        parsed.init_img.count = legacy_init_count;
    }

    // Nếu header không có TLV_NUM_OF_CPU nhưng có vạch chia CPU2 trong RT image thì tự nâng lên 2 CPU.
    if parsed.num_cpus < 2
        && parsed
            .rt_img
            .active_sections()
            .iter()
            .any(|s| s.cpu_index >= 1)
    {
        parsed.num_cpus = 2;
    }

    // Dòng 8000 / AC 8265 đặt chữ ký RSA CSS ngay ở section đầu tiên tại SRAM 0x404000 / 0x405000 + Paging CSS 0x440000.
    if parsed
        .rt_img
        .active_sections()
        .iter()
        .any(|s| s.sram_offset == 0x0040_4000 || s.sram_offset == 0x0044_0000)
    {
        parsed.rt_img.is_secured = true;
    }
    if parsed
        .init_img
        .active_sections()
        .iter()
        .any(|s| s.sram_offset == 0x0040_4000 || s.sram_offset == 0x0044_0000)
    {
        parsed.init_img.is_secured = true;
    }

    if parsed.rt_img.is_empty() {
        return Err(TlvParseError::MissingRuntimeImage);
    }

    Ok(parsed)
}

fn parse_sec_record(
    target: &mut FwSectionSet,
    tlv_pos: usize,
    tlv_type: u32,
    val_start: usize,
    val: &[u8],
) -> Result<(), TlvParseError> {
    if val.len() < 4 {
        return Err(TlvParseError::MalformedSection {
            offset: tlv_pos,
            tlv_type,
        });
    }
    let sram_offset = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
    target.push_raw(
        sram_offset,
        (val_start + 4) as u32,
        (val.len() - 4) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_fw(name: &str) -> Vec<u8> {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let direct = std::path::Path::new(manifest_dir)
            .join("tools")
            .join("firmware")
            .join("wifi")
            .join(name);
        let path = if direct.exists() {
            direct
        } else {
            std::path::Path::new(manifest_dir)
                .join("..")
                .join("tools")
                .join("firmware")
                .join("wifi")
                .join(name)
        };
        std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {:?}: {}", path, e))
    }

    #[test]
    fn parse_real_firmware_files() {
        let names = [
            "iwlwifi-8265-36.ucode",
            "iwlwifi-QuZ-a0-hr-b0-77.ucode",
            "iwlwifi-QuZ-a0-jf-b0-77.ucode",
        ];
        for name in names {
            let blob = read_fw(name);
            let p = parse_iwl_ucode(&blob).expect(&format!("parse_iwl_ucode({}) thất bại", name));

            let mut n_lmac = 0usize;
            let mut n_umac = 0usize;
            let mut n_paging = 0usize;
            for sec in p.rt_img.active_sections() {
                if sec.is_paging {
                    n_paging += 1;
                } else if sec.cpu_index == 0 {
                    n_lmac += 1;
                } else if sec.cpu_index == 1 {
                    n_umac += 1;
                }
            }

            println!(
                "PARSE_OK {} len={} ver={} build={} cpus={} lmac={} umac={} paging={} init={} phy_sku=0x{:08x} n_scan={}",
                name,
                blob.len(),
                p.version_str(),
                p.raw_ver,
                p.num_cpus,
                n_lmac,
                n_umac,
                n_paging,
                p.init_img.count,
                p.phy_sku,
                p.n_scan_channels
            );

            assert!(p.rt_img.count > 0, "{} không có section RT", name);
            assert!(p.phy_sku != 0, "{} phy_sku bằng 0", name);
        }
    }

    #[test]
    fn parse_gen2_cmd_versions_includes_rlc_and_tlc() {
        for name in [
            "iwlwifi-QuZ-a0-hr-b0-77.ucode",
            "iwlwifi-QuZ-a0-jf-b0-77.ucode",
        ] {
            let blob = read_fw(name);
            let p = parse_iwl_ucode(&blob).expect("parse_iwl_ucode Gen 2");
            assert!(
                p.cmd_versions_count > 64,
                "{}: cmd_versions_count ({}) bị cắt cụt ở 64",
                name,
                p.cmd_versions_count
            );
            assert_eq!(p.lookup_cmd_ver(0x01, 0x08), Some(4), "{}: PHY_CONTEXT ver", name);
            assert_eq!(p.lookup_cmd_ver(0x05, 0x08), Some(2), "{}: RLC_CONFIG ver", name);
            assert_eq!(p.lookup_cmd_ver(0x05, 0x0F), Some(4), "{}: TLC_MNG_CONFIG ver", name);
            assert_eq!(p.lookup_cmd_ver(0x05, 0x17), Some(3), "{}: SCD_QUEUE_CFG_V3 ver", name);
        }
    }

    #[test]
    fn parse_gen3_ty_a0_gf_a0_78_has_iml_and_rt() {
        let blob = read_fw("iwlwifi-ty-a0-gf-a0-78.ucode");
        let p = parse_iwl_ucode(&blob).expect(&format!("parse_iwl_ucode(78) thất bại"));

        assert!(p.rt_img.count > 0, "78.ucode không có section RT");
        assert!(p.phy_sku != 0, "78.ucode phy_sku bằng 0");
        // Firmware Gen 3 (AX210+) phải chứa ảnh Image Loader (IML, TLV type 52).
        assert!(
            p.iml_len > 0,
            "78.ucode không chứa section IML (iml_len={})",
            p.iml_len
        );
        assert!(
            p.iml_len > 1024,
            "78.ucode iml_len ({}) quá nhỏ, không phải ảnh IML thật",
            p.iml_len
        );
        assert!(
            p.iml_slice(&blob).is_some(),
            "78.ucode iml_slice() trả về None"
        );
        println!(
            "PARSE_GEN3_OK 78 len={} ver={} build={} cpus={} rt={} init={} iml_off=0x{:08x} iml_len={} phy_sku=0x{:08x}",
            blob.len(),
            p.version_str(),
            p.raw_ver,
            p.num_cpus,
            p.rt_img.count,
            p.init_img.count,
            p.iml_offset,
            p.iml_len,
            p.phy_sku
        );
    }

    #[test]
    fn dump_gen3_ty_a0_gf_a0_78_tlv_sections() {
        let blob = read_fw("iwlwifi-ty-a0-gf-a0-78.ucode");
        let p = parse_iwl_ucode(&blob).expect("parse_iwl_ucode(78) dump failed");

        println!("=== GEN 3 TLV SECTION DUMP: iwlwifi-ty-a0-gf-a0-78.ucode ===");
        println!("File len: {} bytes", blob.len());
        println!("Version: {} (raw=0x{:08x}, build={})", p.version_str(), p.raw_ver, p.build);
        println!("Num CPUs: {}", p.num_cpus);
        println!("PHY SKU: 0x{:08x}", p.phy_sku);
        println!("IML: offset=0x{:08x} len={}", p.iml_offset, p.iml_len);
        println!("RT sections: {}", p.rt_img.count);
        println!("INIT sections: {}", p.init_img.count);
        println!();

        println!("--- RT sections ---");
        for (i, sec) in p.rt_img.active_sections().iter().enumerate() {
            let raw = sec.slice(&blob);
            println!(
                "  RT[{}] sram=0x{:08X} data_off=0x{:08X} data_len={} cpu={} paging={} first4=0x{:08X}",
                i,
                sec.sram_offset,
                sec.data_offset,
                sec.data_len,
                sec.cpu_index,
                sec.is_paging,
                if raw.len() >= 4 {
                    u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                } else {
                    0
                }
            );
        }

        println!("--- INIT sections ---");
        for (i, sec) in p.init_img.active_sections().iter().enumerate() {
            let raw = sec.slice(&blob);
            println!(
                "  INIT[{}] sram=0x{:08X} data_off=0x{:08X} data_len={} cpu={} paging={} first4=0x{:08X}",
                i,
                sec.sram_offset,
                sec.data_offset,
                sec.data_len,
                sec.cpu_index,
                sec.is_paging,
                if raw.len() >= 4 {
                    u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
                } else {
                    0
                }
            );
        }

        println!("=== END TLV SECTION DUMP ===");

        // Sanity checks
        assert!(p.rt_img.count > 0, "No RT sections found");
        assert!(p.iml_len > 0, "No IML section found");
    }
}

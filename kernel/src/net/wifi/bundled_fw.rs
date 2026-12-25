//! Kho vi mã Wi-Fi nhúng sẵn trực tiếp trong nhân / ảnh đĩa `.iso` của Easy OS.
//!
//! Nhờ nhúng sẵn tệp gốc trong `.rodata`, khi người dùng ghi `.iso` ra USB hoặc đĩa CD/DVD và boot
//! trực tiếp ở chế độ Live (hoặc sau khi cài lên ổ cứng NVMe/SATA), driver có thể nạp thẳng firmware
//! vào chip Wi-Fi ngay trong `network::init()` mà không đòi hỏi chép tệp thủ công vào phân vùng FAT32.
//! Nếu người dùng có đặt tệp `.ucode` mới hơn trong `/firmware/wifi/` trên ổ đĩa `Vfs`, hệ thống vẫn hỗ trợ
//! nạp bổ sung cho các dòng chip khác.

#![allow(dead_code)]

/// Vi mã chính thức của Intel cho **Intel Dual Band Wireless-AC 8265** (`36.c8e8e144.0`, Gen 1 FH).
pub static IWLWIFI_8265_36_UCODE: &[u8] =
    include_bytes!("../../../../tools/firmware/wifi/iwlwifi-8265-36.ucode");

/// Vi mã chính thức của Intel cho **Intel Wireless-AC 9560 / Wi-Fi 6 AX201** (dòng QuZ, Gen 2 TFH).
pub static IWLWIFI_QUZ_A0_HR_B0_77_UCODE: &[u8] =
    include_bytes!("../../../../tools/firmware/wifi/iwlwifi-QuZ-a0-hr-b0-77.ucode");

/// Vi mã chính thức của Intel cho **Intel Wireless-AC 9560 / Wi-Fi 6 AX201** (dòng QuZ, Gen 2 TFH).
pub static IWLWIFI_QUZ_A0_JF_B0_77_UCODE: &[u8] =
    include_bytes!("../../../../tools/firmware/wifi/iwlwifi-QuZ-a0-jf-b0-77.ucode");

/// Vi mã chính thức của Intel cho **Intel Wi-Fi 6E AX210** (dòng Typhoon Peak, Gen 3 / 22560+).
/// Lưu ý: `iwlwifi-ty-a0-gf-a0-77.ucode` không tồn tại trên kernel.org (HTTP 404);
/// bản gần nhất có sẵn là `-78.ucode` (tải từ lumag/linux-firmware), tương thích bộ lệnh MVM API -77.
pub static IWLWIFI_TY_A0_GF_A0_78_UCODE: &[u8] =
    include_bytes!("../../../../tools/firmware/wifi/iwlwifi-ty-a0-gf-a0-78.ucode");

/// Platform NVM (PNVM) cho Intel Wi-Fi 6E AX210 (ty-a0-gf-a0).
pub static IWLWIFI_TY_A0_GF_A0_PNVM: &[u8] =
    include_bytes!("../../../../tools/firmware/wifi/iwlwifi-ty-a0-gf-a0.pnvm");

/// Tra cứu firmware tích hợp sẵn khớp với danh sách ứng viên của dòng silicon hiện tại.
pub fn lookup_bundled_firmware(candidates: &[&str]) -> Option<(&'static str, &'static [u8])> {
    for &name in candidates {
        if name.eq_ignore_ascii_case("iwlwifi-8265-36.ucode") {
            return Some(("iwlwifi-8265-36.ucode", IWLWIFI_8265_36_UCODE));
        }
        if name.eq_ignore_ascii_case("iwlwifi-QuZ-a0-hr-b0-77.ucode") {
            return Some(("iwlwifi-QuZ-a0-hr-b0-77.ucode", IWLWIFI_QUZ_A0_HR_B0_77_UCODE));
        }
        if name.eq_ignore_ascii_case("iwlwifi-QuZ-a0-jf-b0-77.ucode") {
            return Some(("iwlwifi-QuZ-a0-jf-b0-77.ucode", IWLWIFI_QUZ_A0_JF_B0_77_UCODE));
        }
        if name.eq_ignore_ascii_case("iwlwifi-ty-a0-gf-a0-78.ucode") {
            return Some(("iwlwifi-ty-a0-gf-a0-78.ucode", IWLWIFI_TY_A0_GF_A0_78_UCODE));
        }
    }
    None
}

/// Tra cứu Platform NVM (PNVM) nhúng sẵn khớp với tên tệp PNVM của dòng silicon hiện tại.
/// Trả `Some((tên_tệp, data))` nếu tìm thấy, `None` nếu dòng silicon không dùng PNVM
/// hoặc tệp PNVM chưa được nhúng sẵn.
pub fn lookup_bundled_pnvm(pnvm_name: &str) -> Option<(&'static str, &'static [u8])> {
    if pnvm_name.eq_ignore_ascii_case("iwlwifi-ty-a0-gf-a0.pnvm") {
        return Some(("iwlwifi-ty-a0-gf-a0.pnvm", IWLWIFI_TY_A0_GF_A0_PNVM));
    }
    if pnvm_name.eq_ignore_ascii_case("iwlwifi-so-a0-gf-a0.pnvm") {
        return Some(("iwlwifi-so-a0-gf-a0.pnvm", IWLWIFI_TY_A0_GF_A0_PNVM));
    }
    None
}

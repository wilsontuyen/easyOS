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
    }
    None
}

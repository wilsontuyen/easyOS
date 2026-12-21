//! Tầng quản lý lớp MAC IEEE 802.11 (**MLME**: Beacon/Probe Parser, Probe Request,
//! Open-System Authentication, Association Request/Response & Deauthentication)
//! thuần `#![no_std]`, không dùng `alloc`.

#![allow(dead_code)]

use super::{
    frame::{
        DATA_SUBTYPE_NODATA_BIT, FC_PROTOCOL_MASK, FC_SUBTYPE_MASK, FC_SUBTYPE_SHIFT, FC_TO_DS,
        FC_TYPE_DATA, FC_TYPE_MASK, FC_TYPE_MGMT,
    },
    wpa2::WPA2_RSN_IE_CCMP_PSK,
    ScannedNetwork, Ssid, WifiSecurity,
};

pub const MGMT_SUBTYPE_ASSOC_REQ: u8 = 0x00;
pub const MGMT_SUBTYPE_ASSOC_RESP: u8 = 0x01;
pub const MGMT_SUBTYPE_PROBE_REQ: u8 = 0x04;
pub const MGMT_SUBTYPE_PROBE_RESP: u8 = 0x05;
pub const MGMT_SUBTYPE_BEACON: u8 = 0x08;
pub const MGMT_SUBTYPE_DISASSOC: u8 = 0x0A;
pub const MGMT_SUBTYPE_AUTH: u8 = 0x0B;
pub const MGMT_SUBTYPE_DEAUTH: u8 = 0x0C;

const CAP_ESS: u16 = 0x0001;
const CAP_PRIVACY: u16 = 0x0010;
const CAP_SHORT_PREAMBLE: u16 = 0x0020;
const CAP_SHORT_SLOT_TIME: u16 = 0x0400;

/// Tốc độ cơ bản & hỗ trợ 802.11b/g/a (đơn vị 0.5 Mbps, bit 7 = Basic Rate).
const SUPPORTED_RATES_IE: [u8; 10] = [
    0x01, 0x08, // IE 1, len = 8
    0x82, 0x84, 0x8B, 0x96, // 1*, 2*, 5.5*, 11* Mbps
    0x0C, 0x12, 0x18, 0x24, // 6, 9, 12, 18 Mbps
];

const EXT_SUPPORTED_RATES_IE: [u8; 6] = [
    0x32, 0x04, // IE 50, len = 4
    0x30, 0x48, 0x60, 0x6C, // 24, 36, 48, 54 Mbps
];

/// Danh sách các kênh ưu tiên quét cho card băng tần kép 2.4 GHz + 5 GHz (như **Intel AC 8265**).
pub const DUAL_BAND_SCAN_CHANNELS: [u8; 21] = [
    // Kênh chính 2.4 GHz trước để thấy mạng nhanh nhất:
    1, 6, 11, 2, 3, 4, 5, 7, 8, 9, 10, 12, 13,
    // Kênh 5 GHz phổ biến (UNII-1 & UNII-3):
    36, 40, 44, 48, 149, 153, 157, 161,
];

/// Chuyển số hiệu kênh IEEE 802.11 sang tần số trung tâm (MHz).
pub const fn channel_to_freq_mhz(channel: u8) -> Option<u16> {
    match channel {
        1..=13 => Some(2407 + (channel as u16) * 5),
        14 => Some(2484),
        36..=177 => Some(5000 + (channel as u16) * 5),
        _ => None,
    }
}

fn write_mgmt_header(
    subtype: u8,
    da: [u8; 6],
    sa: [u8; 6],
    bssid: [u8; 6],
    seq_num: u16,
    out: &mut [u8],
) {
    let fc: u16 = FC_TYPE_MGMT | ((subtype as u16) << FC_SUBTYPE_SHIFT);
    let seq_ctrl: u16 = (seq_num & 0x0FFF) << 4;
    out[0..2].copy_from_slice(&fc.to_le_bytes());
    out[2..4].copy_from_slice(&0u16.to_le_bytes());
    out[4..10].copy_from_slice(&da);
    out[10..16].copy_from_slice(&sa);
    out[16..22].copy_from_slice(&bssid);
    out[22..24].copy_from_slice(&seq_ctrl.to_le_bytes());
}

/// Phân tích khung `Beacon` (`0x80`) hoặc `Probe Response` (`0x50`) thành một mục `ScannedNetwork`.
/// Tự động nhận diện cả kênh 2.4 GHz (`IE 3 DS Parameter`) lẫn kênh 5 GHz (`IE 61 HT Operation`),
/// cũng như bảo mật `Open`, `WEP`, `WPA-PSK`, `WPA2-PSK` (kể cả router chế độ hỗn hợp WPA2/WPA3).
pub fn parse_beacon_or_probe_resp(
    dot11: &[u8],
    fallback_channel: u8,
    rssi_dbm: i8,
) -> Option<ScannedNetwork> {
    // 24 byte Mgmt Header + 12 byte Fixed Params (8B Timestamp + 2B Interval + 2B Capability)
    if dot11.len() < 36 {
        return None;
    }
    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_PROTOCOL_MASK) != 0 || (fc & FC_TYPE_MASK) != FC_TYPE_MGMT {
        return None;
    }
    let subtype = ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8;
    if subtype != MGMT_SUBTYPE_BEACON && subtype != MGMT_SUBTYPE_PROBE_RESP {
        return None;
    }

    let mut bssid = [0u8; 6];
    bssid.copy_from_slice(&dot11[16..22]);
    if bssid == [0; 6] || bssid == [0xFF; 6] {
        return None;
    }

    let cap_info = u16::from_le_bytes([dot11[34], dot11[35]]);
    if (cap_info & CAP_ESS) == 0 {
        return None;
    }

    let mut ssid: Option<Ssid> = None;
    let mut ds_channel: Option<u8> = None;
    let mut ht_channel: Option<u8> = None;
    let mut rsn_sec: Option<WifiSecurity> = None;
    let mut has_wpa1 = false;

    let mut ies = &dot11[36..];
    while ies.len() >= 2 {
        let ie_id = ies[0];
        let ie_len = ies[1] as usize;
        if 2 + ie_len > ies.len() {
            break;
        }
        let body = &ies[2..2 + ie_len];

        match ie_id {
            0 => {
                // SSID: bỏ qua mạng ẩn (độ dài 0 hoặc toàn byte 0x00).
                if !body.is_empty() && body.len() <= 32 && body.iter().any(|&b| b != 0) {
                    ssid = Some(Ssid::from_bytes(body));
                }
            }
            3 if !body.is_empty() => {
                ds_channel = Some(body[0]);
            }
            61 if !body.is_empty() => {
                ht_channel = Some(body[0]);
            }
            48 => {
                rsn_sec = Some(parse_rsn_ie_security(body));
            }
            221 if body.len() >= 4 && body[0..4] == [0x00, 0x50, 0xF2, 0x01] => {
                has_wpa1 = true;
            }
            _ => {}
        }

        ies = &ies[2 + ie_len..];
    }

    let ssid = ssid?;
    let channel = ds_channel.or(ht_channel).unwrap_or(fallback_channel);
    let security = if let Some(rsn) = rsn_sec {
        rsn
    } else if has_wpa1 {
        WifiSecurity::WpaPsk
    } else if (cap_info & CAP_PRIVACY) != 0 {
        WifiSecurity::Wep
    } else {
        WifiSecurity::Open
    };

    Some(ScannedNetwork {
        ssid,
        bssid,
        channel,
        rssi_dbm,
        security,
    })
}

fn parse_rsn_ie_security(rsn: &[u8]) -> WifiSecurity {
    // Tối thiểu Version (2) + Group Cipher (4) + Pairwise Count (2)
    if rsn.len() < 8 {
        return WifiSecurity::Wpa2Psk;
    }
    let pw_count = u16::from_le_bytes([rsn[6], rsn[7]]) as usize;
    let akm_off = 8usize.saturating_add(pw_count.saturating_mul(4));
    if akm_off + 2 > rsn.len() {
        return WifiSecurity::Wpa2Psk;
    }
    let akm_count = u16::from_le_bytes([rsn[akm_off], rsn[akm_off + 1]]) as usize;
    let mut pos = akm_off + 2;
    let mut has_psk = false;
    let mut has_sae = false;

    for _ in 0..akm_count {
        if pos + 4 > rsn.len() {
            break;
        }
        let suite = &rsn[pos..pos + 4];
        if suite == [0x00, 0x0F, 0xAC, 0x02] || suite == [0x00, 0x0F, 0xAC, 0x06] {
            has_psk = true;
        } else if suite == [0x00, 0x0F, 0xAC, 0x08] {
            has_sae = true;
        }
        pos += 4;
    }

    if has_psk {
        // Ưu tiên WPA2-PSK ngay cả trên router chạy chế độ chuyển tiếp WPA2/WPA3.
        WifiSecurity::Wpa2Psk
    } else if has_sae {
        WifiSecurity::Wpa3Sae
    } else {
        WifiSecurity::Wpa2Psk
    }
}

/// Dựng khung `802.11 Probe Request` phát quảng bá để kích thích các Access Point trên kênh hiện tại trả lời ngay.
pub fn build_probe_request(
    sta_mac: [u8; 6],
    target_ssid: Option<&[u8]>,
    seq_num: u16,
    out: &mut [u8],
) -> Option<usize> {
    let ssid_bytes = target_ssid.unwrap_or(&[]);
    if ssid_bytes.len() > 32 {
        return None;
    }
    let total = 24 + 2 + ssid_bytes.len() + SUPPORTED_RATES_IE.len() + EXT_SUPPORTED_RATES_IE.len();
    if out.len() < total {
        return None;
    }

    write_mgmt_header(
        MGMT_SUBTYPE_PROBE_REQ,
        [0xFF; 6],
        sta_mac,
        [0xFF; 6],
        seq_num,
        out,
    );
    let mut p = 24;
    out[p] = 0x00;
    out[p + 1] = ssid_bytes.len() as u8;
    p += 2;
    out[p..p + ssid_bytes.len()].copy_from_slice(ssid_bytes);
    p += ssid_bytes.len();
    out[p..p + SUPPORTED_RATES_IE.len()].copy_from_slice(&SUPPORTED_RATES_IE);
    p += SUPPORTED_RATES_IE.len();
    out[p..p + EXT_SUPPORTED_RATES_IE.len()].copy_from_slice(&EXT_SUPPORTED_RATES_IE);
    p += EXT_SUPPORTED_RATES_IE.len();

    Some(p)
}

/// Dựng khung `802.11 Authentication` (Open System `alg = 0`, `seq = 1`, `status = 0`).
pub fn build_auth_open_seq1(
    sta_mac: [u8; 6],
    bssid: [u8; 6],
    seq_num: u16,
    out: &mut [u8],
) -> Option<usize> {
    if out.len() < 30 {
        return None;
    }
    write_mgmt_header(MGMT_SUBTYPE_AUTH, bssid, sta_mac, bssid, seq_num, out);
    out[24..26].copy_from_slice(&0u16.to_le_bytes()); // Open System
    out[26..28].copy_from_slice(&1u16.to_le_bytes()); // Transaction Sequence = 1
    out[28..30].copy_from_slice(&0u16.to_le_bytes()); // Status = 0
    Some(30)
}

/// Kiểm tra khung `802.11 Authentication` trả về từ AP (`seq == 2`), trả về `Some(status_code)`.
pub fn parse_auth_seq2(dot11: &[u8], expected_bssid: [u8; 6]) -> Option<u16> {
    if dot11.len() < 30 {
        return None;
    }
    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_TYPE_MASK) != FC_TYPE_MGMT
        || ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8 != MGMT_SUBTYPE_AUTH
    {
        return None;
    }
    if dot11[10..16] != expected_bssid {
        return None;
    }
    let seq = u16::from_le_bytes([dot11[26], dot11[27]]);
    if seq != 2 {
        return None;
    }
    Some(u16::from_le_bytes([dot11[28], dot11[29]]))
}

/// Dựng khung `802.11 Association Request` (tự động đính kèm RSN IE `WPA2-PSK AES-CCMP` nếu mạng bảo mật WPA2).
pub fn build_assoc_request(
    sta_mac: [u8; 6],
    bssid: [u8; 6],
    ssid: &[u8],
    security: WifiSecurity,
    seq_num: u16,
    out: &mut [u8],
) -> Option<usize> {
    if ssid.is_empty() || ssid.len() > 32 {
        return None;
    }
    let rsn_len = if security == WifiSecurity::Wpa2Psk {
        WPA2_RSN_IE_CCMP_PSK.len()
    } else {
        0
    };
    let total = 24
        + 4
        + 2
        + ssid.len()
        + SUPPORTED_RATES_IE.len()
        + EXT_SUPPORTED_RATES_IE.len()
        + rsn_len;
    if out.len() < total {
        return None;
    }

    write_mgmt_header(MGMT_SUBTYPE_ASSOC_REQ, bssid, sta_mac, bssid, seq_num, out);
    let mut cap = CAP_ESS | CAP_SHORT_PREAMBLE | CAP_SHORT_SLOT_TIME;
    if security != WifiSecurity::Open {
        cap |= CAP_PRIVACY;
    }
    out[24..26].copy_from_slice(&cap.to_le_bytes());
    out[26..28].copy_from_slice(&10u16.to_le_bytes()); // Listen Interval = 10 beacon periods

    let mut p = 28;
    out[p] = 0x00;
    out[p + 1] = ssid.len() as u8;
    p += 2;
    out[p..p + ssid.len()].copy_from_slice(ssid);
    p += ssid.len();

    out[p..p + SUPPORTED_RATES_IE.len()].copy_from_slice(&SUPPORTED_RATES_IE);
    p += SUPPORTED_RATES_IE.len();
    out[p..p + EXT_SUPPORTED_RATES_IE.len()].copy_from_slice(&EXT_SUPPORTED_RATES_IE);
    p += EXT_SUPPORTED_RATES_IE.len();

    if security == WifiSecurity::Wpa2Psk {
        out[p..p + WPA2_RSN_IE_CCMP_PSK.len()].copy_from_slice(&WPA2_RSN_IE_CCMP_PSK);
        p += WPA2_RSN_IE_CCMP_PSK.len();
    }

    Some(p)
}

/// Kiểm tra khung `802.11 Association Response` từ AP, trả về `Some((status_code, aid))`.
pub fn parse_assoc_response(dot11: &[u8], expected_bssid: [u8; 6]) -> Option<(u16, u16)> {
    if dot11.len() < 30 {
        return None;
    }
    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_TYPE_MASK) != FC_TYPE_MGMT
        || ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8 != MGMT_SUBTYPE_ASSOC_RESP
    {
        return None;
    }
    if dot11[10..16] != expected_bssid {
        return None;
    }
    let status = u16::from_le_bytes([dot11[26], dot11[27]]);
    let aid = u16::from_le_bytes([dot11[28], dot11[29]]) & 0x3FFF;
    Some((status, aid))
}

/// Dựng khung `802.11 Deauthentication` để ngắt kết nối lịch sự với Access Point.
pub fn build_deauth(
    sta_mac: [u8; 6],
    bssid: [u8; 6],
    reason: u16,
    seq_num: u16,
    out: &mut [u8],
) -> Option<usize> {
    if out.len() < 26 {
        return None;
    }
    write_mgmt_header(MGMT_SUBTYPE_DEAUTH, bssid, sta_mac, bssid, seq_num, out);
    out[24..26].copy_from_slice(&reason.to_le_bytes());
    Some(26)
}

/// Dựng khung `802.11 Null Data (To-DS, PM=0)` 24 byte không mã hóa để giữ kết nối (Keep-Alive)
/// và báo trạng thái luôn thức (Active Mode) với Access Point / hệ thống Wi-Fi Mesh.
pub fn build_null_data(
    sta_mac: [u8; 6],
    bssid: [u8; 6],
    seq_num: u16,
    out: &mut [u8],
) -> Option<usize> {
    if out.len() < 24 {
        return None;
    }
    let fc: u16 = FC_TYPE_DATA
        | ((DATA_SUBTYPE_NODATA_BIT as u16) << FC_SUBTYPE_SHIFT)
        | FC_TO_DS;
    let seq_ctrl: u16 = (seq_num & 0x0FFF) << 4;
    out[0..2].copy_from_slice(&fc.to_le_bytes());
    out[2..4].copy_from_slice(&0u16.to_le_bytes());
    out[4..10].copy_from_slice(&bssid);
    out[10..16].copy_from_slice(&sta_mac);
    out[16..22].copy_from_slice(&bssid);
    out[22..24].copy_from_slice(&seq_ctrl.to_le_bytes());
    Some(24)
}

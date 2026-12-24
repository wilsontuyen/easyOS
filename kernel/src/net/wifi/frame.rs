//! Bộ chuyển đổi khung truyền hai chiều `IEEE 802.11 Data (LLC/SNAP)` <-> `Ethernet II (802.3)`
//! thuần `#![no_std]`, không dùng `alloc`, không phụ thuộc phần cứng.
//!
//! Thiết kế tuân thủ:
//! - IEEE 802.11-2020 §9.2 / §9.3 (Data, QoS Data, 3-address & 4-address WDS, +HTC Order).
//! - RFC 1042 (`AA-AA-03`, OUI `00-00-00`) và IEEE 802.1H Bridge-Tunnel (`00-00-F8` cho AARP `0x80F3` & IPX `0x8137`).

#![allow(dead_code)]

pub const ETH_HEADER_LEN: usize = 14;
pub const ETH_MAX_FRAME_LEN: usize = 1514;

pub const DOT11_HDR_ADDR3_LEN: usize = 24;
pub const DOT11_HDR_ADDR4_LEN: usize = 30;
pub const DOT11_QOS_LEN: usize = 2;
pub const DOT11_HTC_LEN: usize = 4;
pub const LLC_SNAP_LEN: usize = 8;

/// Kích thước tối đa của một khung 802.11 Data sau khi bọc header (30 + 2 + 4 + 8 + 1500 + 16 CCMP = 1560 -> chừa 1600 byte).
pub const MAX_DOT11_FRAME_LEN: usize = 1600;

/// IEEE 802.11 Frame Control bits (little-endian u16).
pub const FC_PROTOCOL_MASK: u16 = 0x0003;
pub const FC_TYPE_MASK: u16 = 0x000C;
pub const FC_TYPE_MGMT: u16 = 0x0000;
pub const FC_TYPE_CTRL: u16 = 0x0004;
pub const FC_TYPE_DATA: u16 = 0x0008;

pub const FC_SUBTYPE_MASK: u16 = 0x00F0;
pub const FC_SUBTYPE_SHIFT: u16 = 4;
pub const DATA_SUBTYPE_QOS_BIT: u8 = 0x08;
pub const DATA_SUBTYPE_NODATA_BIT: u8 = 0x04;

pub const FC_TO_DS: u16 = 0x0100;
pub const FC_FROM_DS: u16 = 0x0200;
pub const FC_MORE_FRAG: u16 = 0x0400;
pub const FC_RETRY: u16 = 0x0800;
pub const FC_PWR_MGMT: u16 = 0x1000;
pub const FC_MORE_DATA: u16 = 0x2000;
pub const FC_PROTECTED: u16 = 0x4000;
pub const FC_ORDER: u16 = 0x8000;

/// OUI chuẩn RFC 1042 trong header LLC/SNAP.
const SNAP_RFC1042_OUI: [u8; 3] = [0x00, 0x00, 0x00];
/// OUI Bridge-Tunnel IEEE 802.1H dùng cho AppleTalk AARP (`0x80F3`) và Novell IPX (`0x8137`).
const SNAP_BRIDGE_TUNNEL_OUI: [u8; 3] = [0x00, 0x00, 0xF8];

const ETH_P_AARP: u16 = 0x80F3;
const ETH_P_IPX: u16 = 0x8137;
pub const ETH_P_PAE: u16 = 0x888E; // EAPOL (WPA2 4-Way Handshake)

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameConvertError {
    /// Khung Ethernet đầu vào ngắn hơn 14 byte hoặc vượt quá MTU 1514 byte.
    InvalidEthernetLength,
    /// Bộ đệm đầu ra không đủ chứa khung sau chuyển đổi.
    BufferTooSmall,
    /// Khung 802.11 có phiên bản giao thức khác 0 hoặc quá ngắn.
    MalformedDot11Header,
    /// Không phải khung 802.11 Data (ví dụ Management Beacon/Auth hoặc Control ACK).
    NotDataFrame,
    /// Khung Data rỗng (Null Data / QoS Null) dùng để giữ kết nối / tiết kiệm điện, không chứa gói L2.
    NullDataFrame,
    /// Khung 802.11 đang bật cờ `Protected` (WEP/TKIP/CCMP) chưa được giải mã ở tầng bảo mật.
    EncryptedFrame,
    /// Khung 802.11 bị phân mảnh (`More Fragments` hoặc `Fragment Number != 0`) chưa ghép mảnh.
    FragmentedFrame,
    /// Khung QoS A-MSDU gộp nhiều gói con (chưa bật đàm phán A-MSDU ở giai đoạn cơ bản).
    UnsupportedAmsdu,
    /// BSSID của gói nhận không khớp với Access Point đang kết nối.
    BssidMismatch,
    /// Phần thân khung Data không mang header LLC/SNAP hợp lệ.
    InvalidLlcSnap,
}

#[inline]
const fn select_snap_oui(ethertype: u16) -> [u8; 3] {
    if ethertype == ETH_P_AARP || ethertype == ETH_P_IPX {
        SNAP_BRIDGE_TUNNEL_OUI
    } else {
        SNAP_RFC1042_OUI
    }
}

/// Phân loại nhanh loại khung IEEE 802.11 từ 2 byte Frame Control đầu tiên.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dot11FrameKind {
    Management { subtype: u8 },
    Control { subtype: u8 },
    Data { subtype: u8, protected: bool },
    Invalid,
}

pub fn classify_dot11(dot11: &[u8]) -> Dot11FrameKind {
    if dot11.len() < 2 {
        return Dot11FrameKind::Invalid;
    }
    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_PROTOCOL_MASK) != 0 {
        return Dot11FrameKind::Invalid;
    }
    let subtype = ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8;
    match fc & FC_TYPE_MASK {
        FC_TYPE_MGMT => Dot11FrameKind::Management { subtype },
        FC_TYPE_CTRL => Dot11FrameKind::Control { subtype },
        FC_TYPE_DATA => Dot11FrameKind::Data {
            subtype,
            protected: (fc & FC_PROTECTED) != 0,
        },
        _ => Dot11FrameKind::Invalid,
    }
}

/// Chuyển đổi khung Ethernet II (`802.3`) từ laptop gửi đi thành khung `IEEE 802.11 Data (To-DS)`
/// kèm header `LLC/SNAP` để phát tới Access Point (`bssid`).
///
/// - `eth`: `[DA (6)][SA (6)][EtherType (2)][Payload...]` (`14..=1514` byte).
/// - `bssid`: MAC của Access Point đang kết nối (`Addr1`).
/// - `seq_num`: Số thứ tự 12-bit (`0..4096`), tự ghi vào `Sequence Control` (`frag = 0`).
/// - `qos_tid`: `Some(tid)` (`0..8`) nếu kết nối WMM/QoS (sinh khung QoS Data 26-byte header),
///   hoặc `None` cho khung Data chuẩn 24-byte header.
pub fn ether_to_dot11(
    eth: &[u8],
    bssid: [u8; 6],
    seq_num: u16,
    qos_tid: Option<u8>,
    out: &mut [u8],
) -> Result<usize, FrameConvertError> {
    if eth.len() < ETH_HEADER_LEN || eth.len() > ETH_MAX_FRAME_LEN {
        return Err(FrameConvertError::InvalidEthernetLength);
    }

    let qos_len = if qos_tid.is_some() { DOT11_QOS_LEN } else { 0 };
    let hdr_len = DOT11_HDR_ADDR3_LEN + qos_len;
    let payload_len = eth.len() - ETH_HEADER_LEN;
    let total_len = hdr_len + LLC_SNAP_LEN + payload_len;

    if out.len() < total_len {
        return Err(FrameConvertError::BufferTooSmall);
    }

    let subtype = if qos_tid.is_some() {
        (DATA_SUBTYPE_QOS_BIT as u16) << FC_SUBTYPE_SHIFT
    } else {
        0
    };
    let fc: u16 = FC_TYPE_DATA | subtype | FC_TO_DS;
    let seq_ctrl: u16 = (seq_num & 0x0FFF) << 4;

    // 1. IEEE 802.11 MAC Header (To-DS = 1, From-DS = 0):
    //    Addr1 (RA) = BSSID, Addr2 (TA) = SA (eth[6..12]), Addr3 (DA) = DA (eth[0..6])
    out[0..2].copy_from_slice(&fc.to_le_bytes());
    out[2..4].copy_from_slice(&0u16.to_le_bytes()); // Duration/ID (phần cứng/firmware tự điền khi phát)
    out[4..10].copy_from_slice(&bssid);
    out[10..16].copy_from_slice(&eth[6..12]);
    out[16..22].copy_from_slice(&eth[0..6]);
    out[22..24].copy_from_slice(&seq_ctrl.to_le_bytes());

    if let Some(tid) = qos_tid {
        let qos_ctrl: u16 = (tid & 0x07) as u16; // TID 0..7, Normal Ack, A-MSDU = 0
        out[24..26].copy_from_slice(&qos_ctrl.to_le_bytes());
    }

    // 2. LLC / SNAP Header (8 byte)
    let ethertype = u16::from_be_bytes([eth[12], eth[13]]);
    let oui = select_snap_oui(ethertype);
    let snap = &mut out[hdr_len..hdr_len + LLC_SNAP_LEN];
    snap[0] = 0xAA; // DSAP = SNAP
    snap[1] = 0xAA; // SSAP = SNAP
    snap[2] = 0x03; // Control = Unnumbered Information (UI)
    snap[3..6].copy_from_slice(&oui);
    snap[6..8].copy_from_slice(&eth[12..14]);

    // 3. L3 Payload (IP / ARP / EAPOL...)
    out[hdr_len + LLC_SNAP_LEN..total_len].copy_from_slice(&eth[ETH_HEADER_LEN..]);

    Ok(total_len)
}

/// Chuyển đổi khung `IEEE 802.11 Data` nhận được từ phần cứng (đã bỏ FCS 4 byte ở cuối)
/// về khung `Ethernet II (802.3)` chuẩn 14-byte header để nạp vào `network::poll`.
///
/// - Nếu `expected_bssid` là `Some(ap_mac)`, hàm tự động từ chối gói Data từ BSSID lạ.
/// - Nếu khung vẫn còn cờ `FC_PROTECTED`, trả về `Err(FrameConvertError::EncryptedFrame)` để
///   tầng bảo mật WPA2-CCMP giải mã trước khi gọi lại.
pub fn dot11_to_ether(
    dot11: &[u8],
    expected_bssid: Option<[u8; 6]>,
    out: &mut [u8],
) -> Result<usize, FrameConvertError> {
    if dot11.len() < DOT11_HDR_ADDR3_LEN {
        return Err(FrameConvertError::MalformedDot11Header);
    }

    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_PROTOCOL_MASK) != 0 {
        return Err(FrameConvertError::MalformedDot11Header);
    }
    if (fc & FC_TYPE_MASK) != FC_TYPE_DATA {
        return Err(FrameConvertError::NotDataFrame);
    }

    let subtype = ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8;
    if (subtype & DATA_SUBTYPE_NODATA_BIT) != 0 {
        return Err(FrameConvertError::NullDataFrame);
    }
    if (fc & FC_PROTECTED) != 0 {
        return Err(FrameConvertError::EncryptedFrame);
    }

    let seq_ctrl = u16::from_le_bytes([dot11[22], dot11[23]]);
    let frag_num = seq_ctrl & 0x000F;
    if (fc & FC_MORE_FRAG) != 0 || frag_num != 0 {
        return Err(FrameConvertError::FragmentedFrame);
    }

    let to_ds = (fc & FC_TO_DS) != 0;
    let from_ds = (fc & FC_FROM_DS) != 0;

    let mut hdr_len = if to_ds && from_ds {
        DOT11_HDR_ADDR4_LEN
    } else {
        DOT11_HDR_ADDR3_LEN
    };

    if dot11.len() < hdr_len {
        return Err(FrameConvertError::MalformedDot11Header);
    }

    // Trích xuất DA, SA, BSSID theo bảng địa chỉ IEEE 802.11 §9.3.2.1
    let mut da = [0u8; 6];
    let mut sa = [0u8; 6];
    let mut frame_bssid: Option<[u8; 6]> = None;

    match (to_ds, from_ds) {
        (false, true) => {
            // Infrastructure AP -> Laptop STA (phổ biến nhất): Addr1 = DA, Addr2 = BSSID, Addr3 = SA
            da.copy_from_slice(&dot11[4..10]);
            let mut bssid = [0u8; 6];
            bssid.copy_from_slice(&dot11[10..16]);
            frame_bssid = Some(bssid);
            sa.copy_from_slice(&dot11[16..22]);
        }
        (false, false) => {
            // IBSS / Ad-hoc: Addr1 = DA, Addr2 = SA, Addr3 = BSSID
            da.copy_from_slice(&dot11[4..10]);
            sa.copy_from_slice(&dot11[10..16]);
            let mut bssid = [0u8; 6];
            bssid.copy_from_slice(&dot11[16..22]);
            frame_bssid = Some(bssid);
        }
        (true, false) => {
            // STA -> AP (loopback / test): Addr1 = BSSID, Addr2 = SA, Addr3 = DA
            let mut bssid = [0u8; 6];
            bssid.copy_from_slice(&dot11[4..10]);
            frame_bssid = Some(bssid);
            sa.copy_from_slice(&dot11[10..16]);
            da.copy_from_slice(&dot11[16..22]);
        }
        (true, true) => {
            // WDS 4-address: Addr1 = RA, Addr2 = TA, Addr3 = DA, Addr4 = SA
            da.copy_from_slice(&dot11[16..22]);
            sa.copy_from_slice(&dot11[24..30]);
        }
    }

    if let (Some(expected), Some(actual)) = (expected_bssid, frame_bssid) {
        if expected != actual {
            return Err(FrameConvertError::BssidMismatch);
        }
    }

    // Kiểm tra QoS Control (+2 byte) & HT Control (+4 byte)
    let is_qos = (subtype & DATA_SUBTYPE_QOS_BIT) != 0;
    if is_qos {
        if dot11.len() < hdr_len + DOT11_QOS_LEN {
            return Err(FrameConvertError::MalformedDot11Header);
        }
        let qos_ctrl = u16::from_le_bytes([dot11[hdr_len], dot11[hdr_len + 1]]);
        // Bit 7 của QoS Control là cờ A-MSDU Present
        if (qos_ctrl & 0x0080) != 0 {
            return Err(FrameConvertError::UnsupportedAmsdu);
        }
        hdr_len += DOT11_QOS_LEN;
        if (fc & FC_ORDER) != 0 {
            hdr_len += DOT11_HTC_LEN;
        }
    }

    if dot11.len() < hdr_len + LLC_SNAP_LEN {
        return Err(FrameConvertError::InvalidLlcSnap);
    }

    let snap = &dot11[hdr_len..hdr_len + LLC_SNAP_LEN];
    if snap[0] != 0xAA || snap[1] != 0xAA || snap[2] != 0x03 {
        return Err(FrameConvertError::InvalidLlcSnap);
    }
    let oui = [snap[3], snap[4], snap[5]];
    let ethertype = u16::from_be_bytes([snap[6], snap[7]]);

    let valid_snap = (oui == SNAP_RFC1042_OUI && ethertype != ETH_P_AARP && ethertype != ETH_P_IPX)
        || (oui == SNAP_BRIDGE_TUNNEL_OUI && (ethertype == ETH_P_AARP || ethertype == ETH_P_IPX));
    if !valid_snap {
        return Err(FrameConvertError::InvalidLlcSnap);
    }

    let payload = &dot11[hdr_len + LLC_SNAP_LEN..];
    let eth_len = ETH_HEADER_LEN + payload.len();
    if eth_len > ETH_MAX_FRAME_LEN {
        return Err(FrameConvertError::InvalidEthernetLength);
    }
    if out.len() < eth_len {
        return Err(FrameConvertError::BufferTooSmall);
    }

    out[0..6].copy_from_slice(&da);
    out[6..12].copy_from_slice(&sa);
    out[12..14].copy_from_slice(&snap[6..8]);
    out[ETH_HEADER_LEN..eth_len].copy_from_slice(payload);

    Ok(eth_len)
}

/// Ghi dia chi MAC 6 byte vao `buf` dang `xx:xx:xx:xx:xx:xx` (17 ky tu, khong ket thuc null),
/// tra ve so byte viet. Dung de log dia chi MAC trong `log_info!`/`log_warn!` (cac tham so
/// duoc dinh dang bang `Display`, toi da 8 tham so, khong co `alloc`).
pub fn fmt_mac(buf: &mut [u8; 18], mac: &[u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut n = 0usize;
    let len = mac.len().min(6);
    for i in 0..len {
        if i > 0 {
            buf[n] = b':';
            n += 1;
        }
        let b = mac[i];
        buf[n] = HEX[(b >> 4) as usize];
        buf[n + 1] = HEX[(b & 0x0F) as usize];
        n += 2;
    }
    n
}

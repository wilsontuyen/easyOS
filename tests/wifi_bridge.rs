//! Unit test host cho tầng Wi-Fi (`kernel/src/net/wifi`):
//! - Chuyển đổi khung `802.3 <-> 802.11 Data (LLC/SNAP)` (Data, QoS, HTC, WDS, AARP bridge tunnel).
//! - Từ chối khung lỗi / bị mã hóa / phân mảnh / A-MSDU / sai BSSID / cắt cụt.
//! - Phân họ silicon mờ Intel (`CSR_HW_REV`, Device ID) và Realtek.
//! - Nạp firmware theo thứ tự ứng viên qua `FirmwareBlobSource` giả lập.
//! - `WifiNetAdapter<MockWifiPhy>` hoạt động như một `NetDevice` chuẩn.

#[path = "../kernel/src/net/wifi/mod.rs"]
mod wifi;

use std::collections::{HashMap, VecDeque};
use wifi::firmware::*;
use wifi::frame::*;
use wifi::iwl_tlv::*;
use wifi::mlme::*;
use wifi::wpa2::*;
use wifi::*;

const STA: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
const AP: [u8; 6] = [0xA0, 0xB1, 0xC2, 0xD3, 0xE4, 0xF5];
const GW: [u8; 6] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];

fn eth_frame(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend_from_slice(&dst);
    f.extend_from_slice(&src);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

/// Dựng khung 802.11 Data From-DS (AP -> STA) giống khung thật phần cứng giao lên.
fn ap_to_sta(da: [u8; 6], sa: [u8; 6], ethertype: u16, payload: &[u8], qos: bool) -> Vec<u8> {
    let subtype: u16 = if qos { 0x80 } else { 0x00 };
    let fc: u16 = FC_TYPE_DATA | subtype | FC_FROM_DS;
    let mut f = Vec::new();
    f.extend_from_slice(&fc.to_le_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(&da);
    f.extend_from_slice(&AP);
    f.extend_from_slice(&sa);
    f.extend_from_slice(&(7u16 << 4).to_le_bytes());
    if qos {
        f.extend_from_slice(&[0x05, 0x00]);
    }
    f.extend_from_slice(&[0xAA, 0xAA, 0x03, 0, 0, 0]);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

// ---------------------------------------------------------------------------
// Chuyển đổi khung
// ---------------------------------------------------------------------------

#[test]
fn ether_to_dot11_builds_to_ds_data_with_llc_snap() {
    let payload = [0x45u8, 0, 0, 20, 1, 2, 3, 4];
    let eth = eth_frame(GW, STA, 0x0800, &payload);
    let mut out = [0u8; MAX_DOT11_FRAME_LEN];
    let n = ether_to_dot11(&eth, AP, 0x123, None, &mut out).unwrap();
    assert_eq!(n, 24 + 8 + payload.len());
    let fc = u16::from_le_bytes([out[0], out[1]]);
    assert_eq!(fc & FC_TYPE_MASK, FC_TYPE_DATA);
    assert_eq!(fc & (FC_TO_DS | FC_FROM_DS), FC_TO_DS);
    assert_eq!(&out[4..10], &AP); // Addr1 = BSSID
    assert_eq!(&out[10..16], &STA); // Addr2 = SA
    assert_eq!(&out[16..22], &GW); // Addr3 = DA
    assert_eq!(u16::from_le_bytes([out[22], out[23]]), 0x123 << 4);
    assert_eq!(&out[24..32], &[0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x00]);
    assert_eq!(&out[32..n], &payload);
}

#[test]
fn ether_to_dot11_qos_header_and_sequence_wrap() {
    let eth = eth_frame(GW, STA, 0x0806, &[0u8; 28]);
    let mut out = [0u8; MAX_DOT11_FRAME_LEN];
    let n = ether_to_dot11(&eth, AP, 0x1FFF, Some(6), &mut out).unwrap();
    assert_eq!(n, 26 + 8 + 28);
    let fc = u16::from_le_bytes([out[0], out[1]]);
    assert_eq!((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT, 0x08);
    assert_eq!(u16::from_le_bytes([out[22], out[23]]), 0x0FFF << 4);
    assert_eq!(u16::from_le_bytes([out[24], out[25]]), 6);
    assert_eq!(&out[26..34], &[0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x06]);
}

#[test]
fn aarp_and_ipx_use_bridge_tunnel_oui_and_roundtrip() {
    for et in [0x80F3u16, 0x8137] {
        let eth = eth_frame(GW, STA, et, &[9, 8, 7]);
        let mut d = [0u8; MAX_DOT11_FRAME_LEN];
        let n = ether_to_dot11(&eth, AP, 1, None, &mut d).unwrap();
        assert_eq!(&d[27..30], &[0x00, 0x00, 0xF8]);
        let mut back = [0u8; 1514];
        let m = dot11_to_ether(&d[..n], Some(AP), &mut back).unwrap();
        assert_eq!(&back[..m], &eth[..]);
    }
}

#[test]
fn ether_to_dot11_rejects_bad_lengths_and_small_buffer() {
    let mut out = [0u8; MAX_DOT11_FRAME_LEN];
    for len in 0..14 {
        assert_eq!(
            ether_to_dot11(&vec![0u8; len], AP, 0, None, &mut out),
            Err(FrameConvertError::InvalidEthernetLength)
        );
    }
    assert_eq!(
        ether_to_dot11(&vec![0u8; 1515], AP, 0, None, &mut out),
        Err(FrameConvertError::InvalidEthernetLength)
    );
    let eth = eth_frame(GW, STA, 0x0800, &[0u8; 100]);
    let mut small = [0u8; 24 + 8 + 99];
    assert_eq!(
        ether_to_dot11(&eth, AP, 0, None, &mut small),
        Err(FrameConvertError::BufferTooSmall)
    );
    // Khung tối đa 1514 byte vẫn vừa MAX_DOT11_FRAME_LEN kèm QoS.
    let max = eth_frame(GW, STA, 0x0800, &[0u8; 1500]);
    assert!(ether_to_dot11(&max, AP, 0, Some(0), &mut out).is_ok());
}

#[test]
fn dot11_from_ds_and_qos_convert_back_to_ethernet() {
    let payload = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
    for qos in [false, true] {
        let d = ap_to_sta(STA, GW, 0x0800, &payload, qos);
        let mut eth = [0u8; 1514];
        let n = dot11_to_ether(&d, Some(AP), &mut eth).unwrap();
        assert_eq!(&eth[..n], &eth_frame(STA, GW, 0x0800, &payload)[..]);
    }
}

#[test]
fn dot11_qos_with_htc_order_bit_skips_four_bytes() {
    let mut d = ap_to_sta(STA, GW, 0x0800, &[0xEE; 4], true);
    let fc = u16::from_le_bytes([d[0], d[1]]) | FC_ORDER;
    d[0..2].copy_from_slice(&fc.to_le_bytes());
    d.splice(26..26, [0u8; 4]);
    let mut eth = [0u8; 1514];
    let n = dot11_to_ether(&d, Some(AP), &mut eth).unwrap();
    assert_eq!(&eth[14..n], &[0xEE; 4]);
}

#[test]
fn dot11_wds_four_address_frame() {
    let fc: u16 = FC_TYPE_DATA | FC_TO_DS | FC_FROM_DS;
    let mut d = Vec::new();
    d.extend_from_slice(&fc.to_le_bytes());
    d.extend_from_slice(&[0, 0]);
    d.extend_from_slice(&AP); // RA
    d.extend_from_slice(&GW); // TA
    d.extend_from_slice(&STA); // DA
    d.extend_from_slice(&[0, 0]);
    d.extend_from_slice(&[0x66; 6]); // SA
    d.extend_from_slice(&[0xAA, 0xAA, 0x03, 0, 0, 0, 0x08, 0x00, 0x42]);
    let mut eth = [0u8; 1514];
    let n = dot11_to_ether(&d, None, &mut eth).unwrap();
    assert_eq!(&eth[0..6], &STA);
    assert_eq!(&eth[6..12], &[0x66; 6]);
    assert_eq!(&eth[12..n], &[0x08, 0x00, 0x42]);
}

#[test]
fn dot11_rejections() {
    let good = ap_to_sta(STA, GW, 0x0800, &[1, 2, 3], false);
    let mut eth = [0u8; 1514];
    let conv = |d: &[u8], e: &mut [u8]| dot11_to_ether(d, Some(AP), e);

    // Cắt cụt mọi độ dài trước khi có đủ LLC/SNAP.
    for len in 0..32 {
        assert!(conv(&good[..len], &mut eth).is_err(), "len {len}");
    }

    let set_fc = |d: &mut Vec<u8>, f: &dyn Fn(u16) -> u16| {
        let fc = f(u16::from_le_bytes([d[0], d[1]]));
        d[0..2].copy_from_slice(&fc.to_le_bytes());
    };

    let mut d = good.clone();
    set_fc(&mut d, &|fc| fc | 0x0001);
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::MalformedDot11Header));

    let mut d = good.clone();
    set_fc(&mut d, &|fc| (fc & !FC_TYPE_MASK) | FC_TYPE_MGMT);
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::NotDataFrame));

    let mut d = good.clone();
    set_fc(&mut d, &|fc| fc | (0x04 << 4));
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::NullDataFrame));

    let mut d = good.clone();
    set_fc(&mut d, &|fc| fc | FC_PROTECTED);
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::EncryptedFrame));

    let mut d = good.clone();
    set_fc(&mut d, &|fc| fc | FC_MORE_FRAG);
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::FragmentedFrame));

    let mut d = good.clone();
    d[22] |= 0x01; // fragment number = 1
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::FragmentedFrame));

    let mut d = ap_to_sta(STA, GW, 0x0800, &[1], true);
    d[24] |= 0x80; // A-MSDU present
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::UnsupportedAmsdu));

    assert_eq!(
        dot11_to_ether(&good, Some([9; 6]), &mut eth),
        Err(FrameConvertError::BssidMismatch)
    );

    let mut d = good.clone();
    d[24] = 0x42; // DSAP sai
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::InvalidLlcSnap));

    // RFC1042 OUI không được mang AARP (phải dùng bridge tunnel).
    let mut d = good.clone();
    d[30..32].copy_from_slice(&0x80F3u16.to_be_bytes());
    assert_eq!(conv(&d, &mut eth), Err(FrameConvertError::InvalidLlcSnap));

    let mut small = [0u8; 16];
    assert_eq!(conv(&good, &mut small), Err(FrameConvertError::BufferTooSmall));

    // Payload vượt MTU Ethernet.
    let big = ap_to_sta(STA, GW, 0x0800, &[0u8; 1501], false);
    let mut big_out = [0u8; 2048];
    assert_eq!(
        conv(&big, &mut big_out),
        Err(FrameConvertError::InvalidEthernetLength)
    );
}

#[test]
fn classify_frames() {
    assert_eq!(classify_dot11(&[]), Dot11FrameKind::Invalid);
    assert_eq!(
        classify_dot11(&[0x80, 0x00]),
        Dot11FrameKind::Management { subtype: 8 }
    ); // Beacon
    assert_eq!(
        classify_dot11(&[0xD4, 0x00]),
        Dot11FrameKind::Control { subtype: 0xD }
    ); // ACK
    assert_eq!(
        classify_dot11(&[0x88, 0x42]),
        Dot11FrameKind::Data { subtype: 8, protected: true }
    );
    assert_eq!(classify_dot11(&[0x0C, 0x00]), Dot11FrameKind::Invalid); // type 3 reserved
}

// ---------------------------------------------------------------------------
// Phân họ silicon & firmware
// ---------------------------------------------------------------------------

#[test]
fn intel_hw_rev_fuzzy_families() {
    let rev = |t: u32| (t << 4) | 0x3;
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(0), None);
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(0xFFFF_FFFF), None);
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x15)), Some(IntelSiliconFamily::Iwl7265));
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x20)), Some(IntelSiliconFamily::Iwl8260));
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x24)), Some(IntelSiliconFamily::Iwl8265));
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x200)), Some(IntelSiliconFamily::Iwl8265));
    // AC 8265 (0x24FD) được tách chính xác ngay cả khi CSR_HW_REV báo mã họ 8000 chung (0x20).
    assert_eq!(
        IntelSiliconFamily::resolve_fuzzy(0x24FD, rev(0x20)),
        Some(IntelSiliconFamily::Iwl8265)
    );
    assert_eq!(
        IntelSiliconFamily::Iwl8265.firmware_candidates()[0],
        "iwlwifi-8265-36.ucode"
    );
    assert!(IntelSiliconFamily::Iwl8265.uses_8000_dual_cpu_loader());
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x34)), Some(IntelSiliconFamily::IwlAx200Cc));
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x42)), Some(IntelSiliconFamily::IwlAx210Ty));
    assert_eq!(IntelSiliconFamily::from_csr_hw_rev(rev(0x99)), None);
    assert_eq!(IntelSiliconFamily::Iwl8265.dma_gen(), IntelDmaGen::Gen1Fh);
    assert_eq!(IntelSiliconFamily::IwlAx211So.dma_gen(), IntelDmaGen::Gen2Tfh);
    assert_eq!(
        IntelSiliconFamily::fallback_from_device_id(0x2723),
        Some(IntelSiliconFamily::IwlAx200Cc)
    );
    assert_eq!(
        IntelSiliconFamily::fallback_from_device_id(0xA0F0),
        Some(IntelSiliconFamily::IwlQuZ9560Ax201)
    );
    assert_eq!(IntelSiliconFamily::fallback_from_device_id(0x100E), None);
}

#[test]
fn all_firmware_names_fit_vfs_name_capacity() {
    use IntelSiliconFamily::*;
    use RealtekSiliconFamily::*;
    let intel = [Iwl7260, Iwl7265, Iwl8260, Iwl8265, Iwl9260, IwlQuZ9560Ax201, IwlAx200Cc, IwlAx210Ty, IwlAx211So];
    let rtk = [Rtw8723d, Rtw8821c, Rtw8822b, Rtw8822c, Rtw8852a, Rtw8852b, Rtw8852c];
    let mut names: Vec<&str> = intel.iter().flat_map(|f| f.firmware_candidates().iter().copied()).collect();
    names.extend(rtk.iter().flat_map(|f| f.firmware_candidates().iter().copied()));
    for n in names {
        assert!(!n.is_empty() && n.len() <= 32, "{n} dài {} byte", n.len());
    }
    assert_eq!(RealtekSiliconFamily::from_device_id(0xC822), Some(Rtw8822c));
    assert_eq!(RealtekSiliconFamily::from_device_id(0x8168), None);
}

#[derive(Default)]
struct FakeFs {
    files: HashMap<(String, String), Vec<u8>>,
    lookups: Vec<(String, String)>,
}

impl FirmwareBlobSource for FakeFs {
    fn try_read_firmware(
        &mut self,
        dir: &str,
        filename: &str,
        dst: &mut [u8],
    ) -> Result<Option<usize>, FirmwareError> {
        self.lookups.push((dir.into(), filename.into()));
        match self.files.get(&(dir.to_string(), filename.to_string())) {
            None => Ok(None),
            Some(d) if d.is_empty() => Err(FirmwareError::EmptyFile),
            Some(d) if d.len() > dst.len() => Err(FirmwareError::TooLarge {
                file_size: d.len() as u64,
                buffer_capacity: dst.len(),
            }),
            Some(d) => {
                dst[..d.len()].copy_from_slice(d);
                Ok(Some(d.len()))
            }
        }
    }
}

#[test]
fn firmware_loader_prefers_first_candidate_and_searches_all_dirs() {
    let mut fs = FakeFs::default();
    fs.files.insert(("wifi".into(), "b.ucode".into()), vec![2; 10]);
    fs.files.insert(("System/Drivers/wifi".into(), "a.ucode".into()), vec![1; 5]);
    let mut buf = [0u8; 64];
    let (n, idx) = load_first_matching_firmware(&mut fs, &["a.ucode", "b.ucode"], &mut buf).unwrap();
    assert_eq!((n, idx), (5, 0));
    assert_eq!(&buf[..5], &[1; 5]);

    let mut fs = FakeFs::default();
    let r = load_first_matching_firmware(&mut fs, &["x.bin", ""], &mut buf);
    assert_eq!(r, Err(FirmwareError::NotFound));
    assert_eq!(fs.lookups.len(), FIRMWARE_SEARCH_DIRS.len()); // tên rỗng bị bỏ qua

    let mut fs = FakeFs::default();
    fs.files.insert(("firmware/wifi".into(), "big.bin".into()), vec![0; 65]);
    assert!(matches!(
        load_first_matching_firmware(&mut fs, &["big.bin"], &mut buf),
        Err(FirmwareError::TooLarge { file_size: 65, buffer_capacity: 64 })
    ));
}

// ---------------------------------------------------------------------------
// WifiNetAdapter + MockWifiPhy
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockWifiPhy {
    fw_loaded: Option<Vec<u8>>,
    needs_fw: bool,
    rx_queue: VecDeque<Vec<u8>>,
    tx_log: Vec<Vec<u8>>,
    scan_queue: VecDeque<ScannedNetwork>,
    channel: u8,
    stopped: bool,
}

impl WifiPhy for MockWifiPhy {
    fn driver_name(&self) -> &'static str { "Mock Wi-Fi" }
    fn mac_address(&self) -> [u8; 6] { STA }
    fn needs_firmware(&self) -> bool { self.needs_fw && self.fw_loaded.is_none() }
    fn firmware_candidates(&self) -> &'static [&'static str] { &["mock-a.ucode", "mock-b.ucode"] }
    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        self.fw_loaded = Some(image.to_vec());
        Ok(())
    }
    fn start_scan(&mut self) -> Result<(), NetError> { Ok(()) }
    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> { self.scan_queue.pop_front() }
    fn uses_firmware_scan(&self) -> bool { true }
    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        self.channel = channel;
        Ok(())
    }
    fn transmit_80211(&mut self, f: &[u8]) -> Result<(), NetError> {
        self.tx_log.push(f.to_vec());
        Ok(())
    }
    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        let f = self.rx_queue.pop_front().ok_or(NetError::WouldBlock)?;
        buf[..f.len()].copy_from_slice(&f);
        Ok(f.len())
    }
    fn stop_hw(&mut self, _dev: PciHandle) { self.stopped = true; }
}

fn net(ssid: &str, bssid: u8, rssi: i8) -> ScannedNetwork {
    ScannedNetwork {
        ssid: Ssid::from_str(ssid),
        bssid: [bssid; 6],
        channel: 6,
        rssi_dbm: rssi,
        security: WifiSecurity::Wpa2Psk,
    }
}

#[test]
fn adapter_firmware_flow() {
    let phy = MockWifiPhy { needs_fw: true, ..Default::default() };
    let mut a = WifiNetAdapter::new(phy);
    assert_eq!(a.state(), WifiState::Uninitialized);
    assert!(a.trigger_scan().is_err());

    let mut buf = [0u8; 32];
    let mut empty = FakeFs::default();
    assert_eq!(a.load_firmware_from(&mut empty, &mut buf), Err(FirmwareError::NotFound));
    assert_eq!(a.state(), WifiState::FirmwareMissing);

    let mut fs = FakeFs::default();
    fs.files.insert(("firmware/wifi".into(), "mock-b.ucode".into()), vec![7; 12]);
    assert_eq!(a.load_firmware_from(&mut fs, &mut buf), Ok(12));
    assert_eq!(a.state(), WifiState::Idle);
    assert_eq!(a.phy.fw_loaded.as_deref(), Some(&[7u8; 12][..]));
}

#[test]
fn adapter_scan_dedup_and_keeps_strongest() {
    let mut a = WifiNetAdapter::new(MockWifiPhy::default());
    a.phy.scan_queue.extend([net("Nha", 1, -70), net("Nha", 1, -50), net("Cafe", 2, -80)]);
    a.trigger_scan().unwrap();
    assert_eq!(a.state(), WifiState::Scanning);
    assert_eq!(a.drain_scan_results(), 3);
    a.poll_mlme(10);
    assert_eq!(a.state(), WifiState::Idle);
    let list = a.scanned_networks();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].rssi_dbm, -50);

    // Bảng đầy: thay mạng yếu nhất khi gặp mạng mạnh hơn.
    let mut a = WifiNetAdapter::new(MockWifiPhy::default());
    for i in 0..MAX_SCANNED_NETWORKS as u8 {
        a.phy.scan_queue.push_back(net("x", i + 10, -60 - i as i8));
    }
    a.phy.scan_queue.push_back(net("strong", 200, -30));
    a.drain_scan_results();
    assert_eq!(a.scanned_networks().len(), MAX_SCANNED_NETWORKS);
    assert!(a.scanned_networks().iter().any(|n| n.bssid == [200; 6]));
    assert!(!a.scanned_networks().iter().any(|n| n.rssi_dbm == -60 - 23));
}

#[test]
fn adapter_acts_as_netdevice() {
    let mut a = WifiNetAdapter::new(MockWifiPhy::default());
    let eth = eth_frame(GW, STA, 0x0800, &[1, 2, 3]);
    assert!(!a.is_link_up());
    assert_eq!(a.transmit(&eth), Err(NetError::LinkDown));

    a.mark_connected(Ssid::from_str("Nha"), AP, 11, None).unwrap();
    assert!(a.is_link_up());
    assert_eq!(a.phy.channel, 11);
    assert_eq!(a.current_ssid().as_str(), "Nha");

    a.transmit(&eth).unwrap();
    a.transmit(&eth).unwrap();
    assert_eq!(a.tx_packets(), 2);
    let seq = |f: &Vec<u8>| u16::from_le_bytes([f[22], f[23]]) >> 4;
    assert_eq!(seq(&a.phy.tx_log[0]), 0);
    assert_eq!(seq(&a.phy.tx_log[1]), 1);
    assert_eq!(a.transmit(&[0u8; 5]), Err(NetError::InvalidFrame));

    // RX: Beacon + ACK + Null-data + gói AP lạ bị bỏ qua, gói Data hợp lệ được trả về.
    let mut beacon = vec![0x80, 0x00];
    beacon.extend_from_slice(&[0u8; 30]);
    let ack = vec![0xD4, 0x00, 0, 0, 1, 2, 3, 4, 5, 6];
    let mut null = ap_to_sta(STA, GW, 0x0800, &[], false);
    null[0] |= 0x40;
    let mut foreign = ap_to_sta(STA, GW, 0x0800, &[0xFF], false);
    foreign[10..16].copy_from_slice(&[9; 6]);
    let good = ap_to_sta(STA, GW, 0x0806, &[0xAB; 28], true);
    a.phy.rx_queue.extend([beacon, ack, null, foreign, good]);

    let mut out = [0u8; 1514];
    let n = a.receive(&mut out).unwrap();
    assert_eq!(&out[..n], &eth_frame(STA, GW, 0x0806, &[0xAB; 28])[..]);
    assert_eq!(a.rx_packets(), 1);
    assert_eq!(a.mgmt_frames_seen(), 1);
    assert_eq!(a.receive(&mut out), Err(NetError::WouldBlock));

    a.stop(PciHandle { bus: 0, slot: 0, function: 0 });
    assert!(a.phy.stopped);
    assert!(!a.is_link_up());
}

#[test]
fn adapter_receive_budget_is_non_blocking() {
    let mut a = WifiNetAdapter::new(MockWifiPhy::default());
    a.mark_connected(Ssid::from_str("Nha"), AP, 1, None).unwrap();
    for _ in 0..20 {
        a.phy.rx_queue.push_back(vec![0x80, 0x00, 0, 0]);
    }
    let mut out = [0u8; 1514];
    assert_eq!(a.receive(&mut out), Err(NetError::WouldBlock));
    assert_eq!(a.phy.rx_queue.len(), 0); // chỉ tiêu thụ tối đa 32 khung mỗi lần poll (20 < 32 -> hết hàng đợi)
}

#[test]
fn ssid_handles_long_and_binary_values() {
    let s = Ssid::from_bytes(&[b'A'; 40]);
    assert_eq!(s.as_bytes().len(), 32);
    assert!(Ssid::EMPTY.is_empty());
    assert_eq!(Ssid::from_bytes(&[0xFF, 0xFE]).as_str(), "<SSID nhị phân>");
}

// ---------------------------------------------------------------------------
// Bộ phân tích firmware TLV Intel (.ucode — AC 8265 dual-CPU + Secure Boot)
// ---------------------------------------------------------------------------

fn make_ucode_header(ver_text: &str) -> Vec<u8> {
    let mut b = vec![0u8; IWL_TLV_HEADER_LEN];
    b[4..8].copy_from_slice(&IWL_TLV_UCODE_MAGIC.to_le_bytes());
    let vb = ver_text.as_bytes();
    b[8..8 + vb.len()].copy_from_slice(vb);
    b[72..76].copy_from_slice(&36u32.to_le_bytes());
    b[76..80].copy_from_slice(&0xCA7B_901Du32.to_le_bytes());
    b
}

fn push_tlv(buf: &mut Vec<u8>, tlv_type: u32, payload: &[u8]) {
    buf.extend_from_slice(&tlv_type.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    while buf.len() % 4 != 0 {
        buf.push(0xAA); // padding 4-byte alignment
    }
}

fn push_sec_tlv(buf: &mut Vec<u8>, tlv_type: u32, sram_offset: u32, code: &[u8]) {
    let mut p = Vec::with_capacity(4 + code.len());
    p.extend_from_slice(&sram_offset.to_le_bytes());
    p.extend_from_slice(code);
    push_tlv(buf, tlv_type, &p);
}

#[test]
fn parse_ac8265_dual_cpu_secure_tlv_ucode() {
    let mut blob = make_ucode_header("36.ca7b901d.0 8265-36.ucode   ");
    // NUM_OF_CPU (TLV 27) = 2 (LMAC + UMAC), PHY_SKU (TLV 23) = 0x15
    push_tlv(&mut blob, 27, &2u32.to_le_bytes());
    push_tlv(&mut blob, 23, &0x0000_0015u32.to_le_bytes());
    // SEC_RT không chữ ký (19) xuất hiện trước nhưng phải bị ghi đè bởi SECURE_SEC_RT (26)
    push_sec_tlv(&mut blob, 19, 0x0000_1000, &[0x99; 5]);
    // SECURE_SEC_RT (26): CPU1 section -> SEPARATOR -> CPU2 section (lẻ 7 byte kiểm tra align 4) -> PAGING -> DRAM page
    push_sec_tlv(&mut blob, 26, 0x0040_4000, &[0x11; 16]);
    push_sec_tlv(&mut blob, 26, 0x0000_0000, &[0x22; 13]);
    push_sec_tlv(&mut blob, 26, CPU1_CPU2_SEPARATOR_SECTION, &[]);
    push_sec_tlv(&mut blob, 26, 0x0040_5000, &[0x33; 7]);
    push_sec_tlv(&mut blob, 26, PAGING_SEPARATOR_SECTION, &[]);
    push_sec_tlv(&mut blob, 26, 0x0044_0000, &[0x44; 32]);
    // SEC_INIT (20)
    push_sec_tlv(&mut blob, 20, 0x0040_4000, &[0x55; 8]);

    let fw = parse_iwl_ucode(&blob).unwrap();
    assert_eq!(fw.version_str(), "36.ca7b901d.0 8265-36.ucode");
    assert_eq!(fw.raw_ver, 36);
    assert_eq!(fw.num_cpus, 2);
    assert_eq!(fw.phy_sku, 0x15);
    assert!(fw.rt_img.is_secured);
    assert!(fw.init_img.is_secured);
    assert_eq!(fw.init_img.count, 1);
    assert_eq!(fw.rt_img.count, 4);

    let secs = fw.rt_img.active_sections();
    assert_eq!((secs[0].cpu_index, secs[0].is_paging, secs[0].sram_offset), (0, false, 0x0040_4000));
    assert_eq!(secs[0].slice(&blob), &[0x11; 16]);
    assert_eq!((secs[1].cpu_index, secs[1].is_paging, secs[1].data_len), (0, false, 13));
    assert_eq!((secs[2].cpu_index, secs[2].is_paging, secs[2].sram_offset), (1, false, 0x0040_5000));
    assert_eq!(secs[2].slice(&blob), &[0x33; 7]);
    assert_eq!((secs[3].cpu_index, secs[3].is_paging), (1, true));
    assert_eq!(secs[3].slice(&blob), &[0x44; 32]);
}

#[test]
fn parse_real_bundled_iwlwifi_8265_36_ucode_binary() {
    let (name, blob) = wifi::bundled_fw::lookup_bundled_firmware(
        IntelSiliconFamily::Iwl8265.firmware_candidates(),
    )
    .expect("Phải tìm thấy firmware nhúng sẵn cho Intel AC 8265");
    assert_eq!(name, "iwlwifi-8265-36.ucode");
    assert_eq!(blob.len(), 2_432_528);

    let fw = parse_iwl_ucode(blob).expect("Phải bóc tách thành công file iwlwifi-8265-36.ucode thật");
    assert_eq!(fw.num_cpus, 2);
    assert_eq!(fw.phy_sku, 0x0033_0018);
    assert!(fw.dqa_supported);
    assert_eq!(fw.n_scan_channels, 52);
    assert!(fw.has_capa(wifi::iwl_tlv::IWL_CAPA_LAR_SUPPORT));
    assert!(fw.has_capa(wifi::iwl_tlv::IWL_CAPA_UMAC_SCAN));
    assert!(fw.has_capa(wifi::iwl_tlv::IWL_CAPA_LAR_SUPPORT_V3));
    assert!(fw.has_capa(wifi::iwl_tlv::IWL_CAPA_CT_KILL_BY_FW));
    assert!(fw.has_api(wifi::iwl_tlv::IWL_API_STA_TYPE));
    assert!(fw.has_api(wifi::iwl_tlv::IWL_API_ADAPTIVE_DWELL));
    assert!(!fw.has_api(wifi::iwl_tlv::IWL_API_ADAPTIVE_DWELL_V2));
    assert!(fw.has_api(wifi::iwl_tlv::IWL_API_QUOTA_LOW_LATENCY));
    assert!(fw.rt_img.is_secured);
    assert!(fw.init_img.is_secured);
    // 4 CPU1 + 4 CPU2 + 2 UMAC Paging = 10 section thực thi trong RT image
    assert_eq!(fw.rt_img.count, 10);
    assert_eq!(fw.init_img.count, 11);

    let rt = fw.rt_img.active_sections();
    assert_eq!((rt[0].cpu_index, rt[0].is_paging, rt[0].sram_offset), (0, false, 0x0040_4000));
    assert_eq!((rt[4].cpu_index, rt[4].is_paging, rt[4].sram_offset), (1, false, 0x0040_5000));
    assert_eq!((rt[8].is_paging, rt[8].sram_offset, rt[8].data_len), (true, 0x0044_0000, 664));
    assert_eq!((rt[9].is_paging, rt[9].sram_offset, rt[9].data_len), (true, 0x0100_0000, 159_744));
}

#[test]
fn parse_legacy_tlv_and_reject_corrupt_ucode() {
    assert_eq!(parse_iwl_ucode(&[0; 20]), Err(TlvParseError::BufferTooShort));
    let mut bad = vec![0u8; IWL_TLV_HEADER_LEN];
    bad[4..8].copy_from_slice(b"NOPE");
    assert_eq!(parse_iwl_ucode(&bad), Err(TlvParseError::BadMagic));

    // Chỉ có header, thiếu section RT -> MissingRuntimeImage
    let empty_hdr = make_ucode_header("17.0");
    assert_eq!(parse_iwl_ucode(&empty_hdr), Err(TlvParseError::MissingRuntimeImage));

    // Legacy TLV_INST (1) + TLV_DATA (2)
    let mut leg = make_ucode_header("17.legacy");
    push_tlv(&mut leg, 1, &[0xA1; 12]);
    push_tlv(&mut leg, 2, &[0xB2; 8]);
    let fw = parse_iwl_ucode(&leg).unwrap();
    assert_eq!(fw.rt_img.count, 2);
    assert_eq!(fw.rt_img.active_sections()[0].sram_offset, LEGACY_INST_SRAM_OFFSET);
    assert_eq!(fw.rt_img.active_sections()[1].sram_offset, LEGACY_DATA_SRAM_OFFSET);

    // Bản ghi TLV khai báo dài hơn buffer -> TruncatedTlv
    let mut trunc = leg.clone();
    trunc.extend_from_slice(&19u32.to_le_bytes());
    trunc.extend_from_slice(&100u32.to_le_bytes());
    trunc.extend_from_slice(&[0; 8]);
    assert!(matches!(parse_iwl_ucode(&trunc), Err(TlvParseError::TruncatedTlv { .. })));
}

// ---------------------------------------------------------------------------
// WPA2-PSK Crypto Vectors (IEEE 802.11i / RFC 3394) + MLME + Full 4-Way Handshake
// ---------------------------------------------------------------------------

#[test]
fn ieee80211i_pbkdf2_pmk_official_test_vector() {
    // IEEE 802.11i-2004 Annex H.4 Test Case 1: passphrase = "password", SSID = "IEEE"
    let pmk = pbkdf2_wpa2_pmk(b"password", b"IEEE");
    let expected: [u8; 32] = [
        0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef,
        0x9e, 0xbb, 0x4b, 0x90, 0xb3, 0x8a, 0x5f, 0x90,
        0x2e, 0x83, 0xfe, 0x1b, 0x13, 0x5a, 0x70, 0xe2,
        0x3a, 0xed, 0x76, 0x2e, 0x97, 0x10, 0xa1, 0x2e,
    ];
    assert_eq!(pmk, expected);
}

#[test]
fn aes128_and_rfc3394_key_unwrap_official_vector() {
    // FIPS 197 Appendix B test vector
    let key: [u8; 16] = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6,
        0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f, 0x3c,
    ];
    let pt: [u8; 16] = [
        0x32, 0x43, 0xf6, 0xa8, 0x88, 0x5a, 0x30, 0x8d,
        0x31, 0x31, 0x98, 0xa2, 0xe0, 0x37, 0x07, 0x34,
    ];
    let ct_expected: [u8; 16] = [
        0x39, 0x25, 0x84, 0x1d, 0x02, 0xdc, 0x09, 0xfb,
        0xdc, 0x11, 0x85, 0x97, 0x19, 0x6a, 0x0b, 0x32,
    ];
    let aes = Aes128::new(&key);
    let ct = aes.encrypt_block(&pt);
    assert_eq!(ct, ct_expected);
    assert_eq!(aes.decrypt_block(&ct), pt);

    // RFC 3394 §4.1: 128-bit KEK unwrapping 128-bit Key Data
    let kek: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let wrapped: [u8; 24] = [
        0x1F, 0xA6, 0x8B, 0x0A, 0x81, 0x12, 0xB4, 0x47,
        0xAE, 0xF3, 0x4B, 0xD8, 0xFB, 0x5A, 0x7B, 0x82,
        0x9D, 0x3E, 0x86, 0x23, 0x71, 0xD2, 0xCF, 0xE5,
    ];
    let expected_key: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
    ];
    let mut out = [0u8; 32];
    let n = aes_key_unwrap_128(&kek, &wrapped, &mut out).unwrap();
    assert_eq!(n, 16);
    assert_eq!(&out[..16], &expected_key);
    let mut tampered = wrapped;
    tampered[5] ^= 1;
    assert!(aes_key_unwrap_128(&kek, &tampered, &mut out).is_none());
}

#[test]
fn ccmp_encrypt_decrypt_roundtrip_and_mic_verification() {
    let tk = [0x42u8; 16];
    let clear = ap_to_sta(STA, GW, 0x0800, &[10, 20, 30, 40, 50, 60, 70], true);
    let mut enc = [0u8; MAX_DOT11_FRAME_LEN];
    let enc_len = ccmp_encrypt_dot11(&tk, 0x0102_0304_0506, 0, &clear, &mut enc).unwrap();
    assert_eq!(enc_len, clear.len() + 16);
    assert_ne!(u16::from_le_bytes([enc[0], enc[1]]) & FC_PROTECTED, 0);

    let mut dec = [0u8; MAX_DOT11_FRAME_LEN];
    let (dec_len, pn) = ccmp_decrypt_dot11(&tk, &enc[..enc_len], &mut dec).unwrap();
    assert_eq!(pn, 0x0102_0304_0506);
    assert_eq!(&dec[..dec_len], &clear[..]);

    // Đảo 1 bit ciphertext -> MIC phải từ chối
    enc[38] ^= 0x01;
    assert_eq!(
        ccmp_decrypt_dot11(&tk, &enc[..enc_len], &mut dec),
        Err(CcmpError::MicMismatch)
    );
}

#[test]
fn mlme_beacon_parses_5ghz_ht_channel_and_wpa2_wpa3_mixed_rsn() {
    let mut b = vec![0u8; 36];
    let fc: u16 = FC_TYPE_MGMT | ((MGMT_SUBTYPE_BEACON as u16) << FC_SUBTYPE_SHIFT);
    b[0..2].copy_from_slice(&fc.to_le_bytes());
    b[4..10].copy_from_slice(&[0xFF; 6]);
    b[10..16].copy_from_slice(&AP);
    b[16..22].copy_from_slice(&AP);
    b[34..36].copy_from_slice(&0x0431u16.to_le_bytes()); // ESS + Privacy
    // SSID = "EasyOS_5G"
    b.extend_from_slice(&[0, 9]);
    b.extend_from_slice(b"EasyOS_5G");
    // IE 61 (HT Operation) -> Kênh 5 GHz 149
    b.extend_from_slice(&[61, 2, 149, 0]);
    // IE 48 (RSN): mixed WPA2-PSK (02) + WPA3-SAE (08) -> phải ưu tiên chọn Wpa2Psk
    b.extend_from_slice(&[
        48, 24,
        1, 0,
        0x00, 0x0F, 0xAC, 0x04,
        1, 0, 0x00, 0x0F, 0xAC, 0x04,
        2, 0, 0x00, 0x0F, 0xAC, 0x08, 0x00, 0x0F, 0xAC, 0x02,
        0, 0,
    ]);

    let net = parse_beacon_or_probe_resp(&b, 1, -48).unwrap();
    assert_eq!(net.ssid.as_str(), "EasyOS_5G");
    assert_eq!(net.channel, 149);
    assert_eq!(net.rssi_dbm, -48);
    assert_eq!(net.security, WifiSecurity::Wpa2Psk);
}

#[test]
fn mlme_beacon_parses_2ghz_ds_channel_and_open_security() {
    let mut b = vec![0u8; 36];
    let fc: u16 = FC_TYPE_MGMT | ((MGMT_SUBTYPE_BEACON as u16) << FC_SUBTYPE_SHIFT);
    b[0..2].copy_from_slice(&fc.to_le_bytes());
    b[4..10].copy_from_slice(&[0xFF; 6]);
    b[10..16].copy_from_slice(&AP);
    b[16..22].copy_from_slice(&AP);
    b[34..36].copy_from_slice(&0x0401u16.to_le_bytes()); // ESS, không Privacy -> Open
    // SSID = "EasyOS_2G"
    b.extend_from_slice(&[0, 9]);
    b.extend_from_slice(b"EasyOS_2G");
    // IE 3 (DS Parameter Set) -> Kênh 2.4 GHz 6
    b.extend_from_slice(&[3, 1, 6]);

    let net = parse_beacon_or_probe_resp(&b, 1, -52).unwrap();
    assert_eq!(net.ssid.as_str(), "EasyOS_2G");
    assert_eq!(net.channel, 6); // lấy từ IE 3, không phải fallback 1
    assert_eq!(net.rssi_dbm, -52);
    assert_eq!(net.security, WifiSecurity::Open);
}

#[test]
fn mlme_beacon_parses_2ghz_wep_when_privacy_bit_set() {
    let mut b = vec![0u8; 36];
    let fc: u16 = FC_TYPE_MGMT | ((MGMT_SUBTYPE_BEACON as u16) << FC_SUBTYPE_SHIFT);
    b[0..2].copy_from_slice(&fc.to_le_bytes());
    b[4..10].copy_from_slice(&[0xFF; 6]);
    b[10..16].copy_from_slice(&AP);
    b[16..22].copy_from_slice(&AP);
    b[34..36].copy_from_slice(&0x0411u16.to_le_bytes()); // ESS + Privacy, không RSN/WPA -> WEP
    b.extend_from_slice(&[0, 5]);
    b.extend_from_slice(b"Guest");
    b.extend_from_slice(&[3, 1, 11]);

    let net = parse_beacon_or_probe_resp(&b, 1, -70).unwrap();
    assert_eq!(net.channel, 11);
    assert_eq!(net.security, WifiSecurity::Wep);
}

/// RFC 3394 AES-128 Key Wrap helper chỉ dùng trong test để đóng vai Router phát EAPOL Msg 3/4.
fn aes_key_wrap_128_for_test(kek: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    assert!(plain.len() >= 16 && plain.len() % 8 == 0);
    let n = plain.len() / 8;
    let aes = Aes128::new(kek);
    let mut a = [0xA6u8; 8];
    let mut r = plain.to_vec();
    for j in 0..=5usize {
        for i in 1..=n {
            let mut blk = [0u8; 16];
            blk[0..8].copy_from_slice(&a);
            let roff = (i - 1) * 8;
            blk[8..16].copy_from_slice(&r[roff..roff + 8]);
            let enc = aes.encrypt_block(&blk);
            let t = ((n * j) + i) as u64;
            a.copy_from_slice(&enc[0..8]);
            for (k, tb) in t.to_be_bytes().iter().enumerate() {
                a[k] ^= *tb;
            }
            r[roff..roff + 8].copy_from_slice(&enc[8..16]);
        }
    }
    let mut out = Vec::with_capacity(8 + r.len());
    out.extend_from_slice(&a);
    out.extend_from_slice(&r);
    out
}

#[test]
fn full_wpa2_4way_handshake_and_ccmp_data_plane_end_to_end() {
    let mut a = WifiNetAdapter::new(MockWifiPhy::default());
    let pass = "easyos8265";
    let target = ScannedNetwork {
        ssid: Ssid::from_str("LaptopLab"),
        bssid: AP,
        channel: 36,
        rssi_dbm: -45,
        security: WifiSecurity::Wpa2Psk,
    };

    // Bước 1: Bắt đầu kết nối -> Adapter phát 802.11 Auth (Seq 1)
    a.begin_connect(target, pass, 777).unwrap();
    assert_eq!(a.state(), WifiState::Authenticating);
    assert_eq!(a.phy.tx_log.len(), 1);

    // Bước 2: AP trả lời Auth (Seq 2, status = 0) -> Adapter phát Assoc Request có RSN IE
    let mut auth_resp = vec![0u8; 30];
    auth_resp[0..2].copy_from_slice(&(FC_TYPE_MGMT | ((MGMT_SUBTYPE_AUTH as u16) << 4)).to_le_bytes());
    auth_resp[4..10].copy_from_slice(&STA);
    auth_resp[10..16].copy_from_slice(&AP);
    auth_resp[16..22].copy_from_slice(&AP);
    auth_resp[26..28].copy_from_slice(&2u16.to_le_bytes());
    a.phy.rx_queue.push_back(auth_resp);

    let mut rx_buf = [0u8; 1514];
    let _ = a.receive(&mut rx_buf);
    assert_eq!(a.state(), WifiState::Associating);
    assert_eq!(a.phy.tx_log.len(), 2);
    assert!(a.phy.tx_log[1].windows(WPA2_RSN_IE_CCMP_PSK.len()).any(|w| w == WPA2_RSN_IE_CCMP_PSK));

    // Bước 3: AP trả lời Assoc Response (status = 0, aid = 1) -> Adapter sang HandshakingWpa2
    let mut assoc_resp = vec![0u8; 30];
    assoc_resp[0..2].copy_from_slice(&(FC_TYPE_MGMT | ((MGMT_SUBTYPE_ASSOC_RESP as u16) << 4)).to_le_bytes());
    assoc_resp[4..10].copy_from_slice(&STA);
    assoc_resp[10..16].copy_from_slice(&AP);
    assoc_resp[16..22].copy_from_slice(&AP);
    assoc_resp[28..30].copy_from_slice(&1u16.to_le_bytes());
    a.phy.rx_queue.push_back(assoc_resp);
    let _ = a.receive(&mut rx_buf);
    assert_eq!(a.state(), WifiState::HandshakingWpa2);
    assert!(!a.is_link_up());

    // Bước 4: AP gửi EAPOL Message 1/4 (Pairwise | Ack, version=2, replay=1, ANonce)
    let anonce = [0x37u8; 32];
    let mut msg1_eapol = vec![0u8; 4 + 95];
    msg1_eapol[0] = 2; // EAPOL v2
    msg1_eapol[1] = 3; // EAPOL-Key
    msg1_eapol[2..4].copy_from_slice(&95u16.to_be_bytes());
    msg1_eapol[4] = 2; // RSN Key Descriptor
    msg1_eapol[5..7].copy_from_slice(&(0x008Au16).to_be_bytes()); // Ver=2 | Pairwise(8) | Ack(0x80)
    msg1_eapol[7..9].copy_from_slice(&16u16.to_be_bytes());
    msg1_eapol[9..17].copy_from_slice(&1u64.to_be_bytes()); // Replay = 1
    msg1_eapol[17..49].copy_from_slice(&anonce);
    a.phy.rx_queue.push_back(ap_to_sta(STA, AP, 0x888E, &msg1_eapol, false));

    let _ = a.receive(&mut rx_buf);
    assert_eq!(a.phy.tx_log.len(), 3); // Đã gửi EAPOL Msg 2/4!

    // Trích SNonce từ Msg 2/4 của Adapter và kiểm chứng chữ ký MIC bằng PMK/PTK của Router
    let mut msg2_eth = [0u8; 512];
    let msg2_eth_len = dot11_to_ether(&a.phy.tx_log[2], None, &mut msg2_eth).unwrap();
    let msg2_eapol = &msg2_eth[14..msg2_eth_len];
    let mut snonce = [0u8; 32];
    snonce.copy_from_slice(&msg2_eapol[17..49]);

    let pmk = pbkdf2_wpa2_pmk(pass.as_bytes(), b"LaptopLab");
    let ptk = derive_wpa2_ptk(&pmk, &AP, &STA, &anonce, &snonce);

    // Bước 5: AP bọc khóa nhóm GTK bằng RFC 3394 và ký EAPOL Message 3/4 (Ver=2 | Pairwise | Ack | MIC | Secure | EncData = 0x13CA)
    let ap_gtk: [u8; 16] = [0x91; 16];
    let mut kde = vec![0xDD, 22, 0x00, 0x0F, 0xAC, 0x01, 0x01, 0x00]; // GTK KDE KeyID=1
    kde.extend_from_slice(&ap_gtk); // tổng 24 byte (bội số của 8)
    let wrapped_kde = aes_key_wrap_128_for_test(&ptk.kek, &kde);

    let body3_len = 95 + wrapped_kde.len();
    let mut msg3_eapol = vec![0u8; 4 + body3_len];
    msg3_eapol[0] = 2;
    msg3_eapol[1] = 3;
    msg3_eapol[2..4].copy_from_slice(&(body3_len as u16).to_be_bytes());
    msg3_eapol[4] = 2;
    msg3_eapol[5..7].copy_from_slice(&0x13CAu16.to_be_bytes());
    msg3_eapol[7..9].copy_from_slice(&16u16.to_be_bytes());
    msg3_eapol[9..17].copy_from_slice(&2u64.to_be_bytes()); // Replay = 2
    msg3_eapol[17..49].copy_from_slice(&anonce);
    msg3_eapol[4 + 93..4 + 95].copy_from_slice(&(wrapped_kde.len() as u16).to_be_bytes());
    msg3_eapol[4 + 95..].copy_from_slice(&wrapped_kde);
    let mic3 = hmac_sha1(&ptk.kck, &msg3_eapol);
    msg3_eapol[4 + 77..4 + 93].copy_from_slice(&mic3[..16]);

    a.phy.rx_queue.push_back(ap_to_sta(STA, AP, 0x888E, &msg3_eapol, false));
    let _ = a.receive(&mut rx_buf);

    // Adapter phải phát Msg 4/4 và chuyển thẳng lên Connected (Link UP)!
    assert_eq!(a.state(), WifiState::Connected);
    assert!(a.is_link_up());
    assert_eq!(a.phy.tx_log.len(), 4);

    // Bước 6: Kiểm chứng truyền/nhận dữ liệu thực tế qua AES-CCMP!
    let arp_out = eth_frame([0xFF; 6], STA, 0x0806, &[0x5A; 28]);
    a.transmit(&arp_out).unwrap();
    assert_eq!(a.phy.tx_log.len(), 5);
    let tx_on_air = &a.phy.tx_log[4];
    // Gói phát ra trên không trung bắt buộc đã bật cờ FC_PROTECTED và giải mã được bằng PTK.tk!
    assert_ne!(u16::from_le_bytes([tx_on_air[0], tx_on_air[1]]) & FC_PROTECTED, 0);
    let mut clear_tx = [0u8; MAX_DOT11_FRAME_LEN];
    let (clear_tx_len, tx_pn) = ccmp_decrypt_dot11(&ptk.tk, tx_on_air, &mut clear_tx).unwrap();
    assert_eq!(tx_pn, 1);
    let mut decoded_eth = [0u8; 1514];
    let dec_eth_len = dot11_to_ether(&clear_tx[..clear_tx_len], Some(AP), &mut decoded_eth).unwrap();
    assert_eq!(&decoded_eth[..dec_eth_len], &arp_out[..]);

    // AP gửi gói Broadcast mã hóa bằng GTK -> Adapter phải tự chọn GTK giải mã thành công!
    let bcast_clear = ap_to_sta([0xFF; 6], GW, 0x0806, &[0x77; 28], false);
    let mut bcast_enc = [0u8; MAX_DOT11_FRAME_LEN];
    let bcast_enc_len = ccmp_encrypt_dot11(&ap_gtk, 9, 1, &bcast_clear, &mut bcast_enc).unwrap();
    a.phy.rx_queue.push_back(bcast_enc[..bcast_enc_len].to_vec());

    let rx_n = a.receive(&mut rx_buf).unwrap();
    assert_eq!(&rx_buf[..rx_n], &eth_frame([0xFF; 6], GW, 0x0806, &[0x77; 28])[..]);
}

#[test]
fn atheros_ar9485_tx_ptr_checksum_and_2g_synth_math() {
    use wifi::{ar9003_ptr_checksum_words, ar9485_channel_sel_2g, ar9485_initvals};

    // Kiểm tra kích thước bảng INI của AR9485 được sinh đúng đặc tả Atheros AR9003
    assert_eq!(ar9485_initvals::AR9485_SOC_PREAMBLE.len(), 8);
    assert_eq!(ar9485_initvals::AR9485_MAC_CORE.len(), 158);
    assert_eq!(ar9485_initvals::AR9485_BB_CORE.len(), 133);
    assert_eq!(ar9485_initvals::AR9485_RADIO_CORE.len(), 61);
    assert_eq!(ar9485_initvals::AR9485_PCIE_SERDES.len(), 3);

    // Kênh 1 (2412 MHz): (2412 * 4) = 9648 = 80 * 120 + 48
    // chan_int = 80 (0x50), chan_frac = (48 * 0x20000) / 120 = 52428 (0xCCCC)
    let sel_ch1 = ar9485_channel_sel_2g(2412);
    assert_eq!(sel_ch1 >> 17, 80);
    assert_eq!(sel_ch1 & 0x1FFFF, (48 * 0x20000) / 120);

    // Kênh 6 (2437 MHz) và Kênh 11 (2462 MHz) tăng nghiêm ngặt theo tần số
    let sel_ch6 = ar9485_channel_sel_2g(2437);
    let sel_ch11 = ar9485_channel_sel_2g(2462);
    assert!(sel_ch1 < sel_ch6 && sel_ch6 < sel_ch11);

    // Checksum con trỏ DMA `ar9003_txc` gấp 32-bit thành 16-bit khớp `ar9003_calc_ptr_chksum`
    let info = (0x168Cu32 << 16) | (1 << 15) | (1 << 14) | 0x17;
    let data0 = 0x0123_4800u32;
    let ctl3 = 60u32 << 16;
    let words = [info, 0, data0, ctl3, 0, 0, 0, 0, 0, 0];
    let raw_sum = info.wrapping_add(data0).wrapping_add(ctl3);
    let expected = (((raw_sum & 0xFFFF) + (raw_sum >> 16)) & 0xFFFF) as u16;
    assert_eq!(ar9003_ptr_checksum_words(&words), expected);
}

#[test]
fn atheros_ar9002_ar928x_srev_decode_ini_tables_and_2g_synth() {
    use wifi::{ar9002_channel_sel_2g, ar9002_initvals, decode_ath9k_srev_pair};

    // Kiểm tra kích thước 19 bảng INI 2.4 GHz HT20 của AR9280 / AR9285 / AR9287
    assert_eq!(ar9002_initvals::AR9280_PCIE_SERDES.len(), 10);
    assert_eq!(ar9002_initvals::AR9285_MODES_2G20.len(), 302);
    assert_eq!(ar9002_initvals::AR9285_COMMON.len(), 316);
    assert_eq!(ar9002_initvals::AR9285_TX_GAIN_ORIG_2G20.len(), 37);
    assert_eq!(ar9002_initvals::AR9285_TX_GAIN_XE20_NORM_2G20.len(), 37);
    assert_eq!(ar9002_initvals::AR9287_MODES_2G20.len(), 43);
    assert_eq!(ar9002_initvals::AR9287_COMMON.len(), 365);
    assert_eq!(ar9002_initvals::AR9287_RX_GAIN_2G20.len(), 258);
    assert_eq!(ar9002_initvals::AR9287_TX_GAIN_2G20.len(), 45);
    assert_eq!(ar9002_initvals::AR9287_CCK_FIR_NORMAL.len(), 3);
    assert_eq!(ar9002_initvals::AR9280_MODES_2G20.len(), 46);
    assert_eq!(ar9002_initvals::AR9280_COMMON.len(), 340);

    // Giải mã AR_SREV (ID2 = 0xFF): AR9280 2.0 (0x80.1), AR9285 1.2 (0xC0.2), AR9287 1.3 (0x180.3), AR9485 1.1 (0x240.1)
    assert_eq!(decode_ath9k_srev_pair((0x080 << 12) | (1 << 8) | 0xFF), (0x080, 1));
    assert_eq!(decode_ath9k_srev_pair((0x0C0 << 12) | (2 << 8) | 0xFF), (0x0C0, 2));
    assert_eq!(decode_ath9k_srev_pair((0x180 << 12) | (3 << 8) | 0xFF), (0x180, 3));
    assert_eq!(decode_ath9k_srev_pair((0x240 << 12) | (1 << 8) | 0xFF), (0x240, 1));

    // CHANSEL_2G(2412) = (2412 * 65536) / 15 = 0x00A0_CCCD -> int = 80, frac = 0x0CCCD (~0.4 * 2^17)
    let ch1 = ar9002_channel_sel_2g(2412);
    let ch6 = ar9002_channel_sel_2g(2437);
    let ch13 = ar9002_channel_sel_2g(2472);
    assert_eq!(ch1, (2412 * 0x10000) / 15);
    assert_eq!(ch1 >> 17, 80);
    assert!(ch1 < ch6 && ch6 < ch13);
}

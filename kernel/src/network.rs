//! Ethernet interface (Realtek PCIe/PCI & AMD PCnet), DHCP lease acquisition, ARP, NetBIOS/WSD & SMB2.
use crate::{
    netwire::{self, FRAME_SIZE},
    pcnet::Card,
    realtek::RealtekCard,
};
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;

pub const MAX_PEERS: usize = 32;
static NET_GENERATION: AtomicU64 = AtomicU64::new(1);
static HAS_ADAPTER: AtomicBool = AtomicBool::new(false);
static IS_BOUND: AtomicBool = AtomicBool::new(false);
static SMB: Mutex<crate::smb::SmbClient> = Mutex::new(crate::smb::SmbClient::new());

pub fn smb_request_shares(ip: [u8; 4]) {
    SMB.lock().request_shares(ip, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_dir(ip: [u8; 4], share: &str, subpath: &str) {
    SMB.lock().request_dir(ip, share, subpath, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_file(ip: [u8; 4], share: &str, subpath: &str) {
    SMB.lock().request_file(ip, share, subpath, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_share_info(ip: [u8; 4], share: &str) {
    SMB.lock().request_share_info(ip, share, crate::timer::ticks());
    bump_generation();
}

pub fn smb_share_fs_state() -> crate::smb::ShareFsState {
    SMB.lock().share_fs_state
}

pub fn smb_dir_meta() -> (u64, u64, u64, bool) {
    let smb = SMB.lock();
    (
        smb.dir_created,
        smb.dir_accessed,
        smb.dir_modified,
        smb.dir_readonly,
    )
}

pub fn smb_save_credentials(ip: [u8; 4], user: &str, pass: &str) {
    SMB.lock().save_credentials(ip, user, pass);
}

pub fn smb_cancel() {
    SMB.lock().cancel();
}

pub fn smb_status() -> crate::smb::SmbStatus {
    SMB.lock().status()
}

pub fn smb_failure_details() -> Option<crate::smb::ProtocolReply> {
    SMB.lock().failure_details()
}

pub fn smb_target_ip() -> [u8; 4] {
    SMB.lock().target_ip()
}

pub fn smb_share_count() -> usize {
    SMB.lock().share_count
}

pub fn smb_share_at(idx: usize) -> Option<crate::smb::ShareEntry> {
    let smb = SMB.lock();
    (idx < smb.share_count).then(|| smb.shares[idx])
}

pub fn smb_entry_count() -> usize {
    SMB.lock().entry_count
}

pub fn smb_entry_at(idx: usize) -> Option<crate::smb::RemoteDirEntry> {
    let smb = SMB.lock();
    (idx < smb.entry_count).then(|| smb.entries[idx])
}

pub fn smb_file_data(out: &mut [u8]) -> usize {
    let smb = SMB.lock();
    let n = smb.file_len.min(out.len());
    out[..n].copy_from_slice(&smb.file_data[..n]);
    n
}

pub fn tray_status() -> (bool, bool, crate::pcnet::ActivityLed) {
    (
        HAS_ADAPTER.load(Ordering::Relaxed),
        IS_BOUND.load(Ordering::Relaxed),
        crate::pcnet::activity_led(),
    )
}

pub fn generation() -> u64 {
    NET_GENERATION.load(Ordering::Relaxed)
}

pub fn bump_generation() {
    NET_GENERATION.fetch_add(1, Ordering::Relaxed);
}

enum NicDriver {
    Realtek(RealtekCard),
    Pcnet(Card),
}

impl NicDriver {
    fn mac(&self) -> [u8; 6] {
        match self {
            Self::Realtek(c) => c.mac,
            Self::Pcnet(c) => c.mac,
        }
    }
    fn short_name(&self) -> &'static str {
        match self {
            Self::Realtek(c) => c.kind.label(),
            Self::Pcnet(_) => "PCnet",
        }
    }
    fn received(&self) -> u64 {
        match self {
            Self::Realtek(c) => c.received,
            Self::Pcnet(c) => c.received,
        }
    }
    fn sent(&self) -> u64 {
        match self {
            Self::Realtek(c) => c.sent,
            Self::Pcnet(c) => c.sent,
        }
    }
    fn send(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        match self {
            Self::Realtek(c) => c.send(frame),
            Self::Pcnet(c) => c.send(frame),
        }
    }
    fn receive(&mut self, output: &mut [u8]) -> Option<usize> {
        match self {
            Self::Realtek(c) => c.receive(output),
            Self::Pcnet(c) => c.receive(output),
        }
    }
}

struct State {
    card: Option<NicDriver>,
    rx: [u8; FRAME_SIZE],
    tx: [u8; FRAME_SIZE],
    xid: u32,
    offered: Option<([u8; 4], [u8; 4])>,
    bound: Option<[u8; 4]>,
    lease: u32,
    ticks: u32,
    discovery_ticks: u32,
    discovery_id: u32,
    mask: [u8; 4],
    router: [u8; 4],
    scan_cursor: u16,
    scan_poll_div: u8,
    last_second: Option<u32>,
    peers: [([u8; 32], [u8; 4]); MAX_PEERS],
    peer_count: usize,
}
static STATE: Mutex<State> = Mutex::new(State {
    card: None,
    rx: [0; FRAME_SIZE],
    tx: [0; FRAME_SIZE],
    xid: 0,
    offered: None,
    bound: None,
    lease: 0,
    ticks: 0,
    discovery_ticks: 30,
    discovery_id: 0,
    mask: [0; 4],
    router: [0; 4],
    scan_cursor: 0,
    scan_poll_div: 0,
    last_second: None,
    peers: [([0; 32], [0; 4]); MAX_PEERS],
    peer_count: 0,
});
struct Text {
    bytes: [u8; 96],
    len: usize,
}
impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.len + s.len() > 96 {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}
fn info(args: fmt::Arguments<'_>) {
    let mut text = Text {
        bytes: [0; 96],
        len: 0,
    };
    let _ = text.write_fmt(args);
    crate::log::log_info(core::str::from_utf8(&text.bytes[..text.len]).unwrap_or("Network event"));
}
pub fn init(mapper: &mut OffsetPageTable<'_>) {
    match RealtekCard::init(mapper) {
        Ok(Some(rtl)) => {
            let mut state = STATE.lock();
            let m = rtl.mac;
            let label = rtl.kind.label();
            let t = crate::rtc::now();
            state.xid = u32::from_be_bytes([m[2], m[3], m[4], m[5]])
                ^ ((t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32) << 8)
                ^ 0x45535901;
            state.card = Some(NicDriver::Realtek(rtl));
            state.ticks = 4;
            HAS_ADAPTER.store(true, Ordering::Relaxed);
            info(format_args!(
                "Realtek {} ready MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                label, m[0], m[1], m[2], m[3], m[4], m[5]
            ));
            return;
        }
        Ok(None) => {}
        Err(error) => crate::log::log_error(error),
    }

    match Card::init(mapper) {
        Ok(Some(card)) => {
            let mut state = STATE.lock();
            let m = card.mac;
            let t = crate::rtc::now();
            state.xid = u32::from_be_bytes([m[2], m[3], m[4], m[5]])
                ^ ((t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32) << 8)
                ^ 0x45535901;
            state.card = Some(NicDriver::Pcnet(card));
            state.ticks = 4;
            HAS_ADAPTER.store(true, Ordering::Relaxed);
            info(format_args!(
                "PCnet ready MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0], m[1], m[2], m[3], m[4], m[5]
            ));
        }
        Ok(None) => crate::log::log_info("Network: no Realtek or AMD PCnet PCI adapter present"),
        Err(error) => crate::log::log_error(error),
    }
}
pub fn summary(out: &mut [u8; 48]) -> Option<(&str, bool)> {
    let state = STATE.lock();
    let card = state.card.as_ref()?;
    let mac = card.mac();
    let driver = card.short_name();
    let mut text = Text {
        bytes: [0; 96],
        len: 0,
    };
    let bound = if let Some(ip) = state.bound {
        if state.peer_count > 0 {
            let _ = write!(
                text,
                "Net: {}.{}.{}.{} ({} PC)",
                ip[0], ip[1], ip[2], ip[3], state.peer_count
            );
        } else {
            let _ = write!(
                text,
                "Net: {}.{}.{}.{} ({})",
                ip[0], ip[1], ip[2], ip[3], driver
            );
        }
        true
    } else {
        let _ = write!(
            text,
            "Net: {} {:02x}:{:02x}:{:02x} (DHCP...)",
            driver, mac[3], mac[4], mac[5]
        );
        false
    };
    let len = text.len.min(out.len());
    out[..len].copy_from_slice(&text.bytes[..len]);
    core::str::from_utf8(&out[..len]).ok().map(|s| (s, bound))
}
pub fn peers(out: &mut [([u8; 32], [u8; 4])]) -> usize {
    let state = STATE.lock();
    let n = state.peer_count.min(out.len());
    out[..n].copy_from_slice(&state.peers[..n]);
    n
}
pub fn status_detail() -> Option<([u8; 6], Option<([u8; 4], [u8; 4])>, usize, bool)> {
    let state = STATE.lock();
    let card = state.card.as_ref()?;
    let ip_mask = state.bound.map(|ip| (ip, state.mask));
    let scanning = state.bound.is_some() && state.scan_cursor < 254;
    Some((card.mac(), ip_mask, state.peer_count, scanning))
}
pub fn refresh_discovery() {
    let mut state = STATE.lock();
    state.discovery_ticks = 30;
    state.scan_cursor = 0;
    state.scan_poll_div = 6;
    bump_generation();
}
pub fn poll(now: Option<crate::rtc::DateTime>) -> bool {
    let mut state = STATE.lock();
    let State {
        card,
        rx,
        tx,
        xid,
        offered,
        bound,
        lease,
        ticks,
        discovery_ticks,
        discovery_id,
        mask,
        router,
        scan_cursor,
        scan_poll_div,
        last_second,
        peers,
        peer_count,
    } = &mut *state;
    let Some(card) = card else {
        let mut smb = SMB.lock();
        if smb.is_busy() {
            let (_, smb_changed) = smb.poll_tx([0; 6], None, [0; 4], [0; 4], tx, crate::timer::ticks());
            if smb_changed {
                bump_generation();
            }
            return smb_changed;
        }
        return false;
    };
    let now_tick = crate::timer::ticks();
    let mut changed = false;
    if let Some(t) = now {
        let second = t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32;
        let elapsed = match *last_second {
            None => 1,
            Some(prev) => ((second + 86400 - prev) % 86400).max(1),
        };
        *last_second = Some(second);
        *ticks = ticks.saturating_add(elapsed);
        *discovery_ticks = discovery_ticks.saturating_add(elapsed);
        if bound.is_some() {
            *lease = lease.saturating_sub(elapsed);
            if *lease == 0 {
                *bound = None;
                IS_BOUND.store(false, Ordering::Relaxed);
                *offered = None;
                *ticks = 4;
                *peer_count = 0;
                *discovery_ticks = 30;
                changed = true;
                crate::log::log_warn("Network DHCP lease expired; reacquiring");
            }
        }
    }
    // Fixed budget keeps a busy link from starving mouse/keyboard processing.
    let card_mac = card.mac();
    for _ in 0..8 {
        let Some(n) = card.receive(rx) else {
            break;
        };
        if n == 0 {
            continue;
        }
        if let Some(ip) = *bound {
            let mut smb = SMB.lock();
            if smb.is_busy() {
                let (smb_tx, smb_changed) = smb.on_frame(&rx[..n], card_mac, ip, tx, now_tick);
                if let Some(tx_len) = smb_tx {
                    let _ = card.send(&tx[..tx_len]);
                }
                if smb_changed {
                    changed = true;
                }
            }
        }
        if let Some(reply) = netwire::dhcp_reply(&rx[..n], card_mac, *xid) {
            if reply.kind == 2 && bound.is_none() && offered.is_none() {
                *offered = Some((reply.ip, reply.server));
                *ticks = 4;
                crate::serial_println!(
                    "[NET] DHCP OFFER received rx={} tx={}",
                    card.received(),
                    card.sent()
                );
            } else if reply.kind == 5
                && *offered == Some((reply.ip, reply.server))
                && bound.is_none()
                && reply.lease > 0
            {
                *bound = Some(reply.ip);
                IS_BOUND.store(true, Ordering::Relaxed);
                *lease = reply.lease.min(86400);
                *mask = reply.mask;
                *router = reply.router;
                *scan_cursor = 0;
                *discovery_ticks = 30;
                changed = true;
                info(format_args!(
                    "Network DHCP bound {}.{}.{}.{}",
                    reply.ip[0], reply.ip[1], reply.ip[2], reply.ip[3]
                ));
                crate::serial_println!(
                    "[NET] DHCP ACK rx={} tx={} lease={}",
                    card.received(),
                    card.sent(),
                    reply.lease
                );
            } else if reply.kind == 6 && offered.is_some_and(|(_, server)| server == reply.server) {
                if bound.is_some() {
                    changed = true;
                }
                *bound = None;
                IS_BOUND.store(false, Ordering::Relaxed);
                *offered = None;
                *ticks = 0;
                crate::log::log_warn("Network DHCP NAK; restarting discovery");
            }
        } else if let Some(ip) = *bound {
            if let Some((peer_mac,peer_ip)) = crate::discovery::arp_neighbor(&rx[..n],card_mac,ip,*mask) {
                let n = crate::discovery::nbstat_query(tx,card_mac,ip,peer_mac,peer_ip);
                let _ = card.send(&tx[..n]);
                crate::serial_println!("[NET] ARP neighbor {}.{}.{}.{}; unicast NBSTAT",peer_ip[0],peer_ip[1],peer_ip[2],peer_ip[3]);
            } else if let Some(n) = netwire::arp_reply(&rx[..n], card_mac, ip, tx) {
                let _ = card.send(&tx[..n]);
            } else if let Some(n) = netwire::icmp_echo_reply(&rx[..n], card_mac, ip, tx) {
                let _ = card.send(&tx[..n]);
                crate::serial_println!("[NET] ICMP echo reply");
            } else if let Some(n) = netwire::nbns_reply(&rx[..n], card_mac, ip, tx) {
                let _ = card.send(&tx[..n]);
                crate::serial_println!("[NET] NetBIOS name query answered");
            } else if let Some(n) = netwire::nbstat_reply(&rx[..n], card_mac, ip, tx) {
                let _ = card.send(&tx[..n]);
                crate::serial_println!("[NET] NetBIOS node status answered");
            } else if let Some((name, peer_ip)) = crate::discovery::node_status(&rx[..n])
                .or_else(|| crate::discovery::announcement(&rx[..n]))
                .or_else(|| crate::discovery::windows_host(&rx[..n], *discovery_id)) {
                if peer_ip == ip || peer_ip == [0;4] || peer_ip[0] >= 224 { continue; }
                let wsd = crate::discovery::windows_host(&rx[..n], *discovery_id).is_some();
                if let Some(slot) = peers[..*peer_count].iter().position(|(_, p)| *p == peer_ip) {
                    // Keep the NetBIOS name when a later WSD response only supplies an IP.
                    if !wsd && peers[slot].0 != name { peers[slot] = (name, peer_ip); changed = true; }
                } else if *peer_count < peers.len() {
                    peers[*peer_count] = (name, peer_ip);
                    *peer_count += 1;
                    changed = true;
                    info(format_args!("LAN computer {} at {}.{}.{}.{}",
                        core::str::from_utf8(&name).unwrap_or("?").trim_end_matches('\0'),
                        peer_ip[0],peer_ip[1],peer_ip[2],peer_ip[3]));
                }
                if wsd {
                    let n = crate::discovery::nbstat_query(tx,card_mac,ip,rx[6..12].try_into().unwrap(),peer_ip);
                    let _ = card.send(&tx[..n]);
                }
            }
        }
    }
    if let Some(ip) = *bound {
        let smb_busy = {
            let mut smb = SMB.lock();
            let (smb_tx, smb_changed) =
                smb.poll_tx(card_mac, Some(ip), *mask, *router, tx, now_tick);
            if let Some(tx_len) = smb_tx {
                let _ = card.send(&tx[..tx_len]);
            }
            if smb_changed {
                changed = true;
            }
            smb.is_busy()
        };
        if !smb_busy && *discovery_ticks >= 30 {
            *discovery_id = discovery_id.wrapping_add(1);
            let n = crate::discovery::wsd_probe(tx, card_mac, ip, *discovery_id);
            let _ = card.send(&tx[..n]);
            let dest = crate::discovery::broadcast(ip,*mask).unwrap_or([255;4]);
            let n = crate::discovery::nbstat_query(tx, card_mac, ip, [255;6], dest);
            let _ = card.send(&tx[..n]);
            *discovery_ticks = 0;
            if *scan_cursor >= 254 { *scan_cursor = 0; }
            *scan_poll_div = 6;
            crate::serial_println!("[NET] LAN discovery: WSD Probe + NBSTAT query");
        }
        if !smb_busy && *scan_cursor < 254 && *mask != [0;4] {
            *scan_poll_div = scan_poll_div.saturating_add(1);
            if *scan_poll_div >= 6 || now.is_some() {
                *scan_poll_div = 0;
                for _ in 0..8 {
                    if *scan_cursor >= 254 { break; }
                    if let Some(target) = crate::discovery::scan_target(ip,*mask,*scan_cursor) {
                        let n = crate::discovery::arp_request(tx,card_mac,ip,target);
                        if card.send(&tx[..n]).is_err() { break; }
                    }
                    *scan_cursor += 1;
                }
                if *scan_cursor == 254 {
                    changed = true;
                    info(format_args!("LAN scan complete: {} computers found",*peer_count));
                }
            }
        }
    }
    if bound.is_none() && *ticks >= 4 {
        let n = netwire::dhcp_request(tx, card_mac, *xid, *offered);
        if card.send(&tx[..n]).is_ok() {
            *ticks = 0;
            crate::serial_println!(
                "[NET] DHCP {} queued tx={}",
                if offered.is_some() {
                    "REQUEST"
                } else {
                    "DISCOVER"
                },
                card.sent()
            );
        }
    }
    if changed {
        bump_generation();
    }
    changed
}

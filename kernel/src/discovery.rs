//! Bounded LAN discovery: NetBIOS node status and Windows WS-Discovery.
use crate::netwire::{checksum, FRAME_SIZE};
pub const NAME_LEN: usize = 32;
pub const PROBE_ID: &str = "urn:uuid:ea510500-0000-4000-8000-000000000001";
const PROBE: &str = concat!(
    "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" ",
    "xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" ",
    "xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" ",
    "xmlns:p=\"http://schemas.microsoft.com/windows/pub/2005/07\"><s:Header>",
    "<a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>",
    "<a:MessageID>urn:uuid:ea510500-0000-4000-8000-000000000001</a:MessageID>",
    "<a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>",
    "<a:ReplyTo><a:Address>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:Address></a:ReplyTo>",
    "</s:Header><s:Body><d:Probe><d:Types>p:Computer</d:Types></d:Probe></s:Body></s:Envelope>"
);
fn word(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?))
}
pub fn udp(frame: &[u8]) -> Option<([u8; 4], u16, u16, &[u8])> {
    if word(frame, 12)? != 0x800 {
        return None;
    }
    let ip = frame.get(14..)?;
    let h = (ip.first()? & 15) as usize * 4;
    if ip[0] >> 4 != 4 || h < 20 || *ip.get(9)? != 17 || word(ip, 6)? & 0x3fff != 0 {
        return None;
    }
    if checksum(ip.get(..h)?) != 0 {
        return None;
    }
    let end = word(ip, 2)? as usize;
    let u = ip.get(h..end)?;
    let len = word(u, 4)? as usize;
    if len < 8 {
        return None;
    }
    let u = u.get(..len)?;
    if word(u, 6)? != 0 {
        let mut pseudo = [0u8; FRAME_SIZE + 12];
        if len > FRAME_SIZE {
            return None;
        }
        pseudo[..8].copy_from_slice(ip.get(12..20)?);
        pseudo[9] = 17;
        pseudo[10..12].copy_from_slice(&(len as u16).to_be_bytes());
        pseudo[12..12 + len].copy_from_slice(u);
        if checksum(&pseudo[..12 + len]) != 0 {
            return None;
        }
    }
    Some((
        ip.get(12..16)?.try_into().ok()?,
        word(u, 0)?,
        word(u, 2)?,
        &u[8..],
    ))
}
pub fn packet(
    out: &mut [u8; FRAME_SIZE],
    mac: [u8; 6],
    ip: [u8; 4],
    dest_mac: [u8; 6],
    dest: [u8; 4],
    src_port: u16,
    dest_port: u16,
    data: &[u8],
) -> usize {
    let n = 42 + data.len();
    assert!(n <= out.len());
    out[..n].fill(0);
    out[..6].copy_from_slice(&dest_mac);
    out[6..12].copy_from_slice(&mac);
    out[12..14].copy_from_slice(&0x800u16.to_be_bytes());
    out[14] = 0x45;
    out[16..18].copy_from_slice(&((n - 14) as u16).to_be_bytes());
    out[22] = 1;
    out[23] = 17;
    out[26..30].copy_from_slice(&ip);
    out[30..34].copy_from_slice(&dest);
    let c = checksum(&out[14..34]);
    out[24..26].copy_from_slice(&c.to_be_bytes());
    out[34..36].copy_from_slice(&src_port.to_be_bytes());
    out[36..38].copy_from_slice(&dest_port.to_be_bytes());
    out[38..40].copy_from_slice(&((data.len() + 8) as u16).to_be_bytes());
    out[42..n].copy_from_slice(data);
    n
}
fn message_id(id: u32) -> [u8; 45] {
    let mut result = *b"urn:uuid:ea510500-0000-4000-8000-000000000001";
    for i in 0..8 {
        result[37 + i] = b"0123456789abcdef"[((id >> (28 - i * 4)) & 15) as usize];
    }
    result
}
pub fn wsd_probe(out: &mut [u8; FRAME_SIZE], mac: [u8; 6], ip: [u8; 4], id: u32) -> usize {
    let n = packet(
        out,
        mac,
        ip,
        [1, 0, 0x5e, 0x7f, 0xff, 0xfa],
        [239, 255, 255, 250],
        3702,
        3702,
        PROBE.as_bytes(),
    );
    if let Some(offset) = out[42..n]
        .windows(PROBE_ID.len())
        .position(|w| w == PROBE_ID.as_bytes())
    {
        out[42 + offset..42 + offset + 45].copy_from_slice(&message_id(id));
    }
    n
}
pub fn nbstat_query(
    out: &mut [u8; FRAME_SIZE],
    mac: [u8; 6],
    ip: [u8; 4],
    dest_mac: [u8; 6],
    dest: [u8; 4],
) -> usize {
    let mut q = [0u8; 50];
    q[..2].copy_from_slice(&0x4553u16.to_be_bytes());
    q[2..4].copy_from_slice(&(if dest_mac == [255; 6] { 0x0010u16 } else { 0 }).to_be_bytes());
    q[5] = 1;
    q[12] = 32;
    q[13..45].fill(b'A');
    q[13] = b'C';
    q[14] = b'K'; // '*' followed by zero padding.
    q[47] = 0x21;
    q[49] = 1;
    packet(out, mac, ip, dest_mac, dest, 137, 137, &q)
}

pub fn broadcast(ip: [u8; 4], mask: [u8; 4]) -> Option<[u8; 4]> {
    let mask = u32::from_be_bytes(mask);
    if mask == 0 || (!mask).checked_add(1).map_or(true, |n| n & !mask != 0) {
        return None;
    }
    Some((u32::from_be_bytes(ip) | !mask).to_be_bytes())
}

/// Bounded local scan: at most the directly attached /24 containing our address.
pub fn scan_target(ip: [u8; 4], mask: [u8; 4], index: u16) -> Option<[u8; 4]> {
    broadcast(ip, mask)?;
    let mask = u32::from_be_bytes(mask) | 0xffffff00;
    let network = u32::from_be_bytes(ip) & mask;
    let target = network.checked_add(index as u32 + 1)?;
    if target >= network | !mask || target == u32::from_be_bytes(ip) {
        return None;
    }
    Some(target.to_be_bytes())
}

pub fn arp_request(
    out: &mut [u8; FRAME_SIZE],
    mac: [u8; 6],
    ip: [u8; 4],
    target: [u8; 4],
) -> usize {
    out[..42].fill(0);
    out[..6].fill(255);
    out[6..12].copy_from_slice(&mac);
    out[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    out[22..28].copy_from_slice(&mac);
    out[28..32].copy_from_slice(&ip);
    out[38..42].copy_from_slice(&target);
    42
}

pub fn arp_neighbor(
    frame: &[u8],
    mac: [u8; 6],
    ip: [u8; 4],
    mask: [u8; 4],
) -> Option<([u8; 6], [u8; 4])> {
    if frame.get(..6)? != mac
        || frame.get(12..22)? != [8, 6, 0, 1, 8, 0, 6, 4, 0, 2]
        || frame.get(32..38)? != mac
        || frame.get(38..42)? != ip
    {
        return None;
    }
    let peer_mac: [u8; 6] = frame.get(22..28)?.try_into().ok()?;
    let peer_ip: [u8; 4] = frame.get(28..32)?.try_into().ok()?;
    let m = u32::from_be_bytes(mask);
    if peer_mac[0] & 1 != 0
        || peer_mac == [0; 6]
        || peer_ip == ip
        || peer_ip == [0; 4]
        || m == 0
        || u32::from_be_bytes(peer_ip) & m != u32::from_be_bytes(ip) & m
    {
        return None;
    }
    Some((peer_mac, peer_ip))
}
/// Skip an RFC 1035 name (including a compression pointer), with strict bounds.
fn name_end(b: &[u8], mut i: usize) -> Option<usize> {
    for _ in 0..128 {
        let n = *b.get(i)?;
        i += 1;
        if n == 0 {
            return Some(i);
        }
        if n & 0xc0 == 0xc0 {
            b.get(i)?;
            return Some(i + 1);
        }
        if n > 63 {
            return None;
        }
        b.get(i..i + n as usize)?;
        i += n as usize;
    }
    None
}
pub fn node_status(frame: &[u8]) -> Option<([u8; NAME_LEN], [u8; 4])> {
    let (ip, src, dst, b) = udp(frame)?;
    if src != 137 || dst != 137 || word(b, 0)? != 0x4553 || word(b, 2)? & 0xf80f != 0x8000 {
        return None;
    }
    let mut i = 12;
    for _ in 0..word(b, 4)?.min(16) {
        i = name_end(b, i)?.checked_add(4)?;
    }
    for _ in 0..word(b, 6)?.min(16) {
        i = name_end(b, i)?;
        let typ = word(b, i)?;
        let class = word(b, i + 2)?;
        let n = word(b, i + 8)? as usize;
        let data = b.get(i + 10..i + 10 + n)?;
        i += 10 + n;
        if typ != 0x21 || class != 1 {
            continue;
        }
        let count = *data.first()? as usize;
        let names = data.get(1..1 + count * 18)?;
        for entry in names.chunks_exact(18) {
            if entry[15] == 0 && word(entry, 16)? & 0x8000 == 0 {
                let len = entry[..15].iter().rposition(|&c| c != b' ')? + 1;
                if !entry[..len].iter().all(|c| (32..127).contains(c)) {
                    continue;
                }
                let mut name = [0; NAME_LEN];
                name[..len].copy_from_slice(&entry[..len]);
                return Some((name, ip));
            }
        }
    }
    None
}
pub fn windows_host(frame: &[u8], id: u32) -> Option<([u8; NAME_LEN], [u8; 4])> {
    let (ip, src, dst, b) = udp(frame)?;
    if src != 3702 || dst != 3702 {
        return None;
    }
    let s = core::str::from_utf8(b).ok()?;
    // Computer filter in our probe excludes printers. RelatesTo correlates responses.
    if !s.contains("/ProbeMatches")
        || !s.as_bytes().windows(45).any(|w| w == message_id(id))
        || !s.contains("http://schemas.microsoft.com/windows/pub/2005/07")
        || !s.contains(":Computer")
    {
        return None;
    }
    let mut name = [0u8; NAME_LEN];
    let mut len = 0;
    for (i, value) in ip.iter().enumerate() {
        if i != 0 {
            name[len] = b'.';
            len += 1;
        }
        for div in [100, 10, 1] {
            if *value >= div || div == 1 {
                name[len] = b'0' + (*value / div) % 10;
                len += 1;
            }
        }
    }
    Some((name, ip))
}
pub fn announcement(frame: &[u8]) -> Option<([u8; NAME_LEN], [u8; 4])> {
    let (ip, _, port, b) = udp(frame)?;
    if port != 138 || !(0x10..=0x12).contains(b.first()?) {
        return None;
    }
    let mut offset = name_end(b, 14)?;
    offset = name_end(b, offset)?;
    let smb = b.get(offset..)?;
    if smb.get(..5)? != b"\xffSMB\x25" || *smb.get(32)? < 17 {
        return None;
    }
    let start = u16::from_le_bytes(smb.get(57..59)?.try_into().ok()?) as usize;
    let data = smb.get(start..)?;
    if !matches!(data.first()?, 1 | 12) {
        return None;
    }
    let raw = data.get(6..22)?;
    let len = raw.iter().position(|&c| c == 0).unwrap_or(16);
    if len == 0 || !raw[..len].iter().all(|c| (32..127).contains(c)) {
        return None;
    }
    let mut name = [0; NAME_LEN];
    name[..len].copy_from_slice(&raw[..len]);
    Some((name, ip))
}

pub fn name_query(frame: &[u8], qtype: u16) -> Option<([u8; 16], [u8; 4], u16, &[u8])> {
    let (ip, src, dst, b) = udp(frame)?;
    if dst != 137
        || word(b, 2)? & 0xf800 != 0
        || word(b, 4)? != 1
        || *b.get(12)? != 32
        || *b.get(45)? != 0
        || word(b, 46)? != qtype
        || word(b, 48)? != 1
    {
        return None;
    }
    let mut name = [0; 16];
    for (i, pair) in b.get(13..45)?.chunks_exact(2).enumerate() {
        if !pair.iter().all(|c| (b'A'..=b'P').contains(c)) {
            return None;
        }
        name[i] = (pair[0] - b'A') << 4 | (pair[1] - b'A');
    }
    Some((name, ip, src, b))
}

pub fn name_reply(
    frame: &[u8],
    mac: [u8; 6],
    ip: [u8; 4],
    out: &mut [u8; FRAME_SIZE],
    qtype: u16,
    data: &[u8],
) -> Option<usize> {
    if frame.get(..6)? != mac && frame[..6] != [255; 6] {
        return None;
    }
    let (_, dest, port, query) = name_query(frame, qtype)?;
    let mut reply = [0u8; 256];
    reply[..2].copy_from_slice(query.get(..2)?);
    reply[2..4].copy_from_slice(&0x8400u16.to_be_bytes());
    reply[7] = 1; // No question, one full resource record.
    reply[12..50].copy_from_slice(query.get(12..50)?);
    reply[54..56].copy_from_slice(&(data.len() as u16).to_be_bytes());
    reply.get_mut(56..56 + data.len())?.copy_from_slice(data);
    Some(packet(
        out,
        mac,
        ip,
        frame.get(6..12)?.try_into().ok()?,
        dest,
        137,
        port,
        &reply[..56 + data.len()],
    ))
}

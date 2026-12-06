//! Checked Ethernet/IPv4/UDP DHCP codec. No allocation or unchecked packet offsets.
pub const FRAME_SIZE: usize = 1536;
fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}
fn sum(b: &[u8]) -> u32 {
    let mut n = 0u32;
    for c in b.chunks(2) {
        n += ((c[0] as u32) << 8) | c.get(1).copied().unwrap_or(0) as u32;
    }
    n
}
fn finish(mut n: u32) -> u16 {
    while n >> 16 != 0 {
        n = (n & 0xffff) + (n >> 16);
    }
    !(n as u16)
}
pub fn checksum(b: &[u8]) -> u16 {
    finish(sum(b))
}
pub fn dhcp_request(
    out: &mut [u8; FRAME_SIZE],
    mac: [u8; 6],
    xid: u32,
    request: Option<([u8; 4], [u8; 4])>,
) -> usize {
    out.fill(0);
    out[..6].fill(255);
    out[6..12].copy_from_slice(&mac);
    out[12..14].copy_from_slice(&0x800u16.to_be_bytes());
    let ip = &mut out[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&328u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[16..20].fill(255);
    let c = checksum(ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    out[34..36].copy_from_slice(&68u16.to_be_bytes());
    out[36..38].copy_from_slice(&67u16.to_be_bytes());
    out[38..40].copy_from_slice(&308u16.to_be_bytes()); // IPv4 UDP checksum zero is legal.
    let b = &mut out[42..342];
    b[0] = 1;
    b[1] = 1;
    b[2] = 6;
    b[4..8].copy_from_slice(&xid.to_be_bytes());
    b[10] = 0x80;
    b[28..34].copy_from_slice(&mac);
    b[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let mut i = 240;
    for &v in &[53, 1, if request.is_some() { 3 } else { 1 }, 61, 7, 1] {
        b[i] = v;
        i += 1;
    }
    b[i..i + 6].copy_from_slice(&mac);
    i += 6;
    if let Some((ip, server)) = request {
        b[i..i + 2].copy_from_slice(&[50, 4]);
        b[i + 2..i + 6].copy_from_slice(&ip);
        i += 6;
        b[i..i + 2].copy_from_slice(&[54, 4]);
        b[i + 2..i + 6].copy_from_slice(&server);
        i += 6;
    }
    b[i..i + 6].copy_from_slice(&[55, 3, 1, 3, 6, 255]);
    342
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reply {
    pub kind: u8,
    pub ip: [u8; 4],
    pub server: [u8; 4],
    pub lease: u32,
}
pub fn dhcp_reply(frame: &[u8], mac: [u8; 6], xid: u32) -> Option<Reply> {
    if frame.len() < 14 + 20 + 8 + 240
        || (frame[..6] != mac && frame[..6] != [255; 6])
        || be16(frame, 12) != 0x800
    {
        return None;
    }
    let ip = &frame[14..];
    let h = (ip[0] & 15) as usize * 4;
    if ip[0] >> 4 != 4
        || h < 20
        || h > ip.len()
        || ip[9] != 17
        || be16(ip, 6) & 0x3fff != 0
        || checksum(&ip[..h]) != 0
    {
        return None;
    }
    let length = be16(ip, 2) as usize;
    if length < h + 8 + 240 || length > ip.len() {
        return None;
    }
    let udp = &ip[h..length];
    let ulen = be16(udp, 4) as usize;
    if be16(udp, 0) != 67 || be16(udp, 2) != 68 || ulen < 8 + 240 || ulen > udp.len() {
        return None;
    }
    if be16(udp, 6) != 0 && finish(sum(&ip[12..20]) + 17 + ulen as u32 + sum(&udp[..ulen])) != 0 {
        return None;
    }
    let b = &udp[8..ulen];
    if b[0] != 2
        || b[1] != 1
        || b[2] != 6
        || b[4..8] != xid.to_be_bytes()
        || b[28..34] != mac
        || b[236..240] != [99, 130, 83, 99]
    {
        return None;
    }
    let mut result = Reply {
        kind: 0,
        ip: b[16..20].try_into().ok()?,
        server: [0; 4],
        lease: 0,
    };
    let mut i = 240;
    let mut ended = false;
    while i < b.len() {
        let code = b[i];
        i += 1;
        if code == 255 {
            ended = true;
            break;
        }
        if code == 0 {
            continue;
        }
        let n = *b.get(i)? as usize;
        i += 1;
        let v = b.get(i..i + n)?;
        i += n;
        match (code, n) {
            (53, 1) => result.kind = v[0],
            (54, 4) => result.server.copy_from_slice(v),
            (51, 4) => result.lease = u32::from_be_bytes(v.try_into().ok()?),
            _ => {}
        }
    }
    if !ended || !matches!(result.kind, 2 | 5 | 6) || result.server == [0; 4] {
        return None;
    }
    if result.kind != 6 && (result.ip == [0; 4] || result.ip[0] >= 224) {
        return None;
    }
    Some(result)
}
pub fn arp_reply(
    frame: &[u8],
    mac: [u8; 6],
    ip: [u8; 4],
    out: &mut [u8; FRAME_SIZE],
) -> Option<usize> {
    if frame.len() < 42
        || be16(frame, 12) != 0x806
        || frame[14..22] != [0, 1, 8, 0, 6, 4, 0, 1]
        || frame[38..42] != ip
    {
        return None;
    }
    out[..42].fill(0);
    out[..6].copy_from_slice(&frame[22..28]);
    out[6..12].copy_from_slice(&mac);
    out[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 2]);
    out[22..28].copy_from_slice(&mac);
    out[28..32].copy_from_slice(&ip);
    out[32..38].copy_from_slice(&frame[22..28]);
    out[38..42].copy_from_slice(&frame[28..32]);
    Some(42)
}

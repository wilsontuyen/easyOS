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
    pub mask: [u8; 4],
    pub router: [u8; 4],
    pub dns: [u8; 4],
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
        mask: [0; 4],
        router: [0; 4],
        dns: [0; 4],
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
            (1, 4) => result.mask.copy_from_slice(v),
            (3, n) if n >= 4 => result.router.copy_from_slice(&v[..4]),
            (6, n) if n >= 4 => result.dns.copy_from_slice(&v[..4]),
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
pub fn icmp_echo_reply(
    frame: &[u8],
    mac: [u8; 6],
    ip: [u8; 4],
    out: &mut [u8; FRAME_SIZE],
) -> Option<usize> {
    if frame.len() < 42 || be16(frame, 12) != 0x800 {
        return None;
    }
    let h = &frame[14..];
    if h.len() < 28 || h[0] != 0x45 || h[9] != 1 {
        return None;
    }
    if be16(h, 6) & 0x3fff != 0 || checksum(&h[..20]) != 0 {
        return None;
    }
    let total = be16(h, 2) as usize;
    if total < 28 || total > h.len() || h[16..20] != ip {
        return None;
    }
    let icmp_len = total - 20;
    let icmp = &h[20..total];
    if icmp[0] != 8 || icmp[1] != 0 || checksum(icmp) != 0 {
        return None;
    }
    out[..6].copy_from_slice(&frame[6..12]);
    out[6..12].copy_from_slice(&mac);
    out[12..14].copy_from_slice(&0x800u16.to_be_bytes());
    let o = &mut out[14..34];
    o.fill(0);
    o[0] = 0x45;
    o[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    o[8] = 64;
    o[9] = 1;
    o[12..16].copy_from_slice(&ip);
    o[16..20].copy_from_slice(&h[12..16]);
    let c = checksum(&o[..20]);
    o[10..12].copy_from_slice(&c.to_be_bytes());
    out[34..34 + icmp_len].copy_from_slice(icmp);
    out[34] = 0;
    out[35] = 0;
    out[36..38].fill(0);
    let c = checksum(&out[34..34 + icmp_len]);
    out[36..38].copy_from_slice(&c.to_be_bytes());
    Some(14 + total)
}
/// Maximum length of the computer name (spaces allowed).
pub const MAX_COMPUTER_NAME: usize = 32;

const DEFAULT_NAME: [u8; 7] = *b"Easy OS";

const fn default_name() -> [u8; MAX_COMPUTER_NAME] {
    let mut bytes = [0u8; MAX_COMPUTER_NAME];
    let mut i = 0;
    while i < DEFAULT_NAME.len() {
        bytes[i] = DEFAULT_NAME[i];
        i += 1;
    }
    bytes
}

static mut NAME: [u8; MAX_COMPUTER_NAME] = default_name();
static mut NAME_LEN: usize = DEFAULT_NAME.len();

/// Copies the current computer name into `out`; returns the number of bytes.
pub fn copy_computer_name(out: &mut [u8]) -> usize {
    let len = unsafe { NAME_LEN }.min(out.len());
    unsafe { out[..len].copy_from_slice(&NAME[..len]) }
    len
}

/// Renames the computer. Spaces are allowed; length must be <= 32.
pub fn set_computer_name(name: &str) -> Result<(), &'static str> {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return Err("Tên máy không được bỏ trống.");
    }
    if bytes.len() > MAX_COMPUTER_NAME {
        return Err("Tên máy tối đa 32 ký tự.");
    }
    if bytes.iter().any(|&c| c < 0x20 || c == 0x7f) {
        return Err("Tên máy chứa ký tự không hợp lệ.");
    }
    unsafe {
        NAME[..bytes.len()].copy_from_slice(bytes);
        NAME_LEN = bytes.len();
    }
    Ok(())
}

/// Windows-valid NetBIOS base name (15 chars): uppercase, spaces become
/// hyphens, then space-padded. NetBIOS forbids spaces and >15 characters.
fn netbios_base_name() -> [u8; 15] {
    let mut out = [b' '; 15];
    let mut j = 0;
    unsafe {
        for i in 0..NAME_LEN {
            if j >= 15 {
                break;
            }
            let c = NAME[i].to_ascii_uppercase();
            out[j] = if c == b' ' { b'-' } else { c };
            j += 1;
        }
    }
    out
}

fn is_our_netbios_name(name: &[u8; 16]) -> bool {
    if name[15] >= 0x20 {
        return false;
    }
    let base = netbios_base_name();
    for i in 0..15 {
        if name[i].to_ascii_uppercase() != base[i] {
            return false;
        }
    }
    true
}

/// Writes the computer name wrapped in square brackets, e.g. "[Easy OS]".
pub fn write_display_name(out: &mut [u8; 40]) -> usize {
    let mut len = 0;
    out[len] = b'[';
    len += 1;
    unsafe {
        for i in 0..NAME_LEN {
            out[len] = NAME[i];
            len += 1;
        }
    }
    out[len] = b']';
    len + 1
}
pub fn nbns_reply(frame: &[u8], mac: [u8;6], ip: [u8;4], out: &mut [u8;FRAME_SIZE]) -> Option<usize> {
    let (name,_,_,_) = crate::discovery::name_query(frame,0x20)?;
    if !is_our_netbios_name(&name) { return None; }
    let mut data = [0u8;6]; data[2..].copy_from_slice(&ip);
    crate::discovery::name_reply(frame,mac,ip,out,0x20,&data)
}
/// Xây dựng khung Ethernet/IPv4/TCP vào `out` (KHÔNG gọi `crate::discovery::packet`).
/// Trả về độ dài khung (dùng để gọi `crate::network::tcp_send`).
/// Checksum TCP được tính theo RFC 793 với pseudo-header IPv4.
pub fn tcp_build_frame(
    out: &mut [u8; FRAME_SIZE],
    src_mac: [u8; 6],
    src_ip: [u8; 4],
    dst_mac: [u8; 6],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> usize {
    let tcp_len = 20 + payload.len();
    let total = 14 + 20 + tcp_len;
    let frame_len = total.max(60);
    if frame_len > out.len() {
        return 0;
    }
    // Ethernet (14B).
    out[0..6].copy_from_slice(&dst_mac);
    out[6..12].copy_from_slice(&src_mac);
    out[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    // IPv4 (20B).
    let ip_off = 14;
    out[ip_off] = 0x45; // version_ihl
    out[ip_off + 1] = 0; // dscp_ecn
    out[ip_off + 2..ip_off + 4].copy_from_slice(&((20 + tcp_len) as u16).to_be_bytes()); // total_len
    out[ip_off + 4..ip_off + 6].copy_from_slice(&0u16.to_be_bytes()); // ident
    out[ip_off + 6..ip_off + 8].copy_from_slice(&0x4000u16.to_be_bytes()); // flags_frag (don't fragment)
    out[ip_off + 8] = 64; // ttl
    out[ip_off + 9] = 6; // protocol = TCP
    out[ip_off + 10..ip_off + 12].fill(0); // checksum placeholder
    out[ip_off + 12..ip_off + 16].copy_from_slice(&src_ip);
    out[ip_off + 16..ip_off + 20].copy_from_slice(&dst_ip);
    let c = crate::netwire::checksum(&out[ip_off..ip_off + 20]);
    out[ip_off + 10..ip_off + 12].copy_from_slice(&c.to_be_bytes());
    // TCP (20B).
    let tcp_off = ip_off + 20;
    out[tcp_off..tcp_off + 2].copy_from_slice(&src_port.to_be_bytes());
    out[tcp_off + 2..tcp_off + 4].copy_from_slice(&dst_port.to_be_bytes());
    out[tcp_off + 4..tcp_off + 8].copy_from_slice(&seq.to_be_bytes());
    out[tcp_off + 8..tcp_off + 12].copy_from_slice(&ack.to_be_bytes());
    out[tcp_off + 12] = 0x50; // data_offset = 5 (20 bytes), reserved = 0
    out[tcp_off + 13] = flags; // flags
    out[tcp_off + 14..tcp_off + 16].copy_from_slice(&512u16.to_be_bytes()); // window (512 bytes)
    out[tcp_off + 16..tcp_off + 18].fill(0); // checksum placeholder
    out[tcp_off + 18..tcp_off + 20].copy_from_slice(&0u16.to_be_bytes()); // urgent pointer
    // Payload.
    out[tcp_off + 20..tcp_off + 20 + payload.len()].copy_from_slice(payload);
    // TCP checksum with pseudo-header.
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src_ip);
    pseudo[4..8].copy_from_slice(&dst_ip);
    pseudo[8] = 0; // zero
    pseudo[9] = 6; // protocol = TCP
    pseudo[10..12].copy_from_slice(&(tcp_len as u16).to_be_bytes());
    let mut sum32: u32 = 0;
    for c in pseudo.chunks(2) {
        sum32 += ((c[0] as u32) << 8) | c.get(1).copied().unwrap_or(0) as u32;
    }
    let tcp_start = tcp_off;
    let tcp_end = tcp_start + tcp_len;
    let tcp_bytes = &out[tcp_start..tcp_end];
    // If odd length, pad with zero byte for checksum.
    let padded_len = if tcp_len % 2 == 1 { tcp_len + 1 } else { tcp_len };
    let mut padded = [0u8; 1536]; // large enough for max segment
    padded[..tcp_len].copy_from_slice(tcp_bytes);
    for c in padded[..padded_len].chunks(2) {
        sum32 += ((c[0] as u32) << 8) | c.get(1).copied().unwrap_or(0) as u32;
    }
    while sum32 >> 16 != 0 {
        sum32 = (sum32 & 0xffff) + (sum32 >> 16);
    }
    let tcp_csum = !(sum32 as u16);
    out[tcp_off + 16..tcp_off + 18].copy_from_slice(&tcp_csum.to_be_bytes());
    // Pad lên khung Ethernet tối thiểu 60 byte.
    if total < 60 {
        out[total..60].fill(0);
    }
    frame_len
}

pub fn nbstat_reply(frame: &[u8], mac: [u8;6], ip: [u8;4], out: &mut [u8;FRAME_SIZE]) -> Option<usize> {
    let (name,_,_,_) = crate::discovery::name_query(frame,0x21)?;
    let mut wildcard = [0u8;16]; wildcard[0] = b'*';
    if name != wildcard && !is_our_netbios_name(&name) { return None; }
    // Workstation name only; Easy OS does not offer SMB file service yet.
    let mut data = [0u8;65]; data[0] = 1;
    data[1..16].copy_from_slice(&netbios_base_name());
    data[17..19].copy_from_slice(&0x0400u16.to_be_bytes());
    data[19..25].copy_from_slice(&mac);
    crate::discovery::name_reply(frame,mac,ip,out,0x21,&data)
}

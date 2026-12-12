//! Bounded, zero-allocation `#![no_std]` TCP + SMB2 client for LAN share
//! enumeration (`IPC$` / `srvsvc` `NetrShareEnum`) and shared folder browsing.

use crate::netwire::{checksum, FRAME_SIZE};

#[cfg(test)]
mod wire_regressions {
    use super::*;

    #[test]
    fn vietnamese_paths_round_trip_and_utf16_surrogates_are_not_split() {
        let path = "Phụ trợ\\Thư mục\\Báo cáo 😀.txt";
        let mut wire = [0u8; 256];
        let n = encode_utf16le(path.as_bytes(), false, &mut wire);
        let expected: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(&wire[..n], &expected);
        let mut utf8 = [0; 128];
        let n = decode_utf16le(&wire[..n], &mut utf8);
        assert_eq!(core::str::from_utf8(&utf8[..n]).unwrap(), path);
        assert_eq!(encode_utf16le("😀X".as_bytes(), false, &mut [0; 2]), 0);
        assert_eq!(encode_utf16le("A😀X".as_bytes(), false, &mut [0; 4]), 2);
    }

    #[test]
    fn vietnamese_share_and_nested_folder_are_encoded_on_wire() {
        let mut client = SmbClient::new();
        client.request_dir([10, 0, 2, 20], "Tài liệu", "Phụ trợ\\Thư mục", 0);
        client.prepare_tree_connect();
        let body = &client.tx_pdu[68..client.tx_pdu_len];
        let n = u16::from_le_bytes(body[6..8].try_into().unwrap()) as usize;
        let mut decoded = [0; 128];
        let used = decode_utf16le(&body[8..8+n], &mut decoded);
        assert_eq!(core::str::from_utf8(&decoded[..used]).unwrap(), "\\\\10.0.2.20\\Tài liệu");
        client.prepare_create();
        let body = &client.tx_pdu[68..client.tx_pdu_len];
        let n = u16::from_le_bytes(body[46..48].try_into().unwrap()) as usize;
        let used = decode_utf16le(&body[56..56+n], &mut decoded);
        assert_eq!(core::str::from_utf8(&decoded[..used]).unwrap(), "Phụ trợ\\Thư mục");
    }

    #[test]
    fn directory_reply_keeps_vietnamese_and_non_bmp_names() {
        let name = "Thư mục 😀";
        let raw: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut reply = vec![0u8; 64 + raw.len()];
        reply[56..60].copy_from_slice(&0x10u32.to_le_bytes());
        reply[60..64].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        reply[64..].copy_from_slice(&raw);
        let mut entries = [RemoteDirEntry::EMPTY; MAX_REMOTE_ENTRIES];
        assert_eq!(parse_file_directory_info(&reply, &mut entries), 1);
        assert_eq!(entries[0].name_str(), name);
    }

    #[test]
    fn excessive_utf8_paths_are_refused_instead_of_opening_a_truncated_name() {
        let mut client = SmbClient::new();
        client.request_dir([10, 0, 2, 20], "Tài liệu", &"ợ".repeat(54), 0);
        assert!(matches!(client.status(), SmbStatus::Error(_)));
        assert!(matches!(client.step, Step::Idle));
    }

    #[test]
    fn pipe_transceive_fields_match_ms_smb2_for_bind_and_enumeration() {
        let mut client = SmbClient::new();
        client.target_ip = [192,168,1,20];
        client.file_id = [0x37;16];
        for bind in [true,false] {
            if bind { client.prepare_rpc_bind(); } else { client.prepare_rpc_share_enum(); }
            let smb = &client.tx_pdu[4..client.tx_pdu_len];
            assert_eq!(u16::from_le_bytes(smb[12..14].try_into().unwrap()),11);
            let ioctl = &smb[64..];
            assert_eq!(u16::from_le_bytes(ioctl[..2].try_into().unwrap()),57);
            assert_eq!(read_u32_le(ioctl,4),Some(0x0011c017));
            assert_eq!(&ioctl[8..24],&[0x37;16]);
            assert_eq!(read_u32_le(ioctl,24),Some(120));
            let count = read_u32_le(ioctl,28).unwrap() as usize;
            assert_eq!(120+count,smb.len());
            assert_eq!(read_u32_le(ioctl,32),Some(0)); // MaxInputResponse
            assert_eq!(read_u32_le(ioctl,36),Some(0)); // OutputOffset
            assert_eq!(read_u32_le(ioctl,40),Some(0)); // OutputCount MUST be zero
            assert_eq!(read_u32_le(ioctl,44),Some(14336));
            assert_eq!(read_u32_le(ioctl,48),Some(1)); // SMB2_0_IOCTL_IS_FSCTL
            assert_eq!(read_u32_le(ioctl,52),Some(0));
            assert_eq!(smb[122],if bind {11} else {0}); // RPC packet type
        }
    }

    #[test]
    fn server_ntstatus_keeps_failed_command_and_stage_for_diagnostics() {
        for status in [0xc00000bb_u32,0xc000000d,0xc0000001] {
            let mut client = SmbClient::new();
            client.step = Step::RpcBind;
            client.status = SmbStatus::Connecting;
            client.rx_stream_len = 76;
            client.rx_stream[3] = 72;
            client.rx_stream[4..8].copy_from_slice(b"\xfeSMB");
            client.rx_stream[12..16].copy_from_slice(&status.to_le_bytes());
            client.rx_stream[16..18].copy_from_slice(&11u16.to_le_bytes());
            client.rx_stream[20] = 1;
            assert!(client.handle_smb2_response([0;6],0));
            assert!(matches!(client.status(),SmbStatus::Error(_)));
            assert_eq!(client.failure_details(),Some(ProtocolReply {
                stage: "RPC_BIND", command:11, status,
            }));
            client.request_shares([192,168,1,20],1);
            assert_eq!(client.failure_details(),None);
        }
    }
}

pub const MAX_SHARES: usize = 32;
pub const MAX_REMOTE_ENTRIES: usize = 64;
pub const MAX_SHARE_NAME: usize = 48;
pub const MAX_REMARK: usize = 48;
pub const MAX_PATH_LEN: usize = 160;
pub const MAX_CRED_LEN: usize = 128;
pub const FILE_PREVIEW_CAP: usize = 512;
const RX_STREAM_CAP: usize = 16384;
const TX_PDU_CAP: usize = 4096;
const SMB_PORT: u16 = 445;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShareKind {
    Folder,
    Printer,
    Device,
}

#[derive(Clone, Copy, Debug)]
pub struct ShareEntry {
    pub name: [u8; MAX_SHARE_NAME],
    pub name_len: usize,
    pub remark: [u8; MAX_REMARK],
    pub remark_len: usize,
    pub kind: ShareKind,
}

impl ShareEntry {
    pub const EMPTY: Self = Self {
        name: [0; MAX_SHARE_NAME],
        name_len: 0,
        remark: [0; MAX_REMARK],
        remark_len: 0,
        kind: ShareKind::Folder,
    };

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("?")
    }

    pub fn remark_str(&self) -> &str {
        core::str::from_utf8(&self.remark[..self.remark_len]).unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RemoteDirEntry {
    pub name: [u8; MAX_SHARE_NAME],
    pub name_len: usize,
    pub is_dir: bool,
    pub readonly: bool,
    pub hidden: bool,
    pub size: u64,
    pub alloc_size: u64,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
}

impl RemoteDirEntry {
    pub const EMPTY: Self = Self {
        name: [0; MAX_SHARE_NAME],
        name_len: 0,
        is_dir: false,
        readonly: false,
        hidden: false,
        size: 0,
        alloc_size: 0,
        created: 0,
        accessed: 0,
        modified: 0,
    };

    pub fn name_str(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("?")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareFsInfo {
    pub created: u64,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub unit_bytes: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareFsState {
    Idle,
    Loading,
    Ready(ShareFsInfo),
    Unavailable(&'static str),
}

/// Convert Windows FILETIME (100-ns ticks since 1601-01-01) to Unix seconds since 1970-01-01.
pub fn filetime_to_unix(ft: u64) -> u64 {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ft <= EPOCH_DIFF_100NS {
        0
    } else {
        (ft - EPOCH_DIFF_100NS) / 10_000_000
    }
}

/// Parse SMB2 `FileFsSizeInformation` (24 bytes, MS-FSCC 2.5.8).
pub fn parse_file_fs_size_info(buf: &[u8], created: u64) -> Option<ShareFsInfo> {
    if buf.len() < 24 {
        return None;
    }
    let total_units = u64::from_le_bytes(buf[0..8].try_into().ok()?);
    let avail_units = u64::from_le_bytes(buf[8..16].try_into().ok()?);
    let spu = u32::from_le_bytes(buf[16..20].try_into().ok()?);
    let bps = u32::from_le_bytes(buf[20..24].try_into().ok()?);
    let unit_bytes = spu.checked_mul(bps)?;
    if unit_bytes == 0 {
        return None;
    }
    let total_bytes = total_units.saturating_mul(unit_bytes as u64);
    let free_bytes = avail_units.saturating_mul(unit_bytes as u64).min(total_bytes);
    let used_bytes = total_bytes.saturating_sub(free_bytes);
    Some(ShareFsInfo {
        created,
        total_bytes,
        used_bytes,
        free_bytes,
        unit_bytes,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SmbStatus {
    Idle,
    Connecting,
    ReadyShares,
    ReadyDir,
    ReadyFile,
    AuthRequired,
    Error(&'static str),
}

// ============================================================================
// Pure Cryptographic Primitives: MD4, MD5, HMAC-MD5, SHA-256, HMAC-SHA256
// ============================================================================

pub fn md4(data: &[u8]) -> [u8; 16] {
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let total_blocks = (data.len() + 9).div_ceil(64);

    for blk in 0..total_blocks {
        let mut block = [0u8; 64];
        let base = blk * 64;
        for i in 0..64 {
            let idx = base + i;
            if idx < data.len() {
                block[i] = data[idx];
            } else if idx == data.len() {
                block[i] = 0x80;
            }
        }
        if blk + 1 == total_blocks {
            block[56..64].copy_from_slice(&bit_len.to_le_bytes());
        }

        let mut x = [0u32; 16];
        for i in 0..16 {
            x[i] = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        const S1: [u32; 4] = [3, 7, 11, 19];
        for i in 0..16 {
            let f = (b & c) | (!b & d);
            let t = a.wrapping_add(f).wrapping_add(x[i]).rotate_left(S1[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }
        const IDX2: [usize; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
        const S2: [u32; 4] = [3, 5, 9, 13];
        for i in 0..16 {
            let g = (b & c) | (b & d) | (c & d);
            let t = a
                .wrapping_add(g)
                .wrapping_add(x[IDX2[i]])
                .wrapping_add(0x5a827999)
                .rotate_left(S2[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }
        const IDX3: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
        const S3: [u32; 4] = [3, 9, 11, 15];
        for i in 0..16 {
            let h = b ^ c ^ d;
            let t = a
                .wrapping_add(h)
                .wrapping_add(x[IDX3[i]])
                .wrapping_add(0x6ed9eba1)
                .rotate_left(S3[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let total_blocks = (data.len() + 9).div_ceil(64);

    for blk in 0..total_blocks {
        let mut block = [0u8; 64];
        let base = blk * 64;
        for i in 0..64 {
            let idx = base + i;
            if idx < data.len() {
                block[i] = data[idx];
            } else if idx == data.len() {
                block[i] = 0x80;
            }
        }
        if blk + 1 == total_blocks {
            block[56..64].copy_from_slice(&bit_len.to_le_bytes());
        }

        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn hmac_md5_slices(key: &[u8], parts: &[&[u8]]) -> [u8; 16] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let hk = md5(key);
        k_pad[..16].copy_from_slice(&hk);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }

    let mut buf = [0u8; 4096];
    buf[..64].copy_from_slice(&ipad);
    let mut pos = 64;
    for part in parts {
        let take = part.len().min(buf.len() - pos);
        buf[pos..pos + take].copy_from_slice(&part[..take]);
        pos += take;
    }
    let inner = md5(&buf[..pos]);

    let mut outer = [0u8; 80];
    outer[..64].copy_from_slice(&opad);
    outer[64..80].copy_from_slice(&inner);
    md5(&outer)
}

pub fn sha256_two(p1: &[u8], p2: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let total_len = p1.len() + p2.len();
    let bit_len = (total_len as u64).wrapping_mul(8);
    let total_blocks = (total_len + 9).div_ceil(64);

    for blk in 0..total_blocks {
        let mut block = [0u8; 64];
        let base = blk * 64;
        for i in 0..64 {
            let idx = base + i;
            if idx < p1.len() {
                block[i] = p1[idx];
            } else if idx < total_len {
                block[i] = p2[idx - p1.len()];
            } else if idx == total_len {
                block[i] = 0x80;
            }
        }
        if blk + 1 == total_blocks {
            block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        }

        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let hk = sha256_two(key, &[]);
        k_pad[..32].copy_from_slice(&hk);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }
    let inner = sha256_two(&ipad, data);
    sha256_two(&opad, &inner)
}

// ============================================================================
// UTF-16LE, ASN.1 DER SPNEGO & NTLMv2 Helpers
// ============================================================================

fn encode_utf16le(src: &[u8], upper: bool, out: &mut [u8]) -> usize {
    let Ok(text) = core::str::from_utf8(src) else {
        return 0;
    };
    let mut pos = 0;
    'characters: for ch in text.chars() {
        let mut push = |c: char| {
            if pos + c.len_utf16() * 2 > out.len() { return false; }
            for unit in c.encode_utf16(&mut [0u16; 2]).iter() {
                out[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
                pos += 2;
            }
            true
        };
        if upper {
            for c in ch.to_uppercase() { if !push(c) { break 'characters; } }
        } else if !push(ch) { break; }
    }
    pos
}

fn decode_utf16le(src: &[u8], out: &mut [u8]) -> usize {
    let mut pos = 0;
    let units = src
        .chunks_exact(2)
        .map(|p| u16::from_le_bytes([p[0], p[1]]));
    for ch in core::char::decode_utf16(units) {
        let ch = ch.unwrap_or('\u{fffd}');
        if ch == '\0' {
            break;
        }
        let mut tmp = [0u8; 4];
        let bytes = ch.encode_utf8(&mut tmp).as_bytes();
        if pos + bytes.len() > out.len() {
            break;
        }
        out[pos..pos + bytes.len()].copy_from_slice(bytes);
        pos += bytes.len();
    }
    pos
}

fn der_len_size(len: usize) -> usize {
    if len < 128 {
        1
    } else if len < 256 {
        2
    } else {
        3
    }
}

fn write_der_header(out: &mut [u8], tag: u8, len: usize) -> usize {
    out[0] = tag;
    if len < 128 {
        out[1] = len as u8;
        2
    } else if len < 256 {
        out[1] = 0x81;
        out[2] = len as u8;
        3
    } else {
        out[1] = 0x82;
        out[2] = (len >> 8) as u8;
        out[3] = (len & 0xff) as u8;
        4
    }
}

/// Builds SPNEGO `NegTokenInit` wrapping an NTLMSSP Type 1 Negotiate message.
pub fn build_spnego_ntlm_negotiate(out: &mut [u8]) -> usize {
    let mut ntlm = [0u8; 32];
    ntlm[0..8].copy_from_slice(b"NTLMSSP\0");
    ntlm[8..12].copy_from_slice(&1u32.to_le_bytes());
    //UNICODE | REQUEST_TARGET | NTLM | ALWAYS_SIGN | EXTENDED_SESSIONSECURITY | 128 | 56
    let flags: u32 = 0xa088_8205;
    ntlm[12..16].copy_from_slice(&flags.to_le_bytes());

    const MECH_LIST: [u8; 16] = [
        0xa0, 0x0e, 0x30, 0x0c, 0x06, 0x0a, 0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x02,
        0x0a,
    ];
    const SPNEGO_OID: [u8; 8] = [0x06, 0x06, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x02];

    let oct_len = 1 + der_len_size(ntlm.len()) + ntlm.len();
    let a2_len = 1 + der_len_size(oct_len) + oct_len;
    let seq_inner = MECH_LIST.len() + a2_len;
    let seq_len = 1 + der_len_size(seq_inner) + seq_inner;
    let a0_len = 1 + der_len_size(seq_len) + seq_len;
    let app_inner = SPNEGO_OID.len() + a0_len;

    let mut pos = 0;
    pos += write_der_header(&mut out[pos..], 0x60, app_inner);
    out[pos..pos + SPNEGO_OID.len()].copy_from_slice(&SPNEGO_OID);
    pos += SPNEGO_OID.len();
    pos += write_der_header(&mut out[pos..], 0xa0, seq_len);
    pos += write_der_header(&mut out[pos..], 0x30, seq_inner);
    out[pos..pos + MECH_LIST.len()].copy_from_slice(&MECH_LIST);
    pos += MECH_LIST.len();
    pos += write_der_header(&mut out[pos..], 0xa2, oct_len);
    pos += write_der_header(&mut out[pos..], 0x04, ntlm.len());
    out[pos..pos + ntlm.len()].copy_from_slice(&ntlm);
    pos += ntlm.len();
    pos
}

pub struct NtlmChallenge {
    pub flags: u32,
    pub server_challenge: [u8; 8],
    pub target_info: [u8; 512],
    pub raw: [u8; 1024],
    pub raw_len: usize,
    pub target_info_len: usize,
    pub timestamp: Option<[u8; 8]>,
}

fn ntlm_token(blob: &[u8], depth: u8) -> Option<&[u8]> {
    if blob.starts_with(b"NTLMSSP\0") {
        return Some(blob);
    }
    if depth == 0 {
        return None;
    }
    let mut pos = 0;
    while pos < blob.len() {
        let tag = *blob.get(pos)?;
        let first = *blob.get(pos + 1)?;
        pos += 2;
        let len = if first & 0x80 == 0 {
            first as usize
        } else {
            let count = (first & 0x7f) as usize;
            if count == 0 || count > 2 {
                return None;
            }
            let mut len = 0usize;
            for &b in blob.get(pos..pos + count)? {
                len = len * 256 + b as usize;
            }
            pos += count;
            len
        };
        let value = blob.get(pos..pos.checked_add(len)?)?;
        if tag == 4 && value.starts_with(b"NTLMSSP\0") {
            return Some(value);
        }
        if tag & 0x20 != 0 {
            if let Some(token) = ntlm_token(value, depth - 1) {
                return Some(token);
            }
        }
        pos += len;
    }
    None
}

pub fn parse_ntlm_challenge(blob: &[u8]) -> Option<NtlmChallenge> {
    let msg = ntlm_token(blob, 8)?;
    if msg.len() < 32 || u32::from_le_bytes(msg.get(8..12)?.try_into().ok()?) != 2 {
        return None;
    }
    let flags = u32::from_le_bytes(msg.get(20..24)?.try_into().ok()?);
    let server_challenge: [u8; 8] = msg.get(24..32)?.try_into().ok()?;
    if msg.len() > 1024 {
        return None;
    }
    let mut raw = [0u8; 1024];
    raw[..msg.len()].copy_from_slice(msg);
    let mut target_info = [0u8; 512];
    let mut target_info_len = 0usize;
    let mut timestamp = None;

    if flags & 0x0080_0000 != 0 {
        let ti_len = u16::from_le_bytes(msg.get(40..42)?.try_into().ok()?) as usize;
        let ti_off = u32::from_le_bytes(msg.get(44..48)?.try_into().ok()?) as usize;
        if ti_len > target_info.len() || ti_off < 48 {
            return None;
        }
        let ti = msg.get(ti_off..ti_off.checked_add(ti_len)?)?;
        target_info[..ti.len()].copy_from_slice(ti);
        target_info_len = ti.len();
        let mut cur = 0;
        let mut terminated = ti.is_empty();
        while cur + 4 <= ti.len() {
            let av_id = u16::from_le_bytes([ti[cur], ti[cur + 1]]);
            let av_len = u16::from_le_bytes([ti[cur + 2], ti[cur + 3]]) as usize;
            cur += 4;
            let value = ti.get(cur..cur.checked_add(av_len)?)?;
            if av_id == 0 {
                if av_len != 0 || cur != ti.len() {
                    return None;
                }
                terminated = true;
                break;
            }
            if av_id == 7 {
                timestamp = Some(value.try_into().ok()?);
            }
            if av_id == 6 && av_len != 4 {
                return None;
            }
            cur += av_len;
        }
        if !terminated {
            return None;
        }
    }

    Some(NtlmChallenge {
        raw,
        raw_len: msg.len(),
        flags,
        server_challenge,
        target_info,
        target_info_len,
        timestamp,
    })
}

/// Builds SPNEGO `NegTokenResp` wrapping NTLMSSP Type 3 Authenticate message,
/// returning `(spnego_len, exported_session_key)`.
pub fn build_spnego_ntlm_auth(
    challenge: &NtlmChallenge,
    domain: &[u8],
    username: &[u8],
    password: &[u8],
    anonymous: bool,
    client_nonce: [u8; 8],
    out: &mut [u8],
) -> (usize, [u8; 16]) {
    let mut type3 = [0u8; 2048];
    type3[0..8].copy_from_slice(b"NTLMSSP\0");
    type3[8..12].copy_from_slice(&3u32.to_le_bytes());

    let mut session_key = [0u8; 16];
    // Reserve Version (zero when not negotiated) and MIC, per MS-NLMP 2.2.1.3.
    let mut cursor = if anonymous { 64usize } else { 88usize };

    let put_sec_buf = |hdr: &mut [u8], hdr_off: usize, offset: usize, len: usize| {
        hdr[hdr_off..hdr_off + 2].copy_from_slice(&(len as u16).to_le_bytes());
        hdr[hdr_off + 2..hdr_off + 4].copy_from_slice(&(len as u16).to_le_bytes());
        hdr[hdr_off + 4..hdr_off + 8].copy_from_slice(&(offset as u32).to_le_bytes());
    };

    if anonymous {
        put_sec_buf(&mut type3, 12, cursor, 1);
        type3[cursor] = 0;
        cursor += 1;
        put_sec_buf(&mut type3, 20, cursor, 0);
        put_sec_buf(&mut type3, 28, cursor, 0);
        put_sec_buf(&mut type3, 36, cursor, 0);
        put_sec_buf(&mut type3, 44, cursor, 0);
        put_sec_buf(&mut type3, 52, cursor, 0);
        let flags = (challenge.flags & 0xa088_8205) | 0x0000_0800;
        type3[60..64].copy_from_slice(&flags.to_le_bytes());
    } else {
        let mut dom_u16 = [0u8; 512];
        let dom_len = encode_utf16le(domain, false, &mut dom_u16);
        let mut user_u16 = [0u8; 512];
        let user_len = encode_utf16le(username, false, &mut user_u16);
        let mut user_upper_u16 = [0u8; 512];
        let user_upper_len = encode_utf16le(username, true, &mut user_upper_u16);
        let mut pass_u16 = [0u8; 512];
        let pass_len = encode_utf16le(password, false, &mut pass_u16);
        let mut wks_u16 = [0u8; 32];
        let wks_len = encode_utf16le(b"EASYOS", false, &mut wks_u16);

        let nt_hash = md4(&pass_u16[..pass_len]);
        let response_key_nt = hmac_md5_slices(
            &nt_hash,
            &[&user_upper_u16[..user_upper_len], &dom_u16[..dom_len]],
        );

        // Construct NTLMv2 temp client blob
        let mut temp = [0u8; 576];
        temp[0] = 1;
        temp[1] = 1;
        let ts = challenge.timestamp.unwrap_or_else(|| {
            ((crate::timestamp::now() + 11_644_473_600) * 10_000_000).to_le_bytes()
        });
        temp[8..16].copy_from_slice(&ts);
        temp[16..24].copy_from_slice(&client_nonce);
        let mut ti_len = challenge.target_info_len;
        temp[28..28 + ti_len].copy_from_slice(&challenge.target_info[..ti_len]);
        if ti_len == 0 {
            ti_len = 4;
        } // MsvAvEOL
        let mut cur = 0;
        let mut flags_found = false;
        while cur + 4 <= ti_len {
            let id = u16::from_le_bytes([temp[28 + cur], temp[29 + cur]]);
            let len = u16::from_le_bytes([temp[30 + cur], temp[31 + cur]]) as usize;
            if id == 0 {
                break;
            }
            if id == 6 {
                temp[32 + cur] |= 2; // MsvAvFlags: MIC present
                flags_found = true;
            }
            cur += 4 + len;
        }
        if !flags_found {
            let pos = 28 + ti_len - 4;
            temp[pos..pos + 8].copy_from_slice(&[6, 0, 4, 0, 2, 0, 0, 0]);
            temp[pos + 8..pos + 12].fill(0);
            ti_len += 8;
        }
        let temp_len = 28 + ti_len + 4;

        let nt_proof = hmac_md5_slices(
            &response_key_nt,
            &[&challenge.server_challenge, &temp[..temp_len]],
        );
        session_key = hmac_md5_slices(&response_key_nt, &[&nt_proof]);

        // Domain
        put_sec_buf(&mut type3, 28, cursor, dom_len);
        type3[cursor..cursor + dom_len].copy_from_slice(&dom_u16[..dom_len]);
        cursor += dom_len;

        // User
        put_sec_buf(&mut type3, 36, cursor, user_len);
        type3[cursor..cursor + user_len].copy_from_slice(&user_u16[..user_len]);
        cursor += user_len;

        // Workstation
        put_sec_buf(&mut type3, 44, cursor, wks_len);
        type3[cursor..cursor + wks_len].copy_from_slice(&wks_u16[..wks_len]);
        cursor += wks_len;

        // LmChallengeResponse (24 zero bytes when MsvAvTimestamp present, else LMv2)
        put_sec_buf(&mut type3, 12, cursor, 24);
        if challenge.timestamp.is_some() {
            type3[cursor..cursor + 24].fill(0);
        } else {
            let lmv2 = hmac_md5_slices(
                &response_key_nt,
                &[&challenge.server_challenge, &client_nonce],
            );
            type3[cursor..cursor + 16].copy_from_slice(&lmv2);
            type3[cursor + 16..cursor + 24].copy_from_slice(&client_nonce);
        }
        cursor += 24;

        // NtChallengeResponse = NTProofStr (16) || temp
        let nt_resp_len = 16 + temp_len;
        put_sec_buf(&mut type3, 20, cursor, nt_resp_len);
        type3[cursor..cursor + 16].copy_from_slice(&nt_proof);
        type3[cursor + 16..cursor + nt_resp_len].copy_from_slice(&temp[..temp_len]);
        cursor += nt_resp_len;

        // EncryptedRandomSessionKey (empty since KEY_EXCH is 0)
        put_sec_buf(&mut type3, 52, cursor, 0);

        let flags = (challenge.flags & 0xa088_8205) | 0x0008_8205;
        type3[60..64].copy_from_slice(&flags.to_le_bytes());
    }

    if !anonymous {
        let mut negotiate = [0u8; 96];
        let n = build_spnego_ntlm_negotiate(&mut negotiate);
        let start = negotiate[..n]
            .windows(8)
            .position(|w| w == b"NTLMSSP\0")
            .unwrap();
        let mic = hmac_md5_slices(
            &session_key,
            &[
                &negotiate[start..n],
                &challenge.raw[..challenge.raw_len],
                &type3[..cursor],
            ],
        );
        type3[72..88].copy_from_slice(&mic);
    }
    let ntlm_slice = &type3[..cursor];
    let oct_len = 1 + der_len_size(ntlm_slice.len()) + ntlm_slice.len();
    let a2_len = 1 + der_len_size(oct_len) + oct_len;
    let seq_len = 1 + der_len_size(a2_len) + a2_len;

    let mut pos = 0;
    pos += write_der_header(&mut out[pos..], 0xa1, seq_len);
    pos += write_der_header(&mut out[pos..], 0x30, a2_len);
    pos += write_der_header(&mut out[pos..], 0xa2, oct_len);
    pos += write_der_header(&mut out[pos..], 0x04, ntlm_slice.len());
    out[pos..pos + ntlm_slice.len()].copy_from_slice(ntlm_slice);
    pos += ntlm_slice.len();
    (pos, session_key)
}

// ============================================================================
// NDR Parser for SRVSVC NetrShareEnum Level 1 & SMB2 FileDirectoryInformation
// ============================================================================

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn read_ndr_wstring(stub: &[u8], cursor: &mut usize, out: &mut [u8]) -> Option<usize> {
    *cursor = (*cursor + 3) & !3;
    let _max_count = read_u32_le(stub, *cursor)?;
    let _offset = read_u32_le(stub, *cursor + 4)?;
    let actual_count = read_u32_le(stub, *cursor + 8)? as usize;
    *cursor = cursor.checked_add(12)?;
    let byte_len = actual_count.checked_mul(2)?;
    let raw = stub.get(*cursor..cursor.checked_add(byte_len)?)?;
    *cursor = (*cursor + byte_len + 3) & !3;
    Some(decode_utf16le(raw, out))
}

pub fn parse_netr_share_enum_stub(stub: &[u8], out: &mut [ShareEntry; MAX_SHARES]) -> Option<usize> {
    let level = read_u32_le(stub, 0)?;
    let _switch_val = read_u32_le(stub, 4)?;
    let container_ptr = read_u32_le(stub, 8)?;
    if level != 1 || container_ptr == 0 {
        return Some(0);
    }
    let entries_read = read_u32_le(stub, 12)? as usize;
    let buffer_ptr = read_u32_le(stub, 16)?;
    if entries_read == 0 || buffer_ptr == 0 {
        return Some(0);
    }
    let _max_count = read_u32_le(stub, 20)?;
    let headers_end = 24usize.checked_add(entries_read.checked_mul(12)?)?;
    if headers_end > stub.len() {
        return None;
    }

    let mut cursor = headers_end;
    let mut kept = 0usize;
    for i in 0..entries_read.min(128) {
        let hdr_off = 24 + i * 12;
        let name_ptr = read_u32_le(stub, hdr_off)?;
        let stype = read_u32_le(stub, hdr_off + 4)?;
        let remark_ptr = read_u32_le(stub, hdr_off + 8)?;

        let mut name = [0u8; MAX_SHARE_NAME];
        let name_len = if name_ptr != 0 {
            read_ndr_wstring(stub, &mut cursor, &mut name)?
        } else {
            0
        };
        let mut remark = [0u8; MAX_REMARK];
        let remark_len = if remark_ptr != 0 {
            read_ndr_wstring(stub, &mut cursor, &mut remark)?
        } else {
            0
        };

        if name_len == 0 {
            continue;
        }
        // Hide administrative '$' shares (IPC$, ADMIN$, C$, print$) just like Explorer
        let is_hidden = (stype & 0x8000_0000) != 0 || name[name_len - 1] == b'$';
        if is_hidden {
            continue;
        }
        let kind = match stype & 0x0fff_ffff {
            0 => ShareKind::Folder,
            1 => ShareKind::Printer,
            _ => ShareKind::Device,
        };
        if kept < out.len() {
            out[kept] = ShareEntry {
                name,
                name_len,
                remark,
                remark_len,
                kind,
            };
            kept += 1;
        }
    }
    Some(kept)
}

pub fn parse_file_directory_info(
    buf: &[u8],
    out: &mut [RemoteDirEntry; MAX_REMOTE_ENTRIES],
) -> usize {
    let mut off = 0usize;
    let mut count = 0usize;
    while off + 64 <= buf.len() && count < out.len() {
        let next = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        let cr_ft = u64::from_le_bytes(buf[off + 8..off + 16].try_into().unwrap_or([0; 8]));
        let ac_ft = u64::from_le_bytes(buf[off + 16..off + 24].try_into().unwrap_or([0; 8]));
        let mo_ft = u64::from_le_bytes(buf[off + 24..off + 32].try_into().unwrap_or([0; 8]));
        let eof = u64::from_le_bytes(buf[off + 40..off + 48].try_into().unwrap_or([0; 8]));
        let alloc = u64::from_le_bytes(buf[off + 48..off + 56].try_into().unwrap_or([0; 8]));
        let attrs = u32::from_le_bytes([buf[off + 56], buf[off + 57], buf[off + 58], buf[off + 59]]);
        let name_bytes =
            u32::from_le_bytes([buf[off + 60], buf[off + 61], buf[off + 62], buf[off + 63]]) as usize;
        if let Some(raw_name) = buf.get(off + 64..off + 64 + name_bytes) {
            let mut name = [0u8; MAX_SHARE_NAME];
            let name_len = decode_utf16le(raw_name, &mut name);
            let name_str = core::str::from_utf8(&name[..name_len]).unwrap_or("");
            if name_len > 0 && name_str != "." && name_str != ".." {
                out[count] = RemoteDirEntry {
                    name,
                    name_len,
                    is_dir: (attrs & 0x10) != 0,
                    readonly: (attrs & 0x01) != 0,
                    hidden: (attrs & 0x02) != 0,
                    size: eof,
                    alloc_size: alloc,
                    created: filetime_to_unix(cr_ft),
                    accessed: filetime_to_unix(ac_ft),
                    modified: filetime_to_unix(mo_ft),
                };
                count += 1;
            }
        }
        if next == 0 {
            break;
        }
        off = off.saturating_add(next);
    }
    // Sort directories before files
    for i in 1..count {
        let mut j = i;
        while j > 0 && out[j].is_dir && !out[j - 1].is_dir {
            out.swap(j, j - 1);
            j -= 1;
        }
    }
    count
}

// ============================================================================
// TCP + SMB2 Framing & Non-Blocking State Machine
// ============================================================================

pub fn build_tcp_frame(
    out: &mut [u8; FRAME_SIZE],
    src_mac: [u8; 6],
    dst_mac: [u8; 6],
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    ip_id: u16,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> usize {
    let syn_opt = (flags & 0x02) != 0;
    let tcp_hdr_len = if syn_opt { 24 } else { 20 };
    let ip_total = 20 + tcp_hdr_len + payload.len();
    let frame_len = 14 + ip_total;
    assert!(frame_len <= out.len());

    out[..frame_len].fill(0);
    out[0..6].copy_from_slice(&dst_mac);
    out[6..12].copy_from_slice(&src_mac);
    out[12..14].copy_from_slice(&0x0800u16.to_be_bytes());

    let ip = &mut out[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(ip_total as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 6; // TCP
    ip[12..16].copy_from_slice(&src_ip);
    ip[16..20].copy_from_slice(&dst_ip);
    let ipc = checksum(ip);
    ip[10..12].copy_from_slice(&ipc.to_be_bytes());

    let tcp = &mut out[34..frame_len];
    tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
    tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
    tcp[13] = flags;
    tcp[14..16].copy_from_slice(&16384u16.to_be_bytes());
    if syn_opt {
        tcp[20..24].copy_from_slice(&[2, 4, 0x05, 0xb4]); // MSS 1460
    }
    tcp[tcp_hdr_len..tcp_hdr_len + payload.len()].copy_from_slice(payload);

    let tcp_len = tcp_hdr_len + payload.len();
    let mut pseudo = [0u8; FRAME_SIZE + 12];
    pseudo[0..4].copy_from_slice(&src_ip);
    pseudo[4..8].copy_from_slice(&dst_ip);
    pseudo[9] = 6;
    pseudo[10..12].copy_from_slice(&(tcp_len as u16).to_be_bytes());
    pseudo[12..12 + tcp_len].copy_from_slice(&out[34..frame_len]);
    let tcpc = checksum(&pseudo[..12 + tcp_len]);
    out[34 + 16..34 + 18].copy_from_slice(&tcpc.to_be_bytes());

    frame_len
}

pub struct ParsedTcp<'a> {
    pub src_mac: [u8; 6],
    pub src_ip: [u8; 4],
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub payload: &'a [u8],
}

pub fn parse_tcp_frame<'a>(frame: &'a [u8], expected_dst_ip: [u8; 4]) -> Option<ParsedTcp<'a>> {
    if frame.len() < 54 || u16::from_be_bytes([frame[12], frame[13]]) != 0x0800 {
        return None;
    }
    let src_mac: [u8; 6] = frame.get(6..12)?.try_into().ok()?;
    let ip = frame.get(14..)?;
    let ihl = ((ip[0] & 0x0f) as usize) * 4;
    if (ip[0] >> 4) != 4
        || ihl < 20
        || ip.len() < ihl + 20
        || ip[9] != 6
        || u16::from_be_bytes([ip[6], ip[7]]) & 0x3fff != 0
        || ip.get(16..20)? != expected_dst_ip
        || checksum(ip.get(..ihl)?) != 0
    {
        return None;
    }
    let ip_total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ip_total < ihl + 20 || ip_total > ip.len() {
        return None;
    }
    let src_ip: [u8; 4] = ip.get(12..16)?.try_into().ok()?;
    let tcp = ip.get(ihl..ip_total)?;
    let doff = ((tcp[12] >> 4) as usize) * 4;
    if doff < 20 || doff > tcp.len() {
        return None;
    }
    if tcp.len() + 12 > FRAME_SIZE + 12 {
        return None;
    }
    let mut pseudo = [0u8; FRAME_SIZE + 12];
    pseudo[0..4].copy_from_slice(&src_ip);
    pseudo[4..8].copy_from_slice(&expected_dst_ip);
    pseudo[9] = 6;
    pseudo[10..12].copy_from_slice(&(tcp.len() as u16).to_be_bytes());
    pseudo[12..12 + tcp.len()].copy_from_slice(tcp);
    if checksum(&pseudo[..12 + tcp.len()]) != 0 {
        return None;
    }

    Some(ParsedTcp {
        src_mac,
        src_ip,
        src_port: u16::from_be_bytes([tcp[0], tcp[1]]),
        dst_port: u16::from_be_bytes([tcp[2], tcp[3]]),
        seq: u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]),
        ack: u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]),
        flags: tcp[13],
        payload: &tcp[doff..],
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    None,
    ListShares,
    ListDir,
    ReadFile,
    QueryFsSize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    ArpWait,
    SynSent,
    Negotiate,
    SessionSetup1,
    SessionSetup2,
    TreeConnect,
    CreateTarget,
    RpcBind,
    RpcEnum,
    QueryDir,
    QueryFsSize,
    ReadData,
    CloseFile,
    Done,
}

impl Step {
    fn label(self) -> &'static str {
        match self {
            Self::Negotiate => "NEGOTIATE",
            Self::SessionSetup1 | Self::SessionSetup2 => "LOGIN",
            Self::TreeConnect => "TREE_CONNECT",
            Self::CreateTarget => "OPEN",
            Self::RpcBind => "RPC_BIND",
            Self::RpcEnum => "SHARE_ENUM",
            Self::QueryDir => "LIST_DIR",
            Self::QueryFsSize => "FS_INFO",
            Self::ReadData => "READ",
            Self::CloseFile => "CLOSE",
            _ => "CONNECT",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtocolReply {
    pub stage: &'static str,
    pub command: u16,
    pub status: u32,
}

#[derive(Clone, Copy)]
struct SavedCred {
    ip: [u8; 4],
    user: [u8; MAX_CRED_LEN],
    user_len: usize,
    pass: [u8; MAX_CRED_LEN],
    pass_len: usize,
}

impl SavedCred {
    const EMPTY: Self = Self {
        ip: [0; 4],
        user: [0; MAX_CRED_LEN],
        user_len: 0,
        pass: [0; MAX_CRED_LEN],
        pass_len: 0,
    };
}

pub struct SmbClient {
    status: SmbStatus,
    last_reply: Option<ProtocolReply>,
    task: TaskKind,
    step: Step,
    target_ip: [u8; 4],
    next_hop_ip: [u8; 4],
    peer_mac: [u8; 6],
    local_port: u16,
    ip_id: u16,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    dialect: u16,
    msg_id: u64,
    session_id: u64,
    tree_id: u32,
    file_id: [u8; 16],
    session_key: [u8; 16],
    sign_messages: bool,
    tried_anonymous: bool,
    explicit_creds: bool,
    user: [u8; MAX_CRED_LEN],
    user_len: usize,
    pass: [u8; MAX_CRED_LEN],
    pass_len: usize,
    share: [u8; MAX_SHARE_NAME],
    share_len: usize,
    subpath: [u8; MAX_PATH_LEN],
    subpath_len: usize,
    tx_pdu: [u8; TX_PDU_CAP],
    tx_pdu_len: usize,
    tx_sent: bool,
    last_tx_tick: u64,
    retries: u8,
    rx_stream: [u8; RX_STREAM_CAP],
    rx_stream_len: usize,
    rpc_buf: [u8; RX_STREAM_CAP],
    rpc_len: usize,
    pub shares: [ShareEntry; MAX_SHARES],
    pub share_count: usize,
    pub entries: [RemoteDirEntry; MAX_REMOTE_ENTRIES],
    pub entry_count: usize,
    pub dir_created: u64,
    pub dir_accessed: u64,
    pub dir_modified: u64,
    pub dir_readonly: bool,
    pub share_fs_state: ShareFsState,
    prev_ready_status: SmbStatus,
    last_open_created: u64,
    pub file_data: [u8; FILE_PREVIEW_CAP],
    pub file_len: usize,
    creds: [SavedCred; 8],
}

impl SmbClient {
    pub const fn new() -> Self {
        Self {
            status: SmbStatus::Idle,
            last_reply: None,
            task: TaskKind::None,
            step: Step::Idle,
            target_ip: [0; 4],
            next_hop_ip: [0; 4],
            peer_mac: [0; 6],
            local_port: 49200,
            ip_id: 1,
            snd_una: 0,
            snd_nxt: 0,
            rcv_nxt: 0,
            dialect: 0x0202,
            msg_id: 0,
            session_id: 0,
            tree_id: 0,
            file_id: [0; 16],
            session_key: [0; 16],
            sign_messages: false,
            tried_anonymous: false,
            explicit_creds: false,
            user: [0; MAX_CRED_LEN],
            user_len: 0,
            pass: [0; MAX_CRED_LEN],
            pass_len: 0,
            share: [0; MAX_SHARE_NAME],
            share_len: 0,
            subpath: [0; MAX_PATH_LEN],
            subpath_len: 0,
            tx_pdu: [0; TX_PDU_CAP],
            tx_pdu_len: 0,
            tx_sent: false,
            last_tx_tick: 0,
            retries: 0,
            rx_stream: [0; RX_STREAM_CAP],
            rx_stream_len: 0,
            rpc_buf: [0; RX_STREAM_CAP],
            rpc_len: 0,
            shares: [ShareEntry::EMPTY; MAX_SHARES],
            share_count: 0,
            entries: [RemoteDirEntry::EMPTY; MAX_REMOTE_ENTRIES],
            entry_count: 0,
            dir_created: 0,
            dir_accessed: 0,
            dir_modified: 0,
            dir_readonly: false,
            share_fs_state: ShareFsState::Idle,
            prev_ready_status: SmbStatus::Idle,
            last_open_created: 0,
            file_data: [0; FILE_PREVIEW_CAP],
            file_len: 0,
            creds: [SavedCred::EMPTY; 8],
        }
    }

    pub fn status(&self) -> SmbStatus {
        if self.task == TaskKind::QueryFsSize && matches!(self.prev_ready_status, SmbStatus::ReadyShares | SmbStatus::ReadyDir) {
            return self.prev_ready_status;
        }
        self.status
    }

    pub fn failure_details(&self) -> Option<ProtocolReply> {
        if matches!(self.status, SmbStatus::Error(_) | SmbStatus::AuthRequired) {
            self.last_reply
        } else { None }
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.status, SmbStatus::Connecting)
    }

    pub fn target_ip(&self) -> [u8; 4] {
        self.target_ip
    }

    pub fn save_credentials(&mut self, ip: [u8; 4], username: &str, password: &str) {
        let ubytes = username.as_bytes();
        let pbytes = password.as_bytes();
        let ulen = crate::text::prefix_len(username, MAX_CRED_LEN);
        let plen = crate::text::prefix_len(password, MAX_CRED_LEN);
        let slot = self
            .creds
            .iter()
            .position(|c| c.ip == ip)
            .or_else(|| self.creds.iter().position(|c| c.ip == [0; 4]))
            .unwrap_or(0);
        let mut entry = SavedCred::EMPTY;
        entry.ip = ip;
        entry.user[..ulen].copy_from_slice(&ubytes[..ulen]);
        entry.user_len = ulen;
        entry.pass[..plen].copy_from_slice(&pbytes[..plen]);
        entry.pass_len = plen;
        self.creds[slot] = entry;
    }

    fn load_credentials(&mut self, ip: [u8; 4], anonymous: bool) {
        self.user.fill(0);
        self.pass.fill(0);
        if let Some(c) = self.creds.iter().find(|c| c.ip == ip && c.user_len > 0) {
            self.user[..c.user_len].copy_from_slice(&c.user[..c.user_len]);
            self.user_len = c.user_len;
            self.pass[..c.pass_len].copy_from_slice(&c.pass[..c.pass_len]);
            self.pass_len = c.pass_len;
            self.explicit_creds = true;
        } else if anonymous {
            self.user_len = 0;
            self.pass_len = 0;
            self.explicit_creds = false;
        } else {
            self.user[..5].copy_from_slice(b"Guest");
            self.user_len = 5;
            self.pass_len = 0;
            self.explicit_creds = false;
        }
    }

    fn begin_connection(&mut self, ip: [u8; 4], anonymous_retry: bool, now_tick: u64) {
        self.last_reply = None;
        self.target_ip = ip;
        self.peer_mac = [0; 6];
        self.local_port = 49200 + ((self.local_port.wrapping_sub(49199)) % 14000);
        self.snd_una = 0x4553_0000 ^ ((self.local_port as u32) << 8) ^ (now_tick as u32);
        self.snd_nxt = self.snd_una;
        self.rcv_nxt = 0;
        self.dialect = 0x0202;
        self.msg_id = 0;
        self.session_id = 0;
        self.tree_id = 0;
        self.file_id = [0; 16];
        self.session_key = [0; 16];
        self.sign_messages = false;
        self.tried_anonymous = anonymous_retry;
        self.load_credentials(ip, anonymous_retry);
        self.tx_pdu_len = 0;
        self.tx_sent = false;
        self.last_tx_tick = 0;
        self.retries = 0;
        self.rx_stream_len = 0;
        self.rpc_len = 0;
        self.status = SmbStatus::Connecting;
        self.step = Step::ArpWait;
    }

    pub fn request_shares(&mut self, ip: [u8; 4], now_tick: u64) {
        self.task = TaskKind::ListShares;
        self.share_count = 0;
        self.begin_connection(ip, false, now_tick);
    }

    pub fn request_dir(&mut self, ip: [u8; 4], share: &str, subpath: &str, now_tick: u64) {
        if !self.accept_path(share, subpath) { return; }
        self.task = TaskKind::ListDir;
        self.entry_count = 0;
        self.share.fill(0);
        self.share_len = crate::text::prefix_len(share, MAX_SHARE_NAME);
        self.share[..self.share_len].copy_from_slice(&share.as_bytes()[..self.share_len]);
        self.subpath.fill(0);
        self.subpath_len = crate::text::prefix_len(subpath, MAX_PATH_LEN);
        self.subpath[..self.subpath_len].copy_from_slice(&subpath.as_bytes()[..self.subpath_len]);
        self.begin_connection(ip, false, now_tick);
    }

    pub fn request_file(&mut self, ip: [u8; 4], share: &str, subpath: &str, now_tick: u64) {
        if !self.accept_path(share, subpath) { return; }
        self.task = TaskKind::ReadFile;
        self.file_len = 0;
        self.share.fill(0);
        self.share_len = crate::text::prefix_len(share, MAX_SHARE_NAME);
        self.share[..self.share_len].copy_from_slice(&share.as_bytes()[..self.share_len]);
        self.subpath.fill(0);
        self.subpath_len = crate::text::prefix_len(subpath, MAX_PATH_LEN);
        self.subpath[..self.subpath_len].copy_from_slice(&subpath.as_bytes()[..self.subpath_len]);
        self.begin_connection(ip, false, now_tick);
    }

    pub fn request_share_info(&mut self, ip: [u8; 4], share: &str, now_tick: u64) {
        if !self.accept_path(share, "") { return; }
        if matches!(self.status, SmbStatus::ReadyShares | SmbStatus::ReadyDir) {
            self.prev_ready_status = self.status;
        }
        self.task = TaskKind::QueryFsSize;
        self.share_fs_state = ShareFsState::Loading;
        self.last_open_created = 0;
        self.share.fill(0);
        self.share_len = crate::text::prefix_len(share, MAX_SHARE_NAME);
        self.share[..self.share_len].copy_from_slice(&share.as_bytes()[..self.share_len]);
        self.subpath.fill(0);
        self.subpath_len = 0;
        self.begin_connection(ip, false, now_tick);
    }

    pub fn cancel(&mut self) {
        self.status = SmbStatus::Idle;
        self.step = Step::Idle;
        self.task = TaskKind::None;
    }

    fn accept_path(&mut self, share: &str, path: &str) -> bool {
        if share.len() > MAX_SHARE_NAME || path.len() > MAX_PATH_LEN {
            self.cancel();
            self.status = SmbStatus::Error("Đường dẫn mạng vượt giới hạn bộ đệm UTF-8.");
            return false;
        }
        true
    }

    fn write_smb2_header(&mut self, cmd: u16, body_len: usize) {
        let pdu_len = 64 + body_len;
        self.tx_pdu[..4 + pdu_len].fill(0);
        self.tx_pdu[0] = 0;
        self.tx_pdu[1] = ((pdu_len >> 16) & 0xff) as u8;
        self.tx_pdu[2] = ((pdu_len >> 8) & 0xff) as u8;
        self.tx_pdu[3] = (pdu_len & 0xff) as u8;

        let hdr = &mut self.tx_pdu[4..68];
        hdr[0..4].copy_from_slice(b"\xfeSMB");
        hdr[4..6].copy_from_slice(&64u16.to_le_bytes());
        if cmd != 0 && self.dialect >= 0x0210 {
            hdr[6..8].copy_from_slice(&1u16.to_le_bytes());
        }
        hdr[12..14].copy_from_slice(&cmd.to_le_bytes());
        hdr[14..16].copy_from_slice(&16u16.to_le_bytes());
        hdr[24..32].copy_from_slice(&self.msg_id.to_le_bytes());
        hdr[36..40].copy_from_slice(&self.tree_id.to_le_bytes());
        hdr[40..48].copy_from_slice(&self.session_id.to_le_bytes());
        self.msg_id += 1;
        self.tx_pdu_len = 4 + pdu_len;
    }

    fn finalize_smb2(&mut self) {
        if self.sign_messages && self.tx_pdu_len >= 68 {
            let smb = &mut self.tx_pdu[4..self.tx_pdu_len];
            let flags = u32::from_le_bytes([smb[16], smb[17], smb[18], smb[19]]) | 0x0000_0008;
            smb[16..20].copy_from_slice(&flags.to_le_bytes());
            smb[48..64].fill(0);
            let sig = hmac_sha256(&self.session_key, smb);
            smb[48..64].copy_from_slice(&sig[..16]);
        }
        self.tx_sent = false;
        self.retries = 0;
        self.rx_stream_len = 0;
    }

    fn prepare_negotiate(&mut self, mac: [u8; 6]) {
        self.write_smb2_header(0x0000, 40);
        let b = &mut self.tx_pdu[68..108];
        b[0..2].copy_from_slice(&36u16.to_le_bytes());
        b[2..4].copy_from_slice(&2u16.to_le_bytes());
        b[4..6].copy_from_slice(&1u16.to_le_bytes()); // Signing enabled
        b[12..18].copy_from_slice(&mac);
        b[18..22].copy_from_slice(b"ESOS");
        b[36..38].copy_from_slice(&0x0202u16.to_le_bytes());
        b[38..40].copy_from_slice(&0x0210u16.to_le_bytes());
        self.finalize_smb2();
        self.step = Step::Negotiate;
    }

    fn prepare_session_setup1(&mut self) {
        let mut blob = [0u8; 96];
        let blob_len = build_spnego_ntlm_negotiate(&mut blob);
        self.write_smb2_header(0x0001, 24 + blob_len);
        let b = &mut self.tx_pdu[68..92 + blob_len];
        b[0..2].copy_from_slice(&25u16.to_le_bytes());
        b[3] = 1; // Signing enabled
        b[12..14].copy_from_slice(&88u16.to_le_bytes());
        b[14..16].copy_from_slice(&(blob_len as u16).to_le_bytes());
        b[24..24 + blob_len].copy_from_slice(&blob[..blob_len]);
        self.finalize_smb2();
        self.step = Step::SessionSetup1;
    }

    fn prepare_session_setup2(&mut self, challenge: &NtlmChallenge, mac: [u8; 6], now_tick: u64) {
        let raw_user = &self.user[..self.user_len];
        let mut computer_name = [0u8; MAX_CRED_LEN];
        let mut computer_len = 0;
        let mut cur = 0;
        while cur + 4 <= challenge.target_info_len {
            let id =
                u16::from_le_bytes([challenge.target_info[cur], challenge.target_info[cur + 1]]);
            let len = u16::from_le_bytes([
                challenge.target_info[cur + 2],
                challenge.target_info[cur + 3],
            ]) as usize;
            if id == 1 {
                computer_len = decode_utf16le(
                    &challenge.target_info[cur + 4..cur + 4 + len],
                    &mut computer_name,
                );
                break;
            }
            cur += 4 + len;
        }
        let (domain, username) =
            if let Some(sep) = raw_user.iter().position(|&c| c == b'\\' || c == b'/') {
                let domain = &raw_user[..sep];
                (
                    if domain == b"." {
                        &computer_name[..computer_len]
                    } else {
                        domain
                    },
                    &raw_user[sep + 1..],
                )
            } else {
                (&[][..], raw_user)
            };
        let mut nonce = [0u8; 8];
        nonce[0..6].copy_from_slice(&mac);
        nonce[6..8].copy_from_slice(&(now_tick as u16).to_le_bytes());

        let mut blob = [0u8; 2100];
        let (blob_len, key) = build_spnego_ntlm_auth(
            challenge,
            domain,
            username,
            &self.pass[..self.pass_len],
            self.tried_anonymous && !self.explicit_creds,
            nonce,
            &mut blob,
        );
        self.session_key = key;
        self.write_smb2_header(0x0001, 24 + blob_len);
        let b = &mut self.tx_pdu[68..92 + blob_len];
        b[0..2].copy_from_slice(&25u16.to_le_bytes());
        b[3] = 1;
        b[12..14].copy_from_slice(&88u16.to_le_bytes());
        b[14..16].copy_from_slice(&(blob_len as u16).to_le_bytes());
        b[24..24 + blob_len].copy_from_slice(&blob[..blob_len]);
        self.finalize_smb2();
        self.step = Step::SessionSetup2;
    }

    fn format_ip_ascii(ip: [u8; 4], out: &mut [u8; 16]) -> usize {
        let mut len = 0;
        for (i, &octet) in ip.iter().enumerate() {
            if i > 0 {
                out[len] = b'.';
                len += 1;
            }
            for div in [100u8, 10, 1] {
                if octet >= div || div == 1 {
                    out[len] = b'0' + (octet / div) % 10;
                    len += 1;
                }
            }
        }
        len
    }

    fn prepare_tree_connect(&mut self) {
        let mut unc = [0u8; 96];
        unc[0] = b'\\';
        unc[1] = b'\\';
        let mut ip_str = [0u8; 16];
        let ip_len = Self::format_ip_ascii(self.target_ip, &mut ip_str);
        unc[2..2 + ip_len].copy_from_slice(&ip_str[..ip_len]);
        let mut unc_len = 2 + ip_len;
        unc[unc_len] = b'\\';
        unc_len += 1;
        if self.task == TaskKind::ListShares {
            unc[unc_len..unc_len + 4].copy_from_slice(b"IPC$");
            unc_len += 4;
        } else {
            let sl = self.share_len.min(unc.len() - unc_len);
            unc[unc_len..unc_len + sl].copy_from_slice(&self.share[..sl]);
            unc_len += sl;
        }
        let mut path_u16 = [0u8; 192];
        let path_bytes = encode_utf16le(&unc[..unc_len], false, &mut path_u16);

        self.write_smb2_header(0x0003, 8 + path_bytes);
        let b = &mut self.tx_pdu[68..76 + path_bytes];
        b[0..2].copy_from_slice(&9u16.to_le_bytes());
        b[4..6].copy_from_slice(&72u16.to_le_bytes());
        b[6..8].copy_from_slice(&(path_bytes as u16).to_le_bytes());
        b[8..8 + path_bytes].copy_from_slice(&path_u16[..path_bytes]);
        self.finalize_smb2();
        self.step = Step::TreeConnect;
    }

    fn prepare_create(&mut self) {
        let mut name_u16 = [0u8; 320];
        let (desired_access, create_options, name_len) = match self.task {
            TaskKind::ListShares => {
                let n = encode_utf16le(b"srvsvc", false, &mut name_u16);
                (0x0012_019fu32, 0x0000_0000u32, n)
            }
            TaskKind::ListDir => {
                let mut norm = [0u8; MAX_PATH_LEN];
                let mut nl = 0;
                for &c in &self.subpath[..self.subpath_len] {
                    if nl == 0 && (c == b'/' || c == b'\\') {
                        continue;
                    }
                    norm[nl] = if c == b'/' { b'\\' } else { c };
                    nl += 1;
                }
                let n = encode_utf16le(&norm[..nl], false, &mut name_u16);
                (0x0010_0081u32, 0x0000_0001u32, n)
            }
            TaskKind::ReadFile => {
                let mut norm = [0u8; MAX_PATH_LEN];
                let mut nl = 0;
                for &c in &self.subpath[..self.subpath_len] {
                    if nl == 0 && (c == b'/' || c == b'\\') {
                        continue;
                    }
                    norm[nl] = if c == b'/' { b'\\' } else { c };
                    nl += 1;
                }
                let n = encode_utf16le(&norm[..nl], false, &mut name_u16);
                (0x0012_0089u32, 0x0000_0040u32, n)
            }
            TaskKind::QueryFsSize => (0x0010_0080u32, 0x0000_0001u32, 0),
            TaskKind::None => (0, 0, 0),
        };
        let buf_alloc = name_len.max(2); // Root open requires NameLength=0 with >=1 pad byte
        self.write_smb2_header(0x0005, 56 + buf_alloc);
        let b = &mut self.tx_pdu[68..124 + buf_alloc];
        b[0..2].copy_from_slice(&57u16.to_le_bytes());
        b[4..8].copy_from_slice(&2u32.to_le_bytes()); // Impersonation
        b[24..28].copy_from_slice(&desired_access.to_le_bytes());
        b[32..36].copy_from_slice(&7u32.to_le_bytes()); // Share READ|WRITE|DELETE
        b[36..40].copy_from_slice(&1u32.to_le_bytes()); // FILE_OPEN
        b[40..44].copy_from_slice(&create_options.to_le_bytes());
        b[44..46].copy_from_slice(&120u16.to_le_bytes());
        b[46..48].copy_from_slice(&(name_len as u16).to_le_bytes());
        if name_len > 0 {
            b[56..56 + name_len].copy_from_slice(&name_u16[..name_len]);
        }
        self.finalize_smb2();
        self.step = Step::CreateTarget;
    }

    fn prepare_ioctl_transceive(&mut self, rpc_pdu: &[u8], next_step: Step) {
        self.write_smb2_header(0x000b, 56 + rpc_pdu.len());
        let b = &mut self.tx_pdu[68..124 + rpc_pdu.len()];
        b[0..2].copy_from_slice(&57u16.to_le_bytes());
        b[4..8].copy_from_slice(&0x0011_c017u32.to_le_bytes()); // FSCTL_PIPE_TRANSCEIVE
        b[8..24].copy_from_slice(&self.file_id);
        b[24..28].copy_from_slice(&120u32.to_le_bytes()); // InputOffset = 64 + 56
        b[28..32].copy_from_slice(&(rpc_pdu.len() as u32).to_le_bytes());
        // MS-SMB2 2.2.31: OutputCount at 40 MUST be zero; MaxOutputResponse
        // and Flags are at 44 and 48. A four-byte shift makes real servers
        // reject FSCTL_PIPE_TRANSCEIVE with INVALID_PARAMETER / NOT_SUPPORTED.
        b[44..48].copy_from_slice(&14336u32.to_le_bytes()); // MaxOutputResponse
        b[48..52].copy_from_slice(&1u32.to_le_bytes()); // SMB2_0_IOCTL_IS_FSCTL
        b[56..56 + rpc_pdu.len()].copy_from_slice(rpc_pdu);
        self.finalize_smb2();
        self.step = next_step;
    }

    fn prepare_rpc_bind(&mut self) {
        #[rustfmt::skip]
        const BIND_PDU: [u8; 72] = [
            5, 0, 11, 3, 0x10, 0, 0, 0, 72, 0, 0, 0, 1, 0, 0, 0,
            0xb8, 0x10, 0xb8, 0x10, 0, 0, 0, 0,
            1, 0, 0, 0, 0, 0, 1, 0,
            // srvsvc 4b324fc8-1670-01d3-1278-5a47bf6ee188 v3.0
            0xc8, 0x4f, 0x32, 0x4b, 0x70, 0x16, 0xd3, 0x01,
            0x12, 0x78, 0x5a, 0x47, 0xbf, 0x6e, 0xe1, 0x88, 3, 0, 0, 0,
            // NDR 32-bit 8a885d04-1ceb-11c9-9fe8-08002b104860 v2.0
            0x04, 0x5d, 0x88, 0x8a, 0xeb, 0x1c, 0xc9, 0x11,
            0x9f, 0xe8, 0x08, 0x00, 0x2b, 0x10, 0x48, 0x60, 2, 0, 0, 0,
        ];
        self.prepare_ioctl_transceive(&BIND_PDU, Step::RpcBind);
    }

    fn prepare_rpc_share_enum(&mut self) {
        let mut srv_ascii = [0u8; 24];
        srv_ascii[0] = b'\\';
        srv_ascii[1] = b'\\';
        let mut ip_str = [0u8; 16];
        let ip_len = Self::format_ip_ascii(self.target_ip, &mut ip_str);
        srv_ascii[2..2 + ip_len].copy_from_slice(&ip_str[..ip_len]);
        let char_count = 2 + ip_len + 1; // +1 NUL wchar

        let mut stub = [0u8; 128];
        let mut p = 0usize;
        // ServerName unique ptr + conformant varying wstring
        stub[p..p + 4].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        stub[p + 4..p + 8].copy_from_slice(&(char_count as u32).to_le_bytes());
        stub[p + 8..p + 12].copy_from_slice(&0u32.to_le_bytes());
        stub[p + 12..p + 16].copy_from_slice(&(char_count as u32).to_le_bytes());
        p += 16;
        p += encode_utf16le(&srv_ascii[..2 + ip_len], false, &mut stub[p..]);
        stub[p..p + 2].fill(0); // NUL terminator
        p += 2;
        while p % 4 != 0 {
            stub[p] = 0;
            p += 1;
        }
        // SHARE_ENUM_STRUCT: Level=1, SwitchValue=1, ContainerPtr, EntriesRead=0, BufferPtr=0
        stub[p..p + 4].copy_from_slice(&1u32.to_le_bytes());
        stub[p + 4..p + 8].copy_from_slice(&1u32.to_le_bytes());
        stub[p + 8..p + 12].copy_from_slice(&0x0002_0004u32.to_le_bytes());
        stub[p + 12..p + 16].copy_from_slice(&0u32.to_le_bytes());
        stub[p + 16..p + 20].copy_from_slice(&0u32.to_le_bytes());
        // PreferedMaximumLength = 0xffffffff, ResumeHandle = 0x00020008 -> 0
        stub[p + 20..p + 24].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        stub[p + 24..p + 28].copy_from_slice(&0x0002_0008u32.to_le_bytes());
        stub[p + 28..p + 32].copy_from_slice(&0u32.to_le_bytes());
        p += 32;

        let frag_len = 24 + p;
        let mut rpc = [0u8; 160];
        rpc[0] = 5;
        rpc[1] = 0;
        rpc[2] = 0; // request
        rpc[3] = 3; // first | last
        rpc[4..8].copy_from_slice(&[0x10, 0, 0, 0]);
        rpc[8..10].copy_from_slice(&(frag_len as u16).to_le_bytes());
        rpc[12..16].copy_from_slice(&2u32.to_le_bytes()); // call_id = 2
        rpc[16..20].copy_from_slice(&(p as u32).to_le_bytes()); // alloc_hint
        rpc[22..24].copy_from_slice(&15u16.to_le_bytes()); // opnum 15 = NetrShareEnum
        rpc[24..frag_len].copy_from_slice(&stub[..p]);

        self.rpc_len = 0;
        self.prepare_ioctl_transceive(&rpc[..frag_len], Step::RpcEnum);
    }

    fn prepare_query_dir(&mut self) {
        self.write_smb2_header(0x000e, 34);
        let b = &mut self.tx_pdu[68..102];
        b[0..2].copy_from_slice(&33u16.to_le_bytes());
        b[2] = 1; // FileDirectoryInformation
        b[3] = 1; // SMB2_RESTART_SCANS
        b[8..24].copy_from_slice(&self.file_id);
        b[24..26].copy_from_slice(&96u16.to_le_bytes()); // 64 + 32
        b[26..28].copy_from_slice(&2u16.to_le_bytes());
        b[28..32].copy_from_slice(&12288u32.to_le_bytes());
        b[32] = b'*';
        b[33] = 0;
        self.finalize_smb2();
        self.step = Step::QueryDir;
    }

    fn prepare_read_file(&mut self) {
        self.write_smb2_header(0x0008, 49);
        let b = &mut self.tx_pdu[68..117];
        b[0..2].copy_from_slice(&49u16.to_le_bytes());
        b[2] = 0x50;
        b[4..8].copy_from_slice(&(FILE_PREVIEW_CAP as u32).to_le_bytes());
        b[16..32].copy_from_slice(&self.file_id);
        self.finalize_smb2();
        self.step = Step::ReadData;
    }

    fn prepare_query_fs_size(&mut self) {
        self.write_smb2_header(0x0010, 41);
        let b = &mut self.tx_pdu[68..109];
        b[0..2].copy_from_slice(&41u16.to_le_bytes());
        b[2] = 2; // SMB2_0_INFO_FILESYSTEM
        b[3] = 3; // FileFsSizeInformation
        b[4..8].copy_from_slice(&64u32.to_le_bytes()); // OutputBufferLength
        b[24..40].copy_from_slice(&self.file_id);
        self.finalize_smb2();
        self.step = Step::QueryFsSize;
    }

    fn prepare_close(&mut self) {
        self.write_smb2_header(0x0006, 24);
        let b = &mut self.tx_pdu[68..92];
        b[0..2].copy_from_slice(&24u16.to_le_bytes());
        b[8..24].copy_from_slice(&self.file_id);
        self.finalize_smb2();
        self.step = Step::CloseFile;
    }

    fn fail_or_retry_auth(&mut self, nt_status: u32, now_tick: u64) {
        let is_auth_err = matches!(
            nt_status,
            0xc000_006d // STATUS_LOGON_FAILURE
                | 0xc000_0022 // STATUS_ACCESS_DENIED
                | 0xc000_006e // STATUS_ACCOUNT_RESTRICTION
                | 0xc000_0072 // STATUS_ACCOUNT_DISABLED
                | 0xc000_0064 // STATUS_NO_SUCH_USER
                | 0xc000_006a // STATUS_WRONG_PASSWORD
                | 0xc000_015b // STATUS_LOGON_TYPE_NOT_GRANTED
        );
        if is_auth_err {
            if !self.explicit_creds && !self.tried_anonymous {
                let ip = self.target_ip;
                self.begin_connection(ip, true, now_tick);
                return;
            }
            if self.task == TaskKind::QueryFsSize {
                self.step = Step::Idle;
                self.share_fs_state = ShareFsState::Unavailable("Không đủ quyền đọc dung lượng chia se.");
                self.status = self.prev_ready_status;
                self.task = TaskKind::None;
                return;
            }
            self.step = Step::Idle;
            self.status = SmbStatus::AuthRequired;
            return;
        }
        if self.task == TaskKind::QueryFsSize {
            self.step = Step::Idle;
            self.share_fs_state = ShareFsState::Unavailable("Máy chủ không trả về thông tin dung lượng.");
            self.status = self.prev_ready_status;
            self.task = TaskKind::None;
            return;
        }
        self.step = Step::Idle;
        self.status = match nt_status {
            0 => SmbStatus::Error("Phản hồi SMB2 bị thiếu dữ liệu."),
            0xc000_000d => SmbStatus::Error("Máy chủ từ chối tham số yêu cầu SMB2."),
            0xc000_00bb => SmbStatus::Error("Máy chủ không hỗ trợ thao tác SMB2 này."),
            0xc000_00cc => SmbStatus::Error("Không tìm thấy thư mục chia sẻ trên máy LAN."),
            0xc000_0034 | 0xc000_003a => SmbStatus::Error("Không tìm thấy đường dẫn trên máy LAN."),
            _ => SmbStatus::Error("Máy tính LAN trả về lỗi giao thức SMB2."),
        };
    }

    fn handle_smb2_response(&mut self, mac: [u8; 6], now_tick: u64) -> bool {
        while self.rx_stream_len >= 4 {
            let pdu_len = ((self.rx_stream[1] as usize) << 16)
                | ((self.rx_stream[2] as usize) << 8)
                | (self.rx_stream[3] as usize);
            if pdu_len < 64 || 4 + pdu_len > RX_STREAM_CAP {
                self.step = Step::Idle;
                self.status = SmbStatus::Error("Phản hồi SMB2 không hợp lệ.");
                return true;
            }
            if self.rx_stream_len < 4 + pdu_len {
                return false;
            }
            if &self.rx_stream[4..8] != b"\xfeSMB" {
                self.step = Step::Idle;
                self.status = SmbStatus::Error("Máy tính không hỗ trợ giao thức SMB2.");
                return true;
            }
            let status = u32::from_le_bytes([
                self.rx_stream[12],
                self.rx_stream[13],
                self.rx_stream[14],
                self.rx_stream[15],
            ]);
            let flags = u32::from_le_bytes([
                self.rx_stream[20],
                self.rx_stream[21],
                self.rx_stream[22],
                self.rx_stream[23],
            ]);
            // Skip SMB2 async interim STATUS_PENDING responses
            if status == 0x0000_0103 && (flags & 0x02) != 0 {
                let rem = self.rx_stream_len - (4 + pdu_len);
                self.rx_stream
                    .copy_within(4 + pdu_len..self.rx_stream_len, 0);
                self.rx_stream_len = rem;
                continue;
            }

            self.last_reply = Some(ProtocolReply {
                stage: self.step.label(),
                command: u16::from_le_bytes([self.rx_stream[16], self.rx_stream[17]]),
                status,
            });

            let key_available = self.session_key != [0; 16];
            if self.sign_messages || (flags & 8 != 0 && key_available) {
                let mut signature = [0u8; 16];
                signature.copy_from_slice(&self.rx_stream[52..68]);
                self.rx_stream[52..68].fill(0);
                let expected = hmac_sha256(&self.session_key, &self.rx_stream[4..4 + pdu_len]);
                self.rx_stream[52..68].copy_from_slice(&signature);
                let mismatch = signature
                    .iter()
                    .zip(expected.iter())
                    .fold(0u8, |acc, (a, b)| acc | (a ^ b));
                if flags & 8 == 0 || mismatch != 0 {
                    self.step = Step::Idle;
                    self.status = SmbStatus::Error("Chữ ký phản hồi SMB2 không hợp lệ.");
                    return true;
                }
            }

            let tree_id = u32::from_le_bytes([
                self.rx_stream[40],
                self.rx_stream[41],
                self.rx_stream[42],
                self.rx_stream[43],
            ]);
            let session_id =
                u64::from_le_bytes(self.rx_stream[44..52].try_into().unwrap_or([0; 8]));

            match self.step {
                Step::Negotiate => {
                    if status != 0 || pdu_len < 72 {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Không thương lượng được SMB2.");
                        return true;
                    }
                    self.dialect = u16::from_le_bytes([self.rx_stream[72], self.rx_stream[73]]);
                    self.prepare_session_setup1();
                    return false;
                }
                Step::SessionSetup1 => {
                    self.session_id = session_id;
                    if status == 0 {
                        self.prepare_tree_connect();
                        return false;
                    }
                    if status != 0xc000_0016 || pdu_len < 72 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let sec_off =
                        u16::from_le_bytes([self.rx_stream[72], self.rx_stream[73]]) as usize;
                    let sec_len =
                        u16::from_le_bytes([self.rx_stream[74], self.rx_stream[75]]) as usize;
                    let smb_end = 4 + pdu_len;
                    let Some(blob) = self
                        .rx_stream
                        .get(4 + sec_off..(4 + sec_off + sec_len).min(smb_end))
                    else {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Gói xác thực NTLM không hợp lệ.");
                        return true;
                    };
                    let Some(chal) = parse_ntlm_challenge(blob) else {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Không đọc được gói xác thực NTLM.");
                        return true;
                    };
                    self.prepare_session_setup2(&chal, mac, now_tick);
                    return false;
                }
                Step::SessionSetup2 => {
                    if status != 0 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    self.session_id = session_id;
                    let session_flags = if pdu_len >= 72 {
                        u16::from_le_bytes([self.rx_stream[70], self.rx_stream[71]])
                    } else {
                        0
                    };
                    // Sign all subsequent messages on non-guest, non-null authenticated sessions
                    let is_guest_or_null = (session_flags & 0x0003) != 0
                        || (self.tried_anonymous && !self.explicit_creds);
                    self.sign_messages = !is_guest_or_null && self.session_key != [0; 16];
                    self.prepare_tree_connect();
                    return false;
                }
                Step::TreeConnect => {
                    if status != 0 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    self.tree_id = tree_id;
                    self.prepare_create();
                    return false;
                }
                Step::CreateTarget => {
                    if status != 0 || pdu_len < 64 + 80 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let cr_ft = u64::from_le_bytes(
                        self.rx_stream[68 + 16..68 + 24].try_into().unwrap_or([0; 8]),
                    );
                    let ac_ft = u64::from_le_bytes(
                        self.rx_stream[68 + 24..68 + 32].try_into().unwrap_or([0; 8]),
                    );
                    let mo_ft = u64::from_le_bytes(
                        self.rx_stream[68 + 32..68 + 40].try_into().unwrap_or([0; 8]),
                    );
                    let attrs = u32::from_le_bytes(
                        self.rx_stream[68 + 56..68 + 60].try_into().unwrap_or([0; 4]),
                    );
                    self.last_open_created = filetime_to_unix(cr_ft);
                    if self.task == TaskKind::ListDir {
                        self.dir_created = self.last_open_created;
                        self.dir_accessed = filetime_to_unix(ac_ft);
                        self.dir_modified = filetime_to_unix(mo_ft);
                        self.dir_readonly = (attrs & 0x01) != 0;
                    }
                    self.file_id
                        .copy_from_slice(&self.rx_stream[68 + 64..68 + 80]);
                    match self.task {
                        TaskKind::ListShares => self.prepare_rpc_bind(),
                        TaskKind::ListDir => self.prepare_query_dir(),
                        TaskKind::ReadFile => self.prepare_read_file(),
                        TaskKind::QueryFsSize => self.prepare_query_fs_size(),
                        TaskKind::None => self.prepare_close(),
                    }
                    return false;
                }
                Step::RpcBind => {
                    if status != 0 || pdu_len < 64 + 48 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let out_off = u32::from_le_bytes(
                        self.rx_stream[68 + 32..68 + 36]
                            .try_into()
                            .unwrap_or([0; 4]),
                    ) as usize;
                    let out_len = u32::from_le_bytes(
                        self.rx_stream[68 + 36..68 + 40]
                            .try_into()
                            .unwrap_or([0; 4]),
                    ) as usize;
                    let Some(rpc) = self.rx_stream.get(4 + out_off..4 + out_off + out_len) else {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Phản hồi RPC Bind bị cắt ngắn.");
                        return true;
                    };
                    if rpc.len() < 16 || rpc[2] != 12 {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Máy tính từ chối kết nối dịch vụ SRVSVC.");
                        return true;
                    }
                    self.prepare_rpc_share_enum();
                    return false;
                }
                Step::RpcEnum => {
                    if status != 0 && status != 0x8000_0005 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let out_off = u32::from_le_bytes(
                        self.rx_stream[68 + 32..68 + 36]
                            .try_into()
                            .unwrap_or([0; 4]),
                    ) as usize;
                    let out_len = u32::from_le_bytes(
                        self.rx_stream[68 + 36..68 + 40]
                            .try_into()
                            .unwrap_or([0; 4]),
                    ) as usize;
                    let Some(rpc) = self.rx_stream.get(4 + out_off..4 + out_off + out_len) else {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Dữ liệu danh sách chia sẻ không hợp lệ.");
                        return true;
                    };
                    let mut rpos = 0usize;
                    while rpos + 24 <= rpc.len() {
                        if rpc[rpos + 2] != 2 {
                            break;
                        }
                        let frag_len = u16::from_le_bytes([rpc[rpos + 8], rpc[rpos + 9]]) as usize;
                        if frag_len < 24 || rpos + frag_len > rpc.len() {
                            break;
                        }
                        let stub_part = &rpc[rpos + 24..rpos + frag_len];
                        let copy_n = stub_part.len().min(RX_STREAM_CAP - self.rpc_len);
                        self.rpc_buf[self.rpc_len..self.rpc_len + copy_n]
                            .copy_from_slice(&stub_part[..copy_n]);
                        self.rpc_len += copy_n;
                        rpos += frag_len;
                    }
                    if let Some(count) =
                        parse_netr_share_enum_stub(&self.rpc_buf[..self.rpc_len], &mut self.shares)
                    {
                        self.share_count = count;
                        self.prepare_close();
                        return false;
                    } else {
                        self.step = Step::Idle;
                        self.status = SmbStatus::Error("Không phân tích được danh sách chia sẻ.");
                        return true;
                    }
                }
                Step::QueryDir => {
                    if status == 0x8000_0006 {
                        self.entry_count = 0;
                        self.prepare_close();
                        return false;
                    }
                    if status != 0 || pdu_len < 64 + 8 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let out_off =
                        u16::from_le_bytes([self.rx_stream[68 + 2], self.rx_stream[68 + 3]])
                            as usize;
                    let out_len = u32::from_le_bytes(
                        self.rx_stream[68 + 4..68 + 8].try_into().unwrap_or([0; 4]),
                    ) as usize;
                    if let Some(dir_buf) = self.rx_stream.get(4 + out_off..4 + out_off + out_len) {
                        self.entry_count = parse_file_directory_info(dir_buf, &mut self.entries);
                    }
                    self.prepare_close();
                    return false;
                }
                Step::ReadData => {
                    if status == 0xc000_0011 {
                        self.file_len = 0;
                        self.prepare_close();
                        return false;
                    }
                    if status != 0 || pdu_len < 64 + 16 {
                        self.fail_or_retry_auth(status, now_tick);
                        return true;
                    }
                    let data_off = self.rx_stream[68 + 2] as usize;
                    let data_len = u32::from_le_bytes(
                        self.rx_stream[68 + 4..68 + 8].try_into().unwrap_or([0; 4]),
                    ) as usize;
                    if let Some(bytes) = self.rx_stream.get(4 + data_off..4 + data_off + data_len) {
                        let copy_n = bytes.len().min(FILE_PREVIEW_CAP);
                        self.file_data[..copy_n].copy_from_slice(&bytes[..copy_n]);
                        self.file_len = copy_n;
                    }
                    self.prepare_close();
                    return false;
                }
                Step::QueryFsSize => {
                    if status == 0 && pdu_len >= 64 + 8 {
                        let out_off = u16::from_le_bytes([
                            self.rx_stream[68 + 2],
                            self.rx_stream[68 + 3],
                        ]) as usize;
                        let out_len = u32::from_le_bytes(
                            self.rx_stream[68 + 4..68 + 8].try_into().unwrap_or([0; 4]),
                        ) as usize;
                        if let Some(info_buf) =
                            self.rx_stream.get(4 + out_off..4 + out_off + out_len)
                        {
                            if let Some(info) =
                                parse_file_fs_size_info(info_buf, self.last_open_created)
                            {
                                self.share_fs_state = ShareFsState::Ready(info);
                            } else {
                                self.share_fs_state = ShareFsState::Unavailable(
                                    "Dữ liệu dung lượng chia se không hợp lệ.",
                                );
                            }
                        } else {
                            self.share_fs_state =
                                ShareFsState::Unavailable("Phản hồi dung lượng chia se bị cắt.");
                        }
                    } else {
                        self.share_fs_state = ShareFsState::Unavailable(
                            "Máy chủ không cung cấp thông tin dung lượng chia se.",
                        );
                    }
                    self.prepare_close();
                    return false;
                }
                Step::CloseFile => {
                    self.step = Step::Done;
                    self.status = match self.task {
                        TaskKind::ListShares => SmbStatus::ReadyShares,
                        TaskKind::ListDir => SmbStatus::ReadyDir,
                        TaskKind::ReadFile => SmbStatus::ReadyFile,
                        TaskKind::QueryFsSize => {
                            let prev = self.prev_ready_status;
                            self.task = TaskKind::None;
                            prev
                        }
                        TaskKind::None => SmbStatus::Idle,
                    };
                    return true;
                }
                _ => return false,
            }
        }
        false
    }

    /// Processes an incoming Ethernet frame if an SMB operation is active.
    /// Returns `(Some(tx_len_to_send_immediately), state_changed)`.
    pub fn on_frame(
        &mut self,
        frame: &[u8],
        our_mac: [u8; 6],
        our_ip: [u8; 4],
        tx_out: &mut [u8; FRAME_SIZE],
        now_tick: u64,
    ) -> (Option<usize>, bool) {
        if self.step == Step::Idle || self.step == Step::Done {
            return (None, false);
        }

        if self.step == Step::ArpWait {
            if frame.len() >= 42
                && frame[12..22] == [8, 6, 0, 1, 8, 0, 6, 4, 0, 2]
                && frame[28..32] == self.next_hop_ip
                && frame[38..42] == our_ip
            {
                self.peer_mac.copy_from_slice(&frame[22..28]);
                self.step = Step::SynSent;
                self.tx_sent = false;
                self.retries = 0;
            }
            return (None, false);
        }

        let Some(seg) = parse_tcp_frame(frame, our_ip) else {
            return (None, false);
        };
        if seg.src_ip != self.target_ip || seg.src_port != SMB_PORT || seg.dst_port != self.local_port {
            return (None, false);
        }

        if (seg.flags & 0x04) != 0 {
            self.step = Step::Idle;
            self.status = SmbStatus::Error("Máy tính từ chối kết nối chia sẻ (cổng SMB 445 đóng).");
            return (None, true);
        }

        if self.step == Step::SynSent {
            if (seg.flags & 0x12) == 0x12 && seg.ack == self.snd_nxt {
                self.snd_una = seg.ack;
                self.rcv_nxt = seg.seq.wrapping_add(1);
                self.ip_id = self.ip_id.wrapping_add(1);
                let ack_len = build_tcp_frame(
                    tx_out,
                    our_mac,
                    self.peer_mac,
                    our_ip,
                    self.target_ip,
                    self.ip_id,
                    self.local_port,
                    SMB_PORT,
                    self.snd_nxt,
                    self.rcv_nxt,
                    0x10,
                    &[],
                );
                self.prepare_negotiate(our_mac);
                return (Some(ack_len), false);
            }
            return (None, false);
        }

        if (seg.flags & 0x10) != 0 {
            let acked = seg.ack.wrapping_sub(self.snd_una);
            let outstanding = self.snd_nxt.wrapping_sub(self.snd_una);
            if acked <= outstanding {
                self.snd_una = seg.ack;
            }
        }

        let mut send_ack = false;
        if !seg.payload.is_empty() {
            let offset = self.rcv_nxt.wrapping_sub(seg.seq);
            if offset == 0 {
                let take = seg.payload.len().min(RX_STREAM_CAP - self.rx_stream_len);
                self.rx_stream[self.rx_stream_len..self.rx_stream_len + take]
                    .copy_from_slice(&seg.payload[..take]);
                self.rx_stream_len += take;
                self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
                send_ack = true;
            } else if (offset as usize) < seg.payload.len() {
                let slice = &seg.payload[offset as usize..];
                let take = slice.len().min(RX_STREAM_CAP - self.rx_stream_len);
                self.rx_stream[self.rx_stream_len..self.rx_stream_len + take]
                    .copy_from_slice(&slice[..take]);
                self.rx_stream_len += take;
                self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
                send_ack = true;
            } else if seg.seq.wrapping_sub(self.rcv_nxt) > 0x8000_0000 {
                send_ack = true; // Retransmitted old data: re-ACK current rcv_nxt
            }
        }
        if (seg.flags & 0x01) != 0 && seg.seq.wrapping_add(seg.payload.len() as u32) == self.rcv_nxt {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            send_ack = true;
        }

        let old_port = self.local_port;
        let old_mac = self.peer_mac;
        let old_snd_nxt = self.snd_nxt;
        let old_rcv_nxt = self.rcv_nxt;

        let changed = self.handle_smb2_response(our_mac, now_tick);

        // If handle_smb2_response rotated to a fresh TCP connection (e.g. anonymous retry),
        // reuse the already-resolved MAC and send RST|ACK to close the previous port cleanly.
        if self.local_port != old_port {
            if old_mac != [0; 6] && self.step == Step::ArpWait {
                self.peer_mac = old_mac;
                self.step = Step::SynSent;
            }
            self.ip_id = self.ip_id.wrapping_add(1);
            let rst_len = build_tcp_frame(
                tx_out,
                our_mac,
                old_mac,
                our_ip,
                self.target_ip,
                self.ip_id,
                old_port,
                SMB_PORT,
                old_snd_nxt,
                old_rcv_nxt,
                0x14, // RST | ACK
                &[],
            );
            return (Some(rst_len), false);
        }
        let ack_frame = if send_ack {
            self.ip_id = self.ip_id.wrapping_add(1);
            let flags = if self.step == Step::Done { 0x11 } else { 0x10 }; // FIN|ACK when done
            let len = build_tcp_frame(
                tx_out,
                our_mac,
                self.peer_mac,
                our_ip,
                self.target_ip,
                self.ip_id,
                self.local_port,
                SMB_PORT,
                self.snd_nxt,
                self.rcv_nxt,
                flags,
                &[],
            );
            if self.step == Step::Done {
                self.snd_nxt = self.snd_nxt.wrapping_add(1);
                self.step = Step::Idle;
            }
            Some(len)
        } else {
            if self.step == Step::Done {
                self.ip_id = self.ip_id.wrapping_add(1);
                let len = build_tcp_frame(
                    tx_out,
                    our_mac,
                    self.peer_mac,
                    our_ip,
                    self.target_ip,
                    self.ip_id,
                    self.local_port,
                    SMB_PORT,
                    self.snd_nxt,
                    self.rcv_nxt,
                    0x11,
                    &[],
                );
                self.snd_nxt = self.snd_nxt.wrapping_add(1);
                self.step = Step::Idle;
                return (Some(len), changed);
            }
            None
        };
        (ack_frame, changed)
    }

    /// Periodic TX driver: emits initial packets, retransmits on timeout, or fails cleanly.
    pub fn poll_tx(
        &mut self,
        our_mac: [u8; 6],
        our_ip: Option<[u8; 4]>,
        mask: [u8; 4],
        router: [u8; 4],
        tx_out: &mut [u8; FRAME_SIZE],
        now_tick: u64,
    ) -> (Option<usize>, bool) {
        if self.step == Step::Idle || self.step == Step::Done {
            return (None, false);
        }
        let Some(our_ip) = our_ip else {
            self.step = Step::Idle;
            self.status = SmbStatus::Error("Chưa có địa chỉ IP (DHCP chưa kết nối).");
            return (None, true);
        };
        if self.target_ip == our_ip {
            self.step = Step::Idle;
            self.status = SmbStatus::Error("Máy cục bộ [Easy OS] chưa bật dịch vụ chia sẻ SMB.");
            return (None, true);
        }

        let same_subnet = mask != [0; 4]
            && (u32::from_be_bytes(self.target_ip) & u32::from_be_bytes(mask))
                == (u32::from_be_bytes(our_ip) & u32::from_be_bytes(mask));
        self.next_hop_ip = if same_subnet || router == [0; 4] {
            self.target_ip
        } else {
            router
        };

        let timeout_ticks = 45u64; // 450 ms per retry, max 4 retries (~1.8 s total)
        if self.tx_sent && now_tick.saturating_sub(self.last_tx_tick) < timeout_ticks {
            return (None, false);
        }
        if self.tx_sent {
            self.retries += 1;
            if self.retries > 4 {
                self.step = Step::Idle;
                self.status = match self.step {
                    _ if self.peer_mac == [0; 6] => {
                        SmbStatus::Error("Không phân giải được ARP tới máy tính LAN.")
                    }
                    _ => SmbStatus::Error("Hết thời gian chờ phản hồi chia sẻ SMB (cổng 445)."),
                };
                return (None, true);
            }
        }

        self.last_tx_tick = now_tick;
        self.tx_sent = true;

        match self.step {
            Step::ArpWait => {
                // Send unicast/broadcast ARP request for next_hop_ip
                tx_out[..42].fill(0);
                tx_out[0..6].fill(0xff);
                tx_out[6..12].copy_from_slice(&our_mac);
                tx_out[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
                tx_out[22..28].copy_from_slice(&our_mac);
                tx_out[28..32].copy_from_slice(&our_ip);
                tx_out[38..42].copy_from_slice(&self.next_hop_ip);
                (Some(42), false)
            }
            Step::SynSent => {
                let seq = self.snd_una;
                self.snd_nxt = seq.wrapping_add(1);
                self.ip_id = self.ip_id.wrapping_add(1);
                let n = build_tcp_frame(
                    tx_out,
                    our_mac,
                    self.peer_mac,
                    our_ip,
                    self.target_ip,
                    self.ip_id,
                    self.local_port,
                    SMB_PORT,
                    seq,
                    0,
                    0x02, // SYN
                    &[],
                );
                (Some(n), false)
            }
            _ => {
                if self.tx_pdu_len == 0 {
                    return (None, false);
                }
                // If already ACKed by server, wait up to timeout for SMB2 response PDU
                if self.snd_una == self.snd_nxt && self.retries > 0 {
                    return (None, false);
                }
                let seq = self.snd_una;
                self.snd_nxt = seq.wrapping_add(self.tx_pdu_len as u32);
                self.ip_id = self.ip_id.wrapping_add(1);
                let n = build_tcp_frame(
                    tx_out,
                    our_mac,
                    self.peer_mac,
                    our_ip,
                    self.target_ip,
                    self.ip_id,
                    self.local_port,
                    SMB_PORT,
                    seq,
                    self.rcv_nxt,
                    0x18, // PSH | ACK
                    &self.tx_pdu[..self.tx_pdu_len],
                );
                (Some(n), false)
            }
        }
    }
}

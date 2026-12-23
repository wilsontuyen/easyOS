//! Mật mã & Bảo mật **WPA2-PSK (IEEE 802.11i / RSN)** thuần `#![no_std]`, không dùng `alloc`,
//! tối ưu stack nhỏ (`<= 16 KiB` của Easy OS):
//! - **SHA-1** (FIPS 180-4) & **HMAC-SHA1** (RFC 2104) dạng luồng (streaming).
//! - **PBKDF2-HMAC-SHA1** (4096 vòng chuẩn WPA2: `(passphrase, ssid) -> PMK 32 byte`).
//! - **PRF-384** (`Pairwise key expansion` -> `PTK 48 byte`: `KCK`, `KEK`, `TK`).
//! - **AES-128** (FIPS 197 encrypt & decrypt) + **RFC 3394 AES Key Unwrap** (giải bọc khóa nhóm `GTK`).
//! - **AES-CCMP** (IEEE 802.11-2020 §12.5.3 — mã hóa & giải mã khung 802.11 Data kèm kiểm tra MIC 8 byte).
//! - **EAPOL-Key 4-Way Handshake** (`EtherType = 0x888E`: xử lý Msg 1/4 -> sinh Msg 2/4, xử lý Msg 3/4 -> sinh Msg 4/4).

#![allow(dead_code)]

use crate::log_info;

use super::frame::{
    DOT11_HDR_ADDR3_LEN, DOT11_HDR_ADDR4_LEN, DOT11_HTC_LEN, DOT11_QOS_LEN, ETH_P_PAE, FC_FROM_DS,
    FC_ORDER, FC_PROTECTED, FC_SUBTYPE_MASK, FC_SUBTYPE_SHIFT, FC_TO_DS, FC_TYPE_DATA,
    FC_TYPE_MASK, DATA_SUBTYPE_QOS_BIT,
};

pub const CCMP_HDR_LEN: usize = 8;
pub const CCMP_MIC_LEN: usize = 8;

/// RSN Information Element cố định cho `Association Request` và `EAPOL Msg 2/4`:
/// Version=1, Group=CCMP (`00-0F-AC:04`), Pairwise=1xCCMP (`00-0F-AC:04`), AKM=1xPSK (`00-0F-AC:02`), Caps=0x0000.
pub const WPA2_RSN_IE_CCMP_PSK: [u8; 22] = [
    0x30, 0x14, // Element ID = 48 (RSN), Length = 20
    0x01, 0x00, // Version = 1
    0x00, 0x0F, 0xAC, 0x04, // Group Cipher Suite: AES-CCMP
    0x01, 0x00, 0x00, 0x0F, 0xAC, 0x04, // Pairwise Cipher Suite Count = 1, AES-CCMP
    0x01, 0x00, 0x00, 0x0F, 0xAC, 0x02, // AKM Suite Count = 1, PSK
    0x00, 0x00, // RSN Capabilities = 0
];

// ============================================================================
// 1. SHA-1 (FIPS 180-4) & Streaming HMAC-SHA1 (RFC 2104)
// ============================================================================

#[derive(Clone, Copy)]
pub struct Sha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha1 {
    pub const fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                sha1_compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: &[u8; 64] = data[..64].try_into().unwrap();
            sha1_compress(&mut self.state, block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            sha1_compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        sha1_compress(&mut self.state, &block);

        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn sha1_compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 80];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }

    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];

    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = if i < 20 {
            ((b & c) | ((!b) & d), 0x5A827999)
        } else if i < 40 {
            (b ^ c ^ d, 0x6ED9EBA1)
        } else if i < 60 {
            ((b & c) | (b & d) | (c & d), 0x8F1BBCDC)
        } else {
            (b ^ c ^ d, 0xCA62C1D6)
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

#[derive(Clone, Copy)]
pub struct HmacSha1 {
    inner: Sha1,
    outer_base: Sha1,
}

impl HmacSha1 {
    pub fn new(key: &[u8]) -> Self {
        let mut k_block = [0u8; 64];
        if key.len() > 64 {
            let mut h = Sha1::new();
            h.update(key);
            let digest = h.finalize();
            k_block[..20].copy_from_slice(&digest);
        } else {
            k_block[..key.len()].copy_from_slice(key);
        }

        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5Cu8; 64];
        for i in 0..64 {
            ipad[i] ^= k_block[i];
            opad[i] ^= k_block[i];
        }

        let mut inner = Sha1::new();
        inner.update(&ipad);
        let mut outer_base = Sha1::new();
        outer_base.update(&opad);

        Self { inner, outer_base }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let inner_digest = self.inner.finalize();
        self.outer_base.update(&inner_digest);
        self.outer_base.finalize()
    }
}

pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut mac = HmacSha1::new(key);
    mac.update(data);
    mac.finalize()
}

// ============================================================================
// 2. PBKDF2-HMAC-SHA1 (PMK) & PRF-384 (PTK)
// ============================================================================

/// Dẫn xuất khóa `PMK` 32-byte từ mật khẩu Wi-Fi (`8..=63` ký tự ASCII) và `ssid` (4096 vòng PBKDF2-SHA1).
pub fn pbkdf2_wpa2_pmk(passphrase: &[u8], ssid: &[u8]) -> [u8; 32] {
    let base_hmac = HmacSha1::new(passphrase);
    let mut pmk = [0u8; 32];

    for (block_idx, out_chunk) in [(1u32, 20usize), (2u32, 12usize)] {
        let mut h = base_hmac;
        h.update(ssid);
        h.update(&block_idx.to_be_bytes());
        let mut u = h.finalize();
        let mut acc = u;

        for _ in 1..4096 {
            let mut hn = base_hmac;
            hn.update(&u);
            u = hn.finalize();
            for j in 0..20 {
                acc[j] ^= u[j];
            }
        }

        if block_idx == 1 {
            pmk[0..20].copy_from_slice(&acc[..out_chunk]);
        } else {
            pmk[20..32].copy_from_slice(&acc[..out_chunk]);
        }
    }
    pmk
}

/// Bộ khóa phiên Pairwise Transient Key (48 byte cho WPA2-CCMP).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ptk {
    /// EAPOL-Key Confirmation Key (dùng tính MIC cho Msg 2/3/4).
    pub kck: [u8; 16],
    /// EAPOL-Key Encryption Key (dùng giải bọc khóa nhóm GTK trong Msg 3).
    pub kek: [u8; 16],
    /// Temporal Key (dùng mã hóa/giải mã AES-CCMP cho gói tin dữ liệu 802.11).
    pub tk: [u8; 16],
}

/// Dẫn xuất `PTK` (PRF-384, IEEE 802.11i §8.5.1.2) từ `PMK`, hai địa chỉ MAC (`aa`, `spa`) và hai Nonce (`anonce`, `snonce`).
pub fn derive_wpa2_ptk(
    pmk: &[u8; 32],
    aa: &[u8; 6],
    spa: &[u8; 6],
    anonce: &[u8; 32],
    snonce: &[u8; 32],
) -> Ptk {
    let (mac_min, mac_max) = if aa <= spa { (aa, spa) } else { (spa, aa) };
    let (nonce_min, nonce_max) = if anonce <= snonce {
        (anonce, snonce)
    } else {
        (snonce, anonce)
    };

    let mut prf_out = [0u8; 60]; // 3 * 20 = 60 byte >= 48 byte (384 bit)
    for counter in 0u8..3u8 {
        let mut h = HmacSha1::new(pmk);
        h.update(b"Pairwise key expansion\0");
        h.update(mac_min);
        h.update(mac_max);
        h.update(nonce_min);
        h.update(nonce_max);
        h.update(&[counter]);
        let digest = h.finalize();
        let start = (counter as usize) * 20;
        prf_out[start..start + 20].copy_from_slice(&digest);
    }

    let mut kck = [0u8; 16];
    let mut kek = [0u8; 16];
    let mut tk = [0u8; 16];
    kck.copy_from_slice(&prf_out[0..16]);
    kek.copy_from_slice(&prf_out[16..32]);
    tk.copy_from_slice(&prf_out[32..48]);
    Ptk { kck, kek, tk }
}

// ============================================================================
// 3. AES-128 (FIPS 197) + RFC 3394 AES Key Unwrap
// ============================================================================

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36];

#[inline]
fn xtime(x: u8) -> u8 {
    (x << 1) ^ if (x & 0x80) != 0 { 0x1B } else { 0x00 }
}

#[inline]
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

#[derive(Clone, Copy)]
pub struct Aes128 {
    rk: [[u8; 16]; 11],
}

impl Aes128 {
    pub fn new(key: &[u8; 16]) -> Self {
        let mut w = [0u8; 176];
        w[..16].copy_from_slice(key);

        for i in 4..44 {
            let mut temp = [w[i * 4 - 4], w[i * 4 - 3], w[i * 4 - 2], w[i * 4 - 1]];
            if i % 4 == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[i / 4 - 1],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
            }
            for j in 0..4 {
                w[i * 4 + j] = w[(i - 4) * 4 + j] ^ temp[j];
            }
        }

        let mut rk = [[0u8; 16]; 11];
        for r in 0..11 {
            rk[r].copy_from_slice(&w[r * 16..(r + 1) * 16]);
        }
        Self { rk }
    }

    pub fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut s = *input;
        for i in 0..16 {
            s[i] ^= self.rk[0][i];
        }

        for round in 1..10 {
            for b in &mut s {
                *b = SBOX[*b as usize];
            }
            // ShiftRows
            s.swap(1, 5);
            s.swap(5, 9);
            s.swap(9, 13);
            s.swap(2, 10);
            s.swap(6, 14);
            s.swap(3, 15);
            s.swap(15, 11);
            s.swap(11, 7);

            // MixColumns
            for c in 0..4 {
                let idx = c * 4;
                let (s0, s1, s2, s3) = (s[idx], s[idx + 1], s[idx + 2], s[idx + 3]);
                let t = s0 ^ s1 ^ s2 ^ s3;
                s[idx] ^= t ^ xtime(s0 ^ s1);
                s[idx + 1] ^= t ^ xtime(s1 ^ s2);
                s[idx + 2] ^= t ^ xtime(s2 ^ s3);
                s[idx + 3] ^= t ^ xtime(s3 ^ s0);
            }

            for i in 0..16 {
                s[i] ^= self.rk[round][i];
            }
        }

        for b in &mut s {
            *b = SBOX[*b as usize];
        }
        s.swap(1, 5);
        s.swap(5, 9);
        s.swap(9, 13);
        s.swap(2, 10);
        s.swap(6, 14);
        s.swap(3, 15);
        s.swap(15, 11);
        s.swap(11, 7);

        for i in 0..16 {
            s[i] ^= self.rk[10][i];
        }
        s
    }

    pub fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
        let mut s = *input;
        for i in 0..16 {
            s[i] ^= self.rk[10][i];
        }

        for round in (1..10).rev() {
            // InvShiftRows
            s.swap(1, 13);
            s.swap(13, 9);
            s.swap(9, 5);
            s.swap(2, 10);
            s.swap(6, 14);
            s.swap(3, 7);
            s.swap(7, 11);
            s.swap(11, 15);

            for b in &mut s {
                *b = INV_SBOX[*b as usize];
            }
            for i in 0..16 {
                s[i] ^= self.rk[round][i];
            }

            // InvMixColumns
            for c in 0..4 {
                let idx = c * 4;
                let (s0, s1, s2, s3) = (s[idx], s[idx + 1], s[idx + 2], s[idx + 3]);
                s[idx] = gf_mul(s0, 0x0e) ^ gf_mul(s1, 0x0b) ^ gf_mul(s2, 0x0d) ^ gf_mul(s3, 0x09);
                s[idx + 1] =
                    gf_mul(s0, 0x09) ^ gf_mul(s1, 0x0e) ^ gf_mul(s2, 0x0b) ^ gf_mul(s3, 0x0d);
                s[idx + 2] =
                    gf_mul(s0, 0x0d) ^ gf_mul(s1, 0x09) ^ gf_mul(s2, 0x0e) ^ gf_mul(s3, 0x0b);
                s[idx + 3] =
                    gf_mul(s0, 0x0b) ^ gf_mul(s1, 0x0d) ^ gf_mul(s2, 0x09) ^ gf_mul(s3, 0x0e);
            }
        }

        s.swap(1, 13);
        s.swap(13, 9);
        s.swap(9, 5);
        s.swap(2, 10);
        s.swap(6, 14);
        s.swap(3, 7);
        s.swap(7, 11);
        s.swap(11, 15);

        for b in &mut s {
            *b = INV_SBOX[*b as usize];
        }
        for i in 0..16 {
            s[i] ^= self.rk[0][i];
        }
        s
    }
}

/// Giải bọc dữ liệu khóa bằng RFC 3394 AES-128 Key Unwrap (dùng giải mã RSN Key Data chứa GTK ở Msg 3/4).
pub fn aes_key_unwrap_128(kek: &[u8; 16], wrapped: &[u8], out: &mut [u8]) -> Option<usize> {
    if wrapped.len() < 24 || wrapped.len() % 8 != 0 {
        return None;
    }
    let plain_len = wrapped.len() - 8;
    if out.len() < plain_len {
        return None;
    }

    let n = plain_len / 8;
    let aes = Aes128::new(kek);
    let mut a = [0u8; 8];
    a.copy_from_slice(&wrapped[0..8]);
    out[..plain_len].copy_from_slice(&wrapped[8..]);

    for j in (0..=5usize).rev() {
        for i in (1..=n).rev() {
            let t = ((n * j) + i) as u64;
            let t_bytes = t.to_be_bytes();
            let mut block = [0u8; 16];
            for k in 0..8 {
                block[k] = a[k] ^ t_bytes[k];
            }
            let r_off = (i - 1) * 8;
            block[8..16].copy_from_slice(&out[r_off..r_off + 8]);

            let dec = aes.decrypt_block(&block);
            a.copy_from_slice(&dec[0..8]);
            out[r_off..r_off + 8].copy_from_slice(&dec[8..16]);
        }
    }

    if a != [0xA6; 8] {
        return None;
    }
    Some(plain_len)
}

// ============================================================================
// 4. AES-CCMP (IEEE 802.11-2020 §12.5.3)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CcmpError {
    InvalidHeader,
    BufferTooSmall,
    MicMismatch,
}

fn dot11_data_header_len(dot11: &[u8]) -> Result<(usize, bool, u8), CcmpError> {
    if dot11.len() < DOT11_HDR_ADDR3_LEN {
        return Err(CcmpError::InvalidHeader);
    }
    let fc = u16::from_le_bytes([dot11[0], dot11[1]]);
    if (fc & FC_TYPE_MASK) != FC_TYPE_DATA {
        return Err(CcmpError::InvalidHeader);
    }
    let subtype = ((fc & FC_SUBTYPE_MASK) >> FC_SUBTYPE_SHIFT) as u8;
    let to_ds = (fc & FC_TO_DS) != 0;
    let from_ds = (fc & FC_FROM_DS) != 0;
    let mut hdr_len = if to_ds && from_ds {
        DOT11_HDR_ADDR4_LEN
    } else {
        DOT11_HDR_ADDR3_LEN
    };
    let is_qos = (subtype & DATA_SUBTYPE_QOS_BIT) != 0;
    let mut priority = 0u8;
    if is_qos {
        if dot11.len() < hdr_len + DOT11_QOS_LEN {
            return Err(CcmpError::InvalidHeader);
        }
        priority = dot11[hdr_len] & 0x0F;
        hdr_len += DOT11_QOS_LEN;
        if (fc & FC_ORDER) != 0 {
            hdr_len += DOT11_HTC_LEN;
        }
    }
    if dot11.len() < hdr_len {
        return Err(CcmpError::InvalidHeader);
    }
    Ok((hdr_len, is_qos, priority))
}

fn build_ccmp_nonce_and_aad(
    hdr: &[u8],
    is_qos: bool,
    priority: u8,
    pn: u64,
    aad_out: &mut [u8; 30],
) -> ([u8; 13], usize) {
    let pn_bytes = [
        (pn & 0xFF) as u8,
        ((pn >> 8) & 0xFF) as u8,
        ((pn >> 16) & 0xFF) as u8,
        ((pn >> 24) & 0xFF) as u8,
        ((pn >> 32) & 0xFF) as u8,
        ((pn >> 40) & 0xFF) as u8,
    ];

    let mut nonce = [0u8; 13];
    nonce[0] = priority & 0x0F;
    nonce[1..7].copy_from_slice(&hdr[10..16]); // A2 (Transmitter Address)
    nonce[7] = pn_bytes[5];
    nonce[8] = pn_bytes[4];
    nonce[9] = pn_bytes[3];
    nonce[10] = pn_bytes[2];
    nonce[11] = pn_bytes[1];
    nonce[12] = pn_bytes[0];

    // Masked Frame Control (Protected bit 6 của byte 1 luôn đặt = 1 trong AAD)
    let fc_hi_mask = if is_qos { 0x47 } else { 0xC7 };
    aad_out[0] = hdr[0] & 0x8F;
    aad_out[1] = (hdr[1] & fc_hi_mask) | 0x40;
    aad_out[2..20].copy_from_slice(&hdr[4..22]); // A1, A2, A3
    aad_out[20] = hdr[22] & 0x0F; // Fragment number
    aad_out[21] = 0x00;

    let mut aad_len = 22usize;
    let fc = u16::from_le_bytes([hdr[0], hdr[1]]);
    let has_a4 = (fc & (FC_TO_DS | FC_FROM_DS)) == (FC_TO_DS | FC_FROM_DS);
    let mut qos_off = 24usize;
    if has_a4 {
        aad_out[22..28].copy_from_slice(&hdr[24..30]);
        aad_len = 28;
        qos_off = 30;
    }
    if is_qos {
        aad_out[aad_len] = hdr[qos_off] & 0x8F;
        aad_out[aad_len + 1] = 0x00;
        aad_len += 2;
    }

    (nonce, aad_len)
}

fn ccmp_cbc_mac(aes: &Aes128, nonce: &[u8; 13], aad: &[u8], plain: &[u8]) -> [u8; 8] {
    // Flags = 0x59: Adata=1 (bit 6), M'=(8-2)/2=3 (bits 5:3), L'=2-1=1 (bits 2:0)
    let mut b0 = [0u8; 16];
    b0[0] = 0x59;
    b0[1..14].copy_from_slice(nonce);
    b0[14..16].copy_from_slice(&(plain.len() as u16).to_be_bytes());

    let mut x = aes.encrypt_block(&b0);

    // Khối AAD: 2 byte độ dài BE + AAD, padding 0 tới bội số 16 byte
    let mut aad_blk = [0u8; 32];
    aad_blk[0..2].copy_from_slice(&(aad.len() as u16).to_be_bytes());
    aad_blk[2..2 + aad.len()].copy_from_slice(aad);
    let aad_total = 2 + aad.len();
    let aad_blocks = (aad_total + 15) / 16;
    for bi in 0..aad_blocks {
        for k in 0..16 {
            x[k] ^= aad_blk[bi * 16 + k];
        }
        x = aes.encrypt_block(&x);
    }

    // Các khối Plaintext
    let mut off = 0usize;
    while off < plain.len() {
        let take = (plain.len() - off).min(16);
        for k in 0..take {
            x[k] ^= plain[off + k];
        }
        x = aes.encrypt_block(&x);
        off += take;
    }

    let mut tag = [0u8; 8];
    tag.copy_from_slice(&x[..8]);
    tag
}

fn ccmp_ctr_block(aes: &Aes128, nonce: &[u8; 13], counter: u16) -> [u8; 16] {
    let mut ctr = [0u8; 16];
    ctr[0] = 0x01; // L' = 1
    ctr[1..14].copy_from_slice(nonce);
    ctr[14..16].copy_from_slice(&counter.to_be_bytes());
    aes.encrypt_block(&ctr)
}

/// Mã hóa một khung `IEEE 802.11 Data` chưa bảo vệ (`FC_PROTECTED == 0`) sang khung **WPA2 AES-CCMP**
/// (bật cờ `FC_PROTECTED`, chèn `8-byte CCMP Header` sau MAC header và nối `8-byte MIC` ở cuối).
pub fn ccmp_encrypt_dot11(
    tk: &[u8; 16],
    pn: u64, // 48-bit Packet Number (tăng dần mỗi gói)
    key_id: u8,
    plain_dot11: &[u8],
    out: &mut [u8],
) -> Result<usize, CcmpError> {
    let (hdr_len, is_qos, priority) = dot11_data_header_len(plain_dot11)?;
    let plain_payload = &plain_dot11[hdr_len..];
    let total_len = hdr_len + CCMP_HDR_LEN + plain_payload.len() + CCMP_MIC_LEN;
    if out.len() < total_len {
        return Err(CcmpError::BufferTooSmall);
    }

    let aes = Aes128::new(tk);
    let mut aad = [0u8; 30];
    let (nonce, aad_len) =
        build_ccmp_nonce_and_aad(&plain_dot11[..hdr_len], is_qos, priority, pn, &mut aad);

    let tag = ccmp_cbc_mac(&aes, &nonce, &aad[..aad_len], plain_payload);

    // 1. Sao chép 802.11 MAC header và bật bit FC_PROTECTED
    out[..hdr_len].copy_from_slice(&plain_dot11[..hdr_len]);
    let fc = u16::from_le_bytes([out[0], out[1]]) | FC_PROTECTED;
    out[0..2].copy_from_slice(&fc.to_le_bytes());

    // 2. Ghi 8-byte CCMP Header (ExtIV = bit 5 = 0x20)
    let ccmp_hdr = &mut out[hdr_len..hdr_len + CCMP_HDR_LEN];
    ccmp_hdr[0] = (pn & 0xFF) as u8;
    ccmp_hdr[1] = ((pn >> 8) & 0xFF) as u8;
    ccmp_hdr[2] = 0x00;
    ccmp_hdr[3] = ((key_id & 0x03) << 6) | 0x20;
    ccmp_hdr[4] = ((pn >> 16) & 0xFF) as u8;
    ccmp_hdr[5] = ((pn >> 24) & 0xFF) as u8;
    ccmp_hdr[6] = ((pn >> 32) & 0xFF) as u8;
    ccmp_hdr[7] = ((pn >> 40) & 0xFF) as u8;

    // 3. Mã hóa CTR cho payload (counter = 1..=m)
    let cipher_dst = &mut out[hdr_len + CCMP_HDR_LEN..hdr_len + CCMP_HDR_LEN + plain_payload.len()];
    let mut off = 0usize;
    let mut ctr_idx = 1u16;
    while off < plain_payload.len() {
        let s_blk = ccmp_ctr_block(&aes, &nonce, ctr_idx);
        let take = (plain_payload.len() - off).min(16);
        for k in 0..take {
            cipher_dst[off + k] = plain_payload[off + k] ^ s_blk[k];
        }
        off += take;
        ctr_idx = ctr_idx.wrapping_add(1);
    }

    // 4. Nối 8-byte MIC = T ^ S_0[0..8]
    let s0 = ccmp_ctr_block(&aes, &nonce, 0);
    let mic_dst = &mut out[total_len - CCMP_MIC_LEN..total_len];
    for k in 0..8 {
        mic_dst[k] = tag[k] ^ s0[k];
    }

    Ok(total_len)
}

/// Giải mã và xác minh MIC một khung `IEEE 802.11 Data` có bật cờ `FC_PROTECTED` (WPA2 AES-CCMP).
/// Đầu ra là khung 802.11 Data rõ (đã xóa bit `FC_PROTECTED`, gỡ 8 byte CCMP Header & 8 byte MIC)
/// để truyền thẳng vào `frame::dot11_to_ether`.
pub fn ccmp_decrypt_dot11(
    tk: &[u8; 16],
    protected_dot11: &[u8],
    out: &mut [u8],
) -> Result<(usize, u64), CcmpError> {
    let (hdr_len, is_qos, priority) = dot11_data_header_len(protected_dot11)?;
    let fc = u16::from_le_bytes([protected_dot11[0], protected_dot11[1]]);
    if (fc & FC_PROTECTED) == 0 {
        return Err(CcmpError::InvalidHeader);
    }
    if protected_dot11.len() < hdr_len + CCMP_HDR_LEN + CCMP_MIC_LEN {
        return Err(CcmpError::InvalidHeader);
    }

    let ch = &protected_dot11[hdr_len..hdr_len + CCMP_HDR_LEN];
    if (ch[3] & 0x20) == 0 {
        return Err(CcmpError::InvalidHeader); // ExtIV phải bật trên CCMP
    }
    let pn = (ch[0] as u64)
        | ((ch[1] as u64) << 8)
        | ((ch[4] as u64) << 16)
        | ((ch[5] as u64) << 24)
        | ((ch[6] as u64) << 32)
        | ((ch[7] as u64) << 40);

    let cipher_len = protected_dot11.len() - hdr_len - CCMP_HDR_LEN - CCMP_MIC_LEN;
    let plain_total = hdr_len + cipher_len;
    if out.len() < plain_total {
        return Err(CcmpError::BufferTooSmall);
    }

    let cipher_payload = &protected_dot11[hdr_len + CCMP_HDR_LEN..hdr_len + CCMP_HDR_LEN + cipher_len];
    let rx_mic = &protected_dot11[protected_dot11.len() - CCMP_MIC_LEN..];

    let aes = Aes128::new(tk);
    let mut aad = [0u8; 30];
    let (nonce, aad_len) =
        build_ccmp_nonce_and_aad(&protected_dot11[..hdr_len], is_qos, priority, pn, &mut aad);

    // Giải mã payload vào out[hdr_len..plain_total]
    out[..hdr_len].copy_from_slice(&protected_dot11[..hdr_len]);
    let clear_fc = fc & !FC_PROTECTED;
    out[0..2].copy_from_slice(&clear_fc.to_le_bytes());

    let plain_dst = &mut out[hdr_len..plain_total];
    let mut off = 0usize;
    let mut ctr_idx = 1u16;
    while off < cipher_len {
        let s_blk = ccmp_ctr_block(&aes, &nonce, ctr_idx);
        let take = (cipher_len - off).min(16);
        for k in 0..take {
            plain_dst[off + k] = cipher_payload[off + k] ^ s_blk[k];
        }
        off += take;
        ctr_idx = ctr_idx.wrapping_add(1);
    }

    // Kiểm tra MIC thời gian hằng (constant-time XOR)
    let tag = ccmp_cbc_mac(&aes, &nonce, &aad[..aad_len], plain_dst);
    let s0 = ccmp_ctr_block(&aes, &nonce, 0);
    let mut diff = 0u8;
    for k in 0..8 {
        diff |= (tag[k] ^ s0[k]) ^ rx_mic[k];
    }
    if diff != 0 {
        return Err(CcmpError::MicMismatch);
    }

    Ok((plain_total, pn))
}

// ============================================================================
// 5. EAPOL-Key 4-Way Handshake (WPA2-PSK, EtherType = 0x888E)
// ============================================================================

const EAPOL_TYPE_KEY: u8 = 3;
const EAPOL_KEY_DESC_RSN: u8 = 2; // IEEE 802.11i RSN Key Descriptor

const KEY_INFO_TYPE_MASK: u16 = 0x0007;
const KEY_INFO_HMAC_SHA1_AES: u16 = 0x0002;
const KEY_INFO_PAIRWISE: u16 = 1 << 3;
const KEY_INFO_ACK: u16 = 1 << 7;
const KEY_INFO_MIC: u16 = 1 << 8;
const KEY_INFO_SECURE: u16 = 1 << 9;
const KEY_INFO_ENCRYPTED_DATA: u16 = 1 << 12;

/// Khóa phiên hoàn chỉnh sau khi hoàn tất 4 bước EAPOL Handshake.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Wpa2SessionKeys {
    pub ptk: Ptk,
    pub gtk: [u8; 16],
    pub gtk_key_id: u8,
    pub has_gtk: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EapolStepResult {
    /// Không phải khung EAPOL-Key dành cho bước hiện tại.
    Ignored,
    /// Đã nhận Msg 1/4, ghi xong khung Ethernet trả lời **Msg 2/4** (`reply_eth_len` byte) vào `tx_eth_out`.
    SentMessage2 { reply_eth_len: usize },
    /// Đã nhận & xác thực Msg 3/4, ghi xong khung Ethernet trả lời **Msg 4/4** và hoàn tất cài khóa phiên!
    Completed {
        reply_eth_len: usize,
        keys: Wpa2SessionKeys,
    },
    /// Sai mật khẩu Wi-Fi hoặc MIC của Msg 3/4 không khớp.
    Failed(&'static str),
    /// Đã nhận Group Key Handshake Msg 1/2 (AP đổi khóa nhóm GTK) và dựng xong Msg 2/2.
    GroupKeyUpdated {
        reply_eth_len: usize,
        gtk: [u8; 16],
        gtk_key_id: u8,
        has_gtk: bool,
    },
}

#[derive(Clone, Copy)]
pub struct Wpa2Handshake {
    pmk: [u8; 32],
    sta_mac: [u8; 6],
    ap_bssid: [u8; 6],
    snonce: [u8; 32],
    anonce: [u8; 32],
    ptk: Option<Ptk>,
    last_replay: Option<u64>,
}

impl Wpa2Handshake {
    pub fn new(pmk: [u8; 32], sta_mac: [u8; 6], ap_bssid: [u8; 6], seed_tick: u64) -> Self {
        // Tạo SNonce 32-byte bằng SHA-1/HMAC trộn PMK + MAC + bộ đếm phần cứng để không bao giờ trùng lặp.
        let mut snonce = [0u8; 32];
        let h1 = hmac_sha1(&pmk, &seed_tick.to_le_bytes());
        let h2 = hmac_sha1(&h1, &sta_mac);
        snonce[0..20].copy_from_slice(&h1);
        snonce[20..32].copy_from_slice(&h2[..12]);

        Self {
            pmk,
            sta_mac,
            ap_bssid,
            snonce,
            anonce: [0; 32],
            ptk: None,
            last_replay: None,
        }
    }

    pub const fn snonce(&self) -> &[u8; 32] {
        &self.snonce
    }

    /// Xử lý một khung Ethernet II (`ethertype == 0x888E`) nhận được từ AP và dựng gói trả lời EAPOL vào `tx_eth_out`.
    pub fn process_eapol_ether(
        &mut self,
        rx_eth: &[u8],
        tx_eth_out: &mut [u8],
    ) -> EapolStepResult {
        if rx_eth.len() < 14 + 4 + 95 {
            return EapolStepResult::Ignored;
        }
        let ethertype = u16::from_be_bytes([rx_eth[12], rx_eth[13]]);
        if ethertype != ETH_P_PAE {
            return EapolStepResult::Ignored;
        }

        let eapol = &rx_eth[14..];
        let eapol_pkt_type = eapol[1];
        let eapol_body_len = u16::from_be_bytes([eapol[2], eapol[3]]) as usize;
        if eapol_pkt_type != EAPOL_TYPE_KEY || eapol.len() < 4 + eapol_body_len || eapol_body_len < 95 {
            return EapolStepResult::Ignored;
        }

        let body = &eapol[4..4 + eapol_body_len];
        let desc_type = body[0];
        if desc_type != EAPOL_KEY_DESC_RSN && desc_type != 254 {
            return EapolStepResult::Ignored;
        }

        let key_info = u16::from_be_bytes([body[1], body[2]]);
        if (key_info & KEY_INFO_ACK) == 0 {
            return EapolStepResult::Ignored;
        }
        if (key_info & KEY_INFO_TYPE_MASK) != KEY_INFO_HMAC_SHA1_AES {
            return EapolStepResult::Failed("AP yêu cầu thuật toán EAPOL khác HMAC-SHA1/AES.");
        }

        let replay = u64::from_be_bytes(body[5..13].try_into().unwrap());
        log_info!("[WPA2] EAPOL replay={}", replay);
        if let Some(prev) = self.last_replay {
            if replay <= prev && (key_info & KEY_INFO_MIC) != 0 {
                return EapolStepResult::Ignored;
            }
        }

        let has_mic = (key_info & KEY_INFO_MIC) != 0;

        // --- GROUP KEY HANDSHAKE Msg 1/2: Pairwise=0, Ack=1, MIC=1, Secure=1 ---
        // Nếu không trả lời, AP sẽ Deauth thiết bị sau vài giây.
        if (key_info & KEY_INFO_PAIRWISE) == 0 {
            let Some(ptk) = self.ptk else {
                return EapolStepResult::Ignored;
            };
            if !has_mic || !verify_eapol_mic(&ptk.kck, &eapol[..4 + eapol_body_len]) {
                return EapolStepResult::Ignored;
            }
            self.last_replay = Some(replay);
            let key_data_len = u16::from_be_bytes([body[93], body[94]]) as usize;
            if 95 + key_data_len > body.len() {
                return EapolStepResult::Ignored;
            }
            let key_data = &body[95..95 + key_data_len];
            let mut gtk = [0u8; 16];
            let mut gtk_key_id = 1u8;
            let mut has_gtk = false;
            if (key_info & KEY_INFO_ENCRYPTED_DATA) != 0 && key_data_len >= 24 {
                let mut unwrapped = [0u8; 256];
                if key_data_len <= unwrapped.len() + 8 {
                    if let Some(plain_len) = aes_key_unwrap_128(&ptk.kek, key_data, &mut unwrapped) {
                        if let Some((g, gid)) = extract_gtk_kde(&unwrapped[..plain_len]) {
                            gtk = g;
                            gtk_key_id = gid;
                            has_gtk = true;
                        }
                    }
                }
            }
            let reply_info = KEY_INFO_HMAC_SHA1_AES | KEY_INFO_MIC | KEY_INFO_SECURE;
            let zero_nonce = [0u8; 32];
            let Some(reply_len) = self.build_eapol_reply(
                eapol[0],
                desc_type,
                reply_info,
                replay,
                &zero_nonce,
                &[],
                &ptk.kck,
                tx_eth_out,
            ) else {
                return EapolStepResult::Ignored;
            };
            return EapolStepResult::GroupKeyUpdated {
                reply_eth_len: reply_len,
                gtk,
                gtk_key_id,
                has_gtk,
            };
        }

        if !has_mic {
            // --- MESSAGE 1/4: Pairwise=1, Ack=1, MIC=0 ---
            self.anonce.copy_from_slice(&body[13..45]);
            let ptk = derive_wpa2_ptk(
                &self.pmk,
                &self.ap_bssid,
                &self.sta_mac,
                &self.anonce,
                &self.snonce,
            );
            self.ptk = Some(ptk);
            self.last_replay = Some(replay);
            let ptk = self.ptk.unwrap();
            log_info!(
                "[WPA2] Msg1/4 anonce={:02x}{:02x}{:02x}{:02x} snonce={:02x}{:02x}{:02x}{:02x} kck={:02x}{:02x}{:02x}{:02x}",
                self.anonce[0], self.anonce[1], self.anonce[2], self.anonce[3],
                self.snonce[0], self.snonce[1], self.snonce[2], self.snonce[3],
                ptk.kck[0], ptk.kck[1], ptk.kck[2], ptk.kck[3]
            );

            // Dựng Message 2/4: KeyInfo = Version(2) | Pairwise | MIC
            let reply_info = KEY_INFO_HMAC_SHA1_AES | KEY_INFO_PAIRWISE | KEY_INFO_MIC;
            let Some(reply_len) = self.build_eapol_reply(
                eapol[0],
                desc_type,
                reply_info,
                replay,
                &self.snonce,
                &WPA2_RSN_IE_CCMP_PSK,
                &ptk.kck,
                tx_eth_out,
            ) else {
                return EapolStepResult::Failed("Bộ đệm TX không đủ tạo EAPOL Msg 2/4.");
            };
            EapolStepResult::SentMessage2 {
                reply_eth_len: reply_len,
            }
        } else {
            // --- MESSAGE 3/4: Pairwise=1, Ack=1, MIC=1 ---
            let Some(ptk) = self.ptk else {
                return EapolStepResult::Ignored;
            };

            // 1. Xác minh Key MIC trên toàn bộ khung EAPOL (với 16 byte MIC tại eapol[4+77..4+93] đặt bằng 0).
            if !verify_eapol_mic(&ptk.kck, &eapol[..4 + eapol_body_len]) {
                return EapolStepResult::Failed("Sai mật khẩu Wi-Fi (EAPOL Msg 3 MIC không khớp).");
            }
            self.last_replay = Some(replay);

            // 2. Giải bọc RSN Key Data (nếu Encrypted Key Data bật) để lấy khóa nhóm GTK.
            let key_data_len = u16::from_be_bytes([body[93], body[94]]) as usize;
            log_info!("[WPA2] Msg3/4 key_data_len={}", key_data_len);
            if 95 + key_data_len > body.len() {
                return EapolStepResult::Failed("Khung EAPOL Msg 3/4 bị cắt cụt Key Data.");
            }
            let key_data = &body[95..95 + key_data_len];
            let mut gtk = [0u8; 16];
            let mut gtk_key_id = 1u8;
            let mut has_gtk = false;

            if (key_info & KEY_INFO_ENCRYPTED_DATA) != 0 && key_data_len >= 24 {
                let mut unwrapped = [0u8; 256];
                if key_data_len <= unwrapped.len() + 8 {
                    if let Some(plain_len) =
                        aes_key_unwrap_128(&ptk.kek, key_data, &mut unwrapped)
                    {
                        if let Some((g, gid)) = extract_gtk_kde(&unwrapped[..plain_len]) {
                            gtk = g;
                            gtk_key_id = gid;
                            has_gtk = true;
                        }
                    } else {
                        return EapolStepResult::Failed("Giải mã khóa nhóm GTK (Msg 3/4) thất bại.");
                    }
                }
            }

            // 3. Dựng Message 4/4: KeyInfo = Version(2) | Pairwise | MIC | Secure
            let secure_bit = if (key_info & KEY_INFO_SECURE) != 0 {
                KEY_INFO_SECURE
            } else {
                0
            };
            let reply_info =
                KEY_INFO_HMAC_SHA1_AES | KEY_INFO_PAIRWISE | KEY_INFO_MIC | secure_bit;
            let zero_nonce = [0u8; 32];
            let Some(reply_len) = self.build_eapol_reply(
                eapol[0],
                desc_type,
                reply_info,
                replay,
                &zero_nonce,
                &[],
                &ptk.kck,
                tx_eth_out,
            ) else {
                return EapolStepResult::Failed("Bộ đệm TX không đủ tạo EAPOL Msg 4/4.");
            };

            EapolStepResult::Completed {
                reply_eth_len: reply_len,
                keys: Wpa2SessionKeys {
                    ptk,
                    gtk,
                    gtk_key_id,
                    has_gtk,
                },
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_eapol_reply(
        &self,
        proto_ver: u8,
        desc_type: u8,
        key_info: u16,
        replay_counter: u64,
        nonce: &[u8; 32],
        key_data: &[u8],
        kck: &[u8; 16],
        tx_eth_out: &mut [u8],
    ) -> Option<usize> {
        let eapol_body_len = 95 + key_data.len();
        let total_eth_len = 14 + 4 + eapol_body_len;
        if tx_eth_out.len() < total_eth_len {
            return None;
        }

        for b in &mut tx_eth_out[..total_eth_len] {
            *b = 0;
        }

        // Ethernet II Header: DA = AP BSSID, SA = STA MAC, EtherType = 0x888E
        tx_eth_out[0..6].copy_from_slice(&self.ap_bssid);
        tx_eth_out[6..12].copy_from_slice(&self.sta_mac);
        tx_eth_out[12..14].copy_from_slice(&ETH_P_PAE.to_be_bytes());

        // EAPOL Header (4 byte): dùng version=1 chuẩn STA
        let eapol = &mut tx_eth_out[14..total_eth_len];
        eapol[0] = if proto_ver == 0 { 1 } else { 1 };
        eapol[1] = EAPOL_TYPE_KEY;
        eapol[2..4].copy_from_slice(&(eapol_body_len as u16).to_be_bytes());

        // EAPOL-Key Body (95 byte + key_data)
        let body = &mut eapol[4..];
        body[0] = desc_type;
        body[1..3].copy_from_slice(&key_info.to_be_bytes());
        body[3..5].copy_from_slice(&0u16.to_be_bytes()); // Key Length = 0 trên Msg 2 & Msg 4
        body[5..13].copy_from_slice(&replay_counter.to_be_bytes());
        body[13..45].copy_from_slice(nonce);
        // Key IV [45..61], Key RSC [61..69], Key ID [69..77], Key MIC [77..93] đang là 0
        body[93..95].copy_from_slice(&(key_data.len() as u16).to_be_bytes());
        if !key_data.is_empty() {
            body[95..95 + key_data.len()].copy_from_slice(key_data);
        }

        let mic = hmac_sha1(kck, eapol);
        eapol[4 + 77..4 + 93].copy_from_slice(&mic[..16]);

        Some(total_eth_len)
    }
}

fn verify_eapol_mic(kck: &[u8; 16], eapol_pkt: &[u8]) -> bool {
    if eapol_pkt.len() < 4 + 95 {
        return false;
    }
    let mic_off = 4 + 77;
    let mut mac = HmacSha1::new(kck);
    mac.update(&eapol_pkt[..mic_off]);
    mac.update(&[0u8; 16]);
    mac.update(&eapol_pkt[mic_off + 16..]);
    let calc = mac.finalize();

    let mut diff = 0u8;
    for i in 0..16 {
        diff |= calc[i] ^ eapol_pkt[mic_off + i];
    }
    diff == 0
}

/// Tìm GTK KDE (`DD <len> 00 0F AC 01 <flags> 00 <GTK...>`) bên trong RSN Key Data đã giải bọc.
fn extract_gtk_kde(mut data: &[u8]) -> Option<([u8; 16], u8)> {
    while data.len() >= 2 {
        let id = data[0];
        if id == 0xDD && data.len() == 1 {
            break;
        }
        let len = data[1] as usize;
        if 2 + len > data.len() {
            break;
        }
        let body = &data[2..2 + len];
        // OUI 00-0F-AC, Data Type = 0x01 (GTK KDE), theo sau bởi [KeyID(bits 1:0) | Tx, 0x00, GTK...]
        if id == 0xDD && body.len() >= 6 + 16 && body[0..4] == [0x00, 0x0F, 0xAC, 0x01] {
            let key_id = body[4] & 0x03;
            let mut gtk = [0u8; 16];
            gtk.copy_from_slice(&body[6..22]);
            return Some((gtk, key_id));
        }
        data = &data[2 + len..];
    }
    None
}

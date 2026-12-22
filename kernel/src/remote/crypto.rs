//! # remote_crypto
//!
//! SHA-256 (FIPS 180-4) + ChaCha20-Poly1305 (RFC 8439) thuần `no_std`,
//! không alloc, an toàn stack 16 KiB. Dùng cho signaling channel của
//! Easy Remote Desktop, khớp 100% với `core/crypto.py` của server Python.

#![allow(dead_code)]

// ============================================================================
// SHA-256 (FIPS 180-4)
// ============================================================================

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5,
    0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
    0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
    0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5,
    0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_transform(state: &mut [u32; 8], block: &[u8; 64]) {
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
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K256[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// SHA-256 digest (FIPS 180-4). Trả về mảng 32 byte.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let len = data.len();
    let mut pos = 0;
    while pos + 64 <= len {
        let mut block = [0u8; 64];
        block.copy_from_slice(&data[pos..pos + 64]);
        sha256_transform(&mut state, &block);
        pos += 64;
    }

    let mut buf = [0u8; 64];
    let remaining = len - pos;
    buf[..remaining].copy_from_slice(&data[pos..]);
    buf[remaining] = 0x80;

    if remaining + 1 > 56 {
        sha256_transform(&mut state, &buf);
        buf = [0u8; 64];
    }

    let bit_len = (len as u64).wrapping_mul(8);
    buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_transform(&mut state, &buf);

    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&state[i].to_be_bytes());
    }
    out
}

/// Derive 32-byte key from password (SHA-256 of password bytes).
pub fn derive_key(password: &str) -> [u8; 32] {
    sha256(password.as_bytes())
}

// ============================================================================
// ChaCha20 (RFC 8439, IETF 96-bit nonce)
// ============================================================================

const CHACHA_CONST: [u32; 4] = [
    0x61707865, // "expa"
    0x3320646e, // "nd 3"
    0x79622d32, // "2-byte"
    0x6b206574, // "k"
];

fn chacha20_quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

/// ChaCha20 block: 64 byte keystream vào `out`.
fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12], out: &mut [u8; 64]) {
    let mut st = [0u32; 16];
    st[0] = CHACHA_CONST[0];
    st[1] = CHACHA_CONST[1];
    st[2] = CHACHA_CONST[2];
    st[3] = CHACHA_CONST[3];

    for i in 0..8 {
        st[4 + i] = u32::from_le_bytes([
            key[i * 4],
            key[i * 4 + 1],
            key[i * 4 + 2],
            key[i * 4 + 3],
        ]);
    }

    st[12] = counter;

    for i in 0..3 {
        st[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }

    let mut x = st;

    for _ in 0..10 {
        chacha20_quarter_round(&mut x, 0, 4, 8, 12);
        chacha20_quarter_round(&mut x, 1, 5, 9, 13);
        chacha20_quarter_round(&mut x, 2, 6, 10, 14);
        chacha20_quarter_round(&mut x, 3, 7, 11, 15);
        chacha20_quarter_round(&mut x, 0, 5, 10, 15);
        chacha20_quarter_round(&mut x, 1, 6, 11, 12);
        chacha20_quarter_round(&mut x, 2, 7, 8, 13);
        chacha20_quarter_round(&mut x, 3, 4, 9, 14);
    }

    for i in 0..16 {
        x[i] = x[i].wrapping_add(st[i]);
    }

    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&x[i].to_le_bytes());
    }
}

/// ChaCha20-XOR: XOR keystream vào `data` in-place.
fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], data: &mut [u8]) {
    let mut off = 0;
    while off < data.len() {
        let mut block = [0u8; 64];
        chacha20_block(key, counter, nonce, &mut block);
        let n = (data.len() - off).min(64);
        for i in 0..n {
            data[off + i] ^= block[i];
        }
        off += n;
        counter = counter.wrapping_add(1);
    }
}

// ============================================================================
// Poly1305 (RFC 8439 Section 2.5 — Donna 5-limb 26-bit)
// ============================================================================

fn poly1305(key: &[u8; 32], msg: &[u8], out: &mut [u8; 16]) {
    let t0 = u32::from_le_bytes([key[0], key[1], key[2], key[3]]) & 0x0fff_ffff;
    let t1 = u32::from_le_bytes([key[4], key[5], key[6], key[7]]) & 0x0fff_fffc;
    let t2 = u32::from_le_bytes([key[8], key[9], key[10], key[11]]) & 0x0fff_fffc;
    let t3 = u32::from_le_bytes([key[12], key[13], key[14], key[15]]) & 0x0fff_fffc;

    let r0 = (t0 & 0x03ff_ffff) as u64;
    let r1 = (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff) as u64;
    let r2 = (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff) as u64;
    let r3 = (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff) as u64;
    let r4 = (t3 >> 8) as u64;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u64, 0u64, 0u64, 0u64, 0u64);

    for chunk in msg.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        let hibit: u64 = if chunk.len() == 16 {
            1 << 24
        } else {
            block[chunk.len()] = 1;
            0
        };

        let m0 = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        let m1 = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
        let m2 = u32::from_le_bytes([block[8], block[9], block[10], block[11]]);
        let m3 = u32::from_le_bytes([block[12], block[13], block[14], block[15]]);

        h0 += (m0 & 0x03ff_ffff) as u64;
        h1 += (((m0 >> 26) | (m1 << 6)) & 0x03ff_ffff) as u64;
        h2 += (((m1 >> 20) | (m2 << 12)) & 0x03ff_ffff) as u64;
        h3 += (((m2 >> 14) | (m3 << 18)) & 0x03ff_ffff) as u64;
        h4 += ((m3 >> 8) as u64) | hibit;

        let d0 = (h0 as u128) * (r0 as u128)
            + (h1 as u128) * (s4 as u128)
            + (h2 as u128) * (s3 as u128)
            + (h3 as u128) * (s2 as u128)
            + (h4 as u128) * (s1 as u128);
        let d1 = (h0 as u128) * (r1 as u128)
            + (h1 as u128) * (r0 as u128)
            + (h2 as u128) * (s4 as u128)
            + (h3 as u128) * (s3 as u128)
            + (h4 as u128) * (s2 as u128);
        let d2 = (h0 as u128) * (r2 as u128)
            + (h1 as u128) * (r1 as u128)
            + (h2 as u128) * (r0 as u128)
            + (h3 as u128) * (s4 as u128)
            + (h4 as u128) * (s3 as u128);
        let d3 = (h0 as u128) * (r3 as u128)
            + (h1 as u128) * (r2 as u128)
            + (h2 as u128) * (r1 as u128)
            + (h3 as u128) * (r0 as u128)
            + (h4 as u128) * (s4 as u128);
        let d4 = (h0 as u128) * (r4 as u128)
            + (h1 as u128) * (r3 as u128)
            + (h2 as u128) * (r2 as u128)
            + (h3 as u128) * (r1 as u128)
            + (h4 as u128) * (r0 as u128);

        let mut c = (d0 >> 26) as u64;
        h0 = (d0 & 0x03ff_ffff) as u64;
        let d1 = d1 + c as u128;
        c = (d1 >> 26) as u64;
        h1 = (d1 & 0x03ff_ffff) as u64;
        let d2 = d2 + c as u128;
        c = (d2 >> 26) as u64;
        h2 = (d2 & 0x03ff_ffff) as u64;
        let d3 = d3 + c as u128;
        c = (d3 >> 26) as u64;
        h3 = (d3 & 0x03ff_ffff) as u64;
        let d4 = d4 + c as u128;
        c = (d4 >> 26) as u64;
        h4 = (d4 & 0x03ff_ffff) as u64;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    }

    let mut c = h1 >> 26;
    h1 &= 0x03ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x03ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x03ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x03ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x03ff_ffff;
    h1 += c;

    let mut g0 = h0.wrapping_add(5);
    c = g0 >> 26;
    g0 &= 0x03ff_ffff;
    let mut g1 = h1.wrapping_add(c);
    c = g1 >> 26;
    g1 &= 0x03ff_ffff;
    let mut g2 = h2.wrapping_add(c);
    c = g2 >> 26;
    g2 &= 0x03ff_ffff;
    let mut g3 = h3.wrapping_add(c);
    c = g3 >> 26;
    g3 &= 0x03ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

    let mask = (g4 >> 63).wrapping_sub(1);
    h0 = (h0 & !mask) | (g0 & mask);
    h1 = (h1 & !mask) | (g1 & mask);
    h2 = (h2 & !mask) | (g2 & mask);
    h3 = (h3 & !mask) | (g3 & mask);
    h4 = (h4 & !mask) | (g4 & mask);

    let h_u128: u128 = (h0 as u128)
        | ((h1 as u128) << 26)
        | ((h2 as u128) << 52)
        | ((h3 as u128) << 78)
        | ((h4 as u128) << 104);
    let s_u128 = u128::from_le_bytes([
        key[16], key[17], key[18], key[19],
        key[20], key[21], key[22], key[23],
        key[24], key[25], key[26], key[27],
        key[28], key[29], key[30], key[31],
    ]);
    out.copy_from_slice(&h_u128.wrapping_add(s_u128).to_le_bytes());
}

// ============================================================================
// ChaCha20-Poly1305 AEAD (RFC 8439 Section 2.8)
// ============================================================================

/// Buffer tĩnh cho Poly1305 message construction, hỗ trợ payload lớn (~192 KiB)
/// mà không cấp phát trên stack.
static mut POLY_MSG_BUF: [u8; crate::remote::jpeg::JPEG_OUT_MAX + 256] = [0; crate::remote::jpeg::JPEG_OUT_MAX + 256];

fn aead_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plain: &[u8],
    ct_out: &mut [u8],
    tag_out: &mut [u8; 16],
) -> Option<usize> {
    if ct_out.len() < plain.len() {
        return None;
    }

    let mut poly_block = [0u8; 64];
    chacha20_block(key, 0, nonce, &mut poly_block);
    let mut poly_key = [0u8; 32];
    poly_key.copy_from_slice(&poly_block[..32]);

    ct_out[..plain.len()].copy_from_slice(plain);
    chacha20_xor(key, 1, nonce, &mut ct_out[..plain.len()]);

    let ct_len = plain.len();
    let aad_pad = (16 - aad.len() % 16) % 16;
    let ct_pad = (16 - ct_len % 16) % 16;
    let poly_msg_len = aad.len() + aad_pad + ct_len + ct_pad + 8 + 8;
    let poly_msg = unsafe { &mut *core::ptr::addr_of_mut!(POLY_MSG_BUF) };
    if poly_msg_len > poly_msg.len() {
        return None;
    }
    let mut ppos = 0;
    poly_msg[ppos..ppos + aad.len()].copy_from_slice(aad);
    ppos += aad.len();
    poly_msg[ppos..ppos + aad_pad].fill(0);
    ppos += aad_pad;
    poly_msg[ppos..ppos + ct_len].copy_from_slice(&ct_out[..ct_len]);
    ppos += ct_len;
    poly_msg[ppos..ppos + ct_pad].fill(0);
    ppos += ct_pad;
    poly_msg[ppos..ppos + 8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    ppos += 8;
    poly_msg[ppos..ppos + 8].copy_from_slice(&(ct_len as u64).to_le_bytes());
    ppos += 8;

    poly1305(&poly_key, &poly_msg[..ppos], tag_out);
    Some(ct_len)
}

fn aead_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ct: &[u8],
    tag: &[u8; 16],
    out: &mut [u8],
) -> Option<usize> {
    if out.len() < ct.len() {
        return None;
    }

    let mut poly_block = [0u8; 64];
    chacha20_block(key, 0, nonce, &mut poly_block);
    let mut poly_key = [0u8; 32];
    poly_key.copy_from_slice(&poly_block[..32]);

    let ct_len = ct.len();
    let aad_pad = (16 - aad.len() % 16) % 16;
    let ct_pad = (16 - ct_len % 16) % 16;
    let poly_msg_len = aad.len() + aad_pad + ct_len + ct_pad + 8 + 8;
    let poly_msg = unsafe { &mut *core::ptr::addr_of_mut!(POLY_MSG_BUF) };
    if poly_msg_len > poly_msg.len() {
        return None;
    }
    let mut ppos = 0;
    poly_msg[ppos..ppos + aad.len()].copy_from_slice(aad);
    ppos += aad.len();
    poly_msg[ppos..ppos + aad_pad].fill(0);
    ppos += aad_pad;
    poly_msg[ppos..ppos + ct_len].copy_from_slice(ct);
    ppos += ct_len;
    poly_msg[ppos..ppos + ct_pad].fill(0);
    ppos += ct_pad;
    poly_msg[ppos..ppos + 8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
    ppos += 8;
    poly_msg[ppos..ppos + 8].copy_from_slice(&(ct_len as u64).to_le_bytes());
    ppos += 8;

    let mut expected_tag = [0u8; 16];
    poly1305(&poly_key, &poly_msg[..ppos], &mut expected_tag);

    let mut diff: u8 = 0;
    for i in 0..16 {
        diff |= tag[i] ^ expected_tag[i];
    }
    if diff != 0 {
        for b in out.iter_mut().take(ct_len) {
            *b = 0;
        }
        return None;
    }

    out[..ct_len].copy_from_slice(ct);
    chacha20_xor(key, 1, nonce, &mut out[..ct_len]);
    Some(ct_len)
}

/// Mã hóa payload khớp `core/crypto.py`:
/// `[nonce:12 (counter BE u64 || 0u32)][ciphertext][tag:16]`.
#[inline(never)]
pub fn encrypt_payload(plain: &[u8], key: &[u8; 32], counter: u64, out: &mut [u8]) -> Option<usize> {
    let needed = 12 + plain.len() + 16;
    if out.len() < needed {
        return None;
    }

    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&counter.to_be_bytes());

    let mut tag = [0u8; 16];
    let ct_len = aead_seal(key, &nonce, &[], plain, &mut out[12..12 + plain.len()], &mut tag)?;

    out[..12].copy_from_slice(&nonce);
    out[12 + ct_len..12 + ct_len + 16].copy_from_slice(&tag);
    Some(plain.len() + 28)
}

/// Giải mã payload khớp `core/crypto.py`:
/// `[nonce:12][ciphertext][tag:16]`.
#[inline(never)]
pub fn decrypt_payload(encrypted: &[u8], key: &[u8; 32], out: &mut [u8]) -> Option<usize> {
    if encrypted.len() < 28 {
        return None;
    }
    let ct_len = encrypted.len() - 28;
    if out.len() < ct_len {
        return None;
    }

    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&encrypted[..12]);
    let ct = &encrypted[12..12 + ct_len];
    let mut tag_arr = [0u8; 16];
    tag_arr.copy_from_slice(&encrypted[12 + ct_len..]);

    aead_open(key, &nonce_arr, &[], ct, &tag_arr, &mut out[..ct_len])
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_empty() {
        let h = sha256(b"");
        let expected: [u8; 32] = [
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14,
            0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
            0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c,
            0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
        ];
        assert_eq!(h, expected);
    }

    #[test]
    fn sha256_abc() {
        let h = sha256(b"abc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea,
            0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
            0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c,
            0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(h, expected);
    }

    #[test]
    fn chacha20_block_all_zero() {
        let key: [u8; 32] = [0; 32];
        let nonce: [u8; 12] = [0; 12];
        let mut out = [0u8; 64];
        chacha20_block(&key, 0, &nonce, &mut out);
        let expected: [u8; 64] = [
            0x76, 0xb8, 0xe0, 0xad, 0xa0, 0xf1, 0x3d, 0x90,
            0x40, 0x5d, 0x6a, 0xe5, 0x53, 0x86, 0xbd, 0x28,
            0xbd, 0xd2, 0x19, 0xb8, 0xa0, 0x8d, 0xed, 0x1a,
            0xa8, 0x36, 0xef, 0xcc, 0x8b, 0x77, 0x0d, 0xc7,
            0xda, 0x41, 0x59, 0x7c, 0x51, 0x57, 0x48, 0x8d,
            0x77, 0x24, 0xe0, 0x3f, 0xb8, 0xd8, 0x4a, 0x37,
            0x6a, 0x43, 0xb8, 0xf4, 0x15, 0x18, 0xa1, 0x1c,
            0xc3, 0x87, 0xb6, 0x69, 0xb2, 0xee, 0x65, 0x86,
        ];
        assert_eq!(out, expected);
    }

    #[test]
    fn chacha20_poly1305_rfc8439() {
        let key: [u8; 32] = [
            0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
            0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8d, 0x8e, 0x8f,
            0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
            0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f,
        ];
        let nonce: [u8; 12] = [
            0x07, 0x00, 0x00, 0x00, 0x40, 0x41, 0x42, 0x43,
            0x44, 0x45, 0x46, 0x47,
        ];
        let aad: &[u8] = &[
            0x50, 0x51, 0x52, 0x53, 0xc0, 0xc1, 0xc2, 0xc3,
            0xc4, 0xc5, 0xc6, 0xc7,
        ];
        let plaintext: &[u8] =
            b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
        let expected_tag: [u8; 16] = [
            0x1a, 0xe1, 0x0b, 0x59, 0x4f, 0x09, 0xe2, 0x6a,
            0x7e, 0x90, 0x2e, 0xcb, 0xd0, 0x60, 0x06, 0x91,
        ];

        let mut ct_out = [0u8; 256];
        let mut tag_out = [0u8; 16];
        let ct_len = aead_seal(&key, &nonce, aad, plaintext, &mut ct_out, &mut tag_out).unwrap();
        assert_eq!(ct_len, plaintext.len());
        assert_eq!(&tag_out, &expected_tag, "tag mismatch");

        let mut dec_out = [0u8; 256];
        let dec_len = aead_open(&key, &nonce, aad, &ct_out[..ct_len], &tag_out, &mut dec_out).unwrap();
        assert_eq!(dec_len, plaintext.len());
        assert_eq!(&dec_out[..plaintext.len()], plaintext);
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let key = derive_key("q3tu0y7j");
        let payload = b"{\"action\":\"ping\"}";
        let mut out = [0u8; 256];
        let total = encrypt_payload(payload, &key, 1, &mut out).unwrap();
        assert_eq!(total, payload.len() + 28);

        // Vector khớp 100% Python cryptography (`core/crypto.py`)
        let expected_frame: [u8; 45] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x58, 0xff, 0xbb, 0x1f, 0x86, 0xbd, 0x04, 0x07, 0x66, 0xed, 0xd0, 0xcd,
            0x45, 0x2c, 0x75, 0x6e, 0xf3,
            0x74, 0xcc, 0xfd, 0xbd, 0xfc, 0x14, 0x56, 0xfa, 0xa2, 0x04, 0xe4, 0x8d,
            0x7a, 0xfc, 0x21, 0xe0,
        ];
        assert_eq!(&out[..total], &expected_frame);

        let mut dec_out = [0u8; 256];
        let dec_len = decrypt_payload(&out[..total], &key, &mut dec_out).unwrap();
        assert_eq!(dec_len, payload.len());
        assert_eq!(&dec_out[..payload.len()], payload);
    }

    #[test]
    fn detect_ciphertext_tamper() {
        let key = derive_key("q3tu0y7j");
        let payload = b"{\"action\":\"ping\"}";
        let mut out = [0u8; 256];
        let total = encrypt_payload(payload, &key, 1, &mut out).unwrap();

        let mut tampered = out;
        tampered[12] ^= 0x01;

        let mut dec_out = [0u8; 256];
        assert_eq!(decrypt_payload(&tampered[..total], &key, &mut dec_out), None);
    }

    #[test]
    fn detect_tag_tamper() {
        let key = derive_key("q3tu0y7j");
        let payload = b"{\"action\":\"ping\"}";
        let mut out = [0u8; 256];
        let total = encrypt_payload(payload, &key, 1, &mut out).unwrap();

        let mut tampered = out;
        tampered[total - 1] ^= 0x01;

        let mut dec_out = [0u8; 256];
        assert_eq!(decrypt_payload(&tampered[..total], &key, &mut dec_out), None);
    }

    #[test]
    fn encrypt_payload_out_too_small() {
        let key = derive_key("q3tu0y7j");
        let payload = b"{\"action\":\"ping\"}";
        let mut out = [0u8; 10];
        assert_eq!(encrypt_payload(payload, &key, 1, &mut out), None);
    }

    #[test]
    fn derive_key_matches_sha256() {
        let pw = "q3tu0y7j";
        assert_eq!(derive_key(pw), sha256(pw.as_bytes()));
    }
}
//! Module mã hóa Baseline JPEG (SOF0, YCbCr 4:4:4, MCU 8x8, Quality ~85) cho truyền khung hình
//! từ Easy OS lên Windows Viewer qua kênh TCP Relay.
//!
//! `#![no_std]`, không alloc/heap, an toàn stack 16 KiB. Tất cả buffer lớn nằm trong
//! `static Mutex`. Không giữ spin::Mutex khi gọi `tcp_send` hay ghi `SystemLog`.

#![allow(dead_code)]

use spin::Mutex;

// ============================================================================
// JPEG Markers
// ============================================================================

const MARKER_SOI: u8 = 0xD8;
const MARKER_SOF0: u8 = 0xC0;
const MARKER_DHT: u8 = 0xC4;
const MARKER_DQT: u8 = 0xDB;
const MARKER_SOS: u8 = 0xDA;
const MARKER_EOI: u8 = 0xD9;

const MARKER_PREFIX: u8 = 0xFF;

/// Số byte tối đa tiêu thụ trên output buffer cho khung hình độ phân giải gốc (downscale=1).
/// Caller phải cấp `out` ít nhất lớn bằng này (dùng trong `static` của caller).
pub const JPEG_OUT_MAX: usize = 512 * 1024; // 512 KiB, đủ cho ảnh Full HD scale=1 sắc nét (Quality ~85)

// ============================================================================
// Quantization Tables (IJG Quality 85, scale 30% từ chuẩn Annex K)
// Giữ nét chữ bitmap 1px sắc rõ, triệt tiêu quầng nhiễu (ringing/mosquito noise).
// ============================================================================

const QTABLE_LUMA: [u16; 64] = [
    5,  3,  3,  5,  7, 12, 15, 18,
    4,  4,  4,  6,  8, 17, 18, 17,
    4,  4,  5,  7, 12, 17, 21, 17,
    4,  5,  7,  9, 15, 26, 24, 19,
    5,  7, 11, 17, 20, 33, 31, 23,
    7, 11, 17, 19, 24, 31, 34, 28,
   15, 19, 23, 26, 31, 36, 36, 30,
   22, 28, 29, 29, 34, 30, 31, 30,
];

// Bảng lượng tử hóa cho chế độ "speed" (Quality ~60–65).
// Các hệ số lớn hơn bảng Quality ~85 -> nén nhẹ hơn ~40–50%, file JPEG nhỏ hơn,
// chi phí độ sắc nét giảm một chút. Dùng khi Viewer chọn chế độ "speed".
const QTABLE_LUMA_SPEED: [u16; 64] = [
    8,  6,  6,  8, 11, 20, 24, 29,
    7,  7,  7, 10, 13, 27, 29, 27,
    7,  7,  8, 11, 19, 27, 34, 27,
    7,  8, 11, 14, 24, 42, 38, 30,
    8, 11, 18, 27, 32, 53, 50, 37,
    11, 18, 27, 30, 38, 50, 54, 45,
    24, 30, 37, 42, 50, 58, 58, 48,
    35, 45, 46, 46, 54, 48, 50, 48,
];

const QTABLE_CHROMA_SPEED: [u16; 64] = [
    8,  8, 11, 22, 48, 48, 48, 48,
    8, 10, 13, 32, 48, 48, 48, 48,
    11, 13, 27, 48, 48, 48, 48, 48,
    22, 32, 48, 48, 48, 48, 48, 48,
    48, 48, 48, 48, 48, 48, 48, 48,
    48, 48, 48, 48, 48, 48, 48, 48,
    48, 48, 48, 48, 48, 48, 48, 48,
    48, 48, 48, 48, 48, 48, 48, 48,
];

const QTABLE_CHROMA: [u16; 64] = [
    5,  5,  7, 14, 30, 30, 30, 30,
    5,  6,  8, 20, 30, 30, 30, 30,
    7,  8, 17, 30, 30, 30, 30, 30,
   14, 20, 30, 30, 30, 30, 30, 30,
   30, 30, 30, 30, 30, 30, 30, 30,
   30, 30, 30, 30, 30, 30, 30, 30,
   30, 30, 30, 30, 30, 30, 30, 30,
   30, 30, 30, 30, 30, 30, 30, 30,
];

// ============================================================================
// Zigzag order (8x8)
// ============================================================================

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10,
    17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

// ============================================================================
// Fixed-point cosine table for DCT (Q14)
// COSINE[u][x] = round(cos((2x+1)*u*pi/16) * 16384)
// ============================================================================

const COSINE: [[i32; 8]; 8] = [
    [16384, 16384, 16384, 16384, 16384, 16384, 16384, 16384],
    [16069, 13622, 9102, 3196, -3196, -9102, -13622, -16069],
    [15137, 6269, -6269, -15137, -15137, -6269, 6269, 15137],
    [13622, -3196, -16069, -9102, 9102, 16069, 3196, -13622],
    [11585, -11585, -11585, 11585, 11585, -11585, -11585, 11585],
    [9102, -16069, 3196, 13622, -13622, -3196, 16069, -9102],
    [6269, -15137, 15137, -6269, -6269, 15137, -15137, 6269],
    [3196, -9102, 13622, -16069, 16069, -13622, 9102, -3196],
];

const C_FIXED: [i32; 8] = [11585, 16384, 16384, 16384, 16384, 16384, 16384, 16384];

// ============================================================================
// Standard Huffman tables (Annex K)
// ============================================================================

const LUM_DC_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const LUM_DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const LUM_AC_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const LUM_AC_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const CHR_DC_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const CHR_DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const CHR_AC_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const CHR_AC_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

// ============================================================================
// Huffman table descriptor (dùng để encode)
// ============================================================================

struct HuffmanCodes {
    /// Kích thước mã (bit) cho mỗi symbol (0..255)
    size: [u8; 256],
    /// Mã Huffman cho mỗi symbol (0..255)
    code: [u32; 256],
}

fn build_huffman(bits: &[u8], vals: &[u8]) -> HuffmanCodes {
    let mut size = [0u8; 256];
    let mut code = [0u32; 256];

    // huff_size / huff_code mảng trung gian (index k)
    let mut huff_size = [0u8; 257];
    let mut huff_code = [0u32; 257];

    let mut k = 0usize;
    let mut code_val = 0u32;
    let mut si = 1usize;
    while si <= 16 {
        let count = bits[si - 1] as usize;
        let mut j = 0usize;
        while j < count {
            huff_size[k] = si as u8;
            huff_code[k] = code_val;
            code_val += 1;
            k += 1;
            j += 1;
        }
        code_val <<= 1;
        si += 1;
    }
    huff_size[k] = 0; // terminator

    // Map symbols -> codes
    k = 0;
    let mut i = 0usize;
    while huff_size[i] != 0 {
        size[vals[k] as usize] = huff_size[i];
        code[vals[k] as usize] = huff_code[i];
        i += 1;
        k += 1;
    }

    HuffmanCodes { size, code }
}

// ============================================================================
// Static working buffers (tránh cấp phát stack >16 KiB)
// ============================================================================

struct JpegWork {
    // YCbCr planar buffers cho một MCU 8x8 (4:4:4 không giảm mẫu màu, giữ nét chữ màu)
    y_buf: [[i16; 8]; 8],
    cb_buf: [[i16; 8]; 8],
    cr_buf: [[i16; 8]; 8],
    // DCT workspace (một block 8x8 mỗi lần)
    dct_block: [[i32; 8]; 8],
    zigzag: [i32; 64],
    // Previous DC coefficients (differential encoding, 3 components)
    prev_dc: [i32; 3],
    // Output position (byte offset trong `out` do caller cấp)
    out_pos: usize,
    // Huffman tables (xây dựng một lần)
    huff_lum_dc: HuffmanCodes,
    huff_lum_ac: HuffmanCodes,
    huff_chr_dc: HuffmanCodes,
    huff_chr_ac: HuffmanCodes,
}

static JPEG_WORK: Mutex<JpegWork> = Mutex::new(JpegWork {
    y_buf: [[0; 8]; 8],
    cb_buf: [[0; 8]; 8],
    cr_buf: [[0; 8]; 8],
    dct_block: [[0; 8]; 8],
    zigzag: [0; 64],
    prev_dc: [0; 3],
    out_pos: 0,
    huff_lum_dc: HuffmanCodes { size: [0; 256], code: [0; 256] },
    huff_lum_ac: HuffmanCodes { size: [0; 256], code: [0; 256] },
    huff_chr_dc: HuffmanCodes { size: [0; 256], code: [0; 256] },
    huff_chr_ac: HuffmanCodes { size: [0; 256], code: [0; 256] },
});

// ============================================================================
// Bit writer (viết bit ra output buffer, tự stuff 0xFF -> 0xFF 0x00)
// ============================================================================

struct BitWriter<'a> {
    out: &'a mut [u8],
    pos: usize,
    acc: u32,
    nbits: u32,
    /// true nếu đã từng tràn `out` (lỗi, phải trả về None ở caller).
    overflow: bool,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        BitWriter { out, pos: 0, acc: 0, nbits: 0, overflow: false }
    }

    /// Ghi `n` bit thấp của `value` vào bit stream.
    fn write_bits(&mut self, value: u32, n: u32) -> bool {
        if n == 0 {
            return true;
        }
        self.acc = (self.acc << n) | (value & ((1u32 << n) - 1));
        self.nbits += n;
        while self.nbits >= 8 {
            self.nbits -= 8;
            let byte = ((self.acc >> self.nbits) & 0xFF) as u8;
            if !self.write_entropy_byte(byte) {
                return false;
            }
        }
        true
    }

    /// Ghi một byte thô (dùng cho marker/header, KHÔNG stuff 0xFF).
    fn write_byte(&mut self, b: u8) -> bool {
        if self.pos >= self.out.len() {
            self.overflow = true;
            return false;
        }
        self.out[self.pos] = b;
        self.pos += 1;
        true
    }

    /// Ghi một byte entropy (stuff 0xFF -> 0xFF 0x00 theo chuẩn JPEG).
    fn write_entropy_byte(&mut self, b: u8) -> bool {
        if self.pos >= self.out.len() {
            self.overflow = true;
            return false;
        }
        self.out[self.pos] = b;
        self.pos += 1;
        if b == MARKER_PREFIX {
            // Stuff 0x00 sau 0xFF trong entropy-coded segment.
            if self.pos >= self.out.len() {
                self.overflow = true;
                return false;
            }
            self.out[self.pos] = 0x00;
            self.pos += 1;
        }
        true
    }

    /// Đẩy bit còn lại ra, padding bit 1 vào cuối theo chuẩn JPEG.
    fn flush(&mut self) -> bool {
        if self.nbits > 0 {
            let pad = 8 - self.nbits;
            self.acc = (self.acc << pad) | ((1u32 << pad) - 1);
            let byte = (self.acc & 0xFF) as u8;
            if !self.write_entropy_byte(byte) {
                return false;
            }
            self.nbits = 0;
            self.acc = 0;
        }
        true
    }
}

// ============================================================================
// DCT 8x8 (fixed-point, không FPU)
// ============================================================================

/// Áp dụng 1D DCT-II lên mảng 8 phần tử (fixed-point Q14, shift >>28 cho kết quả chuẩn).
/// He so DCT duoc toan bo tinh toan luc compile time: COSINE[u][x] * C_FIXED[u] >> 14,
/// loai bo phep nhan `sum * cu` trong vong lap noi.
const fn compute_dct_coef() -> [[i32; 8]; 8] {
    let mut coef = [[0i32; 8]; 8];
    let mut u = 0;
    while u < 8 {
        let mut x = 0;
        while x < 8 {
            coef[u][x] = ((COSINE[u][x] as i64 * C_FIXED[u] as i64 + (1 << 13)) >> 14) as i32;
            x += 1;
        }
        u += 1;
    }
    coef
}

const DCT_COEF: [[i32; 8]; 8] = compute_dct_coef();

fn dct_1d(input: &[i32; 8], output: &mut [i32; 8]) {
    for u in 0..8 {
        let mut sum: i64 = 0;
        for x in 0..8 {
            sum += (input[x] as i64) * (DCT_COEF[u][x] as i64);
        }
        output[u] = (sum >> 14) as i32;
    }
}

/// Áp dụng 2D DCT lên block 8x8 (rows rồi cols), kết quả chuẩn JPEG.
#[inline(never)]
fn dct_2d(block: &mut [[i32; 8]; 8]) {
    let mut row_out = [0i32; 8];
    // DCT theo hàng
    for y in 0..8 {
        dct_1d(&block[y], &mut row_out);
        block[y] = row_out;
    }
    // DCT theo cột
    for x in 0..8 {
        let mut col = [0i32; 8];
        for y in 0..8 {
            col[y] = block[y][x];
        }
        dct_1d(&col, &mut row_out);
        for y in 0..8 {
            block[y][x] = row_out[y];
        }
    }
    // Chia 4 (hệ số 1/4 của công thức DCT 2D JPEG)
    for y in 0..8 {
        for x in 0..8 {
            block[y][x] >>= 2;
        }
    }
}

// ============================================================================
// Quantization + zigzag
// ============================================================================

/// Lượng tử hóa block 8x8 và trích xuất theo thứ tự zigzag.
/// Trả về số hệ số phi-zero (dùng để phát hiện block toàn không).
fn quantize_and_zigzag(
    block: &mut [[i32; 8]; 8],
    qtable: &[u16; 64],
    zigzag_out: &mut [i32; 64],
) -> usize {
    // Bieu nghich dao co dinh: inv_q[zi] = (1<<16) / qtable[zi].
    // Thay phep chia nguyen coef / q bang nhan va dich bit >> 16.
    let mut inv_q = [0i32; 64];
    let mut i = 0;
    while i < 64 {
        let q = qtable[i] as i32;
        inv_q[i] = ((1i64 << 16) / q as i64) as i32;
        i += 1;
    }

    let mut nz = 0usize;
    i = 0;
    while i < 64 {
        let zi = ZIGZAG[i];
        let y = zi / 8;
        let x = zi % 8;
        let inv = inv_q[zi];
        let coef = block[y][x];
        // Lượng tử hóa: round(coef / q) ≈ (coef * inv_q + (1<<15)) >> 16
        let qcoef = if coef >= 0 {
            ((coef as i64 * inv as i64 + (1 << 15)) >> 16) as i32
        } else {
            -(((-coef as i64) * inv as i64 + (1 << 15)) >> 16) as i32
        };
        zigzag_out[i] = qcoef;
        if qcoef != 0 {
            nz = i + 1;
        }
        i += 1;
    }
    nz
}

// ============================================================================
// Huffman entropy coding helpers
// ============================================================================

/// Tính số bit cần thiết để biểu thị giá trị âm/dương `val` (mã hóa magnitud).
fn bit_size(val: i32) -> u32 {
    let v = if val < 0 { -val } else { val };
    let mut bits = 0u32;
    let mut vv = v;
    while vv > 0 {
        bits += 1;
        vv >>= 1;
    }
    bits
}

/// Ghi một symbol Huffman (size + value bits).
fn huffman_encode_symbol(
    bw: &mut BitWriter,
    tbl: &HuffmanCodes,
    symbol: u8,
    extra: u32,
    extra_bits: u32,
) -> bool {
    if !bw.write_bits(tbl.code[symbol as usize] as u32, tbl.size[symbol as usize] as u32) {
        return false;
    }
    if extra_bits > 0 {
        if !bw.write_bits(extra, extra_bits) {
            return false;
        }
    }
    true
}

// ============================================================================
// Marker writers
// ============================================================================

fn write_marker(bw: &mut BitWriter, marker: u8) -> bool {
    bw.write_byte(MARKER_PREFIX) && bw.write_byte(marker)
}

fn write_u16(bw: &mut BitWriter, val: u16) -> bool {
    bw.write_byte((val >> 8) as u8) && bw.write_byte(val as u8)
}

// ============================================================================
// Color conversion (RGB/BGR -> YCbCr)
// ============================================================================

/// Chuyển một pixel RGB/BGR -> YCbCr (i16, Y đã trừ 128 để center around 0).
#[inline(always)]
fn rgb_to_ycbcr(r: u8, g: u8, b: u8, is_bgr: bool) -> (i16, i16, i16) {
    let (r, g, b) = if is_bgr { (b, g, r) } else { (r, g, b) };
    let r = r as i32;
    let g = g as i32;
    let b = b as i32;

    // Y = (77*R + 150*G + 29*B) >> 8 - 128
    let y = ((77 * r + 150 * g + 29 * b) >> 8) as i16 - 128;
    // Cb = (-43*R - 85*G + 128*B) >> 8  (khoảng -128..=127, không cộng 128)
    let cb = ((-43 * r - 85 * g + 128 * b) >> 8) as i16;
    // Cr = (128*R - 107*G - 21*B) >> 8  (khoảng -128..=127, không cộng 128)
    let cr = ((128 * r - 107 * g - 21 * b) >> 8) as i16;

    (y, cb, cr)
}

// ============================================================================
// Main encode function
// ============================================================================

/// Mã hóa khung hình framebuffer sang Baseline JPEG (YCbCr 4:4:4, MCU 8x8, Quality ~85).
///
/// Tham số:
///   `fb_ptr`        - con trỏ tới framebuffer (mỗi pixel 4 byte: RGBX/BGRX/RGBA/BGRA)
///   `fb_w`          - chiều rộng (pixel)
///   `fb_h`          - chiều cao (pixel)
///   `fb_stride`     - số byte giữa đầu hai hàng liền nhau (stride)
///   `is_bgr`        - true nếu pixel layout là BGRx, false nếu RGBx
///   `downscale`     - 1 = giữ nguyên, 2 = thu nhỏ 2x
///   `out`           - slice đích (phải đủ lớn, tối thiểu JPEG_OUT_MAX)
///
/// Trả về số byte JPEG đã ghi, hoặc None nếu `out` quá nhỏ.
#[inline(never)]
pub fn encode_rgbx_to_jpeg(
    fb_ptr: *const u8,
    fb_w: usize,
    fb_h: usize,
    fb_stride_bytes: usize,
    is_bgr: bool,
    out_w: usize,
    out_h: usize,
    out: &mut [u8],
    bpp: usize,
    speed_mode: bool,
) -> Option<usize> {
    if fb_w == 0 || fb_h == 0 || fb_stride_bytes == 0 || out.len() < 64 {
        return None;
    }
    let bpp = if bpp == 3 || bpp == 4 { bpp } else { 4 };
    if fb_stride_bytes < fb_w * bpp {
        return None;
    }
    if out_w == 0 || out_h == 0 {
        return None;
    }

    let mut work = JPEG_WORK.lock();
    work.out_pos = 0;
    work.prev_dc = [0; 3];

    // Xây dựng Huffman tables (rất nhanh, chỉ gọi một lần mỗi khung)
    work.huff_lum_dc = build_huffman(&LUM_DC_BITS, &LUM_DC_VALS);
    work.huff_lum_ac = build_huffman(&LUM_AC_BITS, &LUM_AC_VALS);
    work.huff_chr_dc = build_huffman(&CHR_DC_BITS, &CHR_DC_VALS);
    work.huff_chr_ac = build_huffman(&CHR_AC_BITS, &CHR_AC_VALS);

    let bw = &mut BitWriter::new(out);

    // --- SOI ---
    if !write_marker(bw, MARKER_SOI) {
        return None;
    }

    // --- DQT (Luma + Chroma) ---
    if !write_marker(bw, MARKER_DQT) || !write_u16(bw, 132) {
        return None;
    }
    // Chọn bảng lượng tử hóa theo chế độ.
    let qtable_luma = if speed_mode { &QTABLE_LUMA_SPEED } else { &QTABLE_LUMA };
    let qtable_chroma = if speed_mode { &QTABLE_CHROMA_SPEED } else { &QTABLE_CHROMA };
    // Luma table (precision 0 = 8-bit, id 0)
    if !bw.write_byte(0) {
        return None;
    }
    for i in 0..64 {
        if !bw.write_byte(qtable_luma[ZIGZAG[i]] as u8) {
            return None;
        }
    }
    // Chroma table (id 1)
    if !bw.write_byte(1) {
        return None;
    }
    for i in 0..64 {
        if !bw.write_byte(qtable_chroma[ZIGZAG[i]] as u8) {
            return None;
        }
    }

    // --- SOF0 (Baseline DCT) ---
    // Length = 8 + 3*components = 8 + 9 = 17
    if !write_marker(bw, MARKER_SOF0) || !write_u16(bw, 17) {
        return None;
    }
    if !bw.write_byte(8) {
        return None; // precision 8 bits
    }
    if !bw.write_byte((out_h >> 8) as u8) || !bw.write_byte(out_h as u8) {
        return None;
    }
    if !bw.write_byte((out_w >> 8) as u8) || !bw.write_byte(out_w as u8) {
        return None;
    }
    if !bw.write_byte(3) {
        return None; // 3 components
    }
    // Y: id=1, H/V samp=1x1 (4:4:4), quant=0
    if !bw.write_byte(1) || !bw.write_byte(0x11) || !bw.write_byte(0) {
        return None;
    }
    // Cb: id=2, H/V samp=1x1, quant=1
    if !bw.write_byte(2) || !bw.write_byte(0x11) || !bw.write_byte(1) {
        return None;
    }
    // Cr: id=3, H/V samp=1x1, quant=1
    if !bw.write_byte(3) || !bw.write_byte(0x11) || !bw.write_byte(1) {
        return None;
    }

    // --- DHT (4 tables: lum DC, lum AC, chr DC, chr AC) ---
    let dht_tables: [(u8, &'static [u8; 16], &'static [u8]); 4] = [
        (0x00, &LUM_DC_BITS, &LUM_DC_VALS),
        (0x10, &LUM_AC_BITS, &LUM_AC_VALS),
        (0x01, &CHR_DC_BITS, &CHR_DC_VALS),
        (0x11, &CHR_AC_BITS, &CHR_AC_VALS),
    ];

    // Tính tổng độ dài DHT
    let mut dht_len = 2; // marker length field
    for &(class_id, bits, _vals) in &dht_tables {
        dht_len += 1 + 16 + bits.iter().map(|&b| b as usize).sum::<usize>();
    }
    if !write_marker(bw, MARKER_DHT) || !write_u16(bw, dht_len as u16) {
        return None;
    }
    for &(class_id, bits, vals) in &dht_tables {
        if !bw.write_byte(class_id) {
            return None;
        }
        for &b in bits.iter() {
            if !bw.write_byte(b) {
                return None;
            }
        }
        for &v in vals.iter() {
            if !bw.write_byte(v) {
                return None;
            }
        }
    }

    // --- SOS ---
    // Length = 6 + 2*components = 6 + 6 = 12
    if !write_marker(bw, MARKER_SOS) || !write_u16(bw, 12) {
        return None;
    }
    if !bw.write_byte(3) {
        return None; // 3 components
    }
    // Y: id=1, dc_tbl=0, ac_tbl=0 -> 0x00
    if !bw.write_byte(1) || !bw.write_byte(0x00) {
        return None;
    }
    // Cb: id=2, dc_tbl=1, ac_tbl=1 -> 0x11
    if !bw.write_byte(2) || !bw.write_byte(0x11) {
        return None;
    }
    // Cr: id=3, dc_tbl=1, ac_tbl=1 -> 0x11
    if !bw.write_byte(3) || !bw.write_byte(0x11) {
        return None;
    }
    if !bw.write_byte(0) || !bw.write_byte(63) || !bw.write_byte(0) {
        return None; // spectral selection 0-63, successive approx 0
    }

    // --- Entropy-coded scan data (YCbCr 4:4:4, MCU 8x8) ---
    let mcu_w = 8usize;
    let mcu_h = 8usize;

    let mcu_cols = (out_w + mcu_w - 1) / mcu_w;
    let mcu_rows = (out_h + mcu_h - 1) / mcu_h;
    let fb_total_bytes = fb_stride_bytes.saturating_mul(fb_h);

    for mcu_y in 0..mcu_rows {
        for mcu_x in 0..mcu_cols {
            let mx0 = mcu_x * mcu_w;
            let my0 = mcu_y * mcu_h;

            // --- Lấy mẫu YCbCr 4:4:4 cho toàn bộ MCU 8x8 ---
            // Kẹp biên tới pixel hợp lệ cuối cùng (edge replication) để tránh nhiễu viền.
            for by in 0..8 {
                let fy = (my0 + by).min(out_h - 1);
                for bx in 0..8 {
                    let fx = (mx0 + bx).min(out_w - 1);
                    let is_direct = out_w == fb_w && out_h == fb_h;
                    let (r, g, b) = if is_direct {
                        let byte_offset = fy * fb_stride_bytes + fx * bpp;
                        if byte_offset + bpp <= fb_total_bytes {
                            unsafe {
                                let b0 = *fb_ptr.add(byte_offset);
                                let b1 = *fb_ptr.add(byte_offset + 1);
                                let b2 = *fb_ptr.add(byte_offset + 2);
                                if is_bgr { (b2, b1, b0) } else { (b0, b1, b2) }
                            }
                        } else {
                            (0, 0, 0)
                        }
                    } else {
                        // Box-filter lấy mẫu số nguyên: mỗi pixel đích trung bình cộng
                        // khối nguồn tương ứng. Không dùng FPU, không đứt nét chữ 1px.
                        let sy0 = (fy * fb_h / out_h).min(fb_h - 1);
                        let sy1 = ((fy + 1) * fb_h / out_h).max(sy0 + 1).min(fb_h);
                        let sx0 = (fx * fb_w / out_w).min(fb_w - 1);
                        let sx1 = ((fx + 1) * fb_w / out_w).max(sx0 + 1).min(fb_w);
                        let mut r_sum = 0u32;
                        let mut g_sum = 0u32;
                        let mut b_sum = 0u32;
                        let mut count = 0u32;
                        for sy in sy0..sy1 {
                            let row_base = sy * fb_stride_bytes;
                            for sx in sx0..sx1 {
                                let byte_offset = row_base + sx * bpp;
                                if byte_offset + bpp <= fb_total_bytes {
                                    unsafe {
                                        let b0 = *fb_ptr.add(byte_offset);
                                        let b1 = *fb_ptr.add(byte_offset + 1);
                                        let b2 = *fb_ptr.add(byte_offset + 2);
                                        let (pr, pg, pb) = if is_bgr { (b2, b1, b0) } else { (b0, b1, b2) };
                                        r_sum += pr as u32;
                                        g_sum += pg as u32;
                                        b_sum += pb as u32;
                                        count += 1;
                                    }
                                }
                            }
                        }
                        if count > 0 {
                            (
                                ((r_sum + count / 2) / count) as u8,
                                ((g_sum + count / 2) / count) as u8,
                                ((b_sum + count / 2) / count) as u8,
                            )
                        } else {
                            (0, 0, 0)
                        }
                    };

                    let (y, cb, cr) = rgb_to_ycbcr(r, g, b, false);
                    work.y_buf[by][bx] = y;
                    work.cb_buf[by][bx] = cb;
                    work.cr_buf[by][bx] = cr;
                }
            }

            // --- Encode 1 block Y, 1 block Cb, 1 block Cr ---
            let JpegWork {
                y_buf: y_buf_ref,
                cb_buf: cb_buf_ref,
                cr_buf: cr_buf_ref,
                dct_block: dct_block_ref,
                zigzag: zigzag_ref,
                prev_dc: prev_dc_ref,
                huff_lum_dc: huff_lum_dc_ref,
                huff_lum_ac: huff_lum_ac_ref,
                huff_chr_dc: huff_chr_dc_ref,
                huff_chr_ac: huff_chr_ac_ref,
                ..
            } = &mut *work;

            // Y block
            for yy in 0..8 {
                for xx in 0..8 {
                    dct_block_ref[yy][xx] = y_buf_ref[yy][xx] as i32;
                }
            }
            dct_2d(dct_block_ref);
            let nz = quantize_and_zigzag(dct_block_ref, qtable_luma, zigzag_ref);
            if !encode_block(
                bw,
                huff_lum_dc_ref,
                huff_lum_ac_ref,
                &mut prev_dc_ref[0],
                zigzag_ref,
                nz,
            ) {
                return None;
            }

            // Cb block
            for yy in 0..8 {
                for xx in 0..8 {
                    dct_block_ref[yy][xx] = cb_buf_ref[yy][xx] as i32;
                }
            }
            dct_2d(dct_block_ref);
            let nz = quantize_and_zigzag(dct_block_ref, qtable_chroma, zigzag_ref);
            if !encode_block(
                bw,
                huff_chr_dc_ref,
                huff_chr_ac_ref,
                &mut prev_dc_ref[1],
                zigzag_ref,
                nz,
            ) {
                return None;
            }

            // Cr block
            for yy in 0..8 {
                for xx in 0..8 {
                    dct_block_ref[yy][xx] = cr_buf_ref[yy][xx] as i32;
                }
            }
            dct_2d(dct_block_ref);
            let nz = quantize_and_zigzag(dct_block_ref, qtable_chroma, zigzag_ref);
            if !encode_block(
                bw,
                huff_chr_dc_ref,
                huff_chr_ac_ref,
                &mut prev_dc_ref[2],
                zigzag_ref,
                nz,
            ) {
                return None;
            }
        }
    }

    // Flush bit stream
    if !bw.flush() {
        return None;
    }

    // --- EOI ---
    if !write_marker(bw, MARKER_EOI) {
        return None;
    }

    if bw.overflow || bw.pos < 64 {
        return None;
    }

    work.out_pos = bw.pos;
    Some(work.out_pos)
}

/// Encode một block 8x8 đã lượng tử hóa (zigzag order) qua Huffman.
fn encode_block(
    bw: &mut BitWriter,
    tbl_dc: &HuffmanCodes,
    tbl_ac: &HuffmanCodes,
    prev_dc: &mut i32,
    zigzag: &[i32; 64],
    nz: usize,
) -> bool {
    // DC: differential
    let dc = zigzag[0];
    let diff = dc - *prev_dc;
    *prev_dc = dc;

    // Kẹp diff vào khoảng -2047..=2047 (DC category tối đa 11 bit)
    let diff = diff.clamp(-2047, 2047);

    let size = bit_size(diff);
    // DC category symbol = size; giá trị bit cho số âm dùng bù 1 (JPEG spec).
    let extra = if diff < 0 && size > 0 {
        ((1u32 << size) - 1).wrapping_add(diff as u32)
    } else {
        diff as u32
    };
    if !huffman_encode_symbol(bw, tbl_dc, size as u8, extra, size) {
        return false;
    }

    // AC: RLE
    let mut i = 1usize;
    while i < nz {
        let mut run = 0u32;
        while i < nz && zigzag[i] == 0 {
            run += 1;
            i += 1;
        }
        if i >= nz {
            break;
        }
        // Chia run thành các nhánh 16-zero (0xF0)
        while run >= 16 {
            if !huffman_encode_symbol(bw, tbl_ac, 0xF0, 0, 0) {
                return false;
            }
            run -= 16;
        }
        let size = bit_size(zigzag[i]);
        let val = zigzag[i].clamp(-1023, 1023);
        let sym = ((run << 4) | size as u32) as u8;
        let extra = if val < 0 && size > 0 {
            ((1u32 << size) - 1).wrapping_add(val as u32)
        } else {
            val as u32
        };
        if !huffman_encode_symbol(bw, tbl_ac, sym, extra, size) {
            return false;
        }
        i += 1;
    }
    // Nếu chưa duyệt hết 64 hệ số (zigzag[63] == 0), emit EOB để kết thúc block.
    if nz < 64 {
        if !huffman_encode_symbol(bw, tbl_ac, 0x00, 0, 0) {
            return false;
        }
    }
    true
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Kiểm tra ZIGZAG là hoán vị của 0..63 (không trùng, không thiếu).
    #[test]
    fn zigzag_is_permutation() {
        let mut seen = [false; 64];
        for &v in ZIGZAG.iter() {
            assert!(v < 64, "ZIGZAG value {} out of range", v);
            assert!(!seen[v], "ZIGZAG duplicate value {}", v);
            seen[v] = true;
        }
        for (i, &s) in seen.iter().enumerate() {
            assert!(s, "ZIGZAG missing value {}", i);
        }
    }

    /// Kiểm tra encode_rgbx_to_jpeg xuất ra stream bắt đầu 0xFF 0xD8 và kết thúc 0xFF 0xD9.
    #[test]
    fn jpeg_soi_eoi_markers() {
        // Tạo framebuffer giả: 64x48, BGRX, mỗi pixel màu xám khác nhau.
        let fb_w: usize = 64;
        let fb_h: usize = 48;
        let bpp: usize = 4;
        let stride = fb_w * bpp;
        let mut fb = vec![0u8; fb_h * stride];
        for y in 0..fb_h {
            for x in 0..fb_w {
                let base = y * stride + x * bpp;
                let v = ((x + y) % 256) as u8;
                fb[base] = v;     // B
                fb[base + 1] = v; // G
                fb[base + 2] = v; // R
                fb[base + 3] = 0; // X
            }
        }

        let mut out = [0u8; super::JPEG_OUT_MAX];
        let len = super::encode_rgbx_to_jpeg(
            fb.as_ptr(),
            fb_w,
            fb_h,
            stride,
            true, // is_bgr
            fb_w, // out_w (1:1)
            fb_h, // out_h (1:1)
            &mut out,
            bpp,
            false, // speed_mode
        );
        assert!(len.is_some(), "encode_rgbx_to_jpeg returned None for 64x48");
        let len = len.unwrap();
        assert!(len >= 64, "JPEG too short: {} bytes", len);
        assert_eq!(out[0], 0xFF, "SOI byte 0 missing");
        assert_eq!(out[1], 0xD8, "SOI byte 1 missing");
        assert_eq!(out[len - 2], 0xFF, "EOI byte -2 missing");
        assert_eq!(out[len - 1], 0xD9, "EOI byte -1 missing");

        // Kích thước lẻ: 50x37
        let fb_w2: usize = 50;
        let fb_h2: usize = 37;
        let stride2 = fb_w2 * bpp;
        let mut fb2 = vec![0u8; fb_h2 * stride2];
        for y in 0..fb_h2 {
            for x in 0..fb_w2 {
                let base = y * stride2 + x * bpp;
                fb2[base] = (x * 7) as u8;
                fb2[base + 1] = (y * 13) as u8;
                fb2[base + 2] = 128u8;
                fb2[base + 3] = 0;
            }
        }

        let mut out2 = [0u8; super::JPEG_OUT_MAX];
        let len2 = super::encode_rgbx_to_jpeg(
            fb2.as_ptr(),
            fb_w2,
            fb_h2,
            stride2,
            false, // is_bgr (RGBX)
            25,    // out_w (50 / 2)
            18,    // out_h (37 / 2)
            &mut out2,
            bpp,
            false, // speed_mode
        );
        assert!(len2.is_some(), "encode_rgbx_to_jpeg returned None for 50x37 scale=2");
        let len2 = len2.unwrap();
        assert!(len2 >= 64, "JPEG too short: {} bytes", len2);
        assert_eq!(out2[0], 0xFF, "SOI byte 0 missing (odd size)");
        assert_eq!(out2[1], 0xD8, "SOI byte 1 missing (odd size)");
        assert_eq!(out2[len2 - 2], 0xFF, "EOI byte -2 missing (odd size)");
        assert_eq!(out2[len2 - 1], 0xD9, "EOI byte -1 missing (odd size)");
    }

    /// Kiểm tra chế độ speed_mode = true tạo ra JPEG nhỏ hơn speed_mode = false
    /// và vẫn có SOI/EOI hợp lệ.
    #[test]
    fn jpeg_speed_mode_smaller() {
        let fb_w: usize = 64;
        let fb_h: usize = 48;
        let bpp: usize = 4;
        let stride = fb_w * bpp;
        let mut fb = vec![0u8; fb_h * stride];
        for y in 0..fb_h {
            for x in 0..fb_w {
                let base = y * stride + x * bpp;
                let v = ((x * 3 + y * 5) % 256) as u8;
                fb[base] = v;
                fb[base + 1] = (v.wrapping_add(32));
                fb[base + 2] = (v.wrapping_add(64));
                fb[base + 3] = 0;
            }
        }

        let mut out_q = [0u8; super::JPEG_OUT_MAX];
        let len_q = super::encode_rgbx_to_jpeg(
            fb.as_ptr(),
            fb_w,
            fb_h,
            stride,
            true,
            fb_w,
            fb_h,
            &mut out_q,
            bpp,
            false, // speed_mode = quality
        );
        assert!(len_q.is_some(), "quality mode returned None");
        let len_q = len_q.unwrap();
        assert_eq!(out_q[0], 0xFF, "quality SOI missing");
        assert_eq!(out_q[len_q - 2], 0xFF, "quality EOI byte -2 missing");
        assert_eq!(out_q[len_q - 1], 0xD9, "quality EOI byte -1 missing");

        let mut out_s = [0u8; super::JPEG_OUT_MAX];
        let len_s = super::encode_rgbx_to_jpeg(
            fb.as_ptr(),
            fb_w,
            fb_h,
            stride,
            true,
            fb_w,
            fb_h,
            &mut out_s,
            bpp,
            true, // speed_mode = speed
        );
        assert!(len_s.is_some(), "speed mode returned None");
        let len_s = len_s.unwrap();
        assert_eq!(out_s[0], 0xFF, "speed SOI missing");
        assert_eq!(out_s[len_s - 2], 0xFF, "speed EOI byte -2 missing");
        assert_eq!(out_s[len_s - 1], 0xD9, "speed EOI byte -1 missing");

        // Speed mode nên tạo file nhỏ hơn quality mode (bảng Q lớn hơn → ít hệ số phi-zero).
        assert!(
            len_s <= len_q,
            "speed mode ({} bytes) nên <= quality mode ({} bytes)",
            len_s,
            len_q
        );
    }
}

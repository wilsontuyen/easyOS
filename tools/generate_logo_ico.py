#!/usr/bin/env python3
"""Tạo tệp icon .ico cho bie-studio từ thuật toán vẽ logo hoa mai Easy OS
(trong kernel/src/display.rs: build_logo_cache + draw_flower_rgba).

Cải tiến so với bản đầu:
- Vòng tròn nền: bán kính nhỏ hơn 4px so với nửa khung (tránh chạm mép),
  viền mượt bằng math.hypot + vùng chuyển tiếp 1.5px, 4 góc ngoài hoàn toàn trong suốt.
- Bông hoa mai: phóng to 1.45× (khoảng 58–62% đường kính vòng tròn) để dễ nhận
  diện ở cỡ nhỏ (16×16, 32×32) trên Taskbar / thanh tiêu đề.
- Render 1 lần tại 512×512, sau đó downscale ra 4 cỡ ICO.

Kích thước ICO: 16x16, 32x32, 48x48, 256x256 (32-bit RGBA).

Chạy: python tools/generate_logo_ico.py
"""

import math
import os
import struct
import zlib

# Pure-Python struct + zlib, không cần Pillow

# --- Hằng số từ kernel/src/display.rs ---
BOOT_BG = (0, 0, 0)  # Nền đen

# Màu quầng sáng (hồng-tím)
HALO_CENTER = (0xFF, 0x5C, 0xA8)  # hồng sáng ở tâm
HALO_EDGE = (0x78, 0x1E, 0x62)    # tím hồng ở rìa

# Màu nhụy hoa (vàng)
STAMEN_CENTER = (0xFF, 0xEC, 0x70)  # vàng nhạt giữa nhụy
STAMEN_OUTER = (0xFF, 0xDF, 0x45)   # vàng đậm vòng nhụy

# Màu cánh hoa (dải chuyển sắc Gemini: xanh dương -> tím -> hồng cam)
PETAL_START = (0x38, 0x8E, 0xFA)   # xanh dương
PETAL_MID = (0x9B, 0x72, 0xCB)     # tím
PETAL_END = (0xEC, 0x58, 0x78)     # hồng cam

# Render gốc ở độ phân giải cao (512x512) để downscale mượt
RENDER_SIZE = 512

# Vòng tròn nền: bán kính nhỏ hơn nửa khung ảnh 4px (tránh chạm mép)
HALO_RADIUS = RENDER_SIZE / 2.0 - 4.0  # 252px

# Tỷ lệ vẽ hoa: 1.45× so với bản gốc (flower_scale=8 -> 11.6)
FLOWER_SCALE = 8 * 1.45  # 11.6

# Biến đổi từ kernel draw_flower_rgba
BASE_RADIUS = 9
FLOWER_RADIUS = BASE_RADIUS * FLOWER_SCALE       # ~104px
FLOWER_DRAW_RADIUS = FLOWER_RADIUS + 4 * FLOWER_SCALE  # ~150px

# Tâm tại giữa khung ảnh render
CENTER = RENDER_SIZE // 2
LOGO_SIZE = RENDER_SIZE

# Khoảng cách chuyển sắc trên cánh hoa (tương đương kernel)
NUM_MID = 7200 * FLOWER_SCALE
NUM_RANGE = 14400 * FLOWER_SCALE

# Vùng chuyển tiếp mượt ở rìa vòng tròn (px)
TRANSITION = 1.5


def clamp(v, lo, hi):
    return max(lo, min(hi, v))


# =====================================================================
# Pure-Python PNG/ICO export (không phụ thuộc Pillow)
# =====================================================================

def _png_chunk(chunk_type, data):
    """Tạo một chunk PNG."""
    chunk = chunk_type + data
    crc = zlib.crc32(chunk) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk + struct.pack(">I", crc)


def encode_png(rgba_bytes, width, height):
    """Mã hóa dữ liệu RGBA thành bytes PNG (pure-Python)."""
    sig = b"\x89PNG\r\n\x1a\n"
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    stride = width * 4
    raw = b""
    for y in range(height):
        raw += b"\x00" + rgba_bytes[y * stride:(y + 1) * stride]
    compressed = zlib.compress(raw, 6)
    idat = _png_chunk(b"IDAT", compressed)
    iend = _png_chunk(b"IEND", b"")
    return sig + _png_chunk(b"IHDR", ihdr) + idat + iend


def encode_ico(png_by_sizes):
    """Mã hóa danh sách (png_bytes, width, height) thành bytes ICO."""
    count = len(png_by_sizes)
    header = struct.pack("<HHH", 0, 1, count)
    entries = b""
    image_data = b""
    offset = 6 + count * 16
    for png_bytes, w, h in png_by_sizes:
        w_byte = 0 if w >= 256 else w
        h_byte = 0 if h >= 256 else h
        entries += struct.pack("<BBBBHHII", w_byte, h_byte, 0, 0, 1, 32, len(png_bytes), offset)
        image_data += png_bytes
        offset += len(png_bytes)
    return header + entries + image_data


# =====================================================================
# Render logo (giống kernel/src/display.rs, với cải tiến)
# =====================================================================

def draw_halo(size, center, radius):
    """Vẽ nền đen + vòng tròn gradient quầng hồng-tím với viền mượt (RGBA).

    - Bán kính nhỏ hơn nửa khung ảnh 4px -> 4 góc ngoài hoàn toàn trong suốt.
    - Sử dụng math.hypot + vùng chuyển tiếp 1.5px ở rìa để khử răng cưa.
    """
    img = bytearray(size * size * 4)
    half_trans = TRANSITION * 0.5
    inner_edge = radius - half_trans
    outer_edge = radius + half_trans

    for y in range(size):
        dy = y - center
        for x in range(size):
            dx = x - center
            d = math.hypot(dx, dy)

            if d <= inner_edge:
                cov = 1.0
            elif d <= outer_edge:
                cov = clamp((outer_edge - d) / TRANSITION, 0.0, 1.0)
                if cov <= 0.0:
                    continue
            else:
                # Ngoài vòng tròn -> trong suốt hoàn toàn (4 góc ảnh)
                continue

            t = d / radius if radius > 0 else 0.0
            base_r = HALO_CENTER[0] * (1.0 - t) + HALO_EDGE[0] * t
            base_g = HALO_CENTER[1] * (1.0 - t) + HALO_EDGE[1] * t
            base_b = HALO_CENTER[2] * (1.0 - t) + HALO_EDGE[2] * t
            edge_alpha = int((1.0 - t) ** 2 * 220.0 * cov)

            idx = (y * size + x) * 4
            img[idx] = int(base_r * edge_alpha / 255)
            img[idx + 1] = int(base_g * edge_alpha / 255)
            img[idx + 2] = int(base_b * edge_alpha / 255)
            img[idx + 3] = 255

    return bytes(img)


def draw_flower(size, center, scale):
    """Vẽ hoa mai RGBA (tương đương draw_flower_rgba với 4x4 supersampling)."""
    img = bytearray(size * size * 4)  # Mọi pixel ban đầu trong suốt

    stamen_center_sq = (8 * scale) ** 2
    stamen_outer_sq = (14 * scale) ** 2
    gap_sq = (18 * scale) ** 2
    petal_dist_sq = (40 * scale) ** 2

    for py in range(-int(FLOWER_DRAW_RADIUS) - 1, int(FLOWER_DRAW_RADIUS) + 2):
        for px in range(-int(FLOWER_DRAW_RADIUS) - 1, int(FLOWER_DRAW_RADIUS) + 2):
            acc_r = 0
            acc_g = 0
            acc_b = 0
            acc_a = 0

            # 4x4 supersampling
            for sy in range(4):
                y = py * 8 + sy * 2 - 3
                ay = abs(y)
                for sx in range(4):
                    x = px * 8 + sx * 2 - 3
                    ax = abs(x)
                    r2 = ax * ax + ay * ay

                    if r2 <= stamen_center_sq:
                        cr, cg, cb, ca = STAMEN_CENTER + (255,)
                    elif r2 <= stamen_outer_sq:
                        cr, cg, cb, ca = STAMEN_OUTER + (255,)
                    elif r2 <= gap_sq:
                        cr, cg, cb, ca = (0, 0, 0, 0)
                    else:
                        u_i = ax + ay
                        v_i = abs(ax - ay)
                        du = u_i - 57 * scale
                        in_petal = (
                            du * du + v_i * v_i <= petal_dist_sq
                            or (u_i <= 57 * scale and v_i * 57 * scale <= u_i * 19 * scale)
                        )
                        if in_petal:
                            num = max(0, min(NUM_RANGE, x * 65 - y * 75 + NUM_MID))
                            if num <= NUM_MID:
                                inv = NUM_MID - num
                                cr = (0x38 * inv + 0x9B * num) // NUM_MID
                                cg = (0x8E * inv + 0x72 * num) // NUM_MID
                                cb = (0xFA * inv + 0xCB * num) // NUM_MID
                            else:
                                u2 = num - NUM_MID
                                inv = NUM_MID - u2
                                cr = (0x9B * inv + 0xEC * u2) // NUM_MID
                                cg = (0x72 * inv + 0x58 * u2) // NUM_MID
                                cb = (0xCB * inv + 0x78 * u2) // NUM_MID
                            ca = 255
                        else:
                            cr, cg, cb, ca = (0, 0, 0, 0)

                    if ca > 0:
                        acc_r += cr
                        acc_g += cg
                        acc_b += cb
                        acc_a += ca

            if acc_a == 0:
                continue

            samples = acc_a // 255
            out_r = int((acc_r + samples // 2) // samples)
            out_g = int((acc_g + samples // 2) // samples)
            out_b = int((acc_b + samples // 2) // samples)
            out_a = int((acc_a + 8) // 16)

            scr_x = int(center) + int(px)
            scr_y = int(center) + int(py)

            if 0 <= scr_x < size and 0 <= scr_y < size:
                idx = int((scr_y * int(size) + scr_x) * 4)
                img[idx] = out_r
                img[idx + 1] = out_g
                img[idx + 2] = out_b
                img[idx + 3] = out_a

    return bytes(img)


def composite_rgba(bg_rgba, fg_rgba, size):
    """Composite fg lên bg (alpha composite)."""
    out = bytearray(size * size * 4)
    for i in range(0, size * size * 4, 4):
        ba, bg_, bb, ba_a = bg_rgba[i], bg_rgba[i + 1], bg_rgba[i + 2], bg_rgba[i + 3]
        fa, fg_, fb, fa_a = fg_rgba[i], fg_rgba[i + 1], fg_rgba[i + 2], fg_rgba[i + 3]
        if fa_a == 0:
            out[i], out[i + 1], out[i + 2], out[i + 3] = ba, bg_, bb, ba_a
        elif fa_a == 255:
            out[i], out[i + 1], out[i + 2], out[i + 3] = fa, fg_, fb, 255
        else:
            fa_f = fa_a / 255.0
            out[i] = int(fa * fa_f + ba * (1 - fa_f))
            out[i + 1] = int(fg_ * fa_f + bg_ * (1 - fa_f))
            out[i + 2] = int(fb * fa_f + bb * (1 - fa_f))
            out[i + 3] = int(fa_a + ba_a * (1 - fa_f))
    return bytes(out)


def render_logo(target_size, scale):
    """Render logo Easy OS tại kích thước `target_size`.

    Render 1 lần tại 512×512 (do phân giải cao), sau đó downscale
    xuống kích thước mục tiêu bằng bộ lọc trung bình đơn giản.
    """
    halo = draw_halo(LOGO_SIZE, CENTER, HALO_RADIUS)
    flower = draw_flower(LOGO_SIZE, CENTER, scale)

    # Composite hoa mai lên quang hong-tim (kich thước LOGO_SIZE)
    full = composite_rgba(halo, flower, LOGO_SIZE)

    # Downscale den kich thước mục tiêu (bo loc trung binh)
    if target_size == LOGO_SIZE:
        return full

    out = bytearray(target_size * target_size * 4)
    scale_x = LOGO_SIZE / target_size
    scale_y = LOGO_SIZE / target_size
    for ty in range(target_size):
        for tx in range(target_size):
            x0 = int(tx * scale_x)
            x1 = min(int((tx + 1) * scale_x), LOGO_SIZE)
            y0 = int(ty * scale_y)
            y1 = min(int((ty + 1) * scale_y), LOGO_SIZE)
            if x1 <= x0:
                x1 = x0 + 1
            if y1 <= y0:
                y1 = y0 + 1
            r = g = b = a = 0
            count = 0
            for sy in range(y0, y1):
                base = sy * LOGO_SIZE * 4
                for sx in range(x0, x1):
                    idx = base + sx * 4
                    r += full[idx]
                    g += full[idx + 1]
                    b += full[idx + 2]
                    a += full[idx + 3]
                    count += 1
            idx = (ty * target_size + tx) * 4
            out[idx] = r // count
            out[idx + 1] = g // count
            out[idx + 2] = b // count
            out[idx + 3] = a // count
    return bytes(out)


def downscale_rgba(src, src_size, dst_size):
    """Downscale rgba bytes từ src_size x src_size xuống dst_size x dst_size."""
    out = bytearray(dst_size * dst_size * 4)
    sx = src_size / dst_size
    sy = src_size / dst_size
    for ty in range(dst_size):
        for tx in range(dst_size):
            x0 = int(tx * sx)
            x1 = min(int((tx + 1) * sx), src_size)
            y0 = int(ty * sy)
            y1 = min(int((ty + 1) * sy), src_size)
            if x1 <= x0:
                x1 = x0 + 1
            if y1 <= y0:
                y1 = y0 + 1
            r = g = b = a = 0
            count = 0
            for sy_ in range(y0, y1):
                base = sy_ * src_size * 4
                for sx_ in range(x0, x1):
                    idx = base + sx_ * 4
                    r += src[idx]
                    g += src[idx + 1]
                    b += src[idx + 2]
                    a += src[idx + 3]
                    count += 1
            idx = (ty * dst_size + tx) * 4
            out[idx] = r // count
            out[idx + 1] = g // count
            out[idx + 2] = b // count
            out[idx + 3] = a // count
    return bytes(out)


def main():
    script_dir = os.path.dirname(os.path.abspath(__file__))

    # Thu muc assets cua bie-studio
    bie_studio_assets = os.path.abspath(
        os.path.join(script_dir, "..", "bie-ecosystem", "bie-studio", "assets")
    )
    os.makedirs(bie_studio_assets, exist_ok=True)

    # Thu muc assets dung chung (goc du an)
    shared_assets = os.path.abspath(os.path.join(script_dir, "..", "assets"))
    os.makedirs(shared_assets, exist_ok=True)

    # Render logo 1 lan tai do phan giai cao (512x512)
    full_logo = render_logo(LOGO_SIZE, FLOWER_SCALE)

    # Xuat du 4 kich thuoc ICO (downscale tu full_logo 512x512)
    sizes = [16, 32, 48, 256]
    png_by_sizes = []
    for sz in sizes:
        png_bytes = downscale_rgba(full_logo, LOGO_SIZE, sz)
        png_bytes = encode_png(png_bytes, sz, sz)
        png_by_sizes.append((png_bytes, sz, sz))

    # Ma hoa ICO
    ico_bytes = encode_ico(png_by_sizes)

    # Luu ICO cho bie-studio
    ico_path = os.path.join(bie_studio_assets, "bie-studio.ico")
    with open(ico_path, "wb") as f:
        f.write(ico_bytes)
    print(f"Saved ICO bie-studio: {ico_path} ({len(ico_bytes)} bytes)")

    # Luu ICO dung chung tai goc du an
    shared_ico = os.path.join(shared_assets, "easy-os-logo.ico")
    with open(shared_ico, "wb") as f:
        f.write(ico_bytes)
    print(f"Saved shared ICO: {shared_ico} ({len(ico_bytes)} bytes)")

    # Luu PNG 256x256 de tham khao
    png_path = os.path.join(bie_studio_assets, "bie-studio-logo.png")
    with open(png_path, "wb") as f:
        f.write(png_by_sizes[-1][0])
    print(f"Saved PNG: {png_path} ({len(png_by_sizes[-1][0])} bytes)")


if __name__ == "__main__":
    main()

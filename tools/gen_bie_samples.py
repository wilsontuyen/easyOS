#!/usr/bin/env python3
"""Sinh tệp mẫu `.BIE` v1 dùng kiểm thử Chặng 10A (không cần mạng).

- sample_x64.bie: arch=x86_64, 1 section (R+X), code `mov rax,3 / xor rdi,rdi /
  syscall / ud2` (SYS_EXIT(0) -> ProcessExitReason::Normal(0)).
- sample_x86.bie: arch=x86_32, 1 section (R+X), code `mov eax,2 / xor ebx,ebx /
  int 0x80 / ud2` (exit(0) qua Compatibility Mode -> CompatInt80(0)).

payload_sha256 = SHA-256(nội dung các section payload). Tất cả số nguyên
Little-Endian (xem docs/ADR-010-bie-format-and-studio.md §4).
"""
from pathlib import Path
import hashlib
import struct

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "kernel" / "src"

BIE_MAGIC = b"BIE\0"
BIE_VERSION = 1
BIE_HEADER_SIZE = 160
BIE_SECTION_SIZE = 40

READ, WRITE, EXEC = 1, 2, 4


def u32(v):
    return struct.pack("<I", v)


def u64(v):
    return struct.pack("<Q", v)


def build_bie(arch, entry, preferred_base, image_size, sections, payloads):
    """sections: list of (vaddr, vsize, file_offset, file_size, perms)."""
    header = bytearray(BIE_HEADER_SIZE)
    header[0:4] = BIE_MAGIC
    header[4:8] = u32(BIE_VERSION)
    header[8:12] = u32(arch)
    header[12:16] = u32(0)  # flags
    header[16:20] = u32(1)  # cap_mask = VFS (Zero-Trust, chỉ khai báo quyền cần thiết)
    header[20:28] = u64(entry)
    header[28:36] = u64(preferred_base)
    header[36:44] = u64(image_size)
    header[44:48] = u32(len(sections))
    # import_count (48) = 0, reloc_count (52) = 0
    # payload_sha256 (64..96) sau khi biết payload; signature (96..160) = 0 (chưa ký)
    payload = b"".join(payloads)
    header[64:96] = hashlib.sha256(payload).digest()
    blob = bytearray(header)
    for vaddr, vsize, fo, fs_, perms_ in sections:
        s = bytearray(BIE_SECTION_SIZE)
        s[0:8] = u64(vaddr)
        s[8:16] = u64(vsize)
        s[16:24] = u64(fo)
        s[24:32] = u64(fs_)
        s[32:40] = u64(perms_)
        blob.extend(s)
    blob.extend(payload)
    return bytes(blob)


# --- x86_64 mẫu: SYS_EXIT(0) qua lệnh syscall -------------------------------
# `mov eax, 3` (B8 03 00 00 00) trong mode 64-bit zero-extends lên RAX.
code64 = bytes(
    [
        0xB8,
        0x03,
        0x00,
        0x00,
        0x00,  # mov eax, 3 (-> rax = 3)
        0x48,
        0x31,
        0xFF,  # xor rdi, rdi
        0x0F,
        0x05,  # syscall (SYS_EXIT(0))
        0x0F,
        0x0B,  # ud2 (dự phòng, không bao giờ đến)
    ]
)
bie64 = build_bie(
    arch=2,
    entry=0x0000_0000_4000_0000,
    preferred_base=0x0000_0000_4000_0000,
    image_size=4096,
    sections=[
        (
            0x0000_0000_4000_0000,
            4096,
            BIE_HEADER_SIZE + BIE_SECTION_SIZE,
            len(code64),
            READ | EXEC,
        )
    ],
    payloads=[code64],
)
(OUT / "bie_sample_x64.bie").write_bytes(bie64)

# --- x86_32 mẫu: exit(0) qua int 0x80 ở Compatibility Mode ------------------
code32 = bytes(
    [
        0xB8,
        2,
        0,
        0,
        0,  # mov eax, 2
        0x31,
        0xDB,  # xor ebx, ebx
        0xCD,
        0x80,  # int 0x80
        0x0F,
        0x0B,  # ud2
    ]
)
bie32 = build_bie(
    arch=1,
    entry=0x0000_0000_0040_0000,
    preferred_base=0x0000_0000_0040_0000,
    image_size=0x1000,
    sections=[
        (
            0x0000_0000_0040_0000,
            0x1000,
            BIE_HEADER_SIZE + BIE_SECTION_SIZE,
            len(code32),
            READ | EXEC,
        )
    ],
    payloads=[code32],
)
(OUT / "bie_sample_x86.bie").write_bytes(bie32)

print("Da sinh:")
print("  ", OUT / "bie_sample_x64.bie", len(bie64), "byte")
print("  ", OUT / "bie_sample_x86.bie", len(bie32), "byte")
print("SHA-256 payload x64:", hashlib.sha256(code64).hexdigest())
print("SHA-256 payload x86:", hashlib.sha256(code32).hexdigest())

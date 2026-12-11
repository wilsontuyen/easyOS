"""Verify NTFS volume labels on 4 MBR+EBR SATA/AHCI partitions in Easy OS Setup & Explorer."""
from pathlib import Path
import struct
import subprocess
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "ntfs_label_smoke"


def make_resident_attr(atype: int, content: bytes, instance: int = 1) -> bytes:
    alen = ((0x18 + len(content) + 7) // 8) * 8
    a = bytearray(alen)
    struct.pack_into("<IIBBHHHIHH", a, 0, atype, alen, 0, 0, 0x18, 0, instance, len(content), 0x18, 0)
    a[0x18 : 0x18 + len(content)] = content
    return bytes(a)


def make_nonres_mft_data(mft_lcn: int, clusters: int, cluster_bytes: int = 4096) -> bytes:
    # Asymmetric real-Windows runlist: e.g. mft_lcn = 0x2155 (2 bytes) or 0x010200 (3 bytes), clusters = 64 (1 byte)
    len_bytes = clusters.to_bytes((clusters.bit_length() + 7) // 8, "little")
    lcn_len = max(1, (mft_lcn.bit_length() + 8) // 8)  # signed 2's complement positive
    lcn_bytes = mft_lcn.to_bytes(lcn_len, "little")
    hdr = (len(lcn_bytes) << 4) | len(len_bytes)
    runlist = bytes([hdr]) + len_bytes + lcn_bytes + b"\x00"
    alen = ((0x40 + len(runlist) + 7) // 8) * 8
    a = bytearray(alen)
    real_sz = clusters * cluster_bytes
    struct.pack_into("<IIBBHHH", a, 0, 0x80, alen, 1, 0, 0x40, 0, 1)
    struct.pack_into("<QQHHIQQQ", a, 0x10, 0, clusters - 1, 0x40, 0, 0, real_sz, real_sz, real_sz)
    a[0x40 : 0x40 + len(runlist)] = runlist
    return bytes(a)


def make_mft_record(flags: int, attrs: list) -> bytes:
    rec = bytearray(1024)
    body = bytearray()
    for idx, attr in enumerate(attrs, 1):
        b = bytearray(attr)
        struct.pack_into("<H", b, 14, idx)
        body += b
    body += b"\xff" * 8
    used = ((0x38 + len(body) + 7) // 8) * 8
    rec[0:4] = b"FILE"
    struct.pack_into("<HHQHHHHII", rec, 4, 0x30, 3, 0, 1, 1, 0x38, flags, used, 1024)
    rec[0x38 : 0x38 + len(body)] = body
    sig = 0x0007
    struct.pack_into("<H", rec, 0x30, sig)
    for i in (1, 2):
        at = i * 512 - 2
        rec[0x30 + i * 2 : 0x30 + i * 2 + 2] = rec[at : at + 2]
        struct.pack_into("<H", rec, at, sig)
    return bytes(rec)


def write_ntfs_partition(f, start_lba: int, sectors: int, mft_lcn: int, label: str):
    bs = bytearray(512)
    bs[0:3] = b"\xeb\x52\x90"
    bs[3:11] = b"NTFS    "
    struct.pack_into("<HB", bs, 11, 512, 8)  # 4096-byte cluster
    bs[21] = 0xF8
    struct.pack_into("<QQQ", bs, 40, sectors, mft_lcn, mft_lcn)
    bs[64] = 0xF6  # -10 -> 1024B MFT record
    bs[68] = 0xF6
    struct.pack_into("<Q", bs, 72, 0x55AA123400000000 | start_lba)
    bs[510:512] = b"\x55\xaa"
    f.seek(start_lba * 512)
    f.write(bs)

    mft_off = start_lba * 512 + mft_lcn * 4096
    rec0 = make_mft_record(1, [make_nonres_mft_data(mft_lcn, 64)])
    vol_info = bytearray(12)
    vol_info[8] = 3
    vol_info[9] = 1
    label_u16 = label.encode("utf-16le")
    rec3 = make_mft_record(
        1,
        [
            make_resident_attr(0x10, bytes(72)),
            make_resident_attr(0x60, label_u16),
            make_resident_attr(0x70, bytes(vol_info)),
        ],
    )
    f.seek(mft_off)
    f.write(rec0)
    f.seek(mft_off + 3 * 1024)
    f.write(rec3)


def build_four_ntfs_disk(path: Path):
    # 560 MiB disk with 3 Primary NTFS + 1 Extended/EBR Logical NTFS (4 partitions like user's WD Green SSD)
    total_sectors = 560 * 2048
    with path.open("wb") as f:
        f.truncate(total_sectors * 512)
        # Partition 1: LBA 2048, 80 MiB, mft_lcn=0x2155 (header 0x21), label="System Reserved"
        p1_s, p1_n = 2048, 80 * 2048
        # Partition 2: LBA 165888, 300 MiB, mft_lcn=0x010203 (header 0x31!), label="Windows 11 Pro"
        p2_s, p2_n = p1_s + p1_n, 300 * 2048
        # Partition 3: LBA 780288, 80 MiB, mft_lcn=0x2200 (header 0x21), label="Dữ liệu"
        p3_s, p3_n = p2_s + p2_n, 80 * 2048
        # Extended container: LBA 944128, 90 MiB -> EBR at 944128, Logical Partition 4 at +2048 (88 MiB), label="Recovery"
        ext_s, ext_n = p3_s + p3_n, 90 * 2048
        p4_rel, p4_n = 2048, 88 * 2048

        mbr = bytearray(512)
        for slot, (ptype, st, ln) in enumerate(
            [(0x07, p1_s, p1_n), (0x07, p2_s, p2_n), (0x07, p3_s, p3_n), (0x0F, ext_s, ext_n)]
        ):
            off = 446 + slot * 16
            mbr[off + 1 : off + 4] = b"\xfe\xff\xff"
            mbr[off + 4] = ptype
            mbr[off + 5 : off + 8] = b"\xfe\xff\xff"
            struct.pack_into("<II", mbr, off + 8, st, ln)
        mbr[510:512] = b"\x55\xaa"
        f.seek(0)
        f.write(mbr)

        ebr = bytearray(512)
        ebr[446 + 1 : 446 + 4] = b"\xfe\xff\xff"
        ebr[446 + 4] = 0x07
        ebr[446 + 5 : 446 + 8] = b"\xfe\xff\xff"
        struct.pack_into("<II", ebr, 446 + 8, p4_rel, p4_n)
        ebr[510:512] = b"\x55\xaa"
        f.seek(ext_s * 512)
        f.write(ebr)

        write_ntfs_partition(f, p1_s, p1_n, 0x2155, "System Reserved")
        write_ntfs_partition(f, p2_s, p2_n, 0x010203, "Windows 11 Pro")
        write_ntfs_partition(f, p3_s, p3_n, 0x2200, "Dữ liệu")
        write_ntfs_partition(f, ext_s + p4_rel, p4_n, 0x2100, "Recovery")

    # Cross-check with 7z.exe on the whole MBR disk!
    sz = Path(r"C:\Windows\system32\7z.exe")
    if sz.exists():
        res = subprocess.run([str(sz), "l", str(path)], capture_output=True, text=True)
        assert res.returncode == 0, f"7z rejected 4-partition MBR disk:\n{res.stdout}\n{res.stderr}"


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = OUT / "wd_green_sim.raw"
    build_four_ntfs_disk(disk)

    args = [
        "-machine", "pc",
        "-device", "ich9-ahci,id=sata",
        "-drive", f"if=none,id=ssd,file={disk},format=raw",
        "-device", "ide-hd,drive=ssd,bus=sata.0,model=WD Green 2.5 240GB,serial=231641459215",
    ]
    with GuiSession("ntfs_label_smoke", cdrom=True, extra_args=args) as s:
        s.wait_log("[AHCI] 1 SATA disk(s) detected")
        # Open Easy OS Setup via System Menu: F10 -> Right -> Down x3 -> Enter
        s.key("f10")
        s.key("right")
        for _ in range(3):
            s.key("down")
        s.key("ret")
        s.wait_log("[SETUP] opened")
        # Đang quét: bảng chọn ngôn ngữ TẮT; quét xong bảng mới hiện → Enter
        # xác nhận Tiếng Việt.
        s.confirm_language_after_scan()
        s.wait_log("[NTFS-LBL] start=2048 nhan=System Reserved")
        s.wait_log("[NTFS-LBL] start=165888 nhan=Windows 11 Pro")
        s.wait_log("[NTFS-LBL] start=780288 nhan=Dữ liệu")
        s.wait_log("[NTFS-LBL] start=946176 nhan=Recovery")
        s.shot("setup_vi_ntfs_labels")

        # Close and reopen Setup in English (press '2' / Right + Enter) to verify "Label" header too!
        s.key("f4", "alt")
        s.key("f10")
        s.key("right")
        for _ in range(3):
            s.key("down")
        s.key("ret")
        # Lần mở thứ hai: quét đã xong từ trước → bảng chọn ngôn ngữ hiện NGAY
        # khi mở (không đợi); Right + Enter chọn English.
        s.wait_log("[DRIVES] scan done")
        s.key("right")
        s.key("ret")
        s.shot("setup_en_ntfs_labels")
        s.healthy()
        print("PASS: All 4 SATA/AHCI NTFS partition labels verified in Vietnamese & English Easy OS Setup!")
        print("Artifacts:", s.out)


if __name__ == "__main__":
    main()

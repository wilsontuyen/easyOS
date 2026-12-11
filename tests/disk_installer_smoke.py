"""End-to-end QEMU test for Easy OS Setup (Windows Setup partition manager + FAT32 + HDD boot)."""
import hashlib
import argparse
import struct
from pathlib import Path
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "disk_installer_smoke"


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def verify_fat32_partition(f, start_lba: int, sectors: int, expected_label: bytes):
    f.seek(start_lba * 512)
    bpb = f.read(512)
    assert bpb[510:512] == b"\x55\xaa", "Missing BPB 0x55AA"
    assert bpb[82:90] == b"FAT32   ", f"Unexpected FS type: {bpb[82:90]!r}"
    assert bpb[71:82] == expected_label, f"Expected label {expected_label!r}, got {bpb[71:82]!r}"
    bytes_per_sec = struct.unpack_from("<H", bpb, 11)[0]
    sec_per_clus = bpb[13]
    rsvd_sec = struct.unpack_from("<H", bpb, 14)[0]
    num_fats = bpb[16]
    tot_sec = struct.unpack_from("<I", bpb, 32)[0]
    fat_sz = struct.unpack_from("<I", bpb, 36)[0]
    root_clus = struct.unpack_from("<I", bpb, 44)[0]
    fsinfo_sec = struct.unpack_from("<H", bpb, 48)[0]
    bk_boot_sec = struct.unpack_from("<H", bpb, 50)[0]

    assert bytes_per_sec == 512
    assert rsvd_sec == 32 and num_fats == 2 and root_clus == 2
    assert fsinfo_sec == 1 and bk_boot_sec == 6
    assert tot_sec == sectors
    clusters = (tot_sec - rsvd_sec - num_fats * fat_sz) // sec_per_clus
    assert 65525 <= clusters < 0x0FFFFFF5, f"Invalid FAT32 cluster count: {clusters}"

    # Backup boot sector
    f.seek((start_lba + bk_boot_sec) * 512)
    assert f.read(512) == bpb, "Backup BPB mismatch"

    # FSInfo + Backup FSInfo
    f.seek((start_lba + fsinfo_sec) * 512)
    fsinfo = f.read(512)
    assert struct.unpack_from("<I", fsinfo, 0)[0] == 0x41615252
    assert struct.unpack_from("<I", fsinfo, 484)[0] == 0x61417272
    assert struct.unpack_from("<I", fsinfo, 508)[0] == 0xAA550000
    f.seek((start_lba + 7) * 512)
    assert f.read(512) == fsinfo, "Backup FSInfo mismatch"

    # FAT1 and FAT2 headers
    f.seek((start_lba + rsvd_sec) * 512)
    fat1 = f.read(512)
    f.seek((start_lba + rsvd_sec + fat_sz) * 512)
    fat2 = f.read(512)
    assert fat1 == fat2, "FAT1 and FAT2 mismatch"
    assert struct.unpack_from("<I", fat1, 0)[0] == 0x0FFFFFF8
    assert struct.unpack_from("<I", fat1, 8)[0] == 0x0FFFFFFF

    # Root directory entry check
    data_lba = start_lba + rsvd_sec + 2 * fat_sz
    f.seek(data_lba * 512)
    root = f.read(512)
    assert root[0:11] == expected_label
    assert root[32:43] == b"README  TXT"
    return data_lba, sec_per_clus


def type_text(s: GuiSession, text: str):
    for ch in text:
        s.key("spc" if ch == " " else ch.lower())


def open_setup_from_menu(s: GuiSession):
    s.key("f10")
    s.key("right")
    for _ in range(3):
        s.key("down")
    s.key("ret")
    s.wait_log("[SETUP] opened disks=")
    # Đang quét: bảng chọn ngôn ngữ TẮT (chỉ có lớp phủ "Đang quét ổ k/x");
    # quét xong bảng mới xuất hiện → Enter chọn Tiếng Việt.
    s.confirm_language_after_scan()


def main():
    global OUT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sata', action='store_true', help='Exercise AHCI DMA instead of IDE PIO')
    args = parser.parse_args()
    if args.sata:
        OUT = ROOT / 'Logs' / 'ahci_installer_smoke'
    label = OUT.name
    target = 4 if args.sata else 0
    OUT.mkdir(parents=True, exist_ok=True)
    disk0 = OUT / "test_disk0.raw"
    disk1 = OUT / "test_disk1.raw"

    # Create fresh test disks filled with distinct byte patterns (256 MiB and 128 MiB)
    disk0.write_bytes(b"\xa5" * (256 * 1024 * 1024))
    disk1.write_bytes(b"\x5a" * (128 * 1024 * 1024))
    disk0_initial = sha256(disk0)
    disk1_initial = sha256(disk1)

    ide_args = [
        "-machine", "pc",
        "-drive", f"file={disk0},if=ide,index=0,media=disk,format=raw",
        "-drive", f"file={disk1},if=ide,index=1,media=disk,format=raw",
    ]
    if args.sata:
        ide_args = [
            '-machine', 'pc', '-device', 'ich9-ahci,id=sata',
            '-drive', f'file={disk0},if=none,id=disk0,format=raw',
            '-device', 'ide-hd,drive=disk0,bus=sata.0',
            '-drive', f'file={disk1},if=none,id=disk1,format=raw',
            '-device', 'ide-hd,drive=disk1,bus=sata.1',
        ]

    # 1. Draft operations + Cancel must write ZERO bytes to any disk
    with GuiSession(label + "/cancel_check", cdrom=True, extra_args=ide_args) as s:
        if args.sata:
            s.wait_log('[AHCI] 2 SATA disk(s) detected')
        s.wait_log("[SETUP] payload ready bytes=")
        open_setup_from_menu(s)
        assert "[SETUP] opened disks=2" in s.log()
        s.shot("01_setup_initial")
        # Draft-only edits: tạo/xóa/tạo lại phân vùng 80 MiB — mọi thay đổi chỉ
        # trong RAM. LƯU Ý: Enter trên phân vùng TRINH (chưa có dữ liệu) cài
        # luôn không qua hộp XOA BO (từ 8aceb88), nên ở đây chỉ tạo/xóa rồi Esc.
        s.key("n")
        type_text(s, "80")
        s.key("ret")
        s.wait_log("[SETUP] created part=0")
        s.key("d")
        s.wait_log("[SETUP] deleted part=0")
        s.key("n")
        type_text(s, "80")
        s.key("ret")
        s.wait_log("[SETUP] created part=0")
        assert s.log().count("[SETUP] created part=0") >= 2
        assert "[SETUP] install started" not in s.log()
        s.key("esc")  # Close Setup window — draft chưa ghi gì xuống đĩa

    assert sha256(disk0) == disk0_initial, "Draft/canceled Setup modified disk0!"
    assert sha256(disk1) == disk1_initial, "Draft/canceled Setup modified disk1!"
    print("OK 1/4: Draft partition edits + cancel left 0 bytes changed on both disks")

    # 2. Split disk0 into 3 FAT32 partitions (80 MiB + 80 MiB + 50 MiB) + Unallocated tail, install to Part 1
    with GuiSession(label + "/install_iso", cdrom=True, extra_args=ide_args) as s:
        open_setup_from_menu(s)
        # Partition 1: 80 MiB
        s.key("n")
        s.shot("02_create_dialog")
        type_text(s, "80")
        s.key("ret")
        s.wait_log("mib=80")
        # Move to Unallocated, create Partition 2: 80 MiB
        s.key("down")
        s.key("n")
        type_text(s, "80")
        s.key("ret")
        # Move to Unallocated, create Partition 3: 50 MiB (triggers MBR Extended + EBR!)
        s.key("down")
        s.key("n")
        type_text(s, "50")
        s.key("ret")
        s.wait_log("[SETUP] created part=2")
        s.shot("03_three_partitions_and_unallocated")

        # Test Delete + Recreate on Partition 3 to verify live merging & recreation
        s.key("d")
        s.wait_log("[SETUP] deleted part=2")
        s.key("n")
        type_text(s, "50")
        s.key("ret")

        # Select Partition 1 (row 1, right below BootReserved row 0) and install.
        # Phân vùng vừa tạo là TRINH → Enter cài luôn, không qua hộp XOA BO.
        s.key("home")
        s.key("down")
        s.key("ret")
        s.wait_log(f"[SETUP] install started disk={target} target_part=0 parts=3")
        s.shot("04_install_started")
        s.wait_log(f"[SETUP] install complete disk={target} target_part=0 parts=3")
        s.shot("05_install_complete")
        # Pressing Esc on Done closes Setup AND removes Easy Setup from Desktop/Menu
        s.key("esc")
        s.wait_log("[SETUP] removed after install")
        s.shot("05b_setup_removed_after_install")

    assert sha256(disk1) == disk1_initial, "Installing to disk0 modified disk1!"

    # Inspect MBR, Extended EBR chain, and all 3 FAT32 filesystems on disk0
    with disk0.open("rb+") as f:
        mbr = f.read(512)
        assert mbr[510:512] == b"\x55\xaa"
        # Entry 1: BIOS stage-2 (0x20), Entry 2: active BIOS FAT16 boot (0x80, 0x0C)
        assert mbr[450] == 0x20
        assert mbr[462] == 0x80 and mbr[466] == 0x0C
        # Entry 3: Primary FAT32 Partition 1 (80 MiB)
        p1_type = mbr[478 + 4]
        p1_start, p1_sectors = struct.unpack_from("<II", mbr, 478 + 8)
        assert p1_type == 0x0C and p1_sectors == 80 * 2048
        # Entry 4: Extended LBA (0x0F) holding Partition 2 & Partition 3
        ext_type = mbr[494 + 4]
        ext_base, ext_sectors = struct.unpack_from("<II", mbr, 494 + 8)
        assert ext_type == 0x0F and ext_sectors > 0

        # Read EBR #1 (Partition 2)
        f.seek(ext_base * 512)
        ebr1 = f.read(512)
        assert ebr1[510:512] == b"\x55\xaa" and ebr1[446 + 4] == 0x0C
        p2_rel, p2_sectors = struct.unpack_from("<II", ebr1, 446 + 8)
        p2_start = ext_base + p2_rel
        next_rel, _ = struct.unpack_from("<II", ebr1, 462 + 8)
        assert ebr1[462 + 4] == 0x05

        # Read EBR #2 (Partition 3)
        ebr2_lba = ext_base + next_rel
        f.seek(ebr2_lba * 512)
        ebr2 = f.read(512)
        assert ebr2[510:512] == b"\x55\xaa" and ebr2[446 + 4] == 0x0C
        p3_rel, p3_sectors = struct.unpack_from("<II", ebr2, 446 + 8)
        p3_start = ebr2_lba + p3_rel
        assert p3_sectors == 50 * 2048

        verify_fat32_partition(f, p1_start, p1_sectors, b"EASY OS    ")
        p2_data_lba, p2_spc = verify_fat32_partition(f, p2_start, p2_sectors, b"EASY DATA 1")
        verify_fat32_partition(f, p3_start, p3_sectors, b"EASY DATA 2")

        # Write a user sentinel into cluster 5 of Partition 2 to test preservation across reinstall!
        sentinel_lba = p2_data_lba + 3 * p2_spc
        sentinel_payload = b"USER_DATA_SURVIVED_REINSTALL_100_PERCENT!" + b"\x00" * 471
        f.seek(sentinel_lba * 512)
        f.write(sentinel_payload)

    print("OK 2/4: MBR + Extended EBR + 3 FAT32 volumes verified on disk0; disk1 untouched")

    # 3. Boot directly from the installed disk WITHOUT ISO; Setup must be hidden.
    hdd_only_args = [
        "-machine", "pc",
        "-drive", f"file={disk0},if=ide,index=0,media=disk,format=raw",
        "-boot", "c",
    ]
    if args.sata:
        hdd_only_args = [
            '-machine', 'pc', '-device', 'ich9-ahci,id=sata',
            '-drive', f'file={disk0},if=none,id=disk0,format=raw',
            '-device', 'ide-hd,drive=disk0,bus=sata.0,bootindex=1', '-boot', 'c',
        ]
    with GuiSession(label + "/boot_hdd", cdrom=False, extra_args=hdd_only_args) as s:
        s.wait_log("[SETUP] no payload (disk boot) - setup hidden")
        s.shot("06_booted_from_hdd_no_setup_icon")
        # Double-clicking where Easy Setup used to be (60, 344) must NOT open Easy OS Setup
        s.click(60, 344)
        s.click(60, 344)
        assert all(w["kind"] != "Easy OS Setup" for w in s.windows().values()), "Setup should be gone on installed HDD!"

        if args.sata:
            s.wait_log('[AHCI] 1 SATA disk(s) detected')
        s.healthy()

    print('OK 3/4: Booted from installed HDD without ISO; Setup hidden; kernel healthy')

    # 4. Boot ISO again, Format ONLY Partition 1 and reinstall; verify Partition 2 sentinel survives!
    with GuiSession(label + "/reinstall_preserve", cdrom=True, extra_args=ide_args) as s:
        open_setup_from_menu(s)
        s.wait_log("parts=3 boot_installed=true")
        # Row 1 is Partition 1; mark Format [F] and reinstall. Partition 1 ĐÃ
        # có dữ liệu (existing_fat32) → Enter mở hộp XOA BO; gõ sai phải bị
        # chặn, gõ đúng mới ghi.
        s.key("home")
        s.key("down")
        s.key("f")
        s.wait_log("[SETUP] format_marked part=0")
        s.key("ret")
        s.wait_log(f"[SETUP] confirm target_disk={target} target_part=0")
        type_text(s, "wrong")
        s.key("ret")  # Must NOT start install
        assert "[SETUP] install started" not in s.log()
        s.key("esc")  # Cancel ConfirmErase
        s.wait_log("[SETUP] canceled")
        s.key("ret")
        type_text(s, "xoa bo")
        s.key("ret")
        s.wait_log(f"[SETUP] install complete disk={target} target_part=0 parts=3")

    with disk0.open("rb") as f:
        f.seek(sentinel_lba * 512)
        assert f.read(512) == sentinel_payload, "Reinstalling Partition 1 overwrote Partition 2 data!"

    print("OK 4/4: Reinstall + Format on Partition 1 preserved Partition 2 data sentinel intact")
    print("PASS: Easy OS Setup Windows-style Partition Manager + FAT32 + HDD Boot verified")
    print("Artifacts:", OUT)


if __name__ == "__main__":
    main()

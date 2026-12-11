"""Verify redesigned hard-drive icon, drive right-click context menu, and Drive Properties dialog in QEMU."""
from pathlib import Path
import re
from gui_session import GuiSession
from fat32_explorer_smoke import type_text

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "drive_properties_smoke"


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = OUT / "drive_props.raw"
    with disk.open("wb") as f:
        f.truncate(128 * 1024 * 1024)

    args = ["-drive", f"file={disk},if=ide,index=0,media=disk,format=raw"]
    with GuiSession("drive_properties_smoke/run", cdrom=True, extra_args=args) as s:
        # Clean desktop at boot -> double-click My System icon to open Easy Explorer
        assert len(s.windows()) == 0, f"Expected clean desktop, got {s.windows()}"
        s.click(68, 60)
        s.click(68, 60)
        assert 1 in s.windows(), "My System window did not open"
        # Quét ổ nền chạy ngay khi mở cửa sổ: chờ xong + Xác nhận hộp thoại tổng kết
        s.ack_scan_summary()

        # Create a 36 MiB FAT32 drive <THICH1>
        s.key("n")
        for _ in range(10):
            s.key("backspace")
        type_text(s, "36")
        s.key("down")
        type_text(s, "thich1")
        s.key("ret")
        s.wait_log("[DRIVE] created code=THICH1")
        # Tạo phân vùng tự chạy quét lại nền: chờ phiên quét sau tạo xong
        s.wait_log_count("[DRIVES] scan done", 2)

        # Write a file on <THICH1> so used space increases cleanly
        s.key("ret")
        s.key("f")
        s.key("ret")
        s.key("ret")
        type_text(s, "hello easy os")
        s.key("s", "ctrl")
        s.wait_log("[FS] saved name=note.txt bytes=13 persistent=true")
        s.key("esc")

        # Click "Drive List" on the left tree to return to Drive List view
        win = s.windows()[1]
        wx, wy, ww, wh = win["x"], win["y"], win["w"], win["h"]
        # Press Backspace to go to RAM or click Drive List in tree; let's click Drive List row in tree:
        # In DirectoryTree: row 0 = My System, children of ROOT, then Drive List, or open new My System window?
        # Easier: click My System row 0 at (wx + 60, wy + 125) to switch view_type = ExplorerView::Disks!
        s.click(wx + 60, wy + 125)
        img_list = s.shot("drive_list_new_icon")

        # Verify the drive icon at (wx + 25 + sidebar, wy + 124 + 16) has NO yellow folder color (0xF5, 0x9E, 0x0B)
        sidebar = max(168, min(220, ww * 27 // 100)) if ww >= 480 else 0
        ix, iy = wx + 25 + sidebar, wy + 124 + 16
        icon_pixels = [
            img_list.getpixel((x, y))[:3]
            for y in range(iy, iy + 20)
            for x in range(ix, ix + 24)
        ]
        assert (0xF5, 0x9E, 0x0B) not in icon_pixels, "Old yellow folder color still present in drive icon!"
        assert ((0xCB, 0xD5, 0xE1) in icon_pixels or (0xD6, 0xD6, 0xD6) in icon_pixels), "Metallic silver top plate missing in drive icon"
        assert (0x10, 0xB9, 0x81) in icon_pixels or (0x6E, 0xE7, 0xB7) in icon_pixels, "Emerald LED missing in drive icon"

        disk_before = disk.read_bytes()

        # Right-click the drive row in the right-hand Drive List pane
        row_cx = wx + sidebar + 120
        row_cy = wy + 124 + 26
        s.right_click(row_cx, row_cy)
        s.wait_log("[CTX MENU] drive code=THICH1")
        s.shot("drive_context_menu")

        # Parse menu coordinates from serial log and click row 2 ("Thuoc tinh")
        m = re.findall(r"\[CTX MENU\] drive code=THICH1 x=(\d+) y=(\d+)", s.log())[-1]
        mx, my = int(m[0]), int(m[1])
        s.click(mx + 80, my + 8 + 2 * 33 + 14)
        s.wait_log("[DRIVE] properties code=THICH1")
        prop_line = [ln for ln in s.log().splitlines() if "[DRIVE] properties code=THICH1" in ln][-1]
        assert "space_ok=true" in prop_line, prop_line
        created_val = int(re.search(r"created=(\d+)", prop_line).group(1))
        assert created_val > 0, f"Expected non-zero creation timestamp, got {prop_line}"

        s.shot("drive_properties_dialog")

        # Close dialog with Esc and also test right-clicking <THICH1> in the left DirectoryTree!
        s.key("esc")
        # Expand Drive List if needed or right-click mounted <THICH1> in left tree:
        # Since <THICH1> was mounted earlier, drive_list_open is True!
        s.healthy()

        # Viewing drive properties must be 100% read-only on disk
        assert disk.read_bytes() == disk_before, "Viewing drive properties modified disk bytes!"

    print("PASS: new metallic hard-drive icon verified, right-click menu + Thuoc tinh dialog verified, read-only confirmed")
    print("Artifacts:", OUT / "run")


if __name__ == "__main__":
    main()

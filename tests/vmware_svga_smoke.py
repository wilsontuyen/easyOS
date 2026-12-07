"""Verify VMware SVGA II (0x15AD:0x0405) ISO boot, FIFO SVGA_CMD_UPDATE rendering, and mode switching."""
import time
from gui_session import GuiSession


def open_display_settings(s):
    s.right_click(s.width - 15, 60)
    for _ in range(3):
        s.key("down")
    s.key("ret")


def assert_non_black(frame, label):
    # Sample pixels across desktop, icons, and taskbar to confirm SVGA_CMD_UPDATE flushed GFB to host surface.
    colors = set()
    w, h = frame.size
    for y in range(8, h, max(1, h // 24)):
        for x in range(8, w, max(1, w // 32)):
            colors.add(frame.getpixel((x, y)))
    non_black = [c for c in colors if c != (0, 0, 0)]
    assert len(non_black) >= 8, f"{label}: screen is blank/black (distinct colors={colors})"


def main():
    with GuiSession("vmware_svga_smoke", cdrom=True, vga="vmware") as s:
        s.wait_log("[DISPLAY] adapter=VMware SVGA II")
        desktop = s.shot("01_vmware_boot_1280x720")
        assert desktop.size == (1280, 720), f"Unexpected initial size: {desktop.size}"
        assert_non_black(desktop, "1280x720 boot desktop")

        # Test resolution switching via Display Properties on VMware SVGA II: 1024x768 -> 1920x1080 -> 1280x720
        for index, (width, height) in [(2, (1024, 768)), (6, (1920, 1080)), (3, (1280, 720))]:
            open_display_settings(s)
            for _ in range(7):
                s.key("up")
            for _ in range(index):
                s.key("down")
            s.key("ret")
            s.wait_log(f"[DISPLAY] applied {width} x {height}")
            time.sleep(0.4)
            s.width, s.height = width, height
            s.pointer = (min(s.pointer[0], width - 1), min(s.pointer[1], height - 1))
            frame = s.shot(f"mode_{width}x{height}")
            assert frame.size == (width, height), f"Expected {(width, height)}, got {frame.size}"
            assert_non_black(frame, f"mode {width}x{height}")
            s.healthy()

        print("PASS: VMware SVGA II (0x15AD:0x0405) ISO boot, FIFO flush, and resolution switching!")


if __name__ == "__main__":
    main()

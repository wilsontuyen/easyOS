"""Verify i8042 Set-2->Set-1 keyboard translation and bottom Easy OS menu mouse reachability
after rebooting into a higher saved resolution (e.g. 1920x1080 over 1280x720 boot mode)."""
from pathlib import Path
import time
from gui_session import GuiSession
from fat32_explorer_smoke import type_text

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "kbd_and_bottom_menu_smoke"


def send_chord(s: GuiSession, keys):
    def ev(k, down):
        return {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": k}}}

    events = [ev(k, True) for k in keys] + [ev(k, False) for k in reversed(keys)]
    s.qmp("input-send-event", events=events)
    time.sleep(0.25)
    s.healthy()


def final_enter(s: GuiSession):
    s.qmp(
        "input-send-event",
        events=[
            {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": "ret"}}},
            {"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": "ret"}}},
        ],
    )


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = OUT / "kbd_screen.raw"
    with disk.open("wb") as f:
        f.truncate(128 * 1024 * 1024)

    args = ["-drive", f"file={disk},if=ide,index=0,media=disk,format=raw"]
    with GuiSession("kbd_and_bottom_menu_smoke/run", allow_reboot=True, cdrom=True, extra_args=args) as s:
        s.wait_log("[POWER] ACPI pm1a=")
        assert "sw_set2=false" in s.log(), s.log()[-1000:]

        # 1. Open Easy Note via Ctrl+Alt+LeftShift and verify typing letters/digits/symbols works accurately
        send_chord(s, ["ctrl", "alt", "shift"])
        s.wait_log("[SYSTEM MENU] opened (rescue)")
        s.key("down")
        s.key("right")
        s.key("ret")
        s.wait_log("kind=Easy Note")
        type_text(s, "abcxyz 12390")
        s.key("s", "ctrl")
        s.wait_log("[FS] saved name=note1.txt bytes=12")
        send_chord(s, ["alt", "f4"])
        s.wait_log("[WM] closed id=1 count=0")

        # 2. Switch to 1920x1080 (HIGHER than boot 1280x720!) and create <A1> so 1920x1080 is saved on disk
        send_chord(s, ["ctrl", "alt", "shift"])
        s.key("right")
        s.key("end")
        s.key("ret")
        s.wait_log("[DISPLAY] mo cai dat man hinh")
        s.key("down")
        for _ in range(8):
            s.key("down")
        s.key("ret")
        s.wait_log("[DISPLAY] applied 1920 x 1080")
        s.width, s.height = 1920, 1080

        send_chord(s, ["ctrl", "alt", "shift"])
        s.key("right")
        s.key("ret")
        s.wait_log("kind=My System")
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key("n")
        for _ in range(10):
            s.key("backspace")
        type_text(s, "36")
        s.key("ret")
        s.wait_log("[DRIVE] created code=A1")
        s.wait_log_count("[DRIVES] scan done", 2)  # Quét lại nền sau tạo xong
        s.wait_log("[DISPLAY] saved mode 1920x1080 seq=1")
        send_chord(s, ["alt", "f4"])

        # 3. Reboot via Alt+F4 -> Restart
        send_chord(s, ["alt", "f4"])
        s.wait_log("[POWER DIALOG] opened via Alt+F4")
        s.key("up")
        boots = s.log().count("[KBD] ready:")
        final_enter(s)
        deadline = time.monotonic() + 35
        while s.log().count("[KBD] ready:") <= boots:
            assert time.monotonic() < deadline, "Reboot timed out"
            s.healthy()
            time.sleep(0.1)

        s.wait_log("[DISPLAY] restored saved resolution 1920 x 1080")
        s.wait_log("[DISPLAY] active GUI viewport=1920x1080")
        shot = s.shot("rebooted_1920x1080")
        assert shot.size == (1920, 1080), f"Expected 1920x1080, got {shot.size}"
        s.width, s.height = 1920, 1080
        s.pointer = (960, 540)

        # 4. Drag mouse all the way down to y = 1064 and click Easy OS menu WITHOUT opening Display Settings!
        before_menu = s.log().count("[SYSTEM MENU] opened")
        s.click(48, 1064)
        deadline = time.monotonic() + 5
        while s.log().count("[SYSTEM MENU] opened") <= before_menu:
            assert time.monotonic() < deadline, (
                "Mouse could not reach bottom Easy OS button at (48, 1064) after reboot! Log:\n" + s.log()[-1500:]
            )
            time.sleep(0.05)
        s.shot("bottom_menu_clicked_at_1920x1080")
        s.healthy()

    print("PASS: i8042 Set2->Set1 keyboard verified + 1920x1080 bottom Easy OS menu clickable immediately on boot!")


if __name__ == "__main__":
    main()

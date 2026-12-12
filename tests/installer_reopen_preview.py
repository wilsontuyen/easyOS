"""Xem trước luồng mở Cài đặt: lần 1 có lớp phủ quét, lần 2 dùng cache.

Boot QEMU với 2 ổ nhỏ bị giới hạn tốc độ đọc (throttle), mở Setup bằng menu,
chụp liên tục trong lúc quét lần đầu; sau khi quét xong đóng cửa sổ (Esc) và
mở lại — lần 2 phải vào thẳng bảng chọn ngôn ngữ từ cache, KHÔNG lớp phủ,
KHÔNG quét lại (assert không có dòng "[DRIVES] scan begin" thứ hai).
"""
import time
from pathlib import Path

from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "installer_reopen_preview"


def raw_shot(s, name):
    path = OUT / (name + ".ppm")
    s.qmp("screendump", filename=str(path))
    from PIL import Image
    with Image.open(path) as image:
        frame = image.convert("RGB")
        frame.save(OUT / (name + ".png"))
        return frame


def open_setup(s):
    s.key("f10")
    s.key("right")
    for _ in range(3):
        s.key("down")
    s.key("ret")
    s.wait_log("[SETUP] opened disks=")


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk0 = OUT / "preview_disk0.raw"
    disk1 = OUT / "preview_disk1.raw"
    disk0.write_bytes(b"\x00" * (256 * 1024 * 1024))
    disk1.write_bytes(b"\x11" * (128 * 1024 * 1024))
    args = [
        # Giới hạn tốc độ đọc (throttle 4 KiB/s) để quét diễn ra chậm như ổ
        # HDD thật — chụp kịp khung có lớp phủ "Đang quét ổ k/x".
        "-drive", f"file={disk0},if=ide,index=0,media=disk,format=raw,throttling.bps-total=4096",
        "-drive", f"file={disk1},if=ide,index=1,media=disk,format=raw,throttling.bps-total=4096",
    ]
    with GuiSession("installer_reopen_preview", cdrom=True, extra_args=args) as s:
        # LẦN 1: mở Setup, chụp dồn nhiều khung trong lúc quét (lớp phủ).
        open_setup(s)
        for i in range(10):
            frame = raw_shot(s, f"first_scan_{i}")
            if "[DRIVES] scan done" in s.log():
                break
            time.sleep(0.15)
        s.wait_log("[DRIVES] scan done")
        time.sleep(0.3)
        raw_shot(s, "first_language")
        s.key("ret")  # Tiếng Việt
        time.sleep(0.3)
        raw_shot(s, "first_main")
        begins_after_first = s.log().count("[DRIVES] scan begin")
        # Đóng (Esc) rồi mở LẦN 2: phải vào thẳng bảng chọn ngôn ngữ từ cache.
        s.key("esc")
        time.sleep(0.4)
        open_setup(s)
        raw_shot(s, "second_immediate")
        time.sleep(0.5)
        raw_shot(s, "second_after_500ms")
        begins = s.log().count("[DRIVES] scan begin")
        assert begins == begins_after_first, (
            f"Lần 2 ĐÃ quét lại: scan begin {begins_after_first} -> {begins}")
        print(f"OK: scan begin x{begins} (lần 2 dùng cache, không quét lại)")
        s.healthy()
    print("Artifacts:", OUT)


if __name__ == "__main__":
    main()

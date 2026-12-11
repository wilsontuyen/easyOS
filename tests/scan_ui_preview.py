"""Chụp ảnh lớp phủ "Đang quét ổ k/x" và hộp thoại tổng kết quét (bằng chứng UI).

Boot QEMU, mở My System bằng double-click, chụp NGAY 2 khung: trong lúc quét
(không đợi) và khi hộp thoại tổng kết hiện ra; rồi Xác nhận và thoát.
"""
import json
import socket
import subprocess
import time
from pathlib import Path

from gui_session import GuiSession
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "scan_ui_preview"


def raw_shot(s, name):
    """Screendump QMP trực tiếp (không sleep 0.65s của shot()) để bắt khung quét."""
    path = OUT / (name + ".ppm")
    s.qmp("screendump", filename=str(path))
    from PIL import Image
    with Image.open(path) as image:
        frame = image.convert("RGB")
        frame.save(OUT / (name + ".png"))
        return frame


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = OUT / "preview.raw"
    with disk.open("wb") as f:
        f.truncate(512 * 1024 * 1024)
    args = ["-drive", f"file={disk},if=ide,index=0,media=disk,format=raw"]
    with GuiSession("scan_ui_preview", cdrom=True, extra_args=args) as s:
        s.click(68, 60)
        s.click(68, 60)
        # Khung 1: NGAY sau khi cửa sổ mở — lớp phủ "Đang quét ổ 1/x..." (nếu
        # quét đã xong quá nhanh thì khung này là danh sách trống, bỏ qua).
        for attempt in range(6):
            frame = raw_shot(s, f"scanning_{attempt}")
            s.scan_frame = frame
            if "[DRIVES] scan done" in s.log():
                break
        # Khung 2: hộp thoại tổng kết "Máy bạn có x ổ và y phân vùng".
        s.wait_log("[DRIVES] scan done")
        time.sleep(0.3)
        raw_shot(s, "summary_dialog")
        s.key("ret")  # Xác nhận
        time.sleep(0.3)
        raw_shot(s, "after_confirm")
        s.healthy()
    print("Artifacts:", OUT)


if __name__ == "__main__":
    main()

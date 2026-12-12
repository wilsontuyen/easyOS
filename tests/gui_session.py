"""Small QMP harness shared by desktop GUI regressions."""
import json
from pathlib import Path
import re
import socket
import subprocess
import time
from PIL import Image
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]


class GuiSession:
    def __init__(self, label, log_self_test=False, allow_reboot=False, cdrom=False, extra_args=(), crash_self_test=False, on_qmp_ready=None, english_default=False, vga="std"):
        self.out = ROOT / "Logs" / label
        self.out.mkdir(parents=True, exist_ok=True)
        self.image = build_image(log_self_test=log_self_test, build_log=self.out / "build.log", crash_self_test=crash_self_test, english_default=english_default)
        self.allow_reboot = allow_reboot
        self.cdrom = cdrom
        self.extra_args = list(extra_args)
        self.on_qmp_ready = on_qmp_ready
        self.vga = vga
        if cdrom: self.image = self.image.parent / "easyos.iso"
        self.serial = self.out / "serial.log"
        self.serial.write_text("")
        self.connection = self.stream = self.process = None
        self.pointer = None

    def __enter__(self):
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        self.errors = (self.out / "qemu.log").open("wb")
        media = (["-cdrom", str(self.image), "-boot", "d"] if self.cdrom
                 else ([] if self.extra_args else ["-drive", "format=raw,snapshot=on,file=" + str(self.image)]))
        self.process = subprocess.Popen([
            str(ROOT / "qemu" / "qemu-system-x86_64.exe"),
            *media,
            *self.extra_args,
            "-m", "256M", "-vga", self.vga, "-display", "none",
            *([] if self.allow_reboot else ["-no-reboot"]),
            "-serial", "file:" + str(self.serial), "-monitor", "none",
            "-qmp", "tcp:127.0.0.1:{},server=on,wait=off".format(port),
        ], stdout=self.errors, stderr=self.errors)
        try:
            deadline = time.monotonic() + 15
            while True:
                try:
                    self.connection = socket.create_connection(("127.0.0.1", port), timeout=10)
                    break
                except OSError:
                    if time.monotonic() > deadline or self.process.poll() is not None:
                        raise AssertionError("QEMU failed to start: " + str(self.out))
                    time.sleep(0.1)
            self.stream = self.connection.makefile("rwb")
            assert "QMP" in json.loads(self.stream.readline())
            self.qmp("qmp_capabilities")
            if self.on_qmp_ready is not None:
                self.on_qmp_ready(self)
            self.wait_log("[KBD] ready:")
            initial = self.shot("desktop")
            self.width, self.height = initial.size
            self.pointer = (self.width // 2, self.height // 2)
            return self
        except BaseException:
            self.__exit__(None, None, None)
            raise

    def __exit__(self, *args):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=5)
        if self.stream:
            try: self.stream.close()
            except OSError: pass
        if self.connection: self.connection.close()
        self.errors.close()

    def log(self):
        return self.serial.read_text(encoding="utf-8", errors="replace")

    def healthy(self):
        log = self.log()
        assert "[KERNEL PANIC]" not in log and "[EXCEPTION #" not in log, log[-2500:]
        assert self.process.poll() is None, "QEMU exited unexpectedly: " + log[-1200:]

    def wait_log(self, marker):
        deadline = time.monotonic() + 60
        while marker not in self.log():
            self.healthy()
            if time.monotonic() > deadline: raise AssertionError("Missing " + marker)
            time.sleep(0.1)

    def wait_log_count(self, marker, count):
        """Chờ marker xuất hiện đủ `count` lần (mỗi phiên quét ổ nền xong log một lần)."""
        deadline = time.monotonic() + 60
        while self.log().count(marker) < count:
            self.healthy()
            if time.monotonic() > deadline:
                raise AssertionError("Missing %s x%d" % (marker, count))
            time.sleep(0.1)

    def ack_scan_summary(self):
        """Chờ quét ổ nền hoàn tất rồi bấm Enter xác nhận hộp thoại tổng kết
        "Máy bạn có x ổ và y phân vùng" (Explorer) — cửa sổ chỉ nhận phím sau
        khi xác nhận."""
        self.wait_log("[DRIVES] scan done")
        self.key("ret")

    def confirm_language_after_scan(self):
        """Installer: trong lúc quét bảng chọn ngôn ngữ bị TẮT (chỉ có lớp phủ
        "Đang quét ổ k/x"); quét xong bảng mới xuất hiện — chờ rồi Enter chọn
        Tiếng Việt."""
        self.wait_log("[DRIVES] scan done")
        self.key("ret")

    def qmp(self, command, **arguments):
        self.stream.write((json.dumps({"execute": command, "arguments": arguments}) + "\n").encode())
        self.stream.flush()
        while True:
            line = self.stream.readline()
            assert line, "QMP disconnected: " + self.log()[-2000:]
            reply = json.loads(line)
            if "error" in reply: raise AssertionError(reply)
            if "return" in reply: return reply["return"]

    def key(self, key, modifier=None):
        before = self.log().count("[KBD] scancode=")
        events = []
        def event(key, down):
            return {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": key}}}
        if modifier: events.append(event(modifier, True))
        events.extend([event(key, True), event(key, False)])
        if modifier: events.append(event(modifier, False))
        self.qmp("input-send-event", events=events)
        extended = key in ("home", "end", "pgup", "pgdn", "left", "right", "up", "down", "delete")
        expected = before + (4 if extended else 2) + (2 if modifier else 0)
        deadline = time.monotonic() + 10
        while self.log().count("[KBD] scancode=") < expected:
            self.healthy()
            if time.monotonic() > deadline: raise AssertionError("Keyboard event was not consumed: " + key)
            time.sleep(0.01)
        self.healthy()

    def move(self, dx, dy):
        self.qmp("input-send-event", events=[
            {"type": "rel", "data": {"axis": "x", "value": dx}},
            {"type": "rel", "data": {"axis": "y", "value": dy}}])
        time.sleep(0.06)
        if self.pointer:
            x, y = self.pointer
            x += dx * (2 if abs(dx) <= 2 else 3)
            y += dy * (2 if abs(dy) <= 2 else 3)
            self.pointer = (max(0, min(self.width - 1, x)), max(0, min(self.height - 1, y)))

    def point(self, x, y):
        for _ in range(64):
            px, py = self.pointer
            if abs(x - px) <= 2 and abs(y - py) <= 2: return
            def delta(value):
                if abs(value) <= 2: return 0
                return max(-50, min(50, int(value / 3)))
            self.move(delta(x - px), delta(y - py))
        raise AssertionError("Mouse did not reach target")

    def button(self, down, name="left"):
        self.qmp("input-send-event", events=[{"type": "btn", "data": {"down": down, "button": name}}])
        time.sleep(0.12)

    def click(self, x, y):
        self.point(x, y)
        self.button(True, "left")
        self.button(False, "left")

    def right_click(self, x, y):
        self.point(x, y)
        self.button(True, "right")
        self.button(False, "right")

    def shot(self, name, device=None):
        time.sleep(0.65)
        self.healthy()
        path = self.out / (name + ".ppm")
        arguments = {"filename": str(path)}
        if device:
            # Chụp một console cụ thể (VD: virtio-gpu khi std VGA vẫn là console chính).
            arguments.update(device=device, head=0)
        self.qmp("screendump", **arguments)
        with Image.open(path) as image:
            frame = image.convert("RGB")
            frame.save(self.out / (name + ".png"))
            return frame

    def windows(self):
        windows = {}
        for line in self.log().splitlines():
            if "[OK] Khởi động Kernel x86_64" in line:
                windows.clear()
            opened = re.search(r"\[WM\] opened id=(\d+) slot=(\d+) kind=(.*?) x=(\d+) y=(\d+) count=(\d+)", line)
            moved = re.search(r"\[WM\] moved id=(\d+) x=(\d+) y=(\d+)", line)
            resized = re.search(r"\[WM\] resized id=(\d+) maximized=(true|false) x=(\d+) y=(\d+) w=(\d+) h=(\d+)", line)
            minimized = re.search(r"\[WM\] (minimized|unminimized) id=(\d+)", line)
            closed = re.search(r"\[WM\] closed id=(\d+)", line)
            if opened:
                ident, slot, kind, x, y, _ = opened.groups()
                windows[int(ident)] = dict(slot=int(slot), kind=kind, x=int(x), y=int(y),
                                           w=min(760, self.width - 40), h=min(520, self.height - 40),
                                           minimized=False, maximized=False)
            elif moved and int(moved[1]) in windows:
                windows[int(moved[1])].update(x=int(moved[2]), y=int(moved[3]))
            elif resized and int(resized[1]) in windows:
                ident, maximized, x, y, w, h = resized.groups()
                windows[int(ident)].update(x=int(x), y=int(y), w=int(w), h=int(h), maximized=maximized == 'true')
            elif minimized and int(minimized[2]) in windows:
                windows[int(minimized[2])]['minimized'] = minimized[1] == 'minimized'
            elif closed: windows.pop(int(closed[1]), None)
        return windows

    def focus(self, ident):
        # Key release is consumed before a structural desktop repaint starts.
        # Let that repaint finish before a short PS/2 click, which QEMU can coalesce.
        time.sleep(0.7)
        windows = self.windows()
        ordered = sorted(windows, key=lambda key: windows[key]["slot"])
        width = min(144, max(1, (self.width - 104 - 378 - 6) // len(ordered)))
        self.click(104 + ordered.index(ident) * width + width // 2, self.height - 16)
        deadline = time.monotonic() + 10
        while True:
            focus = re.findall(r"\[WM\] (?:focused id=|opened id=)(\d+)", self.log())
            if focus and int(focus[-1]) == ident: return
            self.healthy()
            if time.monotonic() > deadline:
                self.shot("focus_failed")
                raise AssertionError("Could not focus window {} (pointer model {})".format(ident, self.pointer))
            time.sleep(0.02)

    def content(self, frame, ident, address=False):
        window = self.windows()[ident]
        x, y = window["x"], window["y"]
        w = window['w']
        if address: return frame.crop((x + 14, y + 74, x + w - 14, y + 102)).tobytes()
        return frame.crop((x + 26, y + 86, x + w - 60, y + 190)).tobytes()

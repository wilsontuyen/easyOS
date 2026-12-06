"""Build and run the headless QEMU regression for PS/2 input.

Usage: python tests/ps2_smoke.py [--image bios.img] [--qemu qemu-system-x86_64]
Requires Pillow for framebuffer comparisons. Artifacts are written to Logs/ps2_smoke/.
"""

import argparse
import json
from pathlib import Path
import re
import socket
import subprocess
import time

from PIL import Image
from qemu_image import build_image


ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "ps2_smoke"
KEYS = {
    "a": (0x1E,), "b": (0x30,), "f": (0x21,), "s": (0x1F,), "n": (0x31,),
    "ret": (0x1C,), "backspace": (0x0E,), "esc": (0x01,),
    "shift": (0x2A,), "ctrl": (0x1D,),
    "left": (0xE0, 0x4B), "right": (0xE0, 0x4D),
    "up": (0xE0, 0x48), "down": (0xE0, 0x50),
    "home": (0xE0, 0x47), "end": (0xE0, 0x4F),
    "pgup": (0xE0, 0x49), "pgdn": (0xE0, 0x51),
    "delete": (0xE0, 0x53),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--qemu", default=str(ROOT / "qemu" / "qemu-system-x86_64.exe"))
    parser.add_argument("--context-self-test", action="store_true", help="Run the thread regression before GUI testing")
    args = parser.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    image = args.image or build_image(args.context_self_test, OUT / "build.log")
    serial = OUT / "serial.log"
    serial.write_text("")
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    expected = []
    with (OUT / "qemu.log").open("wb") as errors:
        process = subprocess.Popen([
            args.qemu, "-drive", "format=raw,snapshot=on,file=" + str(image.resolve()),
            "-m", "256M", "-vga", "std", "-display", "none", "-no-reboot",
            "-serial", "file:" + str(serial), "-monitor", "none",
            "-qmp", "tcp:127.0.0.1:{},server=on,wait=off".format(port),
        ], stdout=errors, stderr=errors)
        try:
            deadline = time.monotonic() + 10
            while True:
                try:
                    connection = socket.create_connection(("127.0.0.1", port), timeout=5)
                    break
                except OSError:
                    if time.monotonic() > deadline or process.poll() is not None:
                        raise RuntimeError("QEMU failed to start; see " + str(OUT / "qemu.log"))
                    time.sleep(0.1)
            with connection, connection.makefile("rwb") as stream:
                assert "QMP" in json.loads(stream.readline())

                def qmp(command, **arguments):
                    stream.write((json.dumps({"execute": command, "arguments": arguments}) + "\n").encode())
                    stream.flush()
                    while True:
                        reply = json.loads(stream.readline())
                        if "error" in reply:
                            raise RuntimeError(reply)
                        if "return" in reply:
                            return reply["return"]

                qmp("qmp_capabilities")
                deadline = time.monotonic() + 30
                while "[KBD] ready:" not in serial.read_text(errors="replace"):
                    boot_log = serial.read_text(errors="replace")
                    if "[KERNEL PANIC]" in boot_log:
                        raise AssertionError(boot_log[boot_log.index("[KERNEL PANIC]"):])
                    if time.monotonic() > deadline:
                        raise AssertionError("Keyboard initialization did not complete")
                    time.sleep(0.1)
                time.sleep(0.3)
                assert "[TIMER TEST] RAX preserved across IRQ entry" in serial.read_text(errors="replace")

                def event(key, down):
                    code = list(KEYS[key])
                    if not down:
                        code[-1] |= 0x80
                    expected.extend(code)
                    return {"type": "key", "data": {
                        "down": down, "key": {"type": "qcode", "data": key}}}

                def tap(key, modifier=None):
                    events = []
                    if modifier:
                        events.append(event(modifier, True))
                    events.extend([event(key, True), event(key, False)])
                    if modifier:
                        events.append(event(modifier, False))
                    qmp("input-send-event", events=events)
                    time.sleep(0.08)

                def screenshot(name):
                    time.sleep(0.6)
                    path = OUT / (name + ".ppm")
                    qmp("screendump", filename=str(path))
                    with Image.open(path) as frame:
                        result = frame.copy()
                        result.save(OUT / (name + ".png"))
                        return result

                def editor_origin():
                    matches = re.findall(r"\[WM\] opened id=\d+ slot=\d+ kind=Notepad x=(\d+) y=(\d+)",
                                         serial.read_text(errors="replace"))
                    assert matches, "No Notepad window was opened"
                    return tuple(map(int, matches[-1]))

                initial = screenshot("desktop")
                # Create a blank note.txt, select it with arrows, and open it.
                tap("f")
                tap("ret")
                first_file = screenshot("explorer_first")
                width, height = first_file.size
                wx = (width - min(760, width - 40)) // 2
                wy = (height - min(520, height - 40)) // 2
                explorer_x, explorer_y = wx, wy
                list_rect = (wx + 204, wy + 112, wx + 740, wy + 470)
                def list_pixels(frame):
                    return frame.crop(list_rect).tobytes()

                tap("end")
                last_file = list_pixels(screenshot("explorer_end"))
                assert last_file != list_pixels(first_file), "Explorer End did not select last file"
                tap("home")
                assert list_pixels(screenshot("explorer_home")) == list_pixels(first_file)
                tap("pgdn")
                assert list_pixels(screenshot("explorer_page_down")) == last_file
                tap("pgup")
                assert list_pixels(screenshot("explorer_page_up")) == list_pixels(first_file)
                for _ in range(5):
                    tap("down")
                tap("ret")
                blank = screenshot("blank_notepad")
                assert initial.tobytes() != blank.tobytes(), "Keyboard did not open Notepad"
                width, height = blank.size
                wx, wy = editor_origin()
                text_rect = (wx + 26, wy + 86, wx + 700, wy + 200)

                def text_pixels(frame):
                    return frame.crop(text_rect).tobytes()

                for key in ("home", "end", "pgup", "pgdn"):
                    tap(key)
                tap("home", "ctrl")
                tap("end", "ctrl")
                assert text_pixels(screenshot("empty_navigation")) == text_pixels(blank)
                tap("a", "ctrl")
                tap("delete")
                tap("backspace")
                assert text_pixels(screenshot("empty_selection_delete")) == text_pixels(blank)
                tap("a")
                lowercase = text_pixels(screenshot("lowercase"))
                assert lowercase != text_pixels(blank), "Typed character was not rendered"
                tap("backspace")
                tap("a", "shift")
                assert text_pixels(screenshot("uppercase")) != lowercase, "Shift did not uppercase"
                tap("backspace")
                tap("a")
                assert text_pixels(screenshot("shift_released")) == lowercase, "Shift remained pressed"
                tap("s", "ctrl")
                tap("backspace")
                tap("a")
                assert text_pixels(screenshot("ctrl_released")) == lowercase, "Ctrl remained pressed"

                # Selecting only changes the highlight; arrows and Esc cancel it.
                tap("a", "ctrl")
                selected = text_pixels(screenshot("ctrl_a"))
                assert selected != lowercase, "Ctrl+A did not highlight text"
                tap("a", "ctrl")
                assert text_pixels(screenshot("select_all_again")) == selected
                tap("right")
                assert text_pixels(screenshot("selection_cancelled")) == lowercase
                tap("a", "ctrl")
                tap("esc")
                assert text_pixels(screenshot("selection_escape")) == lowercase

                tap("a", "ctrl")
                tap("left")
                tap("delete")  # Forward Delete at the beginning.
                tap("delete")  # Empty document: no underflow or out-of-bounds read.
                assert text_pixels(screenshot("forward_delete")) == text_pixels(blank)
                tap("a")
                for key in ("ret", "b", "b", "ret", "a"):
                    tap(key)
                tap("a", "ctrl")
                screenshot("multiline_selection")
                tap("delete")
                assert text_pixels(screenshot("delete_selection")) == text_pixels(blank)
                for key in ("a", "ret", "b"):
                    tap(key)
                tap("a", "ctrl")
                tap("backspace")
                assert text_pixels(screenshot("backspace_selection")) == text_pixels(blank)
                for key in ("a", "ret", "b"):
                    tap(key)
                tap("a", "ctrl")
                tap("ret")  # Replace the selection with a newline.
                tap("home", "ctrl")
                tap("delete")
                assert text_pixels(screenshot("newline_replacement")) == text_pixels(blank)
                for key in ("a", "ret", "b"):
                    tap(key)
                tap("a", "ctrl")
                tap("a")
                assert text_pixels(screenshot("typing_replaces_selection")) == lowercase

                # Fill all 512 bytes, then replace the selection despite capacity.
                tap("a", "ctrl")
                tap("delete")
                for _ in range(128):
                    events = []
                    for _ in range(4):
                        events.extend([event("b", True), event("b", False)])
                    qmp("input-send-event", events=events)
                    time.sleep(0.08)
                full_buffer = text_pixels(screenshot("full_buffer"))
                tap("b")
                assert text_pixels(screenshot("full_buffer_limit")) == full_buffer
                tap("a", "ctrl")
                tap("a")
                assert text_pixels(screenshot("full_buffer_replaced")) == lowercase
                for key in ("ret", "b", "b", "b", "b", "ret", "ret", "a", "b"):
                    tap(key)
                multiline = text_pixels(screenshot("multiline"))
                tap("home")
                assert text_pixels(screenshot("line_home")) != multiline, "Home did not move the caret"
                tap("end")
                assert text_pixels(screenshot("line_end")) == multiline, "End did not reach line end"
                tap("home", "ctrl")
                document_start = text_pixels(screenshot("document_home"))
                assert document_start != multiline
                tap("end", "ctrl")
                assert text_pixels(screenshot("document_end")) == multiline
                tap("pgup")
                tap("pgup")  # Clamp safely at the start.
                assert text_pixels(screenshot("page_up_start")) == document_start
                tap("pgdn")
                tap("pgdn")  # Clamp safely at the end.
                assert text_pixels(screenshot("page_down_end")) == multiline
                for _ in range(24):
                    tap("a", "ctrl")
                    tap("up")
                    tap("down")
                tap("down")
                tap("down")
                assert text_pixels(screenshot("navigation_stress")) == multiline, "Navigation corrupted the document"
                for _ in range(len("\nbbbb\n\nab")):
                    tap("backspace")
                assert text_pixels(screenshot("navigation_cleaned")) == lowercase, "Multiline editing failed"

                # A document taller than the viewport must scroll with the caret.
                added_text = "\n" + "ab\n" * 32 + "b"
                for char in added_text:
                    tap("ret" if char == "\n" else char)
                scrolled_bottom = text_pixels(screenshot("scrolled_bottom"))
                tap("pgup")
                scrolled_up = text_pixels(screenshot("scrolled_page_up"))
                assert scrolled_up != scrolled_bottom, "Page Up did not scroll"
                tap("pgdn")
                assert text_pixels(screenshot("scrolled_page_down")) == scrolled_bottom, "Page Down did not restore the page"
                tap("home", "ctrl")
                scrolled_top = text_pixels(screenshot("scrolled_top"))
                assert scrolled_top != scrolled_bottom, "Ctrl+Home did not reveal the first line"
                tap("end", "ctrl")
                assert text_pixels(screenshot("scrolled_end")) == scrolled_bottom
                tap("a", "ctrl")
                assert text_pixels(screenshot("scrolled_selection")) != scrolled_bottom
                tap("end", "ctrl")
                for _ in added_text:
                    tap("backspace")
                assert text_pixels(screenshot("scroll_cleaned")) == lowercase, "Scrolling changed the document"

                # More than one queue wrap, including alternating producer/consumer activity.
                for _ in range(80):
                    tap("b")
                for _ in range(80):
                    tap("backspace")
                assert text_pixels(screenshot("queue_wrapped")) == lowercase, "Queue lost/reordered bytes"
                tap("left")
                tap("b")
                tap("right")
                tap("backspace")
                tap("backspace")
                tap("a")
                assert text_pixels(screenshot("arrows")) == lowercase, "Arrow editing failed"
                tap("ret")
                tap("b")
                tap("up")
                tap("down")
                tap("backspace")
                tap("backspace")
                assert text_pixels(screenshot("enter_backspace")) == lowercase, "Line editing failed"

                # Save, close, reopen: check the actual file content survived Ctrl+S.
                tap("a", "ctrl")
                tap("s", "ctrl")
                tap("esc")  # Cancel selection before closing the editor.
                tap("esc")
                tap("ret")
                wx, wy = editor_origin()
                text_rect = (wx + 26, wy + 86, wx + 700, wy + 200)
                assert text_pixels(screenshot("reopened")) == lowercase, "Save/reopen failed"
                tap("esc")

                def move(dx, dy):
                    qmp("input-send-event", events=[
                        {"type": "rel", "data": {"axis": "x", "value": dx}},
                        {"type": "rel", "data": {"axis": "y", "value": dy}},
                    ])
                    time.sleep(0.25)

                # Keep each delta within a PS/2 packet's range; large injected
                # movements can remain pending inside QEMU's mouse device.
                for _ in range(5):
                    move(-100, -100)
                remaining_x, remaining_y = (explorer_x + 165) // 3, (explorer_y + 50) // 3
                while remaining_x or remaining_y:
                    dx, dy = min(50, remaining_x), min(50, remaining_y)
                    move(dx, dy)
                    remaining_x -= dx
                    remaining_y -= dy
                before_click = screenshot("before_mouse_click")
                for down in (True, False):
                    qmp("input-send-event", events=[
                        {"type": "btn", "data": {"down": down, "button": "left"}}])
                    time.sleep(0.1)
                dialog = screenshot("mouse_dialog")
                assert before_click.tobytes() != dialog.tobytes(), "Mouse click did not open file dialog"
                tap("esc")
                assert screenshot("mouse_dialog_closed").tobytes() != dialog.tobytes(), "Esc did not close dialog"

                # More entries than one Explorer page, including mouse selection
                # on the second page after keyboard navigation.
                for length in range(1, 14):
                    tap("n")
                    for _ in range(length):
                        tap("a")
                    tap("ret")
                tap("end")
                second_page = list_pixels(screenshot("explorer_second_page"))
                tap("pgup")
                assert list_pixels(screenshot("explorer_previous_page")) != second_page
                tap("pgdn")
                assert list_pixels(screenshot("explorer_next_page")) == second_page
                # Mouse currently rests on the +File toolbar button; move right into file list.
                move(30, 26)
                for down in (True, False):
                    qmp("input-send-event", events=[
                        {"type": "btn", "data": {"down": down, "button": "left"}}])
                    time.sleep(0.1)
                clicked_second_page = list_pixels(screenshot("explorer_second_page_click"))
                tap("home")
                first_page = list_pixels(screenshot("explorer_home_many_files"))
                for _ in range(12):
                    tap("down")
                assert list_pixels(screenshot("explorer_second_page_keyboard")) == clicked_second_page, "Mouse selected the wrong page entry"
                tap("home")
                tap("pgup")
                assert list_pixels(screenshot("explorer_page_up_limit")) == first_page
                move(-30, -26)  # Restore the pointer position used by second_page.
                tap("end")
                tap("pgdn")
                assert list_pixels(screenshot("explorer_page_down_limit")) == second_page
                tap("ret")
                empty_folder = list_pixels(screenshot("empty_folder"))
                for key in ("home", "end", "pgup", "pgdn"):
                    tap(key)
                assert list_pixels(screenshot("empty_folder_navigation")) == empty_folder

                log = serial.read_text(errors="replace")
                actual = [int(code, 16) for code in re.findall(r"\[KBD\] scancode=0x([0-9A-F]{2})", log)]
                assert actual == expected, "Scan code mismatch: got {} bytes, expected {}".format(len(actual), len(expected))
                assert "[KERNEL PANIC]" not in log and "[EXCEPTION #" not in log
                qmp("quit")
                process.wait(timeout=5)
                print("PASS: timer RAX preservation; {} scan code bytes; Ctrl+A highlighting, Delete/Backspace, selection replacement including full buffer, navigation, scrolling, modifiers, save/reopen, mouse click".format(len(actual)))
                print("Artifacts: " + str(OUT))
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)


if __name__ == "__main__":
    main()

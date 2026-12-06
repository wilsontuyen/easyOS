"""Exercise System Log with actual boot events (--normal) or test fixtures."""
import argparse
from gui_session import GuiSession


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--normal", action="store_true")
    args = parser.parse_args()
    label = "system_log_smoke/" + ("normal" if args.normal else "fixtures")
    with GuiSession(label, log_self_test=not args.normal) as s:
        if not args.normal:
            s.wait_log("[LOG TEST] PASS ring wrap, level filters, clamped pages, UTF-8 truncation")
        s.click(60, 246)
        s.key("ret")
        viewer = max(s.windows())
        assert s.windows()[viewer]["kind"] == "System Log"
        rect = s.windows()[viewer]
        x, y = rect["x"], rect["y"]
        w, h = min(760, s.width - 40), min(520, s.height - 40)
        region = (x + 14, y + 102, x + w - 14, y + h - 90)
        def body(frame): return frame.crop(region).tobytes()
        opened = s.shot("opened")
        if not args.normal:
            s.wait_log("[LOG TEST] Live event appended")
            assert body(s.shot("live_update")) != body(opened)
        s.key("i")
        info = s.shot("info")
        s.key("w")
        warning = s.shot("warning")
        s.key("e")
        error = s.shot("error")
        assert body(info) != body(warning)
        if args.normal:
            assert body(warning) == body(error), "Expected empty Warn/Error views"
        else:
            def colored(frame, target):
                return sum(1 for pixel in frame.crop(region).getdata()
                           if max(abs(pixel[i] - target[i]) for i in range(3)) <= 16)
            for frame, own, other in [
                (info, (3, 105, 161), (185, 28, 28)),
                (warning, (161, 98, 7), (3, 105, 161)),
                (error, (185, 28, 28), (161, 98, 7)),
            ]:
                assert colored(frame, own) > 10 and colored(frame, other) == 0
        s.key("a")
        s.key("end")
        tail = body(s.shot("tail"))
        s.key("pgup")
        assert body(s.shot("previous_page")) != tail
        s.key("pgdn")
        assert body(s.shot("next_page")) == tail
        s.key("home")
        first = body(s.shot("first"))
        s.key("pgup")
        assert body(s.shot("first_limit")) == first
        s.key("end")
        s.key("down")
        assert body(s.shot("last_limit")) == tail
        s.key("f")
        on = s.shot("follow_on")
        s.key("f")
        off = s.shot("follow_off")
        footer = (x + w - 174, y + h - 74, x + w - 16, y + h - 48)
        assert on.crop(footer).tobytes() != off.crop(footer).tobytes()
        s.key("end")
        s.click(x + 140, y + 55)
        assert body(s.shot("mouse_info")) == body(info)
        s.key("r")
        assert body(s.shot("refresh")) == body(info)
        s.click(x + w - 17, y + 16)
        s.shot("closed")
        assert viewer not in s.windows()
        for key in ("f", "ret", "end", "ret", "a"): s.key(key)
        note = max(s.windows())
        text = s.content(s.shot("unsaved_note"), note)
        s.click(60, 246)
        s.click(60, 246)
        log_window = max(s.windows())
        assert s.windows()[log_window]["kind"] == "System Log"
        s.shot("over_notepad")
        s.key("esc")
        assert log_window not in s.windows() and note in s.windows()
        assert s.content(s.shot("restored_note"), note) == text
        s.healthy()
        print("PASS: System Log level filters, paging, live follow, mouse, refresh, independent window and editor preservation")
        print("Artifacts: " + str(s.out))


if __name__ == "__main__": main()

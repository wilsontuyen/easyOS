"""Exercise menu, confirmation, actual reset and ACPI poweroff through a BIOS ISO."""
import time
from gui_session import GuiSession


def final_enter(s):
    s.qmp("input-send-event", events=[
        {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": "ret"}}},
        {"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": "ret"}}},
    ])


def main():
    with GuiSession("system_menu_smoke", allow_reboot=True, cdrom=True) as s:
        s.wait_log("[POWER] ACPI pm1a=")
        desktop = s.shot("desktop")
        s.click(48, s.height - 16)
        menu = s.shot("system_menu")
        assert menu.tobytes() != desktop.tobytes()
        menu_y = s.height - 32 - 6 - 214
        # Hover opens System; crossing into the child menu keeps it open.
        s.point(110, menu_y + 8 + 17)
        system = s.shot("system_submenu")
        assert system.tobytes() != menu.tobytes()
        sub_y = min(menu_y + 8, s.height - 38 - (16 + 6 * 38))
        s.click(370, sub_y + 8 + 2 * 38 + 17)
        viewer = max(s.windows())
        assert s.windows()[viewer]["kind"] == "System Log"
        s.key("esc")
        assert viewer not in s.windows()
        s.key("f10")
        # Clicking outside dismisses without activating the window underneath.
        s.click(s.width - 12, 12)
        s.key("f10")
        s.key("down")
        # Clicking the Notes parent opens its submenu without launching an app.
        before = set(s.windows())
        s.click(110, menu_y + 8 + 38 + 17)
        s.shot("notes_submenu")
        assert set(s.windows()) == before
        s.key("left")
        s.key("right")
        s.key("ret")
        note = max(s.windows())
        assert s.windows()[note]["kind"] == "Easy Note"
        s.key("a")
        text = s.content(s.shot("unsaved_note"), note)
        s.key("f10")
        s.key("end")
        s.key("ret")
        s.shot("shutdown_confirmation")
        s.key("n", "ctrl")
        s.key("b")
        assert max(s.windows()) == note, "Modal leaked Ctrl+N"
        s.key("ret")  # Cancel is the default, to avoid accidental data loss.
        assert s.content(s.shot("cancel_preserved_note"), note) == text
        assert "[POWER] Shutdown requested" not in s.log()
        s.key("f10")
        s.key("end")
        s.key("up")
        s.key("ret")
        s.shot("restart_confirmation")
        s.key("esc")
        assert s.content(s.shot("escape_preserved_note"), note) == text
        s.key("f10")
        s.key("end")
        s.key("up")
        s.key("ret")
        s.key("right")
        boots = s.log().count("[KBD] ready:")
        final_enter(s)
        deadline = time.monotonic() + 35
        while s.log().count("[KBD] ready:") <= boots:
            assert time.monotonic() < deadline, "Restart did not boot again: " + s.log()[-2200:]
            s.healthy()
            time.sleep(0.1)
        assert "[POWER] Restart requested" in s.log()
        s.pointer = (s.width // 2, s.height // 2)
        s.shot("restarted_desktop")
        assert not s.windows(), "Restart kept old GUI state"
        # Choose Shutdown with the mouse, then confirm with the mouse.
        s.click(48, s.height - 16)
        s.click(110, menu_y + 8 + 3 * 38 + 2 * 12 + 17)
        s.shot("shutdown_after_restart")
        x, y = (s.width - 464) // 2, (s.height - 212) // 2
        s.point(x + 330, y + 174)
        # A combined press/release can be coalesced by the PS/2 mouse sampler.
        # The process exits on button-down, so there is no guest left to release into.
        s.button(True)
        assert s.process.wait(timeout=15) == 0
        log = s.log()
        assert "[POWER] Shutdown requested" in log
        assert "[KERNEL PANIC]" not in log and "[EXCEPTION #" not in log
        print("PASS: BIOS ISO boot; hover/click submenus, keyboard navigation and separator skipping; modal isolation, cancel and unsaved buffer; real restart; ACPI shutdown")
        print("Artifacts: " + str(s.out))


if __name__ == "__main__": main()

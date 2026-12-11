"""Native multi-window regression. Tests GUI instances, not Ring 3 processes."""
from gui_session import GuiSession


def newest(session): return max(session.windows())


def main():
    with GuiSession("windows_smoke") as s:
        if not s.windows():
            s.click(68, 60)
            s.click(68, 60)
            s.wait_log("opened id=1")
        first = newest(s)
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        root = s.content(s.shot("initial_root"), first, address=True)
        s.key("n", "ctrl")
        second = newest(s)
        assert len(s.windows()) == 2
        s.focus(first)
        s.key("down")
        s.key("ret")
        documents = s.content(s.shot("first_documents"), first, address=True)
        assert documents != root
        s.focus(second)
        assert s.content(s.shot("second_root"), second, address=True) == root
        s.focus(first)
        assert s.content(s.shot("first_still_documents"), first, address=True) == documents

        # Desktop double-click creates an independent blank editor.
        s.click(60, 156)
        s.click(60, 156)
        note_a = newest(s)
        assert s.windows()[note_a]["kind"] == "Notepad"
        for _ in range(2): s.key("a")
        aa = s.content(s.shot("note_a_aa"), note_a)
        s.key("n", "ctrl")
        note_b = newest(s)
        blank = s.content(s.shot("note_b_blank"), note_b)
        assert blank != aa
        for _ in range(2): s.key("b")
        bb = s.content(s.shot("note_b_bb"), note_b)
        assert bb != aa and bb != blank
        s.key("s", "ctrl")
        s.focus(note_a)
        assert s.content(s.shot("note_a_preserved"), note_a) == aa
        s.key("a")
        aaa = s.content(s.shot("note_a_aaa"), note_a)
        assert aaa != aa
        s.key("s", "ctrl")
        s.focus(note_b)
        assert s.content(s.shot("note_b_preserved"), note_b) == bb
        s.key("tab", "alt")
        s.shot("alt_tab")
        assert "[WM] focused id={}".format(first) == [
            line for line in s.log().splitlines() if line.startswith("[WM] focused id=")][-1]
        s.key("backspace")
        assert s.content(s.shot("alt_tab_keyboard_route"), first, address=True) == root
        assert len(s.windows()) == 4

        s.focus(note_a)
        rect = s.windows()[note_a]
        s.point(rect["x"] + 120, rect["y"] + 16)
        s.button(True)
        s.point(170, 96)
        s.button(False)
        moved = s.windows()[note_a]
        assert abs(moved["x"] - 50) <= 3 and abs(moved["y"] - 80) <= 3
        assert s.content(s.shot("dragged_note"), note_a) == aaa
        s.focus(note_b)
        s.key("f4", "alt")
        assert note_b not in s.windows() and note_a in s.windows()
        assert s.content(s.shot("closed_one_editor"), note_a) == aaa

        # Reopen the two saved files through the second Explorer.
        s.focus(second)
        s.key("end")
        s.key("ret")
        reopened_b = newest(s)
        assert s.content(s.shot("saved_b"), reopened_b) == bb
        s.key("esc")
        s.key("up")
        s.key("ret")
        reopened_a = newest(s)
        assert s.content(s.shot("saved_a"), reopened_a) == aaa
        s.key("b")  # A second view of the same file has its own edit buffer.
        s.focus(note_a)
        assert s.content(s.shot("same_file_independent_buffer"), note_a) == aaa
        s.focus(reopened_a)
        s.key("esc")

        s.focus(second)
        while len(s.windows()) < 8: s.key("n", "ctrl")
        limited = set(s.windows())
        s.key("n", "ctrl")
        s.wait_log("WM: window limit reached (8)")
        assert set(s.windows()) == limited
        s.shot("capacity_8")
        last = newest(s)
        rect = s.windows()[last]
        s.click(rect["x"] + 743, rect["y"] + 16)
        assert last not in s.windows() and len(s.windows()) == 7
        s.key("n", "ctrl")
        assert len(s.windows()) == 8 and newest(s) > last
        s.focus(note_a)
        assert s.content(s.shot("capacity_preserved_editor"), note_a) == aaa

        for ident in list(s.windows()):
            if ident != note_a:
                s.focus(ident)
                s.key("f4", "alt")
        assert set(s.windows()) == {note_a}
        assert s.content(s.shot("last_editor"), note_a) == aaa
        s.key("n", "ctrl")
        empty_note = newest(s)
        assert s.content(s.shot("new_editor_after_close"), empty_note) == blank
        s.key("f4", "alt")
        s.key("f4", "alt")
        assert not s.windows()
        s.shot("all_closed")
        s.key("n", "ctrl")
        explorer = newest(s)
        assert s.windows()[explorer]["kind"] == "My Computer"

        # An editor must not overwrite a different file reusing a deleted node.
        for key in ("f", "ret", "end", "ret", "a"): s.key(key)
        deleted_editor = newest(s)
        unsaved = s.content(s.shot("deleted_file_editor"), deleted_editor)
        s.focus(explorer)
        for key in ("d", "f", "ret"): s.key(key)
        s.focus(deleted_editor)
        s.key("s", "ctrl")
        assert s.content(s.shot("deleted_save_blocked"), deleted_editor) == unsaved
        s.focus(explorer)
        s.key("end")
        s.key("ret")
        replacement = newest(s)
        assert s.content(s.shot("replacement_not_overwritten"), replacement) == blank

        # A folder removed/reused from another Explorer must not keep a stale handle.
        for ident in list(s.windows()):
            s.focus(ident)
            s.key("f4", "alt")
        s.key("n", "ctrl")
        old_folder = newest(s)
        s.key("down")
        s.key("ret")
        assert s.content(s.shot("folder_before_delete"), old_folder, address=True) == documents
        s.key("n", "ctrl")
        other_explorer = newest(s)
        for key in ("down", "d", "n", "a", "ret"): s.key(key)
        s.focus(old_folder)
        assert s.content(s.shot("folder_deleted_reused"), old_folder, address=True) == root
        for key in ("f", "ret", "end", "ret"): s.key(key)
        assert s.windows()[newest(s)]["kind"] == "Notepad"
        s.healthy()
        print("PASS: independent Explorer/Notepad windows, focus, z-order, drag, shortcuts, close, saved files, 8-window limit, deleted-file/folder guards")
        print("Artifacts: " + str(s.out))


if __name__ == "__main__": main()

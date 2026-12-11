"""Exercise caption minimize/maximize/restore and minimized-window routing."""
import time
from gui_session import GuiSession


def main():
    with GuiSession('window_controls_smoke', cdrom=True) as s:
        def wait(predicate):
            deadline = time.monotonic() + 15
            while not predicate():
                s.healthy()
                assert time.monotonic() < deadline, s.log()[-2000:]
                time.sleep(0.05)
        def caption(ident, control):
            time.sleep(0.7)
            rect = s.windows()[ident]
            offset = {'min': 72, 'max': 44, 'close': 16}[control]
            s.click(rect['x'] + rect['w'] - offset, rect['y'] + 16)
        def geometry(ident):
            r = s.windows()[ident]
            return tuple(r[key] for key in ('x', 'y', 'w', 'h'))
        def bar(frame): return frame.crop((0, s.height - 32, s.width - 100, s.height)).tobytes()

        explorer = 1
        s.click(68, 60)
        s.click(68, 60)
        s.wait_log('opened id=1')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key('backspace')  # Drive list -> RAM files.
        root = s.content(s.shot('root_before_minimize'), explorer, address=True)
        for key in ('f10', 'down', 'right', 'ret'):
            s.key(key)  # Phụ trợ -> Ghi chú.
        s.wait_log('kind=Easy Note')
        note = max(s.windows())
        s.key('a')
        s.key('a')
        original = geometry(note)
        text = s.content(s.shot('note_before_minimize'), note)
        caption(note, 'min')
        wait(lambda: s.windows()[note]['minimized'])
        s.key('down')
        s.key('ret')
        assert s.windows()[note]['minimized']
        minimized = s.shot('minimized_note')
        assert s.content(minimized, explorer, address=True) != root, 'Minimized editor kept keyboard focus'
        s.focus(note)
        assert not s.windows()[note]['minimized'] and geometry(note) == original
        assert s.content(s.shot('restored_note'), note) == text

        caption(note, 'max')
        wait(lambda: s.windows()[note]['maximized'])
        assert geometry(note) == (0, 0, s.width, s.height - 32)
        s.point(180, 16)
        maximized = s.shot('maximized_note')
        s.key('b')
        s.key('s', 'ctrl')
        assert bar(s.shot('maximized_after_typing')) == bar(maximized), 'Repaint damaged taskbar'
        caption(note, 'min')
        wait(lambda: s.windows()[note]['minimized'])
        assert s.windows()[note]['maximized']
        s.shot('minimized_maximized_note')
        s.focus(note)
        assert geometry(note) == (0, 0, s.width, s.height - 32)
        caption(note, 'max')
        wait(lambda: not s.windows()[note]['maximized'])
        assert geometry(note) == original
        s.key('backspace')
        assert s.content(s.shot('normal_note_preserved'), note) == text

        # Reflow a wrapped line on resize, then restore the exact original viewport/caret.
        s.key('a', 'ctrl')
        s.key('delete')
        for _ in range(120): s.key('a')
        wrapped = s.content(s.shot('wrapped_normal'), note)
        caption(note, 'max')
        wait(lambda: s.windows()[note]['maximized'])
        s.shot('wrapped_maximized')
        caption(note, 'max')
        wait(lambda: not s.windows()[note]['maximized'])
        assert s.content(s.shot('wrapped_restored'), note) == wrapped
        s.key('a', 'ctrl')
        s.key('a')
        s.key('a')
        assert s.content(s.shot('wrapped_cleaned'), note) == text

        # Explorer keeps its folder and selection across maximize/restore.
        s.focus(explorer)
        folder = s.content(s.shot('explorer_before_maximize'), explorer, address=True)
        explorer_rect = geometry(explorer)
        caption(explorer, 'max')
        wait(lambda: s.windows()[explorer]['maximized'])
        s.key('end')
        s.shot('maximized_explorer')
        caption(explorer, 'max')
        wait(lambda: not s.windows()[explorer]['maximized'])
        assert geometry(explorer) == explorer_rect
        assert s.content(s.shot('explorer_restored'), explorer, address=True) == folder

        # Closing the last visible window must not focus an invisible, minimized editor.
        s.focus(note)
        caption(note, 'min')
        wait(lambda: s.windows()[note]['minimized'])
        caption(explorer, 'close')
        wait(lambda: explorer not in s.windows())
        assert set(s.windows()) == {note} and s.windows()[note]['minimized']
        s.key('b')
        s.shot('only_minimized_desktop')
        s.key('tab', 'alt')
        wait(lambda: not s.windows()[note]['minimized'])
        assert s.content(s.shot('alt_tab_restored'), note) == text

        # The System Log also resizes, and its live repaint leaves the taskbar intact.
        s.key('f10')
        s.key('right')
        s.key('down')
        s.key('ret')
        log = max(s.windows())
        assert s.windows()[log]['kind'] == 'System Log'
        log_rect = geometry(log)
        caption(log, 'max')
        wait(lambda: s.windows()[log]['maximized'])
        s.point(180, 16)
        log_maximized = s.shot('maximized_system_log')
        s.key('w')
        assert bar(s.shot('maximized_log_filtered')) == bar(log_maximized)
        caption(log, 'min')
        wait(lambda: s.windows()[log]['minimized'])
        s.focus(log)
        caption(log, 'max')
        wait(lambda: not s.windows()[log]['maximized'])
        assert geometry(log) == log_rect
        s.shot('system_log_restored')
        s.healthy()
        print('PASS: caption buttons for Explorer/Notepad/System Log; minimize and taskbar/Alt+Tab restore; maximize geometry; editor preservation; taskbar redraw; hidden-window focus')
        print('Artifacts:', s.out)


if __name__ == '__main__': main()

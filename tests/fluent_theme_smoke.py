"""Real-QEMU repaint checks for the Fluent theme and a clean-start desktop."""
import time
from gui_session import GuiSession


def main():
    with GuiSession('fluent_theme_smoke', cdrom=True) as s:
        assert not s.windows()
        desktop = s.shot('wallpaper')
        assert desktop.getpixel((s.width // 2, s.height // 2)) != desktop.getpixel((s.width - 20, 20))

        # Open Ghi chú through Phụ trợ, without relying on removed desktop icons.
        for key in ('f10', 'down', 'right', 'ret'):
            s.key(key)
        s.wait_log('kind=Easy Note')
        note = max(s.windows())
        original = s.windows()[note].copy()
        x, y, w, h = (original[k] for k in ('x', 'y', 'w', 'h'))
        s.point(180, 16)
        before = s.shot('note')

        def corners(frame):
            return tuple(frame.crop(box).tobytes() for box in (
                (x, y, x + 8, y + 8), (x + w - 8, y, x + w, y + 8),
                (x, y + h - 8, x + 8, y + h), (x + w - 8, y + h - 8, x + w, y + h)))

        # Partial repaint must not blend a second shadow over the previous frame.
        for _ in range(8):
            s.key('a')
            s.key('backspace')
        repainted = s.shot('note_after_partial_repaints')
        assert corners(repainted) == corners(before), 'Rounded corners accumulated alpha'
        shadow = (x + w, y + 20, x + w + 16, y + h - 20)
        assert repainted.crop(shadow).tobytes() == before.crop(shadow).tobytes(), 'Shadow darkened on partial repaint'

        def wait(predicate):
            deadline = time.monotonic() + 15
            while not predicate():
                s.healthy()
                assert time.monotonic() < deadline, s.log()[-2000:]
                time.sleep(0.05)

        def caption(offset):
            r = s.windows()[note]
            s.click(r['x'] + r['w'] - offset, r['y'] + 16)

        caption(44)
        wait(lambda: s.windows()[note]['maximized'])
        r = s.windows()[note]
        assert (r['x'], r['y'], r['w'], r['h']) == (0, 0, s.width, s.height - 32)
        s.point(180, 16)
        maximized = s.shot('maximized')
        s.key('b')
        changed = s.shot('maximized_after_typing')
        bar = (0, s.height - 32, s.width - 138, s.height)
        assert changed.crop(bar).tobytes() == maximized.crop(bar).tobytes(), 'Typing damaged taskbar'
        caption(44)
        wait(lambda: not s.windows()[note]['maximized'])
        s.point(180, 16)
        assert corners(s.shot('restored')) == corners(before)

        caption(72)
        wait(lambda: s.windows()[note]['minimized'])
        s.shot('minimized')
        s.key('tab', 'alt')
        wait(lambda: not s.windows()[note]['minimized'])
        s.point(180, 16)
        assert corners(s.shot('unminimized')) == corners(before)

        for key in ('f10', 'right'):
            s.key(key)
        s.shot('system_menu_vietnamese')
        s.key('down')
        s.key('down')
        s.key('ret')
        s.wait_log('kind=System Log')
        s.shot('system_log_vietnamese')
        s.key('f4', 'alt')
        s.key('f4', 'alt')
        assert not s.windows()

        # Repaint both a small framebuffer and a Full HD framebuffer.
        for index, (width, height) in ((0, (640, 480)), (6, (1920, 1080))):
            for key in ('f10', 'right', 'down', 'down', 'down', 'down', 'ret'):
                s.key(key)
            for _ in range(7):
                s.key('up')
            for _ in range(index):
                s.key('down')
            s.key('ret')
            s.wait_log(f'[DISPLAY] applied {width} x {height}')
            s.width, s.height = width, height
            s.pointer = (min(s.pointer[0], width - 1), min(s.pointer[1], height - 1))
            resized = s.shot(f'desktop_{width}x{height}')
            assert resized.size == (width, height)
            assert resized.getpixel((width // 2, height // 2)) != resized.getpixel((width - 20, 20))
            s.click(40, height - 16)
            s.shot(f'menu_{width}x{height}')
            s.key('esc')
        s.healthy()
    print('PASS: Fluent wallpaper at 640/1280/1920, stable rounded corners/shadows, maximize/restore/minimize, taskbar repaint, Vietnamese menus/log viewer')


if __name__ == '__main__':
    main()

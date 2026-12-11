"""fatal_screen/emergency_screen must use the framebuffer stride and the real 7x16 glyph grid,
including after a runtime resolution change (stale stride used to shear the text)."""
import time
from gui_session import GuiSession


def panic(s):
    events = []
    for key, down in [('ctrl', True), ('k', True), ('k', False), ('ctrl', False)]:
        events.append({'type': 'key', 'data': {'down': down, 'key': {'type': 'qcode', 'data': key}}})
    s.qmp('input-send-event', events=events)
    deadline = time.monotonic() + 15
    while '[KERNEL PANIC]' not in s.log():
        assert time.monotonic() < deadline, s.log()[-2000:]
        time.sleep(0.05)
    time.sleep(0.5)


def panic_shot(s, name):
    """GuiSession.shot() refuses to run after a panic, so dump the screen directly."""
    from PIL import Image
    path = s.out / (name + '.ppm')
    s.qmp('screendump', filename=str(path))
    with Image.open(path) as image:
        frame = image.convert('RGB')
        frame.save(s.out / (name + '.png'))
        return frame


def main():
    with GuiSession('fatal_screen_stride_smoke/default', cdrom=True, crash_self_test=True) as s:
        panic(s)
        shot = panic_shot(s, 'panic_default')
        # Orange border pixel and dark band must exist at the very top-left.
        assert shot.getpixel((10, 0))[0] > 0xC0 and shot.getpixel((10, 0))[2] < 0x70, shot.getpixel((10, 0))
        assert shot.getpixel((8, 8)) == (0x14, 0x12, 0x18), shot.getpixel((8, 8))

    with GuiSession('fatal_screen_stride_smoke/resized', cdrom=True, crash_self_test=True) as s:
        # Switch to 1024x768 through the Display dialog (F10 -> Right -> ... -> Display), then panic.
        for key in ('f10', 'right', 'down', 'down', 'down', 'ret'):
            s.key(key)
        for _ in range(7):
            s.key('up')
        s.key('down'); s.key('down')
        s.key('ret')
        s.wait_log('[DISPLAY] applied 1024 x 768')
        s.width, s.height = 1024, 768
        panic(s)
        shot = panic_shot(s, 'panic_1024x768')
        assert shot.size == (1024, 768), shot.size
        assert shot.getpixel((10, 0))[0] > 0xC0 and shot.getpixel((10, 0))[2] < 0x70
        assert shot.getpixel((8, 8)) == (0x14, 0x12, 0x18), shot.getpixel((8, 8))
    print('PASS: panic screen draws correctly with real stride at boot size and after resize')


if __name__ == '__main__':
    main()

"""Switch an open desktop between Vietnamese and English, then boot the English ISO."""
from pathlib import Path
import shutil
import struct
from gui_session import GuiSession
from fat32_explorer_smoke import fixture, START, RESERVED, FAT_SIZE, DATA
from utf8_gui_smoke import records

ROOT = Path(__file__).resolve().parents[1]


def language_dialog(s):
    for key in ('f10', 'right', 'end', 'ret'):
        s.key(key)


def main():
    out = ROOT / 'Logs/language_smoke'
    out.mkdir(parents=True, exist_ok=True)
    disk = out / 'names.raw'
    fixture(disk)
    with disk.open('r+b') as f:
        for fat in (START + RESERVED, START + RESERVED + FAT_SIZE):
            f.seek(fat * 512 + 3 * 4)
            f.write(struct.pack('<I', 0x0fffffff))
        f.seek(DATA * 512)
        f.write(records('Máy tính', b'MAYTIN~1   ', 3, True))
    original_disk = disk.read_bytes()
    with GuiSession('language_smoke/switch', cdrom=True, extra_args=[
            '-drive', f'file={disk},if=ide,index=0,format=raw']) as s:
        s.wait_log('[LANG] initial code=vi')
        s.click(68, 60)
        s.click(68, 60)
        s.wait_log('kind=My System')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key('ret')
        s.wait_log('[FAT32] mounted disk=0')
        s.point(180, 16)
        vi = s.shot('computer_vi')
        window = s.windows()[1]
        x, y = window['x'], window['y']
        name_box = (x + 244, y + 125, x + 314, y + 141)
        original_name = vi.crop(name_box).tobytes()

        language_dialog(s)
        s.shot('language_dialog_vi')
        s.key('down')
        # Cancel must leave the active language unchanged.
        s.key('esc')
        assert '[LANG] changed code=en' not in s.log()
        language_dialog(s)
        s.key('down')
        s.key('ret')
        s.wait_log('[LANG] changed code=en')
        s.point(180, 16)
        en = s.shot('computer_en')
        assert en.crop(name_box).tobytes() == original_name, 'Language switch translated a user folder name'
        title_box = (x + 14, y + 8, x + 150, y + 25)
        assert en.crop(title_box).tobytes() != vi.crop(title_box).tobytes(), 'Open window title did not change'
        toolbar = (x + 14, y + 39, x + 654, y + 63)
        assert en.crop(toolbar).tobytes() != vi.crop(toolbar).tobytes(), 'Open toolbar did not change'
        s.key('f10')
        s.key('right')
        s.shot('system_menu_en')
        s.key('esc')
        s.key('esc')
        # Keyboard routing stays intact while changing language.
        language_dialog(s)
        s.shot('language_dialog_en')
        s.key('up')
        s.key('ret')
        s.wait_log('[LANG] changed code=vi')
        s.point(180, 16)
        restored = s.shot('computer_vi_restored')
        assert restored.crop(title_box).tobytes() == vi.crop(title_box).tobytes()
        assert restored.crop(toolbar).tobytes() == vi.crop(toolbar).tobytes()
        assert restored.crop(name_box).tobytes() == original_name
        s.healthy()
    assert disk.read_bytes() == original_disk, 'Changing language wrote to the user disk'
    test_english_default_export()
    print('PASS: vi/en live switch, Cancel, open-window relabeling, UTF-8 filename preservation, unchanged disk, English-default ISO boot')


def test_english_default_export():
    with GuiSession('language_smoke/english_default', cdrom=True, english_default=True) as s:
        s.wait_log('[LANG] initial code=en')
        s.click(68, 60)
        s.click(68, 60)
        s.wait_log('kind=My System')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.shot('english_computer')
        s.key('f10')
        s.key('right')
        s.shot('english_system_menu')
        s.key('down')
        s.key('down')
        s.key('ret')
        s.wait_log('kind=System Log')
        s.shot('english_system_log')
        language_dialog(s)
        s.shot('english_language_dialog')
        from system_rescue_display_netprops_smoke import send_chord
        send_chord(s, ['ctrl', 'alt', 'shift'])
        s.wait_log('[SYSTEM MENU] opened (rescue)')
        s.shot('rescue_over_language_dialog')
        s.healthy()
        export = ROOT / 'Logs/language_export/EasyOS-English-test.iso'
        export.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(s.image, export)
    print('PASS: English-default ISO boot, System Log, language dialog and rescue menu')


if __name__ == '__main__':
    main()

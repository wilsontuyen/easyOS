"""Regression for labeled-drive Properties and durable panic recovery, on disposable media."""
from pathlib import Path
import struct
import time
import zlib
from gui_session import GuiSession
from fat32_explorer_smoke import fixture, START

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'Logs' / 'disk_properties_crash_smoke'


def owned_fixture(path):
    fixture(path)
    # Match the exact template emitted by Easy OS's formatter. Foreign FAT32
    # volumes deliberately remain ineligible for reserved-sector crash writes.
    with path.open('r+b') as f:
        f.truncate(64 * 1024 * 1024)
        for sector in (START, START + 6):
            f.seek(sector * 512); boot = bytearray(f.read(512))
            struct.pack_into('<HH', boot, 24, 63, 255)
            boot[64] = 0x80; boot[90:92] = b'\xeb\xfe'
            boot[71:82] = b'FULL LABEL1'
            f.seek(sector * 512); f.write(boot)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = (OUT / 'data.raw').resolve(); owned_fixture(disk)
    original = disk.read_bytes()
    args = ['-drive', f'file={disk},if=none,id=data,format=raw',
            '-device', 'ide-hd,drive=data,bus=ide.0,unit=0,model=ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCD']
    with GuiSession('disk_properties_fixed', cdrom=True, extra_args=args) as s:
        s.wait_log('[CRASH] journal ready disk 0 partition 2048')
        win = s.windows()[1]
        s.click(win['x'] + 280, win['y'] + 50)
        s.wait_log('[EXPLORER] properties IDE 0')
        s.shot('properties_full_label_long_model')
        # Moving the window must not shrink its partition list's relative height.
        s.point(win['x'] + 160, win['y'] + 16); s.button(True)
        s.point(win['x'] + 160, 440); s.button(False)
        s.shot('properties_dragged_down')
        s.key('r'); s.shot('properties_reloaded')
        s.key('backspace'); s.key('r'); s.shot('properties_keyboard')
        s.key('f10'); s.shot('renamed_menu')
        s.key('esc')
    assert disk.read_bytes() == original, 'Properties/boot modified disk content'

    with GuiSession('disk_crash_injected', cdrom=True, extra_args=args, crash_self_test=True) as s:
        events = []
        for key, down in [('ctrl', True), ('k', True), ('k', False), ('ctrl', False)]:
            events.append({'type': 'key', 'data': {'down': down, 'key': {'type': 'qcode', 'data': key}}})
        s.qmp('input-send-event', events=events)
        deadline = time.monotonic() + 15
        while '[KERNEL PANIC]' not in s.log():
            assert time.monotonic() < deadline, s.log()[-2000:]
            time.sleep(0.05)
        assert '[CRASH] saved to disk' in s.log(), s.log()[-3000:]
    saved = disk.read_bytes()
    offset = (START + 3) * 512
    record = saved[offset:offset + 512]
    assert record[:8] == b'ESCRASH1'
    assert zlib.crc32(record[:508]) == struct.unpack_from('<I', record, 508)[0]
    assert b'CRASH-SELF-TEST' in record
    assert saved[:offset] == original[:offset]
    assert saved[offset + 512:] == original[offset + 512:], 'Crash wrote outside reserved journal slot'

    with GuiSession('disk_crash_recovered', cdrom=True, extra_args=args) as s:
        s.wait_log('[CRASH] recovered:')
        assert 'CRASH-SELF-TEST: deliberate panic' in s.log()
        assert 'Previous fatal error recovered from disk' in s.log()
        s.key('f10'); s.key('right'); s.key('down'); s.key('down'); s.key('ret')
        assert s.windows()[max(s.windows())]['kind'] == 'System Log'
        s.shot('system_log_recovered_crash')
    assert disk.read_bytes() == saved, 'Recovery changed the saved crash or other disk data'
    print('PASS: labeled Properties by mouse/keyboard; 40-byte model; dragged window; disk remains unchanged; real panic saved in one reserved sector; next boot imports it into System Log')


if __name__ == '__main__': main()

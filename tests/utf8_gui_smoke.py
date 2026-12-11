"""Vietnamese menu, FAT32 filenames and BOM-free UTF-8 editor save in real QEMU."""
from pathlib import Path
import struct
from gui_session import GuiSession
from fat32_explorer_smoke import fixture, START, RESERVED, FAT_SIZE, DATA
from system_rescue_display_netprops_smoke import test_network_properties_over_smb2

ROOT = Path(__file__).resolve().parents[1]

def records(name, short, cluster, directory, size=0):
    checksum = 0
    for byte in short: checksum = (((checksum & 1) << 7) + (checksum >> 1) + byte) & 255
    units = list(struct.unpack('<%dH' % (len(name.encode('utf-16le')) // 2), name.encode('utf-16le')))
    result = bytearray()
    for seq in range((len(units) + 12) // 13, 0, -1):
        raw = bytearray(b'\xff' * 32)
        raw[0] = seq | (0x40 if not result else 0)
        raw[11:14] = bytes([15, 0, checksum]); raw[26:28] = b'\0\0'
        for i, offset in enumerate((1,3,5,7,9,14,16,18,20,22,24,28,30)):
            at = (seq - 1) * 13 + i
            struct.pack_into('<H', raw, offset, units[at] if at < len(units) else (0 if at == len(units) else 0xffff))
        result += raw
    raw = bytearray(32); raw[:11] = short; raw[11] = 16 if directory else 32
    struct.pack_into('<H', raw, 26, cluster); struct.pack_into('<I', raw, 28, size)
    return result + raw

def main():
    out = ROOT / 'Logs/utf8_gui_smoke'; out.mkdir(parents=True, exist_ok=True)
    disk = out / 'vietnamese.raw'; fixture(disk)
    content = 'Tiếng Việt / Phụ trợ / Đường dẫn'.encode('utf-8')
    with disk.open('r+b') as f:
        for fat in [START + RESERVED, START + RESERVED + FAT_SIZE]:
            f.seek(fat * 512 + 3 * 4); f.write(struct.pack('<II', 0x0fffffff, 0x0fffffff))
        f.seek(DATA * 512); f.write(records('Thư mục', b'THUMUC~1   ', 3, True))
        f.seek((DATA + 1) * 512); f.write(records('Phụ trợ.txt', b'PHUTRO~1TXT', 4, False, 3 + len(content)))
        f.seek((DATA + 2) * 512); f.write(b'\xef\xbb\xbf' + content)
    args = ['-machine', 'pc', '-drive', f'file={disk},if=ide,index=0,format=raw']
    with GuiSession('utf8_gui_smoke/local', cdrom=True, extra_args=args) as s:
        s.key('f10'); s.key('down'); s.shot('menu_phu_tro'); s.key('esc')
        s.key('f10'); s.key('right'); s.key('ret'); s.wait_log('kind=My System')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key('ret'); s.wait_log('[FAT32] mounted disk=0'); s.shot('unicode_folder')
        s.key('ret'); s.shot('unicode_filename'); s.key('ret')
        s.shot('unicode_content'); s.key('end', 'ctrl'); s.key('left'); s.key('right'); s.key('s', 'ctrl')
        s.wait_log('[FS] saved name=Phụ trợ.txt')
        s.healthy()
    image = disk.read_bytes()
    # The save may allocate a new cluster. Locate the short directory entry again.
    folder = image[(DATA + 1) * 512:(DATA + 2) * 512]
    at = next(i for i in range(0, 512, 32) if folder[i:i+11] == b'PHUTRO~1TXT')
    cluster = struct.unpack_from('<H', folder, at + 26)[0]
    size = struct.unpack_from('<I', folder, at + 28)[0]
    assert size == len(content)
    saved = image[(DATA + cluster - 2) * 512:(DATA + cluster - 2) * 512 + size]
    assert saved == content and not saved.startswith(b'\xef\xbb\xbf')
    test_network_properties_over_smb2(unicode_names=True)
    print('PASS: Vietnamese menu, FAT32 names, editor UTF-8 save without BOM, SMB share/folder/file properties and nested Unicode path on wire')

if __name__ == '__main__': main()

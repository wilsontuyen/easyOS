"""Create/edit FAT32 data through Explorer and verify it after a QEMU power cycle."""
from pathlib import Path
import argparse
import struct
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "fat32_explorer_smoke"
START, SECTORS, RESERVED, FAT_SIZE = 2048, 73728, 32, 576
DATA = START + RESERVED + FAT_SIZE * 2

def put16(b, offset, n): struct.pack_into("<H",b,offset,n)
def put32(b, offset, n): struct.pack_into("<I",b,offset,n)

def fixture(path):
    image = bytearray(40*1024*1024)
    image[450] = 0x0c
    put32(image,454,START); put32(image,458,SECTORS)
    image[510:512] = b"\x55\xaa"
    boot = bytearray(512)
    boot[:3] = b"\xeb\x58\x90"; boot[3:11] = b"MSWIN4.1"
    put16(boot,11,512); boot[13] = 1; put16(boot,14,RESERVED); boot[16] = 2
    boot[21] = 0xf8; put32(boot,28,START); put32(boot,32,SECTORS)
    put32(boot,36,FAT_SIZE); put32(boot,44,2); put16(boot,48,1); put16(boot,50,6)
    boot[66] = 0x29; put32(boot,67,0xdec60001)
    boot[71:82] = b"TEST DATA  "; boot[82:90] = b"FAT32   "; boot[510:] = b"\x55\xaa"
    for n in [START,START+6]: image[n*512:(n+1)*512] = boot
    info = bytearray(512)
    put32(info,0,0x41615252); put32(info,484,0x61417272)
    put32(info,488,0xffffffff); put32(info,492,0xffffffff); put32(info,508,0xaa550000)
    for n in [START+1,START+7]: image[n*512:(n+1)*512] = info
    for n in [START+RESERVED,START+RESERVED+FAT_SIZE]:
        for i,value in enumerate([0x0ffffff8,0x0fffffff,0x0fffffff]): put32(image,n*512+i*4,value)
    path.write_bytes(image)
    return bytes(image[:START*512]),bytes(image[(START+SECTORS)*512:])

def type_text(s, text):
    for c in text: s.key({".":"dot"," ":"spc"}.get(c,c))

def clear_name(s):
    for _ in range(24): s.key("backspace")

def directory(image, cluster):
    result = []
    parts = {}
    for _ in range(128):
        block = image[(DATA+cluster-2)*512:(DATA+cluster-1)*512]
        for offset in range(0,512,32):
            raw = block[offset:offset+32]
            if raw[0] == 0: return result
            if raw[0] == 0xe5: parts = {}; continue
            if raw[11] == 0x0f:
                if raw[0] & 0x40: parts = {}
                parts[raw[0]&31] = b"".join(raw[i:i+2] for i in [1,3,5,7,9,14,16,18,20,22,24,28,30])
                continue
            if raw[11] & 8 or raw[0] == ord('.'): parts = {}; continue
            name = b"".join(parts[k] for k in sorted(parts)).decode('utf-16le').split('\0')[0].rstrip('\uffff') if parts else raw[:8].decode().strip()+'.'+raw[8:11].decode().strip()
            parts = {}
            first = struct.unpack_from('<H',raw,20)[0]<<16 | struct.unpack_from('<H',raw,26)[0]
            result.append((name,first,struct.unpack_from('<I',raw,28)[0]))
        cluster = struct.unpack_from('<I',image,(START+RESERVED)*512+cluster*4)[0]&0x0fffffff
        if cluster >= 0x0ffffff8: return result
    raise AssertionError('directory chain loop')

def main():
    global OUT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--sata', action='store_true')
    args = parser.parse_args()
    if args.sata: OUT = ROOT / 'Logs' / 'ahci_fat32_explorer_smoke'
    label = OUT.name
    def disk_args(slot):
        if args.sata:
            return ['-machine', 'pc', '-device', 'ich9-ahci,id=sata',
                    '-drive', f'file={disk},if=none,id=data,format=raw',
                    '-device', f'ide-hd,drive=data,bus=sata.{slot}']
        return ['-machine', 'pc', '-drive', f'file={disk},if=ide,index={slot},media=disk,format=raw']
    def open_explorer(s):
        if not s.windows():
            s.key('f10'); s.key('right'); s.key('ret')
            s.wait_log('kind=My System')
            # Quét ổ nền từng đĩa: chờ xong rồi Xác nhận hộp thoại tổng kết
            s.ack_scan_summary()
    OUT.mkdir(parents=True,exist_ok=True)
    disk = OUT / 'data.raw'
    prefix,suffix = fixture(disk)
    extra = disk_args(0)
    with GuiSession(label + '/create',cdrom=True,extra_args=extra) as s:
        open_explorer(s)
        window = s.windows()[1]; x,y = window['x'],window['y']
        s.shot('drive_a1')
        s.click(x+250,y+140)
        assert '[FAT32] mounted' not in s.log(), 'single click opened drive'
        s.click(x+250,y+140)
        s.shot('after_double_click')
        s.wait_log('[FAT32] mounted disk=' + ('4' if args.sata else '0'))
        s.shot('fat32_root')
        s.key('n'); type_text(s,'mydocs'); s.key('ret')
        s.wait_log('[FS] created folder name=mydocs')
        s.key('ret')
        s.key('f'); clear_name(s); type_text(s,'hello.txt'); s.key('ret')
        s.wait_log('[FS] created file name=hello.txt')
        s.key('ret')
        note = max(s.windows()); assert s.windows()[note]['kind'] == 'Easy Note'
        type_text(s,'persisted content'); s.key('s','ctrl')
        s.wait_log('[FS] saved name=hello.txt bytes=17 persistent=true')
        s.point(s.width-12,s.height-44)
        text = s.content(s.shot('saved_text'),note)
        s.key('esc')
        s.key('r'); clear_name(s); type_text(s,'saved note.txt'); s.key('ret')
        s.wait_log('[FS] renamed name=saved note.txt persistent=true')
        s.shot('renamed_file')
        s.key('backspace')
        # A duplicate name must remain an input error, never a false success.
        before = s.log().count('[FS] created folder name=mydocs')
        s.key('n'); type_text(s,'mydocs'); s.key('ret'); s.shot('duplicate_rejected')
        assert s.log().count('[FS] created folder name=mydocs') == before
        s.key('esc'); s.healthy()
    image = disk.read_bytes()
    assert image[:len(prefix)] == prefix
    assert image[(START+SECTORS)*512:] == suffix
    assert image[(START+RESERVED)*512:(START+RESERVED+FAT_SIZE)*512] == image[(START+RESERVED+FAT_SIZE)*512:(START+RESERVED+2*FAT_SIZE)*512]
    root = directory(image,2); assert len(root) == 1 and root[0][0] == 'mydocs',root
    files = directory(image,root[0][1]); assert len(files) == 1 and files[0][0] == 'saved note.txt',files
    name,cluster,size = files[0]; assert size == 17
    assert image[(DATA+cluster-2)*512:(DATA+cluster-2)*512+size] == b'persisted content'
    # Boot a fresh QEMU process, using the same persistent disk in a sparse controller port.
    extra = disk_args(4 if args.sata else 1)
    with GuiSession(label + '/reboot',cdrom=True,extra_args=extra) as s:
        open_explorer(s)
        s.shot('a1_sparse_ide_slot')
        s.key('ret'); s.wait_log('[FAT32] mounted disk=' + ('8' if args.sata else '1'))
        s.shot('root_after_reboot'); s.key('ret')
        s.shot('file_after_reboot'); s.key('ret')
        note = max(s.windows())
        assert s.windows()[note]['kind'] == 'Easy Note'
        s.point(s.width-12,s.height-44)
        assert s.content(s.shot('content_after_reboot'),note) == text, 'saved text changed after power cycle'
        s.key('esc'); s.key('d'); s.shot('file_deleted')
        s.key('backspace'); s.key('d'); s.shot('folder_deleted')
        s.key('backspace'); s.shot('back_to_drives'); s.healthy()
    assert directory(disk.read_bytes(),2) == []
    print('PASS: A1 double-click; FAT32 folder/file creation, editor save, LFN rename, duplicate rejection; independent on-disk verification; power-cycle persistence; sparse controller port; file/folder deletion and drive navigation')
    print('Artifacts: '+str(OUT))

if __name__ == '__main__': main()

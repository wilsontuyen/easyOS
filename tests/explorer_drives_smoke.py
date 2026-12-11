"""Real EBR/FAT32 creation, custom namespaces, pagination and persistence in QEMU."""
from pathlib import Path
import struct
import time
import zlib
from gui_session import GuiSession
from fat32_explorer_smoke import type_text, directory

ROOT=Path(__file__).resolve().parents[1]
OUT=ROOT/'Logs'/'explorer_drives_smoke'
EXPECTED=['K000','A1','C1','B99','A1000','B1','AA1','D7','A2']

def open_my_system(s):
    """Mở cửa sổ My System (Easy Explorer) rồi chờ quét ổ nền xong + Xác nhận."""
    if not s.windows():
        s.click(68, 60)
        s.click(68, 60)
    s.ack_scan_summary()

def create(s,code):
    s.key('n')
    for _ in range(10):s.key('backspace')
    type_text(s,'36');s.key('down')
    if code:type_text(s,code)
    before=s.log().count('[DRIVE] created code=')
    # Baseline "scan done" TRƯỚC Enter: phiên quét lại sau tạo phải vượt mốc này
    # (không đếm tuyệt đối — các lần scan done trước đó đã đổi số lần lặp).
    baseline=s.log().count('[DRIVES] scan done')
    s.key('ret')
    return before,baseline

def wait_rescan(s,created,baseline):
    """Tạo phân vùng xong tự chạy quét lại nền: chờ phiên MỚI hoàn tất."""
    if s.log().count('[DRIVE] created code=')>created:
        deadline=time.monotonic()+60
        while s.log().count('[DRIVES] scan done')<=baseline:
            s.healthy()
            assert time.monotonic()<deadline,'Rescan after create timed out'
            time.sleep(0.1)

def volumes(path):
    result=[]
    with path.open('rb') as f:
        def sector(lba):f.seek(lba*512);return f.read(512)
        mbr=sector(0);assert mbr[510:]==b'\x55\xaa'
        base=struct.unpack_from('<I',mbr,454)[0];at=base
        while True:
            ebr=sector(at);assert ebr[510:]==b'\x55\xaa'
            first=at+struct.unpack_from('<I',ebr,454)[0];length=struct.unpack_from('<I',ebr,458)[0]
            boot=sector(first);assert boot[82:90]==b'FAT32   '
            meta=sector(first+2);assert meta[:8]==b'EASYVOL1'
            assert zlib.crc32(meta[:508])==struct.unpack_from('<I',meta,508)[0]
            result.append((meta[9:9+meta[8]].decode(),first,length))
            if ebr[466]==0:break
            next_at=base+struct.unpack_from('<I',ebr,470)[0];assert next_at>=first+length;at=next_at
    return result

def main():
    OUT.mkdir(parents=True,exist_ok=True)
    disk=OUT/'many_drives.raw'
    with disk.open('wb') as f:f.truncate(512*1024*1024)
    args=['-drive',f'file={disk},if=ide,index=0,media=disk,format=raw']
    with GuiSession('explorer_drives_smoke/create',cdrom=True,extra_args=args) as s:
        open_my_system(s)
        s.shot('empty_drive_list')
        created,baseline=create(s,'k000');s.wait_log('[DRIVE] created code=K000')
        wait_rescan(s,created,baseline)
        s.shot('first_real_partition')
        s.key('ret');s.key('n');type_text(s,'userdocs');s.key('ret');s.key('ret')
        s.key('f');s.key('ret');s.key('ret');type_text(s,'keep');s.key('s','ctrl')
        s.wait_log('[FS] saved name=note.txt bytes=4 persistent=true')
        s.key('esc');s.key('backspace');s.key('backspace')
        for code,expected in zip(['','c1','b99','a1000','b1','aa1','d7',''],EXPECTED[1:]):
            created,baseline=create(s,code)
            s.wait_log('[DRIVE] created code='+expected+' ')
            wait_rescan(s,created,baseline)
        assert s.log().count('[DRIVE] created code=')==9
        s.shot('page_two_custom_codes')
        before=disk.read_bytes()
        created,baseline=create(s,'k000');s.shot('duplicate_rejected')
        assert s.log().count('[DRIVE] created code=')==created
        assert disk.read_bytes()==before,'duplicate creation changed disk'
        s.key('esc')
        # Visit nine volumes with only one browser open: inactive mounts must be evicted.
        s.key('home')
        for i in range(9):
            s.key('ret');s.shot('mounted_'+str(i))
            window=s.windows()[1]
            s.click(window['x']+window['w']-64,window['y']+87)
            assert s.log().split('[PATH] copied ')[-1].splitlines()[0]=='<'+EXPECTED[i]+'>'
            s.key('backspace')
            if i<8:s.key('down')
        s.key('home');s.key('ret');s.key('ret');s.key('ret')
        note=max(s.windows());assert s.windows()[note]['kind']=='Easy Note'
        s.point(s.width-12,s.height-44)
        original=s.content(s.shot('first_file_after_cache_eviction'),note)
        s.healthy()
    found=volumes(disk);assert [v[0] for v in found]==EXPECTED,found
    with GuiSession('explorer_drives_smoke/reboot',cdrom=True,extra_args=args) as s:
        open_my_system(s)
        s.shot('codes_after_reboot');s.key('end');s.shot('last_page_after_reboot')
        s.key('home');s.key('ret');s.key('ret');s.key('ret')
        note=max(s.windows());assert s.windows()[note]['kind']=='Easy Note'
        s.point(s.width-12,s.height-44)
        assert s.content(s.shot('saved_file_after_reboot'),note)==original
        s.healthy()
    assert [v[0] for v in volumes(disk)]==EXPECTED
    print('PASS: nine real FAT32 logical partitions; custom K000/C1/B99; canonical Copy Path matches every selected volume; automatic IDs skip reserved values; duplicate rejected without writes; pagination; cache eviction; old file and drive codes persist across reboot')
    print('Artifacts: '+str(OUT))

if __name__=='__main__':main()

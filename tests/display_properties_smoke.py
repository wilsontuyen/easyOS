"""Real hardware mode changes, mouse bounds, and file/folder Properties in QEMU."""
import time
from pathlib import Path
from gui_session import GuiSession
from fat32_explorer_smoke import fixture

def settings(s):
    s.right_click(s.width-15, 60)
    for _ in range(3): s.key('down')
    s.key('ret')

def main():
    disk = Path(__file__).resolve().parents[1]/'Logs'/'display_properties_smoke'/'fixture.raw'
    disk.parent.mkdir(parents=True, exist_ok=True)
    fixture(disk)
    original = disk.read_bytes()
    args = ['-drive', f'file={disk},format=raw,if=ide,index=0']
    with GuiSession('display_properties_smoke', cdrom=True, extra_args=args) as s:
        assert (s.width,s.height)==(1280,720)
        s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key('r');s.wait_log('[EXPLORER] properties disk 0');s.shot('disk_properties')
        s.key('esc');s.key('backspace')
        s.key('backspace')
        w=s.windows()[1]; x,y=w['x'],w['y']
        s.right_click(x+270,y+132)
        for _ in range(3):s.key('down')
        s.key('ret');s.wait_log('[EXPLORER] item properties')
        s.point(10,10)
        frame=s.shot('folder_properties')
        # Clicking text does not dismiss the modal or open a file behind it.
        s.click(x+230,y+200)
        s.point(10,10)
        assert s.shot('folder_properties_after_click').crop((x+150,y+90,x+610,y+420)).tobytes()==frame.crop((x+150,y+90,x+610,y+420)).tobytes()
        s.key('esc')
        s.right_click(x+270,y+204)
        for _ in range(3):s.key('down')
        s.key('ret');s.shot('file_properties');s.key('esc')
        s.click(x+w['w']-44,y+16) # Maximize; it must track every new desktop size.
        for index,(width,height) in enumerate([(640,480),(800,600),(1024,768),(1280,720),(1280,1024),(1360,768),(1920,1080)]):
            s.click(s.width-72,16) # Minimize the maximized window to expose the desktop.
            settings(s)
            for _ in range(7):s.key('up')
            for _ in range(index):s.key('down')
            s.key('ret');s.wait_log(f'[DISPLAY] applied {width} x {height}')
            time.sleep(.4)
            s.width,s.height=width,height
            s.pointer=(min(s.pointer[0],width-1),min(s.pointer[1],height-1))
            s.click(160,height-16) # Restore the window, keeping its maximized state.
            frame=s.shot(f'mode_{width}x{height}')
            assert frame.size==(width,height), frame.size
            s.point(width-15,height-16)
            s.click(40,height-16) # Taskbar hit testing follows the physical mode.
            s.key('esc')
            s.healthy()
        assert len(s.windows())==1, 'Resolution change lost an open window'
        print('PASS: file/folder Properties modal; all seven physical resolutions; mouse reaches resized taskbar')
    assert disk.read_bytes()==original, 'Viewing Properties modified the fixture disk'

if __name__=='__main__':main()

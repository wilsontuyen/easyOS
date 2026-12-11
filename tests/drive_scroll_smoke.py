"""Use disposable volumes from explorer_drives_smoke to verify drive-list wheel/drag."""
from pathlib import Path
from gui_session import GuiSession
import re


def main():
    disk=Path('Logs/explorer_drives_smoke/many_drives.raw').resolve()
    assert disk.exists(),'Run tests/explorer_drives_smoke.py first to prepare nine test volumes'
    args=['-drive',f'file={disk},if=ide,index=0,format=raw,snapshot=on']
    with GuiSession('drive_scroll_smoke',cdrom=True,extra_args=args) as s:
        if not s.windows():
            s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        w=s.windows()[1];x,y=w['x'],w['y'];s.point(x+420,y+190)
        area=(x+205,y+112,x+380,y+w['h']-50)
        top=s.shot('top').crop(area).tobytes()
        s.button(True,'wheel-down');s.button(False,'wheel-down')
        assert s.shot('wheel_bottom').crop(area).tobytes()!=top
        s.button(True,'wheel-up');s.button(False,'wheel-up')
        assert s.shot('wheel_top').crop(area).tobytes()==top
        s.point(x+w['w']-22,y+120);s.button(True)
        s.point(x+w['w']-22,y+w['h']-54);s.button(False)
        assert s.shot('drag_bottom').crop(area).tobytes()!=top
        s.click(x+w['w']-22,y+116)
        # Track click changes selection; Home restores both first page and selection.
        s.key('home');s.point(x+420,y+190)
        assert s.shot('restored').crop(area).tobytes()==top
        # A visible background window scrolls under the pointer without taking focus.
        s.point(x+160,y+16);s.button(True);s.point(160,16);s.button(False)
        s.key('n','ctrl');s.point(230,200)
        background=(205,112,270,470)
        before=s.shot('hover_background').crop(background).tobytes()
        focused=re.findall(r'\[WM\] (?:focused id=|opened id=)(\d+)',s.log())[-1]
        s.button(True,'wheel-down');s.button(False,'wheel-down')
        assert s.shot('background_scrolled').crop(background).tobytes()!=before
        assert re.findall(r'\[WM\] (?:focused id=|opened id=)(\d+)',s.log())[-1]==focused
        s.healthy()
    print('PASS: FAT32 drive-list wheel/drag, row hover, background-window scrolling without focus')


if __name__=='__main__':main()

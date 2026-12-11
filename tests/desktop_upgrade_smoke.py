"""Clock ticks without input, numeric keypad, and VFS tree navigation."""
from gui_session import GuiSession
import time

def main():
    with GuiSession('desktop_upgrade_smoke', cdrom=True) as s:
        assert not s.windows(), f'Desktop should start clean without auto-opened Explorer: {s.windows()}'
        before=s.shot('clock_before')
        time.sleep(1.2)
        after=s.shot('clock_after')
        box=(s.width-138,s.height-32,s.width-38,s.height)
        assert before.crop(box).tobytes()!=after.crop(box).tobytes(), 'Clock stopped while idle'
        s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        win=s.windows()[1];x,y=win['x'],win['y']
        # Tree rows: My System, Root, System, Documents, Projects, Games, Drive List.
        # "Documents" is row index 3 (y + 116 + 3*24 + 10).
        s.click(x+75,y+116+3*24+10)
        s.wait_log('[TREE] opened node=')
        s.click(x+win['w']-64,y+87);s.wait_log('[PATH] copied /Root/Documents')
        s.shot('documents_from_tree')
        s.key('f');s.key('ret');s.key('end');s.key('ret')
        note=max(s.windows());assert s.windows()[note]['kind']=='Easy Note'
        for key in ['kp_0','kp_1','kp_2','kp_3','kp_4','kp_5','kp_6','kp_7','kp_8','kp_9','kp_decimal','kp_add','kp_subtract','kp_multiply','kp_divide']:
            s.key(key)
        s.key('s','ctrl')
        s.wait_log('[FS] saved name=note.txt bytes=15 persistent=false')
        s.shot('numeric_keypad')
        # Num Lock off turns keypad 7 into Home; overwrite the first character.
        s.key('num_lock');s.key('kp_7');s.key('delete');s.key('num_lock');s.key('kp_9')
        s.key('s','ctrl');s.shot('numlock_navigation')
        assert '[KBD] NumLock=false' in s.log() and '[KBD] NumLock=true' in s.log()
        s.healthy()
    print('PASS: live taskbar date/time; tree opens Documents via VFS; keypad digits/operators; NumLock navigation')

if __name__=='__main__':main()

"""Breadcrumb view, canonical path editing/navigation and a real shared clipboard."""
from pathlib import Path
import struct
import zlib
from gui_session import GuiSession
from fat32_explorer_smoke import fixture,directory,DATA

ROOT=Path(__file__).resolve().parents[1]
OUT=ROOT/'Logs'/'explorer_address_smoke'
CANONICAL='<A1>/Projects/RustOS'

def type_text(s,text):
    for c in text:
        if c.isupper():s.key(c.lower(),'shift')
        elif c=='<':s.key('comma','shift')
        elif c=='>':s.key('dot','shift')
        else:s.key({'.':'dot','/':'slash',' ':'spc','_':'minus'}.get(c,c),'shift' if c=='_' else None)

def address(s,path):
    s.key('l','ctrl');type_text(s,path);s.key('ret')

def copy_path(s,x,y,w):s.click(x+w-64,y+87)

def folder(s,name):s.key('n');type_text(s,name);s.key('ret');s.key('end');s.key('ret')

def main():
    OUT.mkdir(parents=True,exist_ok=True)
    disk=OUT/'a1.raw';custom=OUT/'k000.raw';fixture(disk);fixture(custom)
    with custom.open('r+b') as f:
        metadata=bytearray(512);metadata[:8]=b'EASYVOL1';metadata[8]=4;metadata[9:13]=b'K000';struct.pack_into('<I',metadata,508,zlib.crc32(metadata[:508]));f.seek((2048+2)*512);f.write(metadata)
    args=['-drive',f'file={disk},if=ide,index=0,media=disk,format=raw','-drive',f'file={custom},if=ide,index=1,media=disk,format=raw']
    with GuiSession('explorer_address_smoke',cdrom=True,extra_args=args) as s:
        if not s.windows():
            s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        x,y,w=s.windows()[1]['x'],s.windows()[1]['y'],s.windows()[1]['w']
        s.key('ret');folder(s,'Projects');folder(s,'RustOS')
        s.point(s.width-12,s.height-44);s.shot('breadcrumbs')
        copy_path(s,x,y,w);s.wait_log('[PATH] copied '+CANONICAL)
        s.key('f');s.key('ret');s.key('ret');note=max(s.windows())
        assert s.windows()[note]['kind']=='Easy Note'
        s.key('v','ctrl');s.key('s','ctrl')
        s.wait_log(f'[FS] saved name=note.txt bytes={len(CANONICAL)} persistent=true')
        s.shot('pasted_canonical_path');s.key('esc')
        # Clicking the bar presents the canonical editable string, all selected.
        s.click(x+120,y+87);s.shot('editing_canonical_path')
        # A second click positions the caret, rather than discarding typed text.
        before=s.log().count('[PATH] navigated')
        s.click(x+21,y+87);s.key('delete');type_text(s,'<');s.key('ret')
        assert s.log().count('[PATH] navigated')==before+1
        s.key('l','ctrl')
        before=s.log().count('[PATH] navigated')
        type_text(s,'<A1>/Missing');s.key('ret');s.shot('invalid_path')
        assert s.log().count('[PATH] navigated')==before
        copy_path(s,x,y,w);assert s.log().split('[PATH] copied ')[-1].splitlines()[0]==CANONICAL
        s.key('esc')
        # Root navigation, clipboard paste into the address field, canonical casing.
        address(s,'<A1>');s.shot('drive_root')
        s.key('l','ctrl');s.key('v','ctrl');s.key('ret');s.shot('paste_path_navigation')
        address(s,'<a1>/projects/rustos');copy_path(s,x,y,w)
        assert s.log().split('[PATH] copied ')[-1].splitlines()[0]==CANONICAL
        before=s.log().count('[PATH] navigated');address(s,CANONICAL+'/note.txt')
        assert s.log().count('[PATH] navigated')==before;s.key('esc')
        address(s,'..');address(s,'RustOS/.');copy_path(s,x,y,w)
        assert s.log().split('[PATH] copied ')[-1].splitlines()[0]==CANONICAL
        address(s,'<K000>');copy_path(s,x,y,w);s.wait_log('[PATH] copied <K000>');s.shot('custom_drive_code')
        address(s,CANONICAL);s.shot('returned_to_a1')
        # Full paths survive breadcrumb elision and exceed the old 256-byte buffer.
        long=CANONICAL
        for i in range(12):
            name=f'directory_number_{i:02}';folder(s,name);long+='/'+name
        assert len(long)>256
        copy_path(s,x,y,w);s.wait_log('[PATH] copied '+long);s.shot('elided_breadcrumbs')
        s.key('l','ctrl');s.shot('long_path_editing');s.key('esc')
        s.key('l','ctrl');s.key('home');s.key('delete');s.key('esc')
        copy_path(s,x,y,w);assert s.log().split('[PATH] copied ')[-1].splitlines()[0]==long
        s.healthy()
    image=disk.read_bytes();projects=directory(image,2)[0]
    rust=next(e for e in directory(image,projects[1]) if e[0]=='RustOS')
    note=next(e for e in directory(image,rust[1]) if e[0]=='note.txt')
    assert note[2]==len(CANONICAL)
    assert image[(DATA+note[1]-2)*512:(DATA+note[1]-2)*512+note[2]]==CANONICAL.encode()
    print('PASS: breadcrumbs; canonical address editing; Copy Path and Ctrl+V in Easy Note; absolute/relative/case-insensitive navigation; invalid/file paths preserve location; custom K000; paths longer than 256 bytes; Escape restores location')
    print('Artifacts: '+str(OUT))

if __name__=='__main__':main()

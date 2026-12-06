"""Real PS/2 wheel/scrollbar input and discovery packets through QEMU PCnet DMA."""
import socket
import struct
import time
from gui_session import GuiSession
from fat32_explorer_smoke import type_text


def check_sum(b):
    if len(b) & 1: b += b'\0'
    n = sum(struct.unpack('!%dH' % (len(b)//2), b))
    while n >> 16: n = (n & 65535) + (n >> 16)
    return (~n) & 65535


def packet(mac, ip, source, dest, data, target=b'\xff'*6):
    h = bytearray(20); h[0]=0x45;h[2:4]=struct.pack('!H',28+len(data));h[8]=64;h[9]=17
    h[12:16]=bytes(ip);h[16:20]=bytes([10,0,2,15]);h[10:12]=struct.pack('!H',check_sum(bytes(h)))
    return target+mac+b'\x08\x00'+h+struct.pack('!HHHH',source,dest,8+len(data),0)+data


def wheel(s, down):
    s.button(True, 'wheel-down' if down else 'wheel-up')
    s.button(False, 'wheel-down' if down else 'wheel-up')
    time.sleep(.2)


def main():
    with GuiSession('scroll_smoke',cdrom=True) as s:
        s.key('backspace')  # RAM files.
        for i in range(18):
            s.key('f');type_text(s,'file%02d.txt'%i);s.key('ret')
        s.key('home');s.point(10,10);s.shot('top')
        w=s.windows()[1];x,y=w['x'],w['y'];right=x+w['w']-22
        area=(x+205,y+112,x+380,y+w['h']-48)  # Exclude the moving cursor.
        top=s.shot('before_wheel').crop(area).tobytes()
        s.point(x+400,y+180)
        hovered_top=s.shot('hovered_before_wheel').crop(area).tobytes()
        assert hovered_top!=top,'Hover highlight did not activate on file pane'
        for _ in range(4):wheel(s,True)
        bottom=s.shot('wheel_down').crop(area).tobytes()
        assert bottom!=hovered_top,'Wheel did not reveal lower files'
        for _ in range(4):wheel(s,False)
        assert s.shot('wheel_up').crop(area).tobytes()==hovered_top,'Wheel direction or clamp is wrong'
        s.point(right,y+120);s.button(True);s.point(right,y+w['h']-54);s.button(False)
        assert s.shot('drag_bottom').crop(area).tobytes()!=top,'Scrollbar drag did not move viewport'
        s.click(right,y+116);s.point(10,10)
        assert s.shot('track_top').crop(area).tobytes()==top,'Track did not return to top'
        # Wheel over the desktop must not scroll the focused Explorer.
        s.point(10,10);wheel(s,True)
        assert s.shot('desktop_wheel').crop(area).tobytes()==top
        # Sidebar wheel uses the same direction; modal input blocks file scrolling.
        s.key('f');s.point(x+400,y+180);modal=s.shot('modal').crop(area).tobytes();wheel(s,True)
        assert s.shot('modal_wheel').crop(area).tobytes()==modal,'Wheel changed modal/background'
        s.key('esc');s.healthy()
        print('PASS: PS/2 wheel both directions, file scrollbar track/drag, desktop wheel isolation',flush=True)

    with socket.socket() as listener:
        listener.bind(('127.0.0.1',0));listener.listen();listener.settimeout(20)
        port=listener.getsockname()[1]
        args=['-netdev',f'socket,id=lan,connect=127.0.0.1:{port}','-device','pcnet,netdev=lan']
        with GuiSession('network_discovery_smoke',cdrom=True,extra_args=args) as s:
            conn,_=listener.accept();conn.settimeout(15)
            with conn:
                def send(frame):conn.sendall(struct.pack('!I',len(frame))+frame)
                def exact(n):
                    b=b''
                    while len(b)<n:
                        part=conn.recv(n-len(b));assert part;b+=part
                    return b
                def receive():return exact(struct.unpack('!I',exact(4))[0])
                def until(predicate):
                    for _ in range(60):
                        b=receive()
                        if predicate(b):return b
                    raise AssertionError('Missing discovery packet')
                request=until(lambda b:len(b)>=342 and b[34:38]==struct.pack('!HH',68,67))
                client=request[6:12];server=b'\x02\xaa\xbb\xcc\xdd\xee'
                def dhcp(kind):
                    b=bytearray(request[42:342]);b[0]=2;b[16:20]=bytes([10,0,2,15])
                    b[240:]=bytes([53,1,kind,54,4,10,0,2,2,51,4,0,1,0x51,0x80,255])+bytes(45)
                    return packet(server,[10,0,2,2],67,68,b,client)
                send(dhcp(2));until(lambda b:len(b)>=342 and b[282:285]==bytes([53,1,3]))
                send(dhcp(5));s.wait_log('[NET] DHCP ACK')
                probe=until(lambda b:b'windows/pub/2005/07' in b)
                assert b'p:Computer' in probe
                query=until(lambda b:len(b)>90 and b[34:38]==struct.pack('!HH',137,137))
                # Standards-shaped NBSTAT answer, including compressed RR name.
                name=b'Windows PC'.ljust(15,b' ')+b'\x00'+b'\x04\x00'
                data=b'\x01'+name+bytes(46)
                answer=query[42:44]+struct.pack('!HHHHH',0x8400,1,1,0,0)+query[54:92]
                answer+=b'\xc0\x0c'+struct.pack('!HHIH',0x21,1,0,len(data))+data
                send(packet(server,[10,0,2,2],137,137,answer,client))
                s.wait_log('LAN computer Windows PC at 10.0.2.2')
                # Modern Windows WSD response without NetBIOS yields an address entry.
                import re
                ident=re.search(b'<a:MessageID>(.*?)</a:MessageID>',probe)[1]
                xml=b'<a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action><a:RelatesTo>'+ident+b'</a:RelatesTo><d:Types xmlns:p="http://schemas.microsoft.com/windows/pub/2005/07">p:Computer</d:Types>'
                send(packet(server,[10,0,2,20],3702,3702,xml,client))
                s.wait_log('LAN computer 10.0.2.20 at 10.0.2.20')
                # Verify My Network auto-refreshed in the tree AND opens the Network pane on click.
                w=s.windows()[1];x,y=w['x'],w['y']
                tree_shot=s.shot('tree_auto_refreshed')
                s.click(x+65,y+116+7*24+8)
                net_shot=s.shot('windows_computers')
                assert net_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()!=tree_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()
                s.healthy()
                print('PASS: PCnet DHCP, active WSD/NBSTAT, compressed NBSTAT name with spaces, WSD address fallback',flush=True)


if __name__=='__main__':main()

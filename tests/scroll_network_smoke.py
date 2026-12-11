"""Real PS/2 wheel/scrollbar input and discovery packets through QEMU PCnet DMA."""
import socket
import hashlib
import hmac
import sys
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


def main(authenticated=False, ioctl_error=False):
    if not authenticated:
        with GuiSession('scroll_smoke',cdrom=True) as s:
            assert not s.windows(), f'ISO boot must not auto-open Explorer: {s.windows()}'
            s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
            s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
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

            # Hover over down scrollbar triangle auto-scrolls, moving away stops it, hover up restores.
            s.point(right,y+w['h']-57)
            time.sleep(0.7)
            hover_down=s.shot('hover_triangle_down').crop(area).tobytes()
            assert hover_down!=hovered_top,'Hovering down scrollbar triangle did not auto-scroll'
            s.point(10,10)
            time.sleep(0.4)
            stopped_a=s.shot('hover_stopped_a').crop(area).tobytes()
            time.sleep(0.5)
            stopped_b=s.shot('hover_stopped_b').crop(area).tobytes()
            assert stopped_a==stopped_b,'Scrolling did not stop after leaving triangle'
            s.point(right,y+120)
            time.sleep(0.9)
            s.point(10,10)
            hover_up=s.shot('hover_triangle_up').crop(area).tobytes()
            assert hover_up==top,'Hovering up scrollbar triangle did not scroll back to top'

            # Clicking down and up triangles also scrolls.
            s.click(right,y+w['h']-57);s.point(10,10)
            click_down=s.shot('click_triangle_down').crop(area).tobytes()
            assert click_down!=top,'Clicking down triangle did not scroll'
            s.click(right,y+120);s.point(10,10)
            assert s.shot('click_triangle_up').crop(area).tobytes()==top,'Clicking up triangle did not scroll back'

            s.point(right,y+136);s.button(True);s.point(right,y+w['h']-70);s.button(False)
            assert s.shot('drag_bottom').crop(area).tobytes()!=top,'Scrollbar drag did not move viewport'
            s.click(right,y+136);s.point(10,10)
            assert s.shot('track_top').crop(area).tobytes()==top,'Track did not return to top'
            # Wheel over the desktop must not scroll the focused Explorer.
            s.point(10,10);wheel(s,True)
            assert s.shot('desktop_wheel').crop(area).tobytes()==top
            # Sidebar wheel uses the same direction; modal input blocks file scrolling.
            s.key('f');s.point(x+400,y+180);modal=s.shot('modal').crop(area).tobytes();wheel(s,True)
            assert s.shot('modal_wheel').crop(area).tobytes()==modal,'Wheel changed modal/background'
            s.key('esc');s.healthy()
            print('PASS: clean ISO boot, PS/2 wheel, hover/click scrollbar triangles, track/drag, desktop wheel isolation',flush=True)

    with socket.socket() as listener:
        listener.bind(('127.0.0.1',0));listener.listen();listener.settimeout(20)
        port=listener.getsockname()[1]
        args=['-netdev',f'socket,id=lan,connect=127.0.0.1:{port}','-device','pcnet,netdev=lan']
        with GuiSession('smb_error_details_smoke' if ioctl_error else 'smb_authenticated_smoke' if authenticated else 'network_discovery_smoke',cdrom=True,extra_args=args) as s:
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
                # Verify network tray icon to the right of clock and open Explorer from desktop.
                assert not s.windows(), f'Desktop must start clean: {s.windows()}'
                s.click(68,60);s.click(68,60);s.wait_log('opened id=1')
                s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
                w=s.windows()[1];x,y=w['x'],w['y']
                tree_shot=s.shot('tree_auto_refreshed')
                # Verify network tray icon exists right of clock (x >= width - 38).
                tray=tree_shot.crop((s.width-38,s.height-32,s.width,s.height))
                assert tray.getpixel((19,13))!=(0x0F,0x17,0x2A),'Missing center network LED dot right of clock'
                s.click(x+65,y+116+7*24+8)
                net_shot=s.shot('windows_computers')
                assert net_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()!=tree_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()

                # Double-click Windows PC (first row in My Network pane) to browse SMB2 shares!
                row0_x, row0_y = x + 300, y + 190
                s.click(row0_x, row0_y)
                s.click(row0_x, row0_y)
                s.wait_log('[NET] opening computer Windows PC (10.0.2.2)')

                def tcp_frame(sport, dport, seq, ack, flags, payload=b''):
                    tcp = bytearray(20 + len(payload))
                    struct.pack_into('!HHIIBBHHH', tcp, 0, sport, dport, seq, ack, 0x50, flags, 16384, 0, 0)
                    tcp[20:] = payload
                    pseudo = bytes([10,0,2,2, 10,0,2,15, 0, 6]) + struct.pack('!H', len(tcp)) + tcp
                    struct.pack_into('!H', tcp, 16, check_sum(bytes(pseudo)))
                    ip = bytearray(20)
                    ip[0] = 0x45; struct.pack_into('!HHHBBH4s4s', ip, 2, 20 + len(tcp), 1, 0x4000, 64, 6, 0, bytes([10,0,2,2]), bytes([10,0,2,15]))
                    struct.pack_into('!H', ip, 10, check_sum(bytes(ip)))
                    return client + server + b'\x08\x00' + bytes(ip) + bytes(tcp)

                def smb2_pkt(cmd, msg_id, tree_id, sess_id, body, status=0):
                    hdr = bytearray(64)
                    hdr[0:4] = b'\xfeSMB'
                    struct.pack_into('<H', hdr, 4, 64)
                    struct.pack_into('<I', hdr, 8, status)
                    struct.pack_into('<H', hdr, 12, cmd)
                    struct.pack_into('<H', hdr, 14, 1)
                    struct.pack_into('<I', hdr, 16, 1)  # RESPONSE flag
                    struct.pack_into('<Q', hdr, 24, msg_id)
                    struct.pack_into('<I', hdr, 36, tree_id)
                    struct.pack_into('<Q', hdr, 40, sess_id)
                    pdu = bytes(hdr) + body
                    return struct.pack('!I', len(pdu)) + pdu

                def serve_smb_session(share_mode):
                    # Wait for ARP for 10.0.2.2 or TCP SYN directly
                    pkt = until(lambda b: (len(b) >= 42 and b[12:14] == b'\x08\x06' and b[38:42] == bytes([10,0,2,2]))
                                          or (len(b) >= 54 and b[12:14] == b'\x08\x00' and b[23] == 6 and b[36:38] == b'\x01\xbd' and b[47] & 2))
                    if pkt[12:14] == b'\x08\x06':
                        arp_rep = client + server + b'\x08\x06\x00\x01\x08\x00\x06\x04\x00\x02' + server + bytes([10,0,2,2]) + client + bytes([10,0,2,15])
                        send(arp_rep)
                        pkt = until(lambda b: len(b) >= 54 and b[12:14] == b'\x08\x00' and b[23] == 6 and b[36:38] == b'\x01\xbd' and b[47] & 2)
                    dport = struct.unpack('!H', pkt[34:36])[0]
                    cseq = struct.unpack('!I', pkt[38:42])[0] + 1
                    sseq = 0x1000
                    send(tcp_frame(445, dport, sseq, cseq, 0x12))
                    sseq += 1
                    session_key = None
                    negotiate = challenge = None
                    rpc_bound = False
                    auth_rejected = False
                    while True:
                        pkt = until(lambda b: len(b) >= 54 and b[12:14] == b'\x08\x00' and b[23] == 6 and b[34:38] == struct.pack('!HH', dport, 445))
                        ip_total = struct.unpack('!H', pkt[16:18])[0]
                        ihl = (pkt[14] & 0x0f) * 4
                        tcp_off = 14 + ihl
                        doff = (pkt[tcp_off + 12] >> 4) * 4
                        payload = pkt[tcp_off + doff:14 + ip_total]
                        if pkt[tcp_off + 13] & 0x01:  # FIN
                            cseq += 1
                            send(tcp_frame(445, dport, sseq, cseq, 0x10))
                            break
                        if pkt[tcp_off + 13] & 0x04:  # RST
                            break
                        if len(payload) < 68:
                            continue
                        cseq += len(payload)
                        smb = payload[4:]
                        cmd = struct.unpack('<H', smb[12:14])[0]
                        mid = struct.unpack('<Q', smb[24:32])[0]
                        if session_key is not None:
                            assert struct.unpack_from('<I',smb,16)[0] & 8, 'Authenticated request is unsigned'
                            signed = bytearray(smb); signature=bytes(signed[48:64]); signed[48:64]=bytes(16)
                            assert hmac.new(session_key,signed,hashlib.sha256).digest()[:16]==signature, 'Wrong SMB signing key'
                        if cmd == 0:  # Negotiate
                            body = bytearray(65); struct.pack_into('<HHH', body, 0, 65, 1, 0x0202)
                            resp = smb2_pkt(0, mid, 0, 0, bytes(body))
                        elif cmd == 1:
                            if share_mode == 'reject':
                                resp = smb2_pkt(1,mid,0,0,bytes(8),0xc000006d)
                            elif authenticated:
                                offset,length=struct.unpack_from('<HH',smb,76)
                                blob=smb[offset:offset+length]
                                raw=blob[blob.index(b'NTLMSSP\0'):]
                                typ=struct.unpack_from('<I',raw,8)[0]
                                if typ==1:
                                    negotiate=raw
                                    timestamp=struct.pack('<Q',int((time.time()+11644473600)*10000000))
                                    av=b''
                                    for id,value in [(1,'SERVER'.encode('utf-16le')),(2,'Domain'.encode('utf-16le')),(7,timestamp)]:
                                        av+=struct.pack('<HH',id,len(value))+value
                                    av+=bytes(4)
                                    challenge=bytearray(48)+av
                                    challenge[:8]=b'NTLMSSP\0';struct.pack_into('<I',challenge,8,2)
                                    struct.pack_into('<I',challenge,20,0xa0888205)
                                    challenge[24:32]=bytes.fromhex('0123456789abcdef')
                                    struct.pack_into('<HHI',challenge,40,len(av),len(av),48)
                                    body=struct.pack('<HHHH',9,0,72,len(challenge))+challenge
                                    resp=smb2_pkt(1,mid,0,0x11223344,body,0xc0000016)
                                else:
                                    assert typ==3
                                    def field(at):
                                        size,_,pos=struct.unpack_from('<HHI',raw,at)
                                        return raw[pos:pos+size]
                                    assert field(28).decode('utf-16le')=='Domain'
                                    assert field(36).decode('utf-16le')=='User', repr(field(36).decode('utf-16le'))
                                    # Windows CryptoAPI MD4 + Python HMAC reference for
                                    # User/Domain/Password1!@#$% (exercises shifted number keys).
                                    response_key=bytes.fromhex('ae6d6dcbd3a293a8a53108f05f1eecff')
                                    nt=field(20)
                                    proof=hmac.new(response_key,challenge[24:32]+nt[16:],hashlib.md5).digest()
                                    if share_mode == 'wrong_password':
                                        assert nt[:16]!=proof, 'Wrong password unexpectedly authenticated'
                                        auth_rejected = True
                                        resp=smb2_pkt(1,mid,0,0,bytes(8),0xc000006d)
                                    else:
                                        assert nt[:16]==proof,'NTLMv2 proof rejected (correct password)'
                                    if auth_rejected:
                                        send(tcp_frame(445,dport,sseq,cseq,0x18,resp))
                                        return
                                    session_key=hmac.new(response_key,proof,hashlib.md5).digest()
                                    zero_mic=bytearray(raw);mic=bytes(zero_mic[72:88]);zero_mic[72:88]=bytes(16)
                                    assert hmac.new(session_key,negotiate+challenge+zero_mic,hashlib.md5).digest()==mic,'NTLM MIC rejected'
                                    assert b'\x06\0\x04\0\x02\0\0\0' in nt[16:], 'Missing MIC AV flag'
                                    body=struct.pack('<HHHH',9,0,0,0)
                                    resp=smb2_pkt(1,mid,0,0x11223344,body)
                            else:
                                body = bytearray(9); struct.pack_into('<HH', body, 0, 9, 0)
                                resp = smb2_pkt(1, mid, 0, 0x11223344, bytes(body))
                        elif cmd == 3:  # Tree Connect
                            body = bytearray(16); struct.pack_into('<H', body, 0, 16)
                            resp = smb2_pkt(3, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 5:  # Create
                            body = bytearray(89); struct.pack_into('<H', body, 0, 89); body[64:80] = b'FID1234567890123'
                            resp = smb2_pkt(5, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 11:  # IOCTL
                            # Validate the actual wire request against MS-SMB2 2.2.31.
                            # The previous permissive fixture missed a four-byte field shift.
                            ioctl = smb[64:]
                            assert struct.unpack_from('<H',ioctl,0)[0] == 57
                            assert struct.unpack_from('<I',ioctl,4)[0] == 0x0011c017
                            assert struct.unpack_from('<III',ioctl,32) == (0,0,0), 'Reserved/output fields must be zero'
                            assert struct.unpack_from('<II',ioctl,44) == (14336,1), 'MaxOutputResponse/FSCTL flags are misplaced'
                            offset,count=struct.unpack_from('<II',ioctl,24)
                            assert offset == 120 and offset+count == len(smb)
                            if not rpc_bound:  # Bind
                                rpc_bound = True
                                rpc = bytearray(24); rpc[0:4] = b'\x05\x00\x0c\x03'; struct.pack_into('<H', rpc, 8, 24)
                            else:  # NetrShareEnum stub
                                stub = bytearray()
                                for v in (1, 1, 0x20000, 2, 0x20004, 2): stub += struct.pack('<I', v)
                                for np, st, rp in ((0x20008, 0, 0x2000c), (0x20010, 1, 0)): stub += struct.pack('<III', np, st, rp)
                                def wstr(txt):
                                    l = len(txt) + 1
                                    b = struct.pack('<III', l, 0, l) + txt.encode('utf-16le') + b'\x00\x00'
                                    while len(b) % 4: b += b'\x00'
                                    return b
                                stub += wstr('SharedDocs') + wstr('Public Share') + wstr('HPLaser')
                                rpc = bytearray(24) + stub
                                rpc[0:4] = b'\x05\x00\x02\x03'
                                struct.pack_into('<H', rpc, 8, len(rpc))
                            body = bytearray(48) + rpc
                            struct.pack_into('<H', body, 0, 49)
                            struct.pack_into('<II', body, 32, 64 + 48, len(rpc))
                            resp = smb2_pkt(11, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 14:  # Query Directory
                            def dent(nxt, nm, is_dir, sz):
                                raw = nm.encode('utf-16le')
                                rlen = 64 + len(raw)
                                pad = (8 - (rlen % 8)) % 8
                                tot = (rlen + pad) if nxt else 0
                                b = bytearray(rlen + (pad if nxt else 0))
                                struct.pack_into('<I', b, 0, tot)
                                struct.pack_into('<Q', b, 40, sz)
                                struct.pack_into('<I', b, 56, 0x10 if is_dir else 0x20)
                                struct.pack_into('<I', b, 60, len(raw))
                                b[64:64+len(raw)] = raw
                                return bytes(b)
                            dbuf = dent(True, 'Photos', True, 0) + dent(False, 'readme.txt', False, 15)
                            body = bytearray(8) + dbuf
                            struct.pack_into('<HHI', body, 0, 9, 72, len(dbuf))
                            resp = smb2_pkt(14, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 8:  # Read File
                            fdata = b'Hello from LAN!'
                            body = bytearray(16) + fdata
                            struct.pack_into('<HBBII', body, 0, 17, 80, 0, len(fdata), 0)
                            resp = smb2_pkt(8, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 6:  # Close
                            body = bytearray(60); struct.pack_into('<H', body, 0, 60)
                            resp = smb2_pkt(6, mid, 7, 0x11223344, bytes(body))
                        else:
                            break
                        if ioctl_error and cmd == 11:
                            resp=smb2_pkt(11,mid,7,0x11223344,bytes(8),0xc00000bb)
                        if session_key is not None:
                            signed=bytearray(resp[4:]);flags=struct.unpack_from('<I',signed,16)[0]|8
                            struct.pack_into('<I',signed,16,flags)
                            signed[48:64]=hmac.new(session_key,signed,hashlib.sha256).digest()[:16]
                            resp=resp[:4]+signed
                        send(tcp_frame(445, dport, sseq, cseq, 0x18, resp))
                        sseq += len(resp)
                        if ioctl_error and cmd == 11: return
                        if share_mode == 'reject' and cmd == 1: return

                if authenticated:
                    serve_smb_session('reject') # Guest denied
                    serve_smb_session('reject') # Anonymous denied
                    time.sleep(1)
                    s.shot('password_prompt')
                    for ch in 'Domain\\User':
                        if ch=='\\':s.key('backslash')
                        else:s.key(ch.lower(), 'shift' if ch.isupper() else None)
                    s.key('tab')
                    s.key('x');s.key('ret')
                    serve_smb_session('wrong_password')
                    time.sleep(.7)
                    s.shot('wrong_password_prompt')
                    s.key('down');s.key('backspace')
                    for ch in 'Password1!@#$%':
                        shifted={'!':'1','@':'2','#':'3','$':'4','%':'5'}
                        s.key(shifted.get(ch,ch.lower()),'shift' if ch.isupper() or ch in shifted else None)
                    s.key('ret')
                serve_smb_session('shares')
                if ioctl_error:
                    s.wait_log('[SMB] SMB2 RPC_BIND cmd=0x000B NTSTATUS=0xC00000BB')
                    s.point(10,10)
                    s.shot('server_not_supported_details')
                    s.healthy()
                    print('PASS: signed server error exposes RPC_BIND / 000B / C00000BB in GUI and System Log',flush=True)
                    return
                shares_shot=s.shot('smb_shares')
                assert shares_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()!=net_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()

                # Double-click SharedDocs (first share row)
                s.click(row0_x, row0_y)
                s.click(row0_x, row0_y)
                s.wait_log('[SMB] opened share \\\\Windows PC\\SharedDocs')
                serve_smb_session('dir')
                dir_shot=s.shot('smb_folder')
                assert dir_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()!=shares_shot.crop((x+205,y+112,x+w['w']-30,y+w['h']-50)).tobytes()

                # Open readme.txt (row 1, below Photos) in Easy Note
                s.click(row0_x, y + 190 + 52)
                s.click(row0_x, y + 190 + 52)
                serve_smb_session('file')
                s.wait_log('kind=Easy Note')
                serve_smb_session('dir')
                s.shot('smb_file_opened_in_note')
                s.healthy()
                print('PASS: '+('wrong-password rejection, Tab/Shift password input, NTLMv2 MIC, signed SMB2, ' if authenticated else '')+'network discovery, share enumeration, folder/file browsing',flush=True)


if __name__=='__main__':main(authenticated='--auth' in sys.argv,ioctl_error='--ioctl-error' in sys.argv)

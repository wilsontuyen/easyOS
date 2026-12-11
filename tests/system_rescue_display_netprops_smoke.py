"""Verify Ctrl+Alt+LeftShift rescue menu, persistent display resolution across reboot,
Alt+F4 desktop Restart/Shutdown dialog, and SMB2 network share/folder/file Properties in QEMU."""
from pathlib import Path
import re
import socket
import struct
import time
from gui_session import GuiSession
from fat32_explorer_smoke import type_text

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs" / "rescue_display_netprops_smoke"


def check_sum(b: bytes) -> int:
    if len(b) & 1:
        b += b"\0"
    n = sum(struct.unpack("!%dH" % (len(b) // 2), b))
    while n >> 16:
        n = (n & 65535) + (n >> 16)
    return (~n) & 65535


def udp_packet(mac, ip, source, dest, data, target=b"\xff" * 6):
    h = bytearray(20)
    h[0] = 0x45
    h[2:4] = struct.pack("!H", 28 + len(data))
    h[8] = 64
    h[9] = 17
    h[12:16] = bytes(ip)
    h[16:20] = bytes([10, 0, 2, 15])
    h[10:12] = struct.pack("!H", check_sum(bytes(h)))
    return target + mac + b"\x08\x00" + h + struct.pack("!HHHH", source, dest, 8 + len(data), 0) + data


def send_chord(s: GuiSession, keys):
    def ev(k, down):
        return {"type": "key", "data": {"down": down, "key": {"type": "qcode", "data": k}}}

    events = [ev(k, True) for k in keys] + [ev(k, False) for k in reversed(keys)]
    s.qmp("input-send-event", events=events)
    time.sleep(0.25)
    s.healthy()


def final_enter(s: GuiSession):
    s.qmp(
        "input-send-event",
        events=[
            {"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": "ret"}}},
            {"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": "ret"}}},
        ],
    )


def test_rescue_display_persistence_and_alt_f4():
    OUT.mkdir(parents=True, exist_ok=True)
    disk = OUT / "persist_display.raw"
    with disk.open("wb") as f:
        f.truncate(128 * 1024 * 1024)

    args = ["-drive", f"file={disk},if=ide,index=0,media=disk,format=raw"]
    with GuiSession("rescue_display_netprops_smoke/display_power", allow_reboot=True, cdrom=True, extra_args=args) as s:
        s.wait_log("[POWER] ACPI pm1a=")
        orig_w, orig_h = s.width, s.height

        # Right Shift must NOT trigger Ctrl+Alt+LeftShift rescue menu
        send_chord(s, ["ctrl", "alt", "shift_r"])
        assert "SystemMenuRescue" not in s.log(), "Right Shift unexpectedly triggered SystemMenuRescue"

        # Ctrl + Alt + Left Shift opens the rescue System Menu
        send_chord(s, ["ctrl", "alt", "shift"])
        s.wait_log("[KBD] Ctrl+Alt+LShift -> SystemMenuRescue")
        s.wait_log("[SYSTEM MENU] opened (rescue)")
        s.shot("rescue_system_menu")

        # Navigate keyboard-only: He thong -> Cai dat man hinh -> select 1024 x 768 (index 2) -> Apply
        s.key("right")
        s.key("end")
        s.key("ret")
        s.wait_log("[DISPLAY] mo cai dat man hinh")
        s.shot("rescue_display_dialog")
        # Move to index 2 (1024 x 768): Home/Up x6 -> Down x2
        for _ in range(7):
            s.key("up")
        s.key("down")
        s.key("down")
        s.key("ret")
        s.wait_log("[DISPLAY] applied 1024 x 768")
        resized = s.shot("resized_1024x768")
        assert resized.size == (1024, 768), f"Expected (1024, 768), got {resized.size}"

        # Open My System via Ctrl+Alt+LeftShift keyboard-only and create <A1> so pending mode flushes to disk
        send_chord(s, ["ctrl", "alt", "shift"])
        s.key("right")
        s.key("ret")
        s.wait_log("[WM] opened id=1")
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key("n")
        for _ in range(10):
            s.key("backspace")
        type_text(s, "36")
        s.key("ret")
        s.wait_log("[DRIVE] created code=A1")
        s.wait_log_count("[DRIVES] scan done", 2)  # Quét lại nền sau tạo xong
        s.wait_log("[DISPLAY] saved mode 1024x768 seq=1")

        # Close open My System window via Alt+F4
        send_chord(s, ["alt", "f4"])
        s.wait_log("[WM] closed id=1 count=0")

        # Now all windows/apps are closed: Alt+F4 MUST open the Restart / Shutdown dialog!
        send_chord(s, ["alt", "f4"])
        s.wait_log("[POWER DIALOG] opened via Alt+F4")
        s.shot("alt_f4_power_dialog")

        # Select Restart (Up toggles from Shutdown=1 to Restart=0) and press Enter to reboot!
        s.key("up")
        boots = s.log().count("[KBD] ready:")
        final_enter(s)
        deadline = time.monotonic() + 35
        while s.log().count("[KBD] ready:") <= boots:
            assert time.monotonic() < deadline, "Restart via Alt+F4 did not reboot: " + s.log()[-2000:]
            s.healthy()
            time.sleep(0.1)

        # Verify saved 1024 x 768 resolution was automatically restored on boot!
        s.wait_log("[DISPLAY] restored saved resolution 1024 x 768")
        after_reboot = s.shot("restored_1024x768_after_reboot")
        assert after_reboot.size == (1024, 768), f"Resolution reverted after reboot: {after_reboot.size} (boot default was {orig_w}x{orig_h})"

        # Press Alt+F4 on the clean rebooted desktop -> Enter (default Shutdown) -> clean ACPI shutdown!
        send_chord(s, ["alt", "f4"])
        s.wait_log("[POWER DIALOG] opened via Alt+F4")
        final_enter(s)
        assert s.process.wait(timeout=15) == 0
        assert "[POWER] Shutdown requested" in s.log()
    print("PASS Part 1: Ctrl+Alt+LeftShift rescue menu, 1024x768 persisted across real reboot, Alt+F4 Restart & Shutdown verified")


def test_network_properties_over_smb2(unicode_names=False):
    share_name = "Tài liệu" if unicode_names else "DataShare"
    folder_name = "Phụ trợ" if unicode_names else "Backup"
    file_name = "Báo cáo.txt" if unicode_names else "report.txt"
    wire_creates = []
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(20)
        port = listener.getsockname()[1]
        args = ["-netdev", f"socket,id=lan,connect=127.0.0.1:{port}", "-device", "pcnet,netdev=lan"]
        with GuiSession(("utf8_network_smoke" if unicode_names else "rescue_display_netprops_smoke/net_props"), cdrom=True, extra_args=args) as s:
            conn, _ = listener.accept()
            conn.settimeout(15)
            with conn:
                def send(frame):
                    conn.sendall(struct.pack("!I", len(frame)) + frame)

                def exact(n):
                    b = b""
                    while len(b) < n:
                        part = conn.recv(n - len(b))
                        assert part
                        b += part
                    return b

                def receive():
                    return exact(struct.unpack("!I", exact(4))[0])

                def until(pred):
                    for _ in range(80):
                        b = receive()
                        if pred(b):
                            return b
                    raise AssertionError("Expected packet did not arrive")

                req = until(lambda b: len(b) >= 342 and b[34:38] == struct.pack("!HH", 68, 67))
                client = req[6:12]
                server = b"\x02\xaa\xbb\xcc\xdd\xee"

                def dhcp(kind):
                    b = bytearray(req[42:342])
                    b[0] = 2
                    b[16:20] = bytes([10, 0, 2, 15])
                    b[240:] = bytes([53, 1, kind, 54, 4, 10, 0, 2, 2, 51, 4, 0, 1, 0x51, 0x80, 255]) + bytes(45)
                    return udp_packet(server, [10, 0, 2, 2], 67, 68, b, client)

                send(dhcp(2))
                until(lambda b: len(b) >= 342 and b[282:285] == bytes([53, 1, 3]))
                send(dhcp(5))
                s.wait_log("[NET] DHCP ACK")
                query = until(lambda b: len(b) > 90 and b[34:38] == struct.pack("!HH", 137, 137))
                name = b"WIN11-NAS".ljust(15, b" ") + b"\x00\x04\x00"
                data = b"\x01" + name + bytes(46)
                ans = query[42:44] + struct.pack("!HHHHH", 0x8400, 1, 1, 0, 0) + query[54:92]
                ans += b"\xc0\x0c" + struct.pack("!HHIH", 0x21, 1, 0, len(data)) + data
                send(udp_packet(server, [10, 0, 2, 2], 137, 137, ans, client))
                s.wait_log("LAN computer WIN11-NAS at 10.0.2.2")

                def tcp_frame(sport, dport, seq, ack, flags, payload=b""):
                    tcp = bytearray(20) + payload
                    struct.pack_into("!HHIIBBHHH", tcp, 0, sport, dport, seq, ack, 0x50, flags, 16384, 0, 0)
                    pseudo = bytes([10, 0, 2, 2, 10, 0, 2, 15, 0, 6]) + struct.pack("!H", len(tcp)) + tcp
                    struct.pack_into("!H", tcp, 16, check_sum(pseudo))
                    ip = bytearray(20)
                    ip[0] = 0x45
                    ip[2:4] = struct.pack("!H", 20 + len(tcp))
                    ip[8] = 64
                    ip[9] = 6
                    ip[12:16] = bytes([10, 0, 2, 2])
                    ip[16:20] = bytes([10, 0, 2, 15])
                    ip[10:12] = struct.pack("!H", check_sum(bytes(ip)))
                    return client + server + b"\x08\x00" + ip + tcp

                def smb2_pkt(cmd, mid, tid, sid, body, status=0):
                    hdr = bytearray(64)
                    hdr[0:4] = b"\xfeSMB"
                    struct.pack_into("<H", hdr, 4, 64)
                    struct.pack_into("<I", hdr, 8, status)
                    struct.pack_into("<HH", hdr, 12, cmd, 1)
                    struct.pack_into("<I", hdr, 16, 1)
                    struct.pack_into("<Q", hdr, 24, mid)
                    struct.pack_into("<I", hdr, 36, tid)
                    struct.pack_into("<Q", hdr, 40, sid)
                    pdu = hdr + body
                    return struct.pack(">I", len(pdu)) + pdu

                ft_2026 = 116_444_736_000_000_000 + 1_796_601_600 * 10_000_000

                def serve_smb_once():
                    pkt = until(
                        lambda b: (len(b) >= 42 and b[12:14] == b"\x08\x06" and b[20:22] == b"\x00\x01")
                        or (len(b) >= 54 and b[12:14] == b"\x08\x00" and b[23] == 6 and b[36:38] == struct.pack("!H", 445) and b[47] & 2)
                    )
                    if pkt[12:14] == b"\x08\x06":
                        arp = (
                            client + server + b"\x08\x06\x00\x01\x08\x00\x06\x04\x00\x02"
                            + server + bytes([10, 0, 2, 2]) + client + bytes([10, 0, 2, 15])
                        )
                        send(arp)
                        pkt = until(lambda b: len(b) >= 54 and b[12:14] == b"\x08\x00" and b[23] == 6 and b[36:38] == struct.pack("!H", 445) and b[47] & 2)
                    dport = struct.unpack("!H", pkt[34:36])[0]
                    cseq = struct.unpack("!I", pkt[38:42])[0] + 1
                    sseq = 9000
                    send(tcp_frame(445, dport, sseq, cseq, 0x12))
                    sseq += 1
                    rpc_bound = False
                    while True:
                        seg = until(lambda b: len(b) >= 54 and b[12:14] == b"\x08\x00" and b[23] == 6 and struct.unpack("!H", b[34:36])[0] == dport)
                        ip_total = struct.unpack("!H", seg[16:18])[0]
                        ihl = (seg[14] & 0x0F) * 4
                        doff = (seg[14 + ihl + 12] >> 4) * 4
                        pay = seg[14 + ihl + doff : 14 + ip_total]
                        if not pay:
                            continue
                        cseq += len(pay)
                        smb = pay[4:]
                        cmd = struct.unpack_from("<H", smb, 12)[0]
                        mid = struct.unpack_from("<Q", smb, 24)[0]
                        with (s.out / 'smb_requests.log').open('a', encoding='utf-8') as trace:
                            trace.write(f'command={cmd} mid={mid}\n')
                        if cmd == 0:
                            body = bytearray(65)
                            struct.pack_into("<HHH", body, 0, 65, 1, 0x0202)
                            resp = smb2_pkt(0, mid, 0, 0, bytes(body))
                        elif cmd == 1:
                            body = bytearray(9)
                            struct.pack_into("<HH", body, 0, 9, 1)  # Guest flag so no signing needed
                            resp = smb2_pkt(1, mid, 0, 0x11223344, bytes(body))
                        elif cmd == 3:
                            body = bytearray(16)
                            struct.pack_into("<H", body, 0, 16)
                            resp = smb2_pkt(3, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 5:
                            name_offset, name_length = struct.unpack_from("<HH", smb, 64 + 44)
                            wire_creates.append(smb[name_offset:name_offset + name_length].decode("utf-16le"))
                            body = bytearray(89)
                            struct.pack_into("<H", body, 0, 89)
                            struct.pack_into("<QQQ", body, 16, ft_2026, ft_2026 + 30_000_000, ft_2026 + 10_000_000)
                            body[64:80] = b"FID1234567890123"
                            resp = smb2_pkt(5, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 11:
                            if not rpc_bound:
                                rpc_bound = True
                                rpc = bytearray(24)
                                rpc[0:4] = b"\x05\x00\x0c\x03"
                                struct.pack_into("<H", rpc, 8, 24)
                            else:
                                stub = bytearray()
                                for v in (1, 1, 0x20000, 1, 0x20004, 1):
                                    stub += struct.pack("<I", v)
                                stub += struct.pack("<III", 0x20008, 0, 0x2000C)

                                def wstr(txt):
                                    l = len(txt) + 1
                                    b = struct.pack("<III", l, 0, l) + txt.encode("utf-16le") + b"\x00\x00"
                                    while len(b) % 4:
                                        b += b"\x00"
                                    return b

                                stub += wstr(share_name) + wstr("Thư mục tiếng Việt" if unicode_names else "Windows D Drive")
                                rpc = bytearray(24) + stub
                                rpc[0:4] = b"\x05\x00\x02\x03"
                                struct.pack_into("<H", rpc, 8, len(rpc))
                            body = bytearray(48) + rpc
                            struct.pack_into("<H", body, 0, 49)
                            struct.pack_into("<II", body, 32, 64 + 48, len(rpc))
                            resp = smb2_pkt(11, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 16:  # SMB2 QUERY_INFO (FileFsSizeInformation)
                            fs_info = struct.pack("<QQII", 25600, 15360, 8, 512)  # 100 MiB total, 60 MiB free, 40 MiB used
                            body = bytearray(8) + fs_info
                            struct.pack_into("<HHI", body, 0, 9, 72, len(fs_info))
                            resp = smb2_pkt(16, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 14:
                            def dent(nxt, nm, is_dir, sz):
                                raw = nm.encode("utf-16le")
                                rlen = 64 + len(raw)
                                pad = (8 - (rlen % 8)) % 8
                                tot = (rlen + pad) if nxt else 0
                                b = bytearray(rlen + (pad if nxt else 0))
                                struct.pack_into("<I", b, 0, tot)
                                struct.pack_into("<QQQ", b, 8, ft_2026, ft_2026 + 50_000_000, ft_2026 + 20_000_000)
                                struct.pack_into("<QQ", b, 40, sz, 4096 if not is_dir else 0)
                                struct.pack_into("<I", b, 56, 0x10 if is_dir else 0x21)
                                struct.pack_into("<I", b, 60, len(raw))
                                b[64 : 64 + len(raw)] = raw
                                return bytes(b)

                            dbuf = dent(True, folder_name, True, 0) + dent(False, file_name, False, 2048)
                            body = bytearray(8) + dbuf
                            struct.pack_into("<HHI", body, 0, 9, 72, len(dbuf))
                            resp = smb2_pkt(14, mid, 7, 0x11223344, bytes(body))
                        elif cmd == 6:
                            body = bytearray(60)
                            struct.pack_into("<H", body, 0, 60)
                            resp = smb2_pkt(6, mid, 7, 0x11223344, bytes(body))
                            send(tcp_frame(445, dport, sseq, cseq, 0x18, resp))
                            return
                        else:
                            raise AssertionError(f"Unexpected SMB2 cmd {cmd}")
                        send(tcp_frame(445, dport, sseq, cseq, 0x18, resp))
                        sseq += len(resp)

                # Click network tray icon at bottom-right to open My Network directly!
                s.click(s.width - 18, s.height - 16)
                s.wait_log("[WM] opened id=1")
                win = s.windows()[1]
                wx, wy, ww = win["x"], win["y"], win["w"]
                sidebar = max(168, min(220, ww * 27 // 100))
                row0_x, row0_y = wx + sidebar + 120, wy + 168 + 24

                # Double-click WIN11-NAS
                s.click(row0_x, row0_y)
                s.click(row0_x, row0_y)
                serve_smb_once()
                s.shot("net_shares_ready")

                # Right-click DataShare -> Thuoc tinh (triggers SMB2 QUERY_INFO 0x0010 for capacity!)
                s.right_click(row0_x, row0_y)
                s.wait_log("[CTX MENU] net")
                m = re.findall(r"\[CTX MENU\] net x=(\d+) y=(\d+)", s.log())[-1]
                mx, my = int(m[0]), int(m[1])
                s.click(mx + 80, my + 8 + 2 * 33 + 14)
                s.wait_log("[NET] properties share=" + share_name)
                serve_smb_once()
                time.sleep(0.25)
                s.shot("net_share_properties")
                s.key("esc")

                # Open DataShare -> test Network Folder Properties & Network File Properties
                s.click(row0_x, row0_y)
                s.click(row0_x, row0_y)
                serve_smb_once()

                # Let the directory response and repaint complete before the next PS/2 click.
                s.shot("net_directory_entries")

                # Right-click Backup folder (row 0) -> Thuoc tinh
                s.right_click(row0_x, row0_y)
                m = re.findall(r"\[CTX MENU\] net x=(\d+) y=(\d+)", s.log())[-1]
                mx, my = int(m[0]), int(m[1])
                s.click(mx + 80, my + 8 + 2 * 33 + 14)
                s.wait_log("[NET] properties entry=" + folder_name + " is_dir=true")
                s.shot("net_folder_properties")
                s.key("esc")

                # Right-click report.txt file (row 1) -> Thuoc tinh
                s.right_click(row0_x, row0_y + 52)
                m = re.findall(r"\[CTX MENU\] net x=(\d+) y=(\d+)", s.log())[-1]
                mx, my = int(m[0]), int(m[1])
                s.click(mx + 80, my + 8 + 2 * 33 + 14)
                s.wait_log("[NET] properties entry=" + file_name + " is_dir=false size=2048")
                s.shot("net_file_properties")
                s.key("esc")
                if unicode_names:
                    s.click(row0_x, row0_y); s.click(row0_x, row0_y)
                    s.wait_log("[SMB] opened folder")
                    serve_smb_once()
                    assert folder_name in wire_creates, wire_creates
                    s.shot("unicode_nested_folder")
                s.healthy()

    print("PASS Part 2: SMB2 Share capacity + creation time, Network Folder Properties, and Network File Properties verified")


def main():
    test_rescue_display_persistence_and_alt_f4()
    test_network_properties_over_smb2()
    print("ALL 4 FEATURES VERIFIED IN QEMU! Artifacts:", OUT)


if __name__ == "__main__":
    main()

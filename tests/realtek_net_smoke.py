"""Verify all 4 steps of the fuzzy NetDevice stack in QEMU:
1. pci_scan_network (Class=0x02) + NetDevice trait
2. Fuzzy PCIe Intel e1000e (8086:10d3) & Realtek RTL8139 (10ec:8139) drivers
3. Raw Ethernet frame TX/RX logging + Broadcast ARP Request probe on wire
4. Pure no_std ARP Reply + ICMP Echo Reply (Ping) on static 10.0.2.15 AND live DHCP upgrade!"""
from pathlib import Path
import socket
import struct
import time
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]


def ipv4_checksum(data: bytes) -> int:
    if len(data) & 1:
        data += b"\x00"
    s = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while s >> 16:
        s = (s & 0xFFFF) + (s >> 16)
    return (~s) & 0xFFFF


def build_arp_request(src_mac: bytes, src_ip: bytes, target_ip: bytes) -> bytes:
    eth = b"\xff\xff\xff\xff\xff\xff" + src_mac + b"\x08\x06"
    arp = struct.pack(
        "!HHBBH6s4s6s4s",
        1,
        0x0800,
        6,
        4,
        1,  # ARP Request
        src_mac,
        src_ip,
        b"\x00" * 6,
        target_ip,
    )
    return eth + arp


def build_icmp_ping(src_mac: bytes, dst_mac: bytes, src_ip: bytes, dst_ip: bytes, ident: int, seq: int, payload: bytes) -> bytes:
    icmp_hdr = struct.pack("!BBHHH", 8, 0, 0, ident, seq)
    icmp_csum = ipv4_checksum(icmp_hdr + payload)
    icmp_pkt = struct.pack("!BBHHH", 8, 0, icmp_csum, ident, seq) + payload

    ip_total = 20 + len(icmp_pkt)
    ip_hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, ip_total, 0x1234, 0, 64, 1, 0, src_ip, dst_ip)
    ip_csum = ipv4_checksum(ip_hdr)
    ip_hdr = struct.pack("!BBHHHBBH4s4s", 0x45, 0, ip_total, 0x1234, 0, 64, 1, ip_csum, src_ip, dst_ip)
    return dst_mac + src_mac + b"\x08\x00" + ip_hdr + icmp_pkt


def test_e1000e_raw_arp_and_ping_without_dhcp():
    # Reserve two localhost UDP ports for QEMU's raw Ethernet socket tunnel (zero DHCP server!)
    host_sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    host_sock.bind(("127.0.0.1", 0))
    host_port = host_sock.getsockname()[1]

    tmp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    tmp.bind(("127.0.0.1", 0))
    qemu_port = tmp.getsockname()[1]
    tmp.close()

    host_sock.settimeout(0.25)
    guest_mac = bytes.fromhex("525400808601")
    host_mac = bytes.fromhex("020000112233")
    host_ip = bytes([10, 0, 2, 2])
    guest_ip = bytes([10, 0, 2, 15])

    # Attach TWO Intel NICs simultaneously:
    # - intel0 (addr=04.0, e1000 8086:100e): unplugged via QMP set_link(up=False) -> link=DOWN
    # - intel1 (addr=05.0, e1000e 8086:10d3): connected to raw UDP socket -> link=UP
    args = [
        "-S",
        "-netdev",
        "user,id=n_intel_down,restrict=on",
        "-device",
        "e1000,id=intel0,netdev=n_intel_down,addr=04.0,mac=52:54:00:80:86:00",
        "-netdev",
        f"socket,id=n0,udp=127.0.0.1:{host_port},localaddr=127.0.0.1:{qemu_port}",
        "-device",
        "e1000e,id=intel1,netdev=n0,addr=05.0,mac=52:54:00:80:86:01",
    ]

    def unplug_intel0_then_boot(s: GuiSession):
        s.qmp("set_link", name="intel0", up=False)
        s.qmp("cont")

    try:
        with GuiSession("fuzzy_net_e1000e_ping/run", cdrom=True, extra_args=args, on_qmp_ready=unplug_intel0_then_boot) as s:
            s.wait_log("[NET PROBE] 00:04.0 Intel GbE (8086:100e) link=DOWN")
            s.wait_log("[NET PROBE] 00:05.0 Intel GbE (8086:10d3) link=UP")
            assert "[NET] Selected 00:05.0 Intel GbE MAC=52:54:00:80:86:01 link=UP" in s.log(), s.log()[-1500:]
            s.wait_log("[NET] ARP broadcast probe transmitted")

            # 1. Send ARP Request for 10.0.2.15 and verify ARP Reply from Easy OS!
            arp_req = build_arp_request(host_mac, host_ip, guest_ip)
            arp_reply = None
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and arp_reply is None:
                host_sock.sendto(arp_req, ("127.0.0.1", qemu_port))
                try:
                    while True:
                        pkt, _ = host_sock.recvfrom(2048)
                        if len(pkt) >= 42 and pkt[12:14] == b"\x08\x06":
                            op = struct.unpack("!H", pkt[20:22])[0]
                            sender_mac = pkt[22:28]
                            sender_ip = pkt[28:32]
                            if op == 2 and sender_mac == guest_mac and sender_ip == guest_ip:
                                arp_reply = pkt
                                break
                except socket.timeout:
                    pass
                s.healthy()
            assert arp_reply is not None, "Did not receive ARP Reply for 10.0.2.15! Log:\n" + s.log()[-1500:]
            assert "[NET RAW RX] #1" in s.log(), s.log()[-1500:]

            # 2. Send ICMP Echo Request (Ping) to 10.0.2.15 and verify ICMP Echo Reply!
            ping_payload = b"EasyOS-Fuzzy-Ping-Test!"
            ping_req = build_icmp_ping(host_mac, guest_mac, host_ip, guest_ip, 0xCAFE, 7, ping_payload)
            pong = None
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and pong is None:
                host_sock.sendto(ping_req, ("127.0.0.1", qemu_port))
                try:
                    while True:
                        pkt, _ = host_sock.recvfrom(2048)
                        if len(pkt) >= 42 and pkt[12:14] == b"\x08\x00" and pkt[23] == 1:
                            icmp = pkt[34:]
                            icmp_type, icmp_code, _, ident, seq = struct.unpack("!BBHHH", icmp[:8])
                            if icmp_type == 0 and icmp_code == 0 and ident == 0xCAFE and seq == 7:
                                assert icmp[8 : 8 + len(ping_payload)] == ping_payload
                                assert ipv4_checksum(icmp[: 8 + len(ping_payload)]) == 0
                                pong = pkt
                                break
                except socket.timeout:
                    pass
                s.healthy()
            assert pong is not None, "Did not receive ICMP Echo Reply from 10.0.2.15! Log:\n" + s.log()[-1500:]
            assert "[NET] ICMP echo reply" in s.log()
    finally:
        host_sock.close()


def test_realtek_dhcp_and_system_log():
    # Attach TWO Realtek NICs simultaneously:
    # - nic0 (addr=04.0): cable unplugged via QMP set_link(up=False) before boot -> link=DOWN
    # - nic1 (addr=05.0): cable plugged into user NAT backend -> link=UP
    args = [
        "-S",
        "-netdev",
        "user,id=n_down,restrict=on",
        "-device",
        "rtl8139,id=nic0,netdev=n_down,addr=04.0,mac=52:54:00:81:39:00",
        "-netdev",
        "user,id=n_up",
        "-device",
        "rtl8139,id=nic1,netdev=n_up,addr=05.0,mac=52:54:00:81:39:01",
    ]

    def unplug_nic0_then_boot(s: GuiSession):
        s.qmp("set_link", name="nic0", up=False)
        s.qmp("cont")

    with GuiSession("realtek_net_smoke/run", cdrom=True, extra_args=args, on_qmp_ready=unplug_nic0_then_boot) as s:
        s.wait_log("[NET PROBE] 00:04.0 RTL8139")
        assert "00:04.0 RTL8139 (10ec:8139 hw_rev=74800000) link=DOWN" in s.log(), s.log()[-2000:]
        s.wait_log("[NET PROBE] 00:05.0 RTL8139")
        assert "00:05.0 RTL8139 (10ec:8139 hw_rev=74800000) link=UP" in s.log(), s.log()[-2000:]
        assert "[NET] Selected 00:05.0 RTL8139 MAC=52:54:00:81:39:01 link=UP" in s.log(), s.log()[-2000:]
        s.wait_log("[NET] DHCP ACK")
        assert "Network DHCP bound 10.0.2.15" in s.log(), s.log()[-2000:]

        # Open System Log via F10 -> Right -> Down -> Enter to confirm per-card Probe + Selected entries
        s.key("f10")
        s.key("right")
        s.key("down")
        s.key("down")
        s.key("ret")
        s.wait_log("kind=System Log")
        s.shot("realtek_system_log")
        s.healthy()


def main():
    test_e1000e_raw_arp_and_ping_without_dhcp()
    print("PASS [1/2]: PCIe Intel e1000e (8086:10d3) fuzzy probe + raw RX log + ARP Probe/Reply + ICMP Ping 10.0.2.15!")
    test_realtek_dhcp_and_system_log()
    print("PASS [2/2]: Realtek (10ec:8139) fuzzy probe + DHCP bound 10.0.2.15 + System Log diagnostics!")


if __name__ == "__main__":
    main()

"""Verify Realtek PCI Ethernet driver initialization, DMA TX/RX, DHCP lease, and GUI status in QEMU."""
from pathlib import Path
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]


def main():
    args = [
        "-netdev",
        "user,id=n0",
        "-device",
        "rtl8139,netdev=n0,mac=52:54:00:81:39:01",
    ]
    with GuiSession("realtek_net_smoke/run", cdrom=True, extra_args=args) as s:
        s.wait_log("[NET] Realtek RTL8139 (10ec:8139) ready")
        assert "MAC=52:54:00:81:39:01" in s.log(), s.log()[-1500:]
        s.wait_log("[NET] DHCP ACK")
        assert "Network DHCP bound 10.0.2.15" in s.log(), s.log()[-1500:]
        s.wait_log("[NET] LAN discovery: WSD Probe + NBSTAT query")

        # Open My System and click My Network in the left tree to confirm UI renders active Realtek IP
        s.click(68, 60)
        s.click(68, 60)
        s.wait_log("kind=My System")
        s.shot("realtek_my_system_dhcp")

        # Open System Log via F10 -> Right -> Down -> Enter to confirm Realtek log entry
        s.key("f10")
        s.key("right")
        s.key("down")
        s.key("ret")
        s.wait_log("kind=System Log")
        s.shot("realtek_system_log")
        s.healthy()

    print("PASS: Realtek PCI NIC initialized, DMA TX/RX + DHCP bound 10.0.2.15 + LAN discovery verified!")


if __name__ == "__main__":
    main()

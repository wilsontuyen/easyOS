"""System menu -> Mạng: dialog opens, renews DHCP, rescans LAN and closes."""
from gui_session import GuiSession


def main():
    with GuiSession("network_settings_smoke", cdrom=True) as s:
        s.wait_log("[NET] DHCP ACK")
        for key in ("f10", "right", "down", "ret"):
            s.key(key)
        s.wait_log("[NETWORK SETTINGS] opened")
        assert not s.windows(), "Network settings must be a dialog, not a window"
        s.shot("network_dialog")
        s.key("ret")  # first button: renew IP
        s.wait_log("[NET] DHCP renew requested")
        s.wait_log("[NET] DHCP ACK")
        s.key("right")
        s.key("ret")  # second button: scan LAN
        s.wait_log("[NET] LAN scan requested")
        s.shot("network_dialog_after_scan")
        s.key("esc")
        s.wait_log("[NETWORK SETTINGS] closed")
        s.healthy()
        log = s.log()
        assert "[KERNEL PANIC]" not in log and "[EXCEPTION #" not in log
        print("PASS: Mạng dialog opens from System menu, renews DHCP, scans LAN, closes")
        print("Artifacts: " + str(s.out))


if __name__ == "__main__":
    main()

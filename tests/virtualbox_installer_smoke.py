"""Own a temporary VM + VDI; test partitioning, FAT32 install from ISO, then boot from VDI without ISO."""
import os
from pathlib import Path
import shutil
import subprocess
import time
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "Logs/virtualbox_installer_smoke"
VBOX = r"C:\Program Files\Oracle\VirtualBox\VBoxManage.exe"

SCANCODES = {
    "f10": ("44", "c4"),
    "enter": ("1c", "9c"),
    "esc": ("01", "81"),
    "up": ("e0", "48", "e0", "c8"),
    "down": ("e0", "50", "e0", "d0"),
    "home": ("e0", "47", "e0", "c7"),
    "end": ("e0", "4f", "e0", "cf"),
    "right": ("e0", "4d", "e0", "cd"),
    "n": ("31", "b1"),
    "d": ("20", "a0"),
    "f": ("21", "a1"),
    "e": ("12", "92"),
    "r": ("13", "93"),
    "a": ("1e", "9e"),
    "b": ("30", "b0"),
    "o": ("18", "98"),
    "x": ("2d", "ad"),
    "space": ("39", "b9"),
    "s": ("1f", "9f"),
    "0": ("0b", "8b"),
    "1": ("02", "82"),
    "2": ("03", "83"),
    "8": ("09", "89"),
}


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    iso_image = build_image(build_log=OUT / "build.log").parent / "easyos.iso"
    pid = os.getpid()
    name = f"Easy OS Installer Test {pid}"
    vdi_path = OUT / f"test-disk-{pid}.vdi"
    serial_iso = OUT / f"serial-iso-{pid}.log"
    serial_hdd = OUT / f"serial-hdd-{pid}.log"
    prefix = ["rtk", "proxy"] if shutil.which("rtk") else []

    def vbox(*args, check=True):
        result = subprocess.run(
            [*prefix, VBOX, *args],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )
        if check and result.returncode:
            raise AssertionError(result.stdout + result.stderr)
        return result.stdout

    def read_log(path: Path) -> str:
        return path.read_text(errors="replace") if path.exists() else ""

    def wait_for(predicate, log_path: Path, message: str, timeout=50):
        deadline = time.monotonic() + timeout
        while not predicate():
            assert time.monotonic() < deadline, message + "\n" + read_log(log_path)[-2500:]
            time.sleep(0.2)

    def press(*keys):
        codes = []
        for k in keys:
            codes.extend(SCANCODES[k])
        vbox("controlvm", name, "keyboardputscancode", *codes)
        time.sleep(0.3)

    def shot(label: str):
        time.sleep(0.5)
        vbox("controlvm", name, "screenshotpng", str(OUT / f"{label}.png"))

    registered = False
    created_vdi = False
    try:
        vbox("createmedium", "disk", "--filename", str(vdi_path), "--size", "256", "--format", "VDI")
        created_vdi = True
        vbox("createvm", "--name", name, "--ostype", "Other_64", "--basefolder", str(OUT), "--register")
        registered = True
        vbox(
            "modifyvm", name,
            "--memory", "256", "--cpus", "1", "--firmware", "bios",
            "--x86-pae", "on", "--x86-long-mode", "on", "--ioapic", "on",
            "--graphicscontroller", "vboxvga", "--vram", "32",
            "--boot1", "dvd", "--boot2", "disk", "--boot3", "none", "--boot4", "none",
            "--nic1", "none",
            "--uart1", "0x3f8", "4", "--uartmode1", "file", str(serial_iso),
        )
        vbox("storagectl", name, "--name", "IDE", "--add", "ide", "--controller", "PIIX4")
        vbox("storageattach", name, "--storagectl", "IDE", "--port", "0", "--device", "0",
             "--type", "hdd", "--medium", str(vdi_path))
        vbox("storageattach", name, "--storagectl", "IDE", "--port", "1", "--device", "0",
             "--type", "dvddrive", "--medium", str(iso_image))

        # Phase 1: Boot from ISO, split VDI into 2 FAT32 partitions (100 MiB + 120 MiB) + Unallocated, install
        vbox("startvm", name, "--type", "headless")
        wait_for(lambda: "[KBD] ready:" in read_log(serial_iso), serial_iso, "VBox ISO boot did not reach GUI")
        assert "[SETUP] payload ready bytes=" in read_log(serial_iso)

        # Open Easy OS Setup via System Menu: F10 -> Right -> Down x2 -> Enter
        press("f10")
        press("right", "down", "down", "down", "enter")
        wait_for(lambda: "[SETUP] opened disks=1" in read_log(serial_iso), serial_iso, "VBox Setup did not find VDI")
        shot("01_vbox_setup_initial")

        # Create Partition 1: 100 MiB
        press("n")
        press("1", "0", "0", "enter")
        wait_for(lambda: "mib=100" in read_log(serial_iso), serial_iso, "Partition 1 not created")

        # Select Unallocated and create Partition 2: 120 MiB
        press("down")
        press("n")
        press("1", "2", "0", "enter")
        wait_for(lambda: "mib=120" in read_log(serial_iso), serial_iso, "Partition 2 not created")
        shot("02_vbox_two_partitions")

        # Select Partition 1 and install
        press("home", "down", "enter")
        wait_for(lambda: "[SETUP] confirm target_disk=0 target_part=0" in read_log(serial_iso),
                 serial_iso, "ConfirmErase did not open")
        shot("03_vbox_confirm_erase")
        press("x", "o", "a", "space", "b", "o", "enter")
        wait_for(lambda: "[SETUP] install complete disk=0 target_part=0 parts=2" in read_log(serial_iso),
                 serial_iso, "VBox install did not complete", timeout=75)
        shot("04_vbox_install_done")

        # Power off VM via ACPI Shutdown (Esc on Done closes Setup & hides it, then F10 -> End -> Enter -> Right -> Enter)
        press("esc")
        press("f10")
        press("end", "enter")
        press("right", "enter")
        wait_for(lambda: 'VMState="poweroff"' in vbox("showvminfo", name, "--machinereadable"),
                 serial_iso, "VBox did not power off after install")

        # Phase 2: Detach ISO completely, boot ONLY from the installed VDI!
        vbox("storageattach", name, "--storagectl", "IDE", "--port", "1", "--device", "0",
             "--type", "dvddrive", "--medium", "emptydrive")
        vbox("modifyvm", name, "--boot1", "disk", "--boot2", "none",
             "--uartmode1", "file", str(serial_hdd))

        vbox("startvm", name, "--type", "headless")
        wait_for(lambda: "[KBD] ready:" in read_log(serial_hdd), serial_hdd, "VBox failed to boot from installed VDI!")
        assert "[SETUP] no payload (disk boot) - setup hidden" in read_log(serial_hdd)
        shot("05_vbox_booted_from_vdi_no_setup")

        # Open System Menu on VDI boot to verify Setup is hidden (5 items) and shut down cleanly
        press("f10")
        shot("06_vbox_installed_menu_without_setup")
        press("end", "enter")
        press("right", "enter")
        wait_for(lambda: 'VMState="poweroff"' in vbox("showvminfo", name, "--machinereadable"),
                 serial_hdd, "VBox VDI boot did not power off")

        for log_path in (serial_iso, serial_hdd):
            text = read_log(log_path)
            assert "[KERNEL PANIC]" not in text and "[EXCEPTION #" not in text

        print("PASS: VirtualBox ISO partitioning (100 MiB + 120 MiB FAT32), install, ISO removal, and standalone VDI boot!")
        print("Artifacts:", OUT)
    finally:
        if registered:
            vbox("controlvm", name, "poweroff", check=False)
            time.sleep(0.5)
            vbox("storageattach", name, "--storagectl", "IDE", "--port", "0", "--device", "0",
                 "--medium", "none", check=False)
            vbox("storageattach", name, "--storagectl", "IDE", "--port", "1", "--device", "0",
                 "--medium", "none", check=False)
            vbox("unregistervm", name, check=False)
        if created_vdi:
            vbox("closemedium", "disk", str(vdi_path), "--delete", check=False)


if __name__ == "__main__":
    main()

"""Own a temporary, diskless VM; test BIOS ISO menu/reset/poweroff without changing user VMs."""
from pathlib import Path
import os
import subprocess
import time
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'Logs/virtualbox_power_smoke'
VBOX = r'C:\Program Files\Oracle\VirtualBox\VBoxManage.exe'


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    image = build_image(build_log=OUT / 'build.log').parent / 'easyos.iso'
    name = 'Easy OS Power Test {}'.format(os.getpid())
    serial = OUT / ('serial-{}.log'.format(os.getpid()))
    def vbox(*args, check=True):
        result = subprocess.run(['rtk', 'proxy', VBOX, *args], capture_output=True, text=True,
                                encoding='utf-8', errors='replace', timeout=50)
        if check and result.returncode: raise AssertionError(result.stdout + result.stderr)
        return result.stdout
    def log(): return serial.read_text(errors='replace') if serial.exists() else ''
    def wait_for(predicate, message):
        deadline = time.monotonic() + 40
        while not predicate():
            assert time.monotonic() < deadline, message + '\n' + log()[-2500:]
            time.sleep(0.2)
    def key(*codes):
        vbox('controlvm', name, 'keyboardputscancode', *codes)
        time.sleep(0.35)
    def shot(label):
        time.sleep(0.5)
        vbox('controlvm', name, 'screenshotpng', str(OUT / (label + '.png')))
    registered = False
    try:
        vbox('createvm', '--name', name, '--ostype', 'Other_64', '--basefolder', str(OUT), '--register')
        registered = True
        vbox('modifyvm', name, '--memory', '256', '--cpus', '1', '--firmware', 'bios',
             '--x86-pae', 'on', '--x86-long-mode', 'on', '--ioapic', 'on',
             '--graphicscontroller', 'vboxvga', '--vram', '32', '--boot1', 'dvd',
             '--boot2', 'none', '--boot3', 'none', '--boot4', 'none', '--nic1', 'none',
             '--uart1', '0x3f8', '4', '--uartmode1', 'file', str(serial))
        vbox('storagectl', name, '--name', 'IDE', '--add', 'ide', '--controller', 'PIIX4')
        vbox('storageattach', name, '--storagectl', 'IDE', '--port', '0', '--device', '0',
             '--type', 'dvddrive', '--medium', str(image))
        vbox('startvm', name, '--type', 'headless')
        wait_for(lambda: '[KBD] ready:' in log(), 'VirtualBox did not reach GUI')
        shot('desktop')
        assert '[POWER] ACPI pm1a=0x0 ' not in log() and '[POWER] ACPI pm1a=' in log()
        key('44', 'c4')
        shot('menu')
        key('e0', '4f', 'e0', 'cf')
        key('e0', '48', 'e0', 'c8')
        key('1c', '9c')
        shot('restart_confirmation')
        key('e0', '4d', 'e0', 'cd')
        boots = log().count('[KBD] ready:')
        key('1c', '9c')
        wait_for(lambda: log().count('[KBD] ready:') > boots, 'VirtualBox Restart did not boot again')
        assert '[POWER] Restart requested' in log()
        shot('restarted')
        key('44', 'c4')
        key('e0', '4f', 'e0', 'cf')
        key('1c', '9c')
        shot('shutdown_confirmation')
        key('e0', '4d', 'e0', 'cd')
        key('1c', '9c')
        wait_for(lambda: 'VMState="poweroff"' in vbox('showvminfo', name, '--machinereadable'),
                 'VirtualBox Shutdown did not power off')
        assert '[POWER] Shutdown requested' in log()
        assert '[KERNEL PANIC]' not in log() and '[EXCEPTION #' not in log()
        print('PASS: VirtualBox BIOS ISO boot, system menu, real ACPI restart and shutdown (Other_64, 256 MiB, VBoxVGA)')
        print('Artifacts:', OUT)
    finally:
        if registered:
            vbox('controlvm', name, 'poweroff', check=False)
            vbox('unregistervm', name, check=False)  # Keep config/log evidence; no --delete.


if __name__ == '__main__': main()

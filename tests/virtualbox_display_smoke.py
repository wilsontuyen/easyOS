"""Exercise real VBoxVGA DISPI modes in a private, diskless VirtualBox VM."""
import argparse
import os
from pathlib import Path
import subprocess
import time
from PIL import Image
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'Logs' / 'virtualbox_display_smoke'
VBOX = r'C:\Program Files\Oracle\VirtualBox\VBoxManage.exe'

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--image', type=Path)
    parser.add_argument('--expect-capacity-error', action='store_true')
    parser.add_argument('--vram', type=int, default=35)
    parser.add_argument('--controller', default='vboxvga', choices=['vboxvga', 'vmsvga'])
    args = parser.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    image = args.image or build_image(build_log=OUT/'build.log').parent/'easyos.iso'
    config = OUT/'private-config'
    config.mkdir(exist_ok=True)
    env = dict(os.environ, VBOX_USER_HOME=str(config))
    os.environ['VBOX_USER_HOME'] = str(config)
    name = 'Easy OS Display Regression '+str(os.getpid())
    serial = OUT/('serial-'+str(os.getpid())+'.log')
    owned = (OUT/name).resolve()
    registered = False

    def call(*argv, check=True):
        r = subprocess.run(['rtk','proxy',VBOX,*map(str,argv)], env=env,
                           capture_output=True, text=True, encoding='utf-8',errors='replace',timeout=60)
        if check and r.returncode: raise AssertionError(r.stdout+r.stderr)
        return r.stdout
    def log(): return serial.read_text(errors='replace') if serial.exists() else ''
    def wait(marker, seconds=45):
        deadline = time.monotonic()+seconds
        while marker not in log():
            assert '[KERNEL PANIC]' not in log() and '[EXCEPTION #' not in log(), log()[-3000:]
            assert time.monotonic()<deadline, 'Missing '+marker+'\n'+log()[-3000:]
            time.sleep(.15)
    def key(*sc):
        call('controlvm',name,'keyboardputscancode',*sc)
        time.sleep(.07)
    def settings():
        previous = log().count('[DISPLAY] mo cai dat')
        import win32com.client
        vbox = win32com.client.Dispatch('VirtualBox.VirtualBox')
        session = win32com.client.Dispatch('VirtualBox.Session')
        machine = vbox.FindMachine(name)
        machine.LockMachine(session,1) # Shared lock on this owned, running test VM.
        try:
            session.Console.Mouse.PutMouseEvent(0,0,0,0,2)
            time.sleep(.15)
            session.Console.Mouse.PutMouseEvent(0,0,0,0,0)
        finally:
            session.UnlockMachine()
        for _ in range(3):key('e0','50','e0','d0')
        key('1c','9c')
        assert log().count('[DISPLAY] mo cai dat')>previous, 'Display settings did not open'

    try:
        print('Creating private {} VM, VRAM={} MiB'.format(args.controller, args.vram),flush=True)
        call('createvm','--name',name,'--ostype','Other_64','--basefolder',OUT,'--register')
        registered = True
        call('modifyvm',name,'--memory','2048','--cpus','4','--firmware','bios',
             '--x86-pae','on','--x86-long-mode','on','--ioapic','on',
             '--graphicscontroller',args.controller,'--vram',args.vram,'--boot1','dvd',
             '--boot2','none','--boot3','none','--boot4','none','--nic1','none',
             '--uart1','0x3f8','4','--uartmode1','file',serial)
        call('storagectl',name,'--name','IDE','--add','ide','--controller','PIIX4')
        call('storageattach',name,'--storagectl','IDE','--port','0','--device','0',
             '--type','dvddrive','--medium',image)
        call('startvm',name,'--type','headless')
        wait('[KBD] ready:')
        print('VirtualBox booted',flush=True)
        modes = [(640,480),(800,600),(1024,768),(1280,720),(1280,1024),(1360,768),(1920,1080)]
        if args.expect_capacity_error:
            settings()
            for _ in range(7):key('e0','50','e0','d0')
            key('1c','9c')
            wait('[DISPLAY] rejected 1920 x 1080')
            print('REPRODUCED: original ISO rejects 1080p on VBoxVGA with ample VRAM',flush=True)
            return
        # Cả hai controller đều log "[DISPLAY] adapter=" (VBoxVGA DISPI hay VMSVGA
        # mạo danh VMware SVGA II đều đi qua dòng này).
        wait('[DISPLAY] adapter=')
        for index,(width,height) in enumerate(modes):
            settings()
            for _ in range(7):key('e0','48','e0','c8')
            for _ in range(index):key('e0','50','e0','d0')
            key('1c','9c')
            wait(f'[DISPLAY] applied {width} x {height}')
            time.sleep(.4)
            shot=OUT/f'{args.vram}MiB_{width}x{height}.png'
            call('controlvm',name,'screenshotpng',shot)
            with Image.open(shot) as frame: assert frame.size==(width,height),frame.size
            print(f'PASS: {args.controller} physical {width}x{height}',flush=True)
        assert '[DISPLAY] rejected' not in log()
    finally:
        if registered:
            call('controlvm',name,'poweroff',check=False)
            time.sleep(.5)
            call('storageattach',name,'--storagectl','IDE','--port','0','--device','0','--medium','none',check=False)
            assert owned.parent==OUT.resolve() and ROOT.resolve() in owned.parents
            call('unregistervm',name,'--delete',check=False)

if __name__=='__main__':main()

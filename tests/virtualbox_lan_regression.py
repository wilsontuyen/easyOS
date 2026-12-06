"""Private VM, copied VDI, four CPUs and bridged PCnet; never edits the user VM."""
from pathlib import Path
import os
import shutil
import subprocess
import time
from qemu_image import build_image

ROOT=Path(__file__).resolve().parents[1]
OUT=ROOT/'Logs'/'virtualbox_lan_regression'
VBOX=r'C:\Program Files\Oracle\VirtualBox\VBoxManage.exe'

def main():
    OUT.mkdir(parents=True,exist_ok=True)
    image=build_image(build_log=OUT/'build.log').parent/'easyos.iso'
    name='Easy OS LAN Regression '+str(os.getpid())
    serial=OUT/('serial-'+str(os.getpid())+'.log')
    disk=OUT/('copy-'+str(os.getpid())+'.vdi')
    shutil.copyfile(ROOT/'Logs/power_disk_debug/copied.vdi',disk)
    def call(*args,check=True):
        cmd=(['rtk','proxy',VBOX,*args] if shutil.which('rtk') else [VBOX,*args])
        r=subprocess.run(cmd,capture_output=True,text=True,encoding='utf-8',errors='replace',timeout=60)
        if check and r.returncode:raise AssertionError(r.stdout+r.stderr)
        return r.stdout
    def log():return serial.read_text(errors='replace') if serial.exists() else ''
    def wait(predicate,message,seconds=50):
        end=time.monotonic()+seconds
        while not predicate():
            assert time.monotonic()<end,message+'\n'+log()[-2500:]
            assert '[KERNEL PANIC]' not in log() and '[EXCEPTION #' not in log(),log()[-2500:]
            time.sleep(.2)
    def key(*codes):call('controlvm',name,'keyboardputscancode',*codes);time.sleep(.3)
    registered=False
    try:
        call('internalcommands','sethduuid',str(disk))
        call('createvm','--name',name,'--ostype','Other_64','--basefolder',str(OUT),'--register');registered=True
        call('modifyvm',name,'--memory','2048','--cpus','4','--firmware','bios','--x86-pae','off',
             '--x86-long-mode','on','--ioapic','on','--nested-paging','off',
             '--graphicscontroller','vboxvga','--vram','35','--boot1','dvd','--boot2','disk',
             '--nic1','bridged','--bridgeadapter1','Intel(R) Ethernet Controller (3) I225-V',
             '--nictype1','Am79C973','--cableconnected1','on',
             '--uart1','0x3f8','4','--uartmode1','file',str(serial))
        call('storagectl',name,'--name','IDE','--add','ide','--controller','PIIX4')
        call('storageattach',name,'--storagectl','IDE','--port','0','--device','0','--type','hdd','--medium',str(disk))
        call('storageattach',name,'--storagectl','IDE','--port','1','--device','0','--type','dvddrive','--medium',str(image))
        call('startvm',name,'--type','headless');wait(lambda:'[KBD] ready:' in log(),'GUI did not boot')
        wait(lambda:'[NET] DHCP ACK' in log(),'Bridged DHCP failed')
        key('1d','31','b1','9d');wait(lambda:'opened id=2' in log(),'Second Explorer failed')
        call('controlvm',name,'screenshotpng',str(OUT/'two_explorers.png'))
        # Let the bounded ARP/NBSTAT scan finish, recording real LAN responses.
        wait(lambda:'LAN scan complete:' in log(),'LAN scan did not finish',80)
        time.sleep(.5)
        call('controlvm',name,'screenshotpng',str(OUT/'lan_discovered.png'))
        lines=[l for l in log().splitlines() if 'LAN computer' in l or 'ARP neighbor' in l or 'scan complete' in l]
        print('\n'.join(lines),flush=True)
        key('44','c4');key('e0','4f','e0','cf');key('e0','48','e0','c8');key('1c','9c');key('e0','4d','e0','cd')
        boots=log().count('[KBD] ready:');key('1c','9c')
        wait(lambda:log().count('[KBD] ready:')>boots,'Restart failed with copied installed disk')
        print('PASS: VirtualBox four CPUs, 2 GiB, copied installed disk, two Explorers, real restart',flush=True)
        key('44','c4');key('e0','4f','e0','cf');key('1c','9c');key('e0','4d','e0','cd');key('1c','9c')
        wait(lambda:'VMState="poweroff"' in call('showvminfo',name,'--machinereadable'),'Shutdown failed')
        print('PASS: VirtualBox ACPI shutdown with real partitions and bridged network',flush=True)
    finally:
        if registered:
            call('controlvm',name,'poweroff',check=False)
            time.sleep(1.0)
            call('unregistervm',name,'--delete',check=False)
        if disk.exists():
            try:disk.unlink()
            except OSError:pass

if __name__=='__main__':main()

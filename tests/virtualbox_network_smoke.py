"""Disposable VirtualBox PCnet NAT VM; never edits an existing user VM."""
from pathlib import Path
import os
import re
import shutil
import subprocess
import time
from PIL import Image
from qemu_image import build_image

ROOT=Path(__file__).resolve().parents[1]
OUT=ROOT/'Logs'/'virtualbox_network_smoke'
VBOX=r'C:\Program Files\Oracle\VirtualBox\VBoxManage.exe'
PREFIX=['rtk','proxy'] if shutil.which('rtk') else []

def main():
    OUT.mkdir(parents=True,exist_ok=True)
    image=build_image(build_log=OUT/'build.log').parent/'easyos.iso'
    name='Easy OS Network Test '+str(os.getpid())
    serial=OUT/('serial-'+str(os.getpid())+'.log')
    vm=name;registered=False
    def call(*args,check=True):
        r=subprocess.run([*PREFIX,VBOX,*args],capture_output=True,text=True,encoding='utf-8',errors='replace',timeout=60)
        if check and r.returncode:raise AssertionError(r.stdout+r.stderr)
        return r.stdout
    def log():return serial.read_text(errors='replace') if serial.exists() else ''
    def wait(marker):
        end=time.monotonic()+55
        while marker not in log():
            assert time.monotonic()<end, 'Missing '+marker+'\n'+log()[-3000:]
            assert '[KERNEL PANIC]' not in log() and '[EXCEPTION #' not in log(), log()[-2500:]
            time.sleep(.2)
    def key(*codes):call('controlvm',vm,'keyboardputscancode',*codes)
    def shot(label):
        p=OUT/(label+'.png');call('controlvm',vm,'screenshotpng',str(p));return Image.open(p).convert('RGB')
    try:
        result=call('createvm','--name',name,'--ostype','Other_64','--basefolder',str(OUT),'--register')
        registered=True;vm=re.search(r'UUID:\s*([0-9a-fA-F-]+)',result)[1]
        print('Created temporary network VM',flush=True)
        call('modifyvm',vm,'--memory','256','--cpus','1','--firmware','bios',
             '--x86-pae','on','--x86-long-mode','on','--ioapic','on','--rtcuseutc','off',
             '--graphicscontroller','vboxvga','--vram','32','--boot1','dvd',
             '--boot2','none','--boot3','none','--boot4','none',
             '--nic1','nat','--nictype1','Am79C973','--cableconnected1','off',
             '--uart1','0x3f8','4','--uartmode1','file',str(serial))
        call('storagectl',vm,'--name','IDE','--add','ide','--controller','PIIX4')
        call('storageattach',vm,'--storagectl','IDE','--port','0','--device','0','--type','dvddrive','--medium',str(image))
        call('startvm',vm,'--type','headless');wait('[KBD] ready:');wait('[NET] PCnet ready')
        first=shot('pcnet_cable_disconnected');time.sleep(1.2);second=shot('clock_while_disconnected')
        w,h=first.size;assert first.crop((w-100,h-32,w,h)).tobytes()!=second.crop((w-100,h-32,w,h)).tobytes()
        assert '[NET] DHCP ACK' not in log(),'Unexpected lease with disconnected cable'
        print('PCnet initialized; GUI clock alive with cable disconnected',flush=True)
        call('controlvm',vm,'setlinkstate1','on');wait('[NET] DHCP ACK')
        assert 'Network DHCP bound 10.0.2.15' in log(),log()[-2500:]
        shot('pcnet_dhcp_my_system')
        # Open Easy Note from System Menu (F10 -> Down -> Right -> Enter) and test right numpad digits!
        key('44','c4');time.sleep(.3);key('e0','50','e0','d0');time.sleep(.3);key('e0','4d','e0','cd');time.sleep(.3);key('1c','9c')
        wait('kind=Easy Note')
        for sc_make, sc_break in [('52','d2'),('4f','cf'),('50','d0'),('51','d1'),('4b','cb'),('4c','cc'),('4d','cd'),('47','c7'),('48','c8'),('49','c9')]:
            key(sc_make, sc_break);time.sleep(.08)
        key('1d','1f','9f','9d')
        wait('bytes=10 persistent=false')
        shot('vbox_numpad_digits')
        # Show network diagnostics in the actual System Log window.
        key('44','c4');time.sleep(.3);key('e0','4d','e0','cd');time.sleep(.3);key('e0','50','e0','d0');time.sleep(.3);key('1c','9c')
        wait('kind=System Log');shot('pcnet_dhcp_system_log')
        assert '[KERNEL PANIC]' not in log() and '[EXCEPTION #' not in log()
        print('PASS: VirtualBox Am79C973 DMA RX/TX; live clock with cable down; NAT DHCP DISCOVER/OFFER/REQUEST/ACK; Numpad 0-9; System Log',flush=True)
    finally:
        if registered:
            call('controlvm',vm,'poweroff',check=False)
            time.sleep(0.5)
            call('storageattach',vm,'--storagectl','IDE','--port','0','--device','0','--medium','none',check=False)
            owned=(OUT/name).resolve();assert ROOT.resolve() in owned.parents and owned.parent==OUT.resolve()
            call('unregistervm',vm,'--delete',check=False)

if __name__=='__main__':main()

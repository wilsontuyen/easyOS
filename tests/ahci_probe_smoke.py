"""Boot-time AHCI probes: Q35, ATAPI exclusion, 512e, mixed IDE/SATA IDs.

All disks are disposable workspace files, verified unchanged after probing.
"""
import hashlib
from pathlib import Path
from gui_session import GuiSession

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'Logs' / 'ahci_probe_smoke'

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def main():
    OUT.mkdir(parents=True, exist_ok=True)
    files = [OUT / name for name in ('512e.raw', '4kn.raw', 'ide.raw')]
    for path in files:
        with path.open('wb') as f: f.truncate(64 * 1024 * 1024)
    before = [digest(path) for path in files]
    good, large, ide = files
    args = ['-machine', 'q35',
            '-drive', f'if=none,id=good,file={good},format=raw',
            '-device', 'ide-hd,drive=good,bus=ide.4,logical_block_size=512,physical_block_size=4096']
    with GuiSession('ahci_probe_smoke/q35', cdrom=True, extra_args=args) as s:
        s.wait_log('[AHCI] 1 SATA disk(s) detected')
        s.wait_log('[AHCI] disk=8 port=4')
        assert 'skipped non-ATA signature=0xeb140101' in s.log(), s.log()
        s.key('f10'); s.key('right'); s.key('down'); s.key('down'); s.key('down'); s.key('ret')
        s.wait_log('[SETUP] opened disks=1')
        # Đang quét: bảng ngôn ngữ tắt; quét xong bảng mới hiện → Enter (VI)
        s.confirm_language_after_scan()
        s.wait_log('[SETUP] disk=8')
        s.healthy()
    args = ['-machine', 'pc', '-device', 'ich9-ahci,id=sata',
            '-drive', f'if=ide,index=0,file={ide},format=raw',
            '-drive', f'if=none,id=good,file={good},format=raw',
            '-device', 'ide-hd,drive=good,bus=sata.4']
    with GuiSession('ahci_probe_smoke/mixed', cdrom=True, extra_args=args) as s:
        s.wait_log('[AHCI] disk=8 port=4')
        s.key('f10'); s.key('right'); s.key('down'); s.key('down'); s.key('down'); s.key('ret')
        s.wait_log('[SETUP] opened disks=2')
        # Đang quét: bảng ngôn ngữ tắt; quét xong bảng mới hiện → Enter (VI)
        s.confirm_language_after_scan()
        s.wait_log('[SETUP] disk=0')
        s.key('right')
        s.wait_log('[SETUP] disk=8')
        s.healthy()
    assert [digest(path) for path in files] == before, 'Probing modified a disk'
    print('PASS: Q35, ATAPI skipped, 512e accepted on SATA port 4, mixed IDE/SATA IDs, all disks unchanged')

if __name__ == '__main__': main()

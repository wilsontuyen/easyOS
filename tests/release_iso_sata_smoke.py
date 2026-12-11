"""Install and boot the exact exported release ISO without triggering another Cargo build."""
import argparse
import hashlib
import json
import struct
from pathlib import Path
import gui_session
from disk_installer_smoke import open_setup_from_menu, type_text, verify_fat32_partition

ROOT = Path(__file__).resolve().parents[1]

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('build_report', type=Path)
    args = parser.parse_args()
    raw = args.build_report.read_bytes()
    report = raw.decode('utf-16' if raw.startswith(b'\xff\xfe') else 'utf-8-sig')
    variables = {}
    for line in report.splitlines():
        event = json.loads(line)
        if event.get('reason') == 'build-script-executed': variables.update(event.get('env', []))
    iso, bios = Path(variables['EXPORTED_ISO']), Path(variables['BIOS_IMAGE'])
    assert iso.read_bytes() == Path(variables['ISO_IMAGE']).read_bytes()
    # Keep the GUI/QMP harness, but always use this build's artifact. No rebuild or mtime lookup.
    gui_session.build_image = lambda **kwargs: bios
    out = ROOT / 'Logs' / 'release_iso_sata_smoke'
    out.mkdir(parents=True, exist_ok=True)
    disk = out / 'target.raw'
    with disk.open('wb') as f: f.truncate(160 * 1024 * 1024)
    sata = ['-machine', 'pc', '-device', 'ich9-ahci,id=sata',
            '-drive', f'if=none,id=target,file={disk},format=raw',
            '-device', 'ide-hd,drive=target,bus=sata.0,bootindex=1']
    session = gui_session.GuiSession('release_iso_sata_smoke/install', cdrom=True, extra_args=sata)
    session.image = iso
    with session as s:
        s.wait_log('[AHCI] 1 SATA disk(s) detected')
        open_setup_from_menu(s)
        s.key('n'); type_text(s, '80'); s.key('ret')
        s.wait_log('[SETUP] created part=0')
        s.key('ret'); s.wait_log('[SETUP] confirm target_disk=4 target_part=0')
        type_text(s, 'xoa bo'); s.key('ret')
        s.wait_log('[SETUP] install complete disk=4 target_part=0 parts=1')
        s.shot('installed_release')
    with disk.open('rb') as f:
        mbr = f.read(512)
        assert mbr[510:] == b'\x55\xaa'
        start, sectors = struct.unpack_from('<II', mbr, 486)
        assert sectors == 80 * 2048
        verify_fat32_partition(f, start, sectors, b'EASY OS    ')
    with gui_session.GuiSession('release_iso_sata_smoke/boot', extra_args=sata + ['-boot', 'c']) as s:
        s.wait_log('[AHCI] 1 SATA disk(s) detected')
        s.wait_log('[SETUP] no payload (disk boot) - setup hidden')
        s.wait_log('[CRASH] journal ready disk 4')
        s.key('f10'); s.key('right'); s.key('ret')
        s.wait_log('kind=My System')
        s.ack_scan_summary()  # Chờ quét ổ nền xong + Xác nhận tổng kết
        s.key('ret'); s.wait_log('[FAT32] mounted disk=4')
        s.shot('booted_release_from_sata')
        s.healthy()
    result = {'iso': str(iso), 'bytes': iso.stat().st_size,
              'sha256': hashlib.sha256(iso.read_bytes()).hexdigest(),
              'release_iso_install': 'PASS', 'sata_disk_boot_without_iso': 'PASS',
              'fat32_mount_after_reboot': 'PASS'}
    (out / 'result.json').write_text(json.dumps(result, indent=2), encoding='utf-8')
    print(json.dumps(result, indent=2))

if __name__ == '__main__': main()

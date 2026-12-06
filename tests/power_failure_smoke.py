"""Unsupported ACPI must show an error and leave the GUI responsive."""
import time
from pathlib import Path
from gui_session import GuiSession
from disk_properties_crash_smoke import owned_fixture


def main():
    with GuiSession('power_failure_smoke',cdrom=True,extra_args=['-machine','pc,acpi=off']) as s:
        s.key('f10');s.key('end');s.key('ret');s.key('right');s.key('ret')
        s.wait_log('[POWER] Shutdown requested')
        s.wait_log('[LOG ERROR] POWER E001:')
        first=s.shot('unsupported_shutdown')
        time.sleep(1.2);second=s.shot('clock_still_running')
        area=(s.width-100,s.height-32,s.width,s.height)
        assert first.crop(area).tobytes()!=second.crop(area).tobytes(),'GUI clock froze after failed shutdown'
        s.key('esc');s.key('f10');s.shot('menu_after_failure');s.healthy()
        print('PASS: unsupported S5 reports POWER E001; GUI clock and keyboard remain alive')

    disk=Path('Logs/power_failure_smoke/diagnostics.raw').resolve();owned_fixture(disk)
    args=['-machine','pc,acpi=off','-drive',f'file={disk},if=ide,index=0,format=raw']
    with GuiSession('power_failure_persistent',cdrom=True,extra_args=args) as s:
        s.wait_log('[CRASH] journal ready')
        s.key('f10');s.key('end');s.key('ret');s.key('right');s.key('ret')
        s.wait_log('[LOG ERROR] POWER E001:')
        deadline=time.monotonic()+10
        while s.log().count('[CRASH] saved to disk')<2:
            assert time.monotonic()<deadline,'Final error diagnostic was not persisted'
            s.healthy();time.sleep(.05)
    with GuiSession('power_failure_recovered',cdrom=True,extra_args=args) as s:
        s.wait_log('Previous power diagnostic recovered from disk:')
        s.wait_log('[CRASH] recovered:')
        assert 'POWER E001:' in s.log()
        s.shot('recovered_power_diagnostic');s.healthy()
    print('PASS: power failure diagnostic survives a cold boot in the reserved journal')


if __name__=='__main__':main()

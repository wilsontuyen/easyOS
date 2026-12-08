"""Probe virtio-gpu queue status sau khi kernel boot (debug tool, không phải smoke test)."""
import glob
import json
import os
import socket
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
img = max(glob.glob(os.path.join(ROOT, 'target/debug/build/my_rust_os_runner/*/out/bios.img')),
          key=os.path.getmtime)
QEMU = os.path.join(ROOT, 'qemu', 'qemu-system-x86_64.exe')

s = socket.socket()
s.bind(('127.0.0.1', 0))
port = s.getsockname()[1]
s.close()
p = subprocess.Popen([
    QEMU, '-M', 'pc', '-m', '512M', '-drive', f'format=raw,snapshot=on,file={img}',
    '-device', 'virtio-gpu-pci,id=virtio0', '-vga', 'std', '-display', 'none', '-no-reboot',
    '-serial', 'file:' + os.path.join(ROOT, 'Logs', 'vq_status.log'),
    '-qmp', f'tcp:127.0.0.1:{port},server=on,wait=off',
], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

conn = None
for _ in range(100):
    try:
        conn = socket.create_connection(('127.0.0.1', port), timeout=2)
        break
    except OSError:
        time.sleep(0.2)
if conn is None:
    print('QMP connect failed; QEMU alive:', p.poll() is None)
    try:
        p.terminate()
    except Exception:
        pass
    sys.exit(1)
conn.settimeout(5)
f = conn.makefile('rwb')
f.readline()

# Đợi kernel boot: serial log phải chứa dấu hiệu display init trước khi probe.
deadline = time.time() + 40
serial_path = os.path.join(ROOT, 'Logs', 'vq_status.log')
while time.time() < deadline:
    try:
        with open(serial_path, 'r', errors='replace') as fh:
            content = fh.read()
        if 'virtio-gpu' in content or 'FROZEN' in content or 'adapter=' in content:
            break
    except OSError:
        pass
    if p.poll() is not None:
        print('QEMU exited early; output:')
        print(p.stdout.read().decode('utf-8', errors='replace')[-2000:])
        sys.exit(1)
    time.sleep(0.5)
else:
    print('Kernel did not reach display init in 40s; serial tail:')
    try:
        with open(serial_path, 'r', errors='replace') as fh:
            print(fh.read()[-1500:])
    except OSError as e:
        print('no serial file:', e)
    p.terminate()
    sys.exit(1)


def q(cmd, **args):
    f.write((json.dumps({'execute': cmd, 'arguments': args}) + '\n').encode())
    f.flush()
    while True:
        line = f.readline()
        if not line:
            return {'__disconnected': True}
        r = json.loads(line)
        if 'return' in r or 'error' in r:
            return r


q('qmp_capabilities')
time.sleep(3)
try:
    devs = q('x-query-virtio')
    print('devices:', json.dumps(devs))
    for d in devs.get('return', []):
        path = d.get('path')
        try:
            dst = q('x-query-virtio-status', path=path)
            print('device status:', json.dumps(dst, indent=1))
        except Exception as e:
            print('device status err:', e)
        for queue in (0, 1, 2):
            st = q('x-query-virtio-queue-status', path=path, queue=queue)
            print(f'queue{queue}:', json.dumps(st.get('return', st), indent=1))
except Exception as e:
    print('probe error:', e)
finally:
    try:
        p.terminate()
        p.wait(timeout=5)
    except Exception:
        p.kill()
sys.exit(0)

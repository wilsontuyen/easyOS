"""Verify actual Cargo builds export increasing ISO versions without overwriting files."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def digest(path): return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--destination', type=Path, default=ROOT / 'Logs/build_export_smoke/exports')
    args = parser.parse_args()
    out = ROOT / 'Logs/build_export_smoke'
    out.mkdir(parents=True, exist_ok=True)
    args.destination.mkdir(parents=True, exist_ok=True)
    previous = {path: digest(path) for path in args.destination.glob('*.iso')}
    exported = []
    for index in range(2):
        env = os.environ.copy()
        env['EASYOS_EXPORT_ISO'] = '1'
        env['EASYOS_EXPORT_DIR'] = str(args.destination.resolve())
        result = subprocess.run(['rtk', 'proxy', 'cargo', 'build', '--offline', '--message-format=json'],
                                cwd=ROOT, env=env, capture_output=True, text=True, encoding='utf-8')
        (out / ('build-{}.log'.format(index + 1))).write_text(result.stderr, encoding='utf-8')
        assert result.returncode == 0, result.stderr[-4000:]
        variables = {}
        kernel_fresh = False
        for line in result.stdout.splitlines():
            event = json.loads(line)
            if event.get('reason') == 'build-script-executed': variables.update(event.get('env', []))
            if event.get('reason') == 'compiler-artifact' and event.get('target', {}).get('name') == 'kernel':
                kernel_fresh = event.get('fresh', False)
        path = Path(variables['EXPORTED_ISO'])
        assert path.parent.resolve() == args.destination.resolve()
        assert path.read_bytes() == Path(variables['ISO_IMAGE']).read_bytes()
        assert path not in previous
        exported.append(path)
        previous[path] = digest(path)
        if index == 1: assert kernel_fresh, 'Second build unexpectedly rebuilt the kernel'
        print('EXPORTED:', path, '| bytes:', path.stat().st_size, '| SHA256:', digest(path))
    def version(path): return tuple(map(int, path.stem[len('EasyOS v'):].split('.')))
    first, second = map(version, exported)
    assert second == (first[0], first[1] + 1)
    assert all(digest(path) == value for path, value in previous.items()), 'An earlier ISO changed'
    print('PASS: two actual Cargo builds, cached kernel, consecutive versions and no overwritten ISO')


if __name__ == '__main__': main()

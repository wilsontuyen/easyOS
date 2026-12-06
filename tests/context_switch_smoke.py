"""Build and test with the context-self-test feature (or --normal).

Runs two synthetic Ring 3 payloads and requires their normal exit followed by
GUI/PS2 initialization. Does not claim Win32 compatibility or memory isolation.
"""
import argparse
from pathlib import Path
import re
import subprocess
import time
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--qemu", default=str(ROOT / "qemu" / "qemu-system-x86_64.exe"))
    parser.add_argument("--label", default="after")
    parser.add_argument("--normal", action="store_true", help="Check the default PE32+ demo boot instead")
    args = parser.parse_args()
    out = ROOT / "Logs" / "context_switch_smoke" / args.label
    out.mkdir(parents=True, exist_ok=True)
    image = args.image or build_image(context_self_test=not args.normal, build_log=out / "build.log")
    (out / "image_path.txt").write_text(str(image), encoding="utf-8")
    serial = out / "serial.log"
    serial.write_text("")
    with (out / "qemu.log").open("wb") as errors:
        process = subprocess.Popen([
            args.qemu, "-drive", "format=raw,snapshot=on,file=" + str(image.resolve()),
            "-m", "256M", "-vga", "std", "-display", "none", "-monitor", "none",
            "-serial", "file:" + str(serial), "-no-reboot", "-no-shutdown",
        ], stdout=errors, stderr=errors)
        try:
            deadline = time.monotonic() + 30
            while True:
                log = serial.read_text(errors="replace")
                if "[KERNEL PANIC]" in log or "[EXCEPTION #" in log:
                    raise AssertionError(log[-2500:])
                if process.poll() is not None:
                    raise AssertionError("QEMU exited early; see " + str(out))
                if "[KBD] ready:" in log:
                    break
                if time.monotonic() > deadline:
                    raise AssertionError("Timed out; serial tail:\n" + log[-2500:])
                time.sleep(0.1)
            if args.normal:
                assert "[CONTEXT TEST] begin" not in log
                assert "[PE LOADER (Ring 3)] Chay file .EXE 64-bit thanh cong!" in log
            else:
                assert "[CONTEXT TEST] PASS Ring 0 IRQ leaves selected user context unchanged" in log
                for tid in range(2):
                    found = re.search(r"\[CONTEXT TEST\] PASS tid={} PIT=(\d+) yields=16 exit=0".format(tid), log)
                    assert found and int(found.group(1)) >= 16, "Missing successful thread {}".format(tid)
                preemptions = re.findall(r"Timer preempt thread #([01]) -> Ready \(con (\d+) lan\)", log)
                expected = [(str(tid), str(10000 - round_number))
                            for round_number in range(1, 17) for tid in range(2)]
                assert preemptions[:32] == expected, "Round robin or single budget charge failed"
                reloads = re.findall(r"\[TIMER\] reload CR3 0x[0-9A-F]+ -> (0x[0-9A-F]+)", log)
                assert len(set(reloads)) == 2, "Both hardware CR3 roots must be activated"
                assert "[CONTEXT TEST] PASS complete: both threads exited normally" in log
            assert "[OK] Khoi dong Easy Explorer GUI" in log
            print("PASS: default PE32+ demo, GUI/PS2 ready" if args.normal else
                  "PASS: both threads preserved GPR/RSP across PIT preemption and 16 yields, exited normally, GUI/PS2 ready")
            print("Serial: " + str(serial))
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)


if __name__ == "__main__":
    main()

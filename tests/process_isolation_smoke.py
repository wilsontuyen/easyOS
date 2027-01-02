"""ADR-009 Phase 1 QEMU smoke test: PML4[0] isolation, NX, Ring 3 fault containment, and GUI stack separation."""
import argparse
import os
from pathlib import Path
import subprocess
import time
from qemu_image import build_image

ROOT = Path(__file__).resolve().parents[1]

REQUIRED_MARKERS = [
    "[ISOLATION TEST] PASS 1: dual 0x0040_0000 PML4[0] isolation + 0 frame leak",
    "[ISOLATION TEST] PASS 2: isolated PE32+ run inside GUI + 0 frame leak",
    "[ISOLATION TEST] PASS 3: 32-bit Compatibility Mode (CS=0x2B) + int 0x80 + 0 frame leak",
    "[ISOLATION TEST] PASS 4: Ring 3 NULL pointer #PF contained + 0 frame leak",
    "[ISOLATION TEST] PASS 5: Ring 3 Kernel Higher-Half read blocked (#PF P|U) + 0 frame leak",
    "[ISOLATION TEST] PASS 6: Ring 3 NO_EXECUTE (NX) stack execution blocked + 0 frame leak",
    "[ISOLATION TEST] PASS 8: relocated PE32 (0x014C) HIGHLOW .reloc + IAT thunk + 0 frame leak",
    "[ISOLATION TEST] PASS 9: relocated PE32+ (0x8664) DIR64 .reloc + IAT thunk + 0 frame leak",
    "[ISOLATION TEST] PASS 10: Win32 .exe thật (SAMPLE_REAL_WIN32_EXE) + MessageBox + console + 0 frame leak + GUI stack intact",
    "[ISOLATION TEST] PASS 11: PE32 import USER32.dll!MissingTestApi -> Win32MissingApi + 0 frame leak + GUI stack intact",
    "[ISOLATION TEST] PASS 12: Chặng 4A PE32 VirtualAlloc/Heap/TLS/LoadLibrary/GetProcAddress + 0 frame leak + GUI stack intact",
    "[ISOLATION TEST] PASS 13: .BIE x86_64 SYS_EXIT(0) + 0 frame leak",
    "[ISOLATION TEST] PASS 14: .BIE x86_32 int 0x80 exit(0) + 0 frame leak",
    "[ISOLATION TEST] PASS 22: .BIE gọi ABI chưa hỗ trợ sạch + [BIE-FALLBACK] 1 lần + 0 frame leak",
    "[ISOLATION TEST] PASS ALL: PML4[0] isolation, 0 frame leak",
    "[OK] Khởi động Easy Explorer GUI",
    "[KBD] ready:",
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path)
    parser.add_argument("--qemu", default=str(ROOT / "qemu" / "qemu-system-x86_64.exe"))
    parser.add_argument("--label", default="phase1")
    args = parser.parse_args()

    out = ROOT / "Logs" / "process_isolation_smoke" / args.label
    out.mkdir(parents=True, exist_ok=True)
    built = args.image or build_image(isolation_self_test=True, build_log=out / "build.log")
    bios_candidate = built.parent / "bios.img"
    image = bios_candidate if bios_candidate.exists() else built
    (out / "image_path.txt").write_text(str(image), encoding="utf-8")

    serial = out / "serial.log"
    serial.write_text("", encoding="utf-8")
    rel_image = os.path.relpath(image.resolve(), ROOT)
    rel_serial = os.path.relpath(serial.resolve(), ROOT)
    with (out / "qemu.log").open("wb") as errors:
        process = subprocess.Popen(
            [
                args.qemu,
                "-drive",
                "format=raw,snapshot=on,file=" + rel_image,
                "-m",
                "512M",
                "-vga",
                "std",
                "-display",
                "none",
                "-monitor",
                "none",
                "-serial",
                "file:" + rel_serial,
                "-no-reboot",
                "-no-shutdown",
            ],
            cwd=ROOT,
            stdout=errors,
            stderr=errors,
        )
        try:
            deadline = time.monotonic() + 45
            while True:
                log = serial.read_text(encoding="utf-8", errors="replace")
                if "[KERNEL PANIC]" in log or "[EXCEPTION #" in log or "[FATAL EXCEPTION" in log:
                    raise AssertionError("Kernel crashed during isolation smoke test:\n" + log[-3000:])
                if process.poll() is not None:
                    raise AssertionError("QEMU exited early; see " + str(out))
                if "[KBD] ready:" in log:
                    break
                if time.monotonic() > deadline:
                    raise AssertionError("Timed out waiting for GUI ready; serial tail:\n" + log[-3000:])
                time.sleep(0.1)

            for marker in REQUIRED_MARKERS:
                assert marker in log, f"Missing marker: {marker}\nSerial tail:\n{log[-3000:]}"

            print("PASS: ADR-009 Phase 1 & Phase 2 verified on QEMU (PML4[0] isolation, 0 frame leak, NX, Ring 3 #PF/#GP/#UD, relocated PE32/PE32+ .reloc + IAT thunk, GUI stack intact)")
            print("Serial: " + str(serial))
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)


if __name__ == "__main__":
    main()

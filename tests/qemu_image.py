"""Resolve the image from Cargo's build result, including cached builds.

Modification time cannot identify an image reliably when feature builds coexist.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def build_image(context_self_test=False, build_log=None, log_self_test=False):
    command = ["cargo", "build", "--offline", "--message-format=json"]
    features = []
    if context_self_test: features.append("context-self-test")
    if log_self_test: features.append("log-self-test")
    if features: command.extend(["--features", ",".join(features)])
    if shutil.which("rtk"):
        command = ["rtk", "proxy"] + command
    env = os.environ.copy()
    env["EASYOS_EXPORT_ISO"] = "0"  # Tests keep their ISO in OUT_DIR, without publishing fixture builds.
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, encoding="utf-8", env=env)
    if build_log:
        Path(build_log).write_text(result.stderr, encoding="utf-8")
    if result.returncode:
        raise RuntimeError("Cargo build failed:\n" + result.stderr[-4000:])
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event.get("reason") == "build-script-executed":
            for name, value in event.get("env", []):
                if name == "BIOS_IMAGE":
                    return Path(value)
    raise RuntimeError("Cargo did not report BIOS_IMAGE")

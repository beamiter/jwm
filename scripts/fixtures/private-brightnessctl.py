#!/usr/bin/python3
"""Caller-owned synthetic backlight. This fixture never opens real devices."""
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

DEVICE = "jwm_fixture_panel"
MAX_RAW = 15


def main():
    root = Path(os.environ["JWM_BRIGHTNESS_FIXTURE_ROOT"]).resolve(strict=True)
    if (root.name != "brightness-fixture" or
            not root.parent.name.startswith("jwm-appearance-") or
            root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077):
        raise SystemExit("refusing non-fixture brightness destination")
    args = sys.argv[1:]
    if args[:2] != ["-c", "backlight"] or Path(sys.argv[0]).name != "brightnessctl":
        raise SystemExit("unexpected device class or executable")
    args = args[2:]
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = root / "state.json"
        state = json.loads(path.read_text())
        raw = state["raw"]
        if not isinstance(raw, int) or not 1 <= raw <= MAX_RAW:
            raise SystemExit("invalid synthetic backlight state")
        if args in (["-m"], ["-d", DEVICE, "-m"]):
            percent = (100 * raw + MAX_RAW // 2) // MAX_RAW
            print(f"{DEVICE},backlight,{raw},{percent}%,{MAX_RAW}")
            return
        if (len(args) != 5 or args[:4] != ["-d", DEVICE, "-n1", "set"]
                or not re.fullmatch(r"(?:[1-9]|1[0-5])", args[4])):
            raise SystemExit("unexpected fixture brightness command")
        state["raw"] = raw = int(args[4])
        state["writes"].append({"device": DEVICE, "raw": raw})
        pending = path.with_suffix(".tmp")
        pending.write_text(json.dumps(state))
        pending.replace(path)


def self_test():
    with tempfile.TemporaryDirectory(prefix="jwm-appearance-") as parent:
        root = Path(parent) / "brightness-fixture"
        root.mkdir(mode=0o700)
        tool = root / "brightnessctl"
        shutil.copyfile(__file__, tool)
        tool.chmod(0o700)
        path = root / "state.json"
        path.write_text(json.dumps({"raw": 3, "writes": []}))
        env = {"JWM_BRIGHTNESS_FIXTURE_ROOT": str(root), "PATH": os.defpath}

        def call(*args):
            return subprocess.run([str(tool), *args], env=env, capture_output=True,
                                  text=True, timeout=2)

        assert call("-c", "backlight", "-m").stdout.strip() == f"{DEVICE},backlight,3,20%,15"
        assert call("-c", "backlight", "-d", DEVICE, "-n1", "set", "8").returncode == 0
        assert call("-c", "backlight", "-d", DEVICE, "-m").stdout.strip() == f"{DEVICE},backlight,8,53%,15"
        for bad in (("-c", "leds", "-m"), ("-m",),
                    ("-c", "backlight", "-d", "other", "-n1", "set", "8"),
                    ("-c", "backlight", "-d", DEVICE, "-n1", "set", "0"),
                    ("-c", "backlight", "-d", DEVICE, "-n1", "set", "80%")):
            assert call(*bad).returncode != 0, bad
        assert json.loads(path.read_text()) == {
            "raw": 8, "writes": [{"device": DEVICE, "raw": 8}],
        }
        print("synthetic backlight: pinned raw 8/15 reads back 53%, five unsafe/ambiguous requests refused")


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"] and Path(sys.argv[0]).name == "private-brightnessctl.py":
        self_test()
    else:
        main()

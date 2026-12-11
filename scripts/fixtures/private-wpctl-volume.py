#!/usr/bin/python3
"""Fixture-only wpctl for isolated Control Center pointer tests."""
import fcntl
import json
import os
from pathlib import Path
import re
import sys

root = Path(os.environ["JWM_VOLUME_FIXTURE_ROOT"]).resolve(strict=True)
if root.name != "volume-fixture" or not root.parent.name.startswith("jwm-appearance-"):
    raise SystemExit("refusing non-fixture audio destination")
tool = Path(sys.argv[0]).name
if tool != "wpctl":
    (root / "denied.log").write_text(tool + "\n")
    raise SystemExit("real audio fallback forbidden")

args = sys.argv[1:]
sink = "@DEFAULT_AUDIO_SINK@"
source = "@DEFAULT_AUDIO_SOURCE@"
with (root / "lock").open("a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    target = root / "state.json"
    state = json.loads(target.read_text())
    if args == ["status"]:
        print("Audio\n ├─ Sinks:\n │  *  49. Private fixture sink        [vol: 0.35]"
              "\n ├─ Sources:\n │  *  50. Private fixture source      [vol: 1.00]"
              "\n └─ Streams:\n")
    elif args == ["get-volume", source]:
        print("Volume: 1.00")
    elif args == ["get-volume", sink]:
        print(f"Volume: {state['level'] / 100:.2f}" + (" [MUTED]" if state["muted"] else ""))
    elif args == ["set-mute", sink, "toggle"]:
        state["muted"] = not state["muted"]
        state["writes"].append(["mute", state["muted"]])
    elif len(args) == 5 and args[:4] == ["set-volume", "-l", "1.0", sink] and args[4] in ("5%+", "5%-"):
        delta = 5 if args[4].endswith("+") else -5
        state["level"] = max(0, min(100, state["level"] + delta))
        state["writes"].append(["volume", state["level"]])
    elif (len(args) == 3 and args[:2] == ["set-volume", sink]
          and re.fullmatch(r"(?:100|[0-9]{1,2})%", args[2])):
        state["level"] = int(args[2][:-1])
        state["writes"].append(["volume", state["level"]])
    else:
        (root / "denied.log").write_text(repr(args) + "\n")
        raise SystemExit("unexpected fixture audio command")
    if args[0] in ("set-mute", "set-volume"):
        pending = target.with_suffix(".tmp")
        pending.write_text(json.dumps(state))
        pending.replace(target)

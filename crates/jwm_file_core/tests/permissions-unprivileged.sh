#!/usr/bin/env bash
# Exercise the real ACCESS fallback, including deterministic concurrent renames.
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
python3 - <<'PY'
import os
import platform
from pathlib import Path

if platform.system() != "Linux":
    raise SystemExit("Permission acceptance requires Linux /proc/self/fd.")
status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
capabilities = int(status["CapEff"].strip(), 16)
if os.geteuid() == 0 or capabilities:
    raise SystemExit("Run as an ordinary owner with zero effective capabilities; root can hide the ACCESS branch.")
print(f"permission acceptance: euid={os.geteuid()} CapEff={capabilities:016x} kernel={platform.release()}", flush=True)
PY

fixture=$(mktemp -d "${TMPDIR:-/tmp}/jwm-permission-acceptance.XXXXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export TMPDIR="$fixture"
export XDG_CONFIG_HOME="$fixture/config"
export XDG_CACHE_HOME="$fixture/cache"
export XDG_STATE_HOME="$fixture/state"
export XDG_DATA_HOME="$fixture/data"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME"

cargo test --manifest-path "$root/Cargo.toml" --locked --lib permissions:: \
    -- --include-ignored --list > "$fixture/tests.txt"
python3 - "$fixture/tests.txt" <<'PY'
import sys
from pathlib import Path

tests = [line for line in Path(sys.argv[1]).read_text().splitlines()
         if line.startswith("permissions::") and line.endswith(": test")]
if len(tests) != 10:
    raise SystemExit(f"Expected all 10 permission checks, found {len(tests)}: {tests!r}")
PY
cargo test --manifest-path "$root/Cargo.toml" --locked --lib permissions:: \
    -- --include-ignored --nocapture --test-threads=1

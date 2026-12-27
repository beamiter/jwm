#!/usr/bin/env bash
# Run in the diagnostic checkout. Supply an existing, fresh report directory.
set -euo pipefail

if [[ $# != 4 || ! $4 =~ ^[1-3]$ ]]; then
    echo 'usage: bash preview-race-pairs.sh RELEASE_BINARY CORPUS REPORT_DIR REPLICA_1_TO_3' >&2
    exit 2
fi
binary=$(realpath -e "$1")
fixture=$(realpath -e "$2")
report=$(realpath -e "$3")
replica=$4
pilot="$(dirname "$(realpath -e "$0")")/preview-regression-pilot.py"
revision=$(git -C "$(dirname "$pilot")" rev-parse HEAD)
test -x "$binary"
test -f "$fixture/manifest.json"
test ! -e "$report/outcomes.tsv"

{
    printf 'source_sha=%s\nreplica=%s\nrunner=%s\nrunner_arch=%s\nimage_os=%s\nimage_version=%s\nrun_id=%s\nrun_attempt=%s\n' \
        "$revision" "$replica" "${RUNNER_NAME:-local}" "${RUNNER_ARCH:-unknown}" \
        "${ImageOS:-unknown}" "${ImageVersion:-unknown}" "${GITHUB_RUN_ID:-local}" "${GITHUB_RUN_ATTEMPT:-local}"
    printf 'instance_boot_id='
    cat /proc/sys/kernel/random/boot_id
    uname -srmo
    printf 'available_cpus=%s\n' "$(nproc)"
    awk '/^model name/ { print; exit }' /proc/cpuinfo
    /usr/bin/python3 --version
    dpkg-query -W -f='${binary:Package} ${Version}\n' \
        libgtk-4-1 libjpeg-turbo8 libgstreamer1.0-0 libgstreamer-plugins-base1.0-0 xvfb xdotool x11-utils x11-apps python3-pil python3-xlib dbus-daemon
    sha256sum "$binary" "$fixture/manifest.json" "$pilot"
    ldd "$binary"
} > "$report/environment.txt"

# Keep the run/phase and source schedule used by #440, including the error and
# reverse sessions before each pair of close scenarios. Use a fresh X server
# and session bus for every arm. No observation runs between input commands.
printf 'pair\torder\tarm\tpilot_rc\treceipt_rc\n' > "$report/outcomes.tsv"
failed=0
for pair in 1 2 3 4 5 6; do
    arms=(original traced)
    if (( (pair + replica) % 2 )); then arms=(traced original); fi
    for i in "${!arms[@]}"; do
        arm=${arms[i]}
        name="pair-$pair-$arm"
        out="$report/$name"
        settings=(-u JWM_PREVIEW_RACE_TRACE -u JWM_FILE_PREVIEW_RACE_FILE -u JWM_FILE_PREVIEW_INPUT_TRACE)
        if [[ $arm == traced ]]; then settings+=(JWM_PREVIEW_RACE_TRACE=1); fi
        printf 'Starting replica %s pair %s arm %s\n' "$replica" "$pair" "$arm"
        pilot_rc=0
        env "${settings[@]}" GITHUB_SHA="$revision" \
            timeout --kill-after=10s 200s dbus-run-session -- \
            xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp' bash -c "
                export JWM_FILE_PREVIEW_PRIVATE_DISPLAY=\$DISPLAY
                exec /usr/bin/python3 \"\$@\"
            " preview-race "$pilot" "$binary" "$fixture" --report "$out" --trials 2 --loops 4 \
            > "$out.console" 2>&1 || pilot_rc=$?
        receipt_rc=0
        /usr/bin/python3 - "$out/events.jsonl" >> "$out.console" 2>&1 <<'PY' || receipt_rc=$?
import json
import sys
from collections import Counter
from pathlib import Path

rows = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
completed = Counter(row["scenario"] for row in rows if row["event"] == "reopened_pixels")
expected = Counter(f"close-{gate}-{n}" for n in (1, 2) for gate in ("read_end", "decode_end"))
if not rows or rows[-1].get("status") != "passed" or completed != expected:
    raise SystemExit(f"incomplete pilot: {completed=}, {expected=}")
PY
        printf '%s\t%s\t%s\t%s\t%s\n' "$pair" "$((i + 1))" "$arm" "$pilot_rc" "$receipt_rc" |
            tee -a "$report/outcomes.tsv"
        if (( pilot_rc != 0 || receipt_rc != 0 )); then failed=1; fi
    done
done
exit "$failed"

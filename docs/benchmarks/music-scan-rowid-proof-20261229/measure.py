"""Run two release Music test executables against an owned synthetic catalog.

Build the before test binary with the same appended scan_identity_pair
module as the candidate. See README. No existing Music library is opened.
"""
import argparse
import csv
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("baseline", type=Path)
parser.add_argument("candidate", type=Path)
parser.add_argument("output", type=Path)
parser.add_argument("--ordered", action="store_true")
parser.add_argument("--cpu", default="2")
args = parser.parse_args()
base, cand = args.baseline.resolve(), args.candidate.resolve()
print("binary hashes", [(str(p), hashlib.file_digest(p.open("rb"), "sha256").hexdigest())
                        for p in (base, cand)], flush=True)
with tempfile.TemporaryDirectory(prefix="jwm-scan-rowid-pair-") as td:
    (Path(td) / ".jwm-scan-benchmark").write_bytes(b"owned synthetic scan fixture\n")
    root = Path(td) / "music"
    root.mkdir()
    for i in range(30_000):
        n = i if args.ordered else i * 7919 % 30_000
        (root / f"{n:05} 歌曲.WAV").touch()
    env = dict(os.environ, JWM_SCAN_PAIR_FIXTURE=td)

    def run(binary):
        p = subprocess.run(["taskset", "-c", args.cpu, str(binary), "--ignored",
                            "--exact", "scan_identity_pair::scan_identity_pair",
                            "--nocapture", "--test-threads=1"],
                           env=env, text=True, capture_output=True)
        if p.returncode:
            print(p.stdout, p.stderr, flush=True)
            p.check_returncode()
        rows = re.findall(r"SCAN_IDENTITY_PAIR,([\d.]+)", p.stdout)
        if len(rows) != 1:
            raise ValueError("missing exact benchmark receipt")
        return float(rows[0])

    assert run(base) > 0
    with args.output.open("x", newline="") as f:
        w = csv.writer(f)
        w.writerow(["comparison", "trial", "order", "baseline_ms", "other_ms"])
        for trial in range(12):
            for mode in (["AB", "AA"] if trial % 2 == 0 else ["AA", "AB"]):
                second = cand if mode == "AB" else base
                order = "AB" if trial % 2 == 0 else "BA"
                if order == "AB":
                    a, b = run(base), run(second)
                else:
                    b, a = run(second), run(base)
                w.writerow([mode, trial, order, a, b])
                f.flush()

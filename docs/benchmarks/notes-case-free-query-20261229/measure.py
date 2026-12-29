#!/usr/bin/env python3
"""Compile and compare the exact old and current production matcher."""
import pathlib
import subprocess
import tempfile
import os

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SOURCE = "crates/jwm_apps/src/notes_search.rs"
BASE = "e79b1644733a757acff22b3993662dc3891caf66"

def matcher(source, name):
    first = source.index("fn contains_folded_literal(")
    end = source.index("\nfn matches_query(", first)
    return source[first:end].replace("fn contains_folded_literal(", f"fn {name}(", 1)

old = subprocess.check_output(["git", "show", f"{BASE}:{SOURCE}"], cwd=ROOT, text=True)
new = (ROOT / SOURCE).read_text()
code = (HERE / "pair.rs.in").read_text()
code = code.replace("// @BASELINE@", matcher(old, "baseline"))
code = code.replace("// @CANDIDATE@", matcher(new, "candidate"))
with tempfile.TemporaryDirectory(prefix="notes-case-free-") as work:
    path = pathlib.Path(work)
    src = path / "pair.rs"
    exe = path / "pair"
    src.write_text(code)
    subprocess.run([os.environ.get("RUSTC", "rustc"), "--edition", "2024", "-C",
                    "opt-level=3", str(src), "-o", str(exe)], check=True)
    print("workload,pair,ab,bytes,baseline_us,candidate_us", flush=True)
    subprocess.run([str(exe)], check=True)

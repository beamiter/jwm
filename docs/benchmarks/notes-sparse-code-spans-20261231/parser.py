#!/usr/bin/env python3
"""Reproduce exact production tag parser pairs; use Rust 1.92 and idle CPUs."""
import os, subprocess, tempfile
from pathlib import Path
HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
BASE = "dac95283a69454d468cafa5fb2c3c7e2dab6c70c"
PATH = "crates/jwm_markdown/src/metadata.rs"
with tempfile.TemporaryDirectory(prefix="notes-code-span-parser-") as staging:
    p = Path(staging)
    (p/"base.rs").write_bytes(subprocess.check_output(
        ["git","show", f"{BASE}:{PATH}"], cwd=os.environ.get("BASE_REPO",ROOT)))
    (p/"candidate.rs").write_bytes((ROOT/PATH).read_bytes())
    for source, output, expr in [("base.rs","base_stats.rs","outside_code_spans(t)"), ("candidate.rs","candidate_stats.rs","outside_code_spans_impl::<true>(t)")]:
        (p/output).write_text((p/source).read_text()+f"\npub fn stats(t:&str)->(usize,usize){{let s={expr};(s.len(),s.capacity())}}\n")
    rustc=os.environ.get("RUSTC","rustc")
    for name in ("pair","oracle","spans"):
        (p/f"{name}.rs").write_bytes((HERE/f"{name}.rs").read_bytes())
        subprocess.run([rustc,"--edition=2024","-O",str(p/f"{name}.rs"),"-o",str(p/name)],check=True)
    subprocess.run([str(p/"oracle")],check=True)
    subprocess.run([str(p/"spans")],check=True)
    for cpu in ("2","6"):
        with open(HERE/f"reproduced-cpu{cpu}.csv", "x") as output:
            subprocess.run(["taskset","-c",cpu,str(p/"pair")],stdout=output,check=True)

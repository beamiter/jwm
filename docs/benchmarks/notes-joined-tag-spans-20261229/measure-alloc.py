#!/usr/bin/env python3
"""Measure allocation requests of exact old/new standalone portable metadata parser."""
import os
from pathlib import Path
import subprocess
import tempfile
HERE=Path(__file__).resolve().parent
ROOT=HERE.parents[2]
BASE="d1debd3365bf8acde8b5c5df05082c73c386a802"
with tempfile.TemporaryDirectory(prefix="notes-tag-alloc-") as temp:
    d=Path(temp)
    path="crates/jwm_markdown/src/metadata.rs"
    (d/"before.rs").write_bytes(subprocess.check_output(["git","show",f"{BASE}:{path}"],cwd=ROOT))
    (d/"after.rs").write_bytes((ROOT/path).read_bytes())
    (d/"main.rs").write_bytes((HERE/"alloc.rs.in").read_bytes())
    subprocess.run([os.environ.get("RUSTC","rustc"),"--edition=2024","-C","opt-level=3",str(d/"main.rs"),"-o",str(d/"run")],check=True)
    subprocess.run([str(d/"run")],check=True)

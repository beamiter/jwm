#!/usr/bin/env python3
"""Rebuild the exact source parsers from a pinned base and the checkout."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--count-allocations", action="store_true")
args = parser.parse_args()
root = Path(__file__).resolve().parents[3]
path = "crates/jwm_music/src/lyrics.rs"
base = "ea2c175176c3d9bd5fe7ccc1e541cc0b55a1723e"


def module(source, name):
    part = source[source.index("const MAX_BYTES"):source.index("struct Authority")]
    part = part.replace("fn timestamp(", "pub fn timestamp(", 1)
    return f"mod {name} {{ use std::sync::Arc;\n{part}\n}}"


old = subprocess.check_output(["git", "show", f"{base}:{path}"], cwd=root, text=True)
new = (root / path).read_text()
template = Path(__file__).with_name("pair.rs.in").read_text()
source = template.replace("// BASELINE", module(old, "old")).replace("// CANDIDATE", module(new, "new"))
with tempfile.TemporaryDirectory() as directory:
    src = Path(directory) / "pair.rs"
    binary = src.with_suffix("")
    src.write_text(source)
    command = [os.environ.get("RUSTC", "rustc"), "-Awarnings", "-O", "--edition", "2024"]
    if args.count_allocations:
        command += ["--cfg", "count_alloc"]
    subprocess.run([*command, str(src), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)

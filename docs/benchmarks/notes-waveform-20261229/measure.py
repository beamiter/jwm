#!/usr/bin/env python3
"""Compile the exact two source reducers in one optimized benchmark binary."""
import os
import pathlib
import subprocess
import tempfile

root = pathlib.Path(__file__).resolve().parents[3]
path = "crates/jwm_apps/src/notes_media.rs"
baseline = "489b8846f40d0733bbca5a77bcac95d6c54d95eb"


def extract(source, name):
    start = source.index("fn wave_peaks(")
    end = source.index("\n#[cfg(test)]", start)
    return source[start:end].replace("fn wave_peaks(", f"fn {name}(", 1)


old = subprocess.check_output(["git", "show", f"{baseline}:{path}"], cwd=root, text=True)
new = (root / path).read_text()
template = pathlib.Path(__file__).with_name("pair.rs.in").read_text()
source = template.replace("// BASELINE", extract(old, "old")).replace("// CANDIDATE", extract(new, "new"))
with tempfile.TemporaryDirectory() as directory:
    source_path = pathlib.Path(directory) / "pair.rs"
    binary = source_path.with_suffix("")
    source_path.write_text(source)
    subprocess.run([os.environ.get("RUSTC", "rustc"), "--edition", "2024", "-O", str(source_path), "-o", str(binary)], check=True)
    # Optional affinity is established by the caller (e.g. taskset -c N).
    subprocess.run([str(binary)], check=True)

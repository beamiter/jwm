#!/usr/bin/env python3
"""Compile exact production Notes indexing modules without desktop dependencies."""
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
APP = ROOT / "crates/jwm_apps"
BASE = "e79b1644733a757acff22b3993662dc3891caf66"

def registry_identity(path):
    return {(x["name"], x["version"], x["source"], x.get("checksum"))
            for x in tomllib.loads(path.read_text())["package"] if "source" in x}

def main():
    with tempfile.TemporaryDirectory(prefix="notes-module-") as temp:
        h = Path(temp)
        (h/"src").mkdir()
        src = (APP/"src/notes.rs").read_text()
        read = src[src.index("fn read_limited("):src.index("\n// GIO", src.index("fn read_limited("))]
        lib = (APP/"src/lib.rs").read_text()
        title = lib[lib.index("pub fn note_title("):lib.index("\npub fn image_path(", lib.index("pub fn note_title("))]
        const = next(x for x in src.splitlines() if x.startswith("const MAX_TEXT_BYTES:"))
        rows = next(x for x in src.splitlines() if x.startswith("type NotesRows ="))
        (h/"src/lib.rs").write_text(
            "use std::{io::Read,path::PathBuf};\n"+const+"\n"+rows+"\n"+read+"\n"+title+"\n"+
            f'#[path="{APP/"src/notes_scope.rs"}"]\nmod notes_scope;\n'
            f'#[path="{APP/"src/notes_search.rs"}"]\nmod notes_search;\n'+(HERE/"scan.rs.in").read_text())
        base = subprocess.check_output(["git", "show", f"{BASE}:crates/jwm_apps/src/notes_search.rs"], cwd=ROOT, text=True)
        (h/"src/baseline.rs").write_text(base[:base.index("\n#[cfg(test)]\nmod tests {")])
        (h/"Cargo.toml").write_text(f'''[package]
name = "notes-search-harness"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
jwm_content_core = {{path="{ROOT/"crates/jwm_content_core"}"}}
jwm_knowledge = {{path="{ROOT/"crates/jwm_knowledge"}"}}
rusqlite = {{version="=0.43.0",default-features=false,features=["bundled","hooks"]}}
serde_json = "1"
sha2 = "=0.10.9"
libc = "0.2"
''')
        (h/"Cargo.lock").write_bytes((APP/"Cargo.lock").read_bytes())
        cargo = os.environ.get("CARGO", "cargo")
        # A new harness package requires a lock rewrite, then all selected
        # registry package identities must match the production lock exactly.
        subprocess.run([cargo,"test","--release","--lib","--no-run"],cwd=h,check=True)
        selected = registry_identity(h/"Cargo.lock")
        assert selected <= registry_identity(APP/"Cargo.lock"), "selected dependency identity changed"
        print(f"registry identities matched: {len(selected)}",flush=True)
        subprocess.run([cargo,"test","--locked","--release","--lib","--","--test-threads=1"],cwd=h,check=True)
        subprocess.run([cargo,"test","--locked","--release","--lib","paired_case_free_scan","--",
                        "--exact","--ignored","--nocapture","--test-threads=1"],cwd=h,check=True)

if __name__ == "__main__":
    main()

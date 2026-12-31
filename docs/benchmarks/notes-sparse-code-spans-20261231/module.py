#!/usr/bin/env python3
"""Compile production Notes reconciliation/search modules with exact old/new tag parsers, without GTK."""
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
APP = ROOT / "crates/jwm_apps"
BASE = "dac95283a69454d468cafa5fb2c3c7e2dab6c70c"

def registry_identity(path):
    return {(x["name"],x["version"],x["source"],x.get("checksum"))
            for x in tomllib.loads(path.read_text())["package"] if "source" in x}

def main():
    with tempfile.TemporaryDirectory(prefix="notes-tag-module-") as temp:
        h=Path(temp);(h/"src").mkdir()
        src=(APP/"src/notes.rs").read_text()
        read=src[src.index("fn read_limited("):src.index("\n// GIO",src.index("fn read_limited("))]
        lib=(APP/"src/lib.rs").read_text()
        title=lib[lib.index("pub fn note_title("):lib.index("\npub fn image_path(",lib.index("pub fn note_title("))]
        const=next(x for x in src.splitlines() if x.startswith("const MAX_TEXT_BYTES:"))
        rows=next(x for x in src.splitlines() if x.startswith("type NotesRows ="))
        (h/"src/lib.rs").write_text("use std::{io::Read,path::PathBuf};\n"+const+"\n"+rows+"\n"+read+"\n"+title+
            f'\n#[path="{APP/"src/notes_scope.rs"}"]\nmod notes_scope;\n#[path="{APP/"src/notes_search.rs"}"]\nmod notes_search;\n'
            '#[cfg(test)] mod baseline;\n#[cfg(test)] mod baseline_metadata;\n#[cfg(test)] include!("scan.rs");\n')
        def git_file(path):
            return subprocess.check_output(["git","show",f"{BASE}:{path}"],cwd=os.environ.get("BASE_REPO",ROOT),text=True)
        base=git_file("crates/jwm_apps/src/notes_search.rs")
        base=base[:base.index("\n#[cfg(test)]\nmod tests {")]
        old="use jwm_knowledge::markdown::{tags, valid_tag};"
        assert base.count(old)==1
        (h/"src/baseline.rs").write_text(base.replace(old,"use crate::baseline_metadata::{tags, valid_tag};"))
        meta=git_file("crates/jwm_markdown/src/metadata.rs")
        (h/"src/baseline_metadata.rs").write_text(meta[:meta.index("\n#[cfg(test)]\nmod tests {")])
        (h/"src/scan.rs").write_text((HERE/"scan.rs.in").read_text())
        (h/"Cargo.toml").write_text(f"""[package]
name="notes-tag-harness"
version="0.1.0"
edition="2024"
[workspace]
[dependencies]
jwm_content_core={{path="{ROOT/"crates/jwm_content_core"}"}}
jwm_knowledge={{path="{ROOT/"crates/jwm_knowledge"}"}}
rusqlite={{version="=0.43.0",default-features=false,features=["bundled","hooks"]}}
serde_json="1"
sha2="=0.10.9"
libc="0.2"
""")
        (h/"Cargo.lock").write_bytes((APP/"Cargo.lock").read_bytes())
        cargo=os.environ.get("CARGO","cargo")
        subprocess.run([cargo,"test","--release","--lib","--no-run"],cwd=h,check=True)
        selected=registry_identity(h/"Cargo.lock")
        assert selected<=registry_identity(APP/"Cargo.lock")
        print("registry identities exact",len(selected),flush=True)
        subprocess.run([cargo,"test","--locked","--release","--lib","--","--test-threads=1"],cwd=h,check=True)
        for cpu in ("2", "6"):
            print("PINNED_CPU",cpu,flush=True)
            subprocess.run(["taskset","-c",cpu,cargo,"test","--locked","--release","--lib","paired_tag_scan","--","--exact","--ignored","--nocapture","--test-threads=1"],cwd=h,check=True)

if __name__=="__main__": main()

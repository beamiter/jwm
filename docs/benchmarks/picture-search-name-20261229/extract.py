"""Extract exact production functions from the before and candidate revisions."""
import pathlib
import subprocess
import sys
def source(ref):
    return subprocess.check_output(["git", "show", f"{ref}:crates/jwm_apps/src/viewer/search.rs"], text=True)
def extract(text):
    return text[text.index("fn ui_name("):text.index("\nfn scan(")]
old, new = map(source, sys.argv[1:])
pathlib.Path("functions.rs").write_text(
    "mod baseline { use std::path::Path; " + extract(old).replace("fn ui_name", "pub fn ui_name") + "}\n"
    "mod candidate { use std::{borrow::Cow,path::Path}; " +
    extract(new).replace("fn ui_name", "pub fn ui_name").replace("fn folded_name", "pub fn folded_name") + "}\n"
)

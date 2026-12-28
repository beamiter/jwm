#!/usr/bin/env python3
"""Print a test-only source variant; use it in a disposable checkout only."""
import pathlib
import subprocess

root = pathlib.Path(__file__).resolve().parents[3]
path = "crates/jwm_apps/src/notes_search.rs"
base = "7b062718faf98a8293195d754a5210947a860279"
candidate = (root / path).read_text()
old = subprocess.check_output(["git", "-C", str(root), "show", f"{base}:{path}"], text=True)
walker = old[old.index("fn walk("):old.index("\nfn read_note(")]
walker = walker.replace("fn walk(", "fn walk_baseline(").replace("walk(&path", "walk_baseline(&path")
index = old[old.index("fn indexed_with_observed_layout("):old.index("// SQLite owns this text until")]
index = index.replace("fn indexed_with_observed_layout(", "fn indexed_baseline(").replace("    walk(", "    walk_baseline(")
test = pathlib.Path(__file__).with_name("benchmark-test.rs").read_text()
end = candidate.rfind("\n}")
print(candidate[:end] + "\n" + walker + "\n" + index + "\n" + test + candidate[end:])

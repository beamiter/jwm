#!/usr/bin/env python3
"""Candidate-only negative control: original scheduler, identical test hooks."""
from pathlib import Path
import subprocess

path = Path("crates/jwm_files/src/index_search_ui.rs")
base = "7d9adb0adada14e5b74d746a203ad050653b6429"
original = subprocess.check_output(["git", "show", f"{base}:{path}"], text=True)
candidate = path.read_text()
start = "#[cfg(test)]\nthread_local! {"
end = "type RevealInFolder ="
hooks = candidate[candidate.index(start):candidate.index(end)]
original = original[:original.index(start)] + hooks + original[original.index(end):]

old_hold = """            #[cfg(test)]
            if TEST_PREVIEW_HELD.get() {
                TEST_PREVIEW_WAITING.set(true);
                while TEST_PREVIEW_HELD.get() {
                    glib::timeout_future(std::time::Duration::from_millis(4)).await;
                }
                TEST_PREVIEW_WAITING.set(false);
            }
"""
assert original.count(old_hold) == 1
original = original.replace(old_hold, """            #[cfg(test)]
            pause_test_preview_completion(&held_relative).await;
""")
anchor = "            let read_cancel = cancel.clone();\n"
assert original.count(anchor) == 1
original = original.replace(anchor, """            #[cfg(test)]
            let held_relative = relative.clone();
            #[cfg(test)]
            TEST_PREVIEW_STARTED.set(TEST_PREVIEW_STARTED.get() + 1);
""" + anchor)
path.write_text(original)
print(f"Serial negative control restored from {base}; only cfg(test) hooks extended")

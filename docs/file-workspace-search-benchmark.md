# Files acceptance: find and open a specific duplicate name

This is a reproducible task protocol, not a performance result. It tests name matching under a selected directory and correct file choice, not full-text search, recursive traversal throughput, or a claim about any file manager being faster overall.

## Fixture

In a disposable workspace run:

```sh
python3 crates/jwm_files/tests/make-search-benchmark-corpus.py /absolute/path/to/new-corpus
```

The output directory must not already exist. Open its `search-root` as the search scope. The fixture contains 10,000 files, including two identically named `机房交接.txt` files under different relative paths and a content-only decoy. A third identical name is outside the search root. The sibling `manifest.json` records the exact relative paths and payloads.

## Trial

1. Start at the root with the file manager focused. The trial target is the file under `projects/beta/records`; use `projects/alpha/records` on alternating trials.
2. Start the clock when invoking the file manager's scoped search. Search for the exact query from the manifest as a **filename substring**, limited to the selected directory and descendants. In JWM Files use **操作 → 查找子目录文件名**. Do not start from a terminal, a known full path, or a preselected result.
3. Record when both intended rows are first visible and distinguishable by path. Also record any in-scope content-only or out-of-scope results; those are incorrect for this mode. If filename filtering or scoped search cannot be configured, report the limitation rather than substituting a different task silently.
4. Use the app's own reveal/open flow. If none exists, copy the selected result path (or URI) and open it with the file manager or a text viewer; in JWM Files the copy action is **复制完整路径**; include every extra user action. Stop the end-to-end clock once the target's content is visibly open. Check the distinct payload against the manifest. A wrong duplicate, missing row, timeout, or unverified payload is not a successful trial.

For repeated trials, record results separately for a fresh search surface and for a subsequent query on a reused surface, where supported. Record OS and app versions, hardware, filesystem, display backend, locale, indexing state and whether it is known, search mode, recording method, and whether any setup time was excluded. Do not call a freshly opened window or panel a cold filesystem cache. Do not drop system caches. If background indexing is a prerequisite, record that separately and keep its state consistent inside each trial set. For Linux comparisons use the same machine and filesystem for JWM Files, Nemo and Nautilus; report Finder in a separate macOS cohort and do not attribute hardware differences to the apps.

Report planned and completed sample counts, median and P95 latency to distinguishable rows and to verified open (successful trials only, nearest-rank P95), user actions, failures, and the timeout used. Use at least 30 trials per supported state for a comparative result, or label smaller samples a pilot. Preserve failures alongside timings; do not average them away. Automated probes and human/video timings should be labeled separately.

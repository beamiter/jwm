# Return to the same Files search and open another result

The default JWM Files release build preserved the same scoped search after opening a document and returning from its external viewer. On isolated X11, **all four searches opened both intended Unicode same-name files**, for eight verified file opens. Each path was the starting selection twice. The test used 10,000 synthetic files, two matching names under different parent directories, and deliberately distinct content. No experimental build feature or runtime opt-in was enabled.

The test made one search, opened the first result in the private default text viewer, closed that viewer, explicitly returned focus to the original search window, selected the other exact row and opened it. Evidence matched the same search-window XID and query before and after return, as well as both final absolute paths, content SHA-256 values, the viewers' frame-clock after-paint receipts, and the visible accessible body. The workflow used three input gestures after the first open (close, select, open) **plus an explicit focus transition**. It did not prove automatic focus restoration, Wayland continuation, physical-display behavior, usability parity, or comparative latency. There was no second query.

## Evidence and replay

- [X11 run 47609317228](https://github.com/beamiter/jwm/actions/runs/47609317228) and [exact checkout](https://github.com/beamiter/jwm/commit/d37cb423fb1903cdec10dd731489e750ae0cc874). The diagnostic branch changed only the test driver and its workflow relative to its base; this report changes no runtime behavior.
- Artifact: `files-native-same-panel-x11`; ZIP SHA-256 `ca317513de8995af66604a0c985e84f1b22a99838c0e20606d0a16c4e729a561`.
- Verify the ZIP digest, extract it, run `python3 audit.py /path/to/extracted/archive > replay.json`, then `cmp summary.json replay.json`. The normalized [summary](summary.json) preserves paths, hashes and counts after the original artifact expires. Replaying the visual and accessibility evidence requires the original ZIP.

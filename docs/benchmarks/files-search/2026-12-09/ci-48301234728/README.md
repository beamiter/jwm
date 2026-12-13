# Empty and deep initial search on a native Files panel

[CI 48301234728](https://github.com/beamiter/jwm/actions/runs/48301234728) used one release candidate binary in a private X11 session, toggling its opt-in search mode. The same synthetic tree contained 100,002 files. Each of eight pairs per case alternated run order, used fresh processes/profiles and shared a warmed corpus. Positive receipts matched one visible row exactly, including twelve subdirectories and a Unicode basename, then verified the exact preview text. Negative receipts required zero rows and no enabled copy/open/preview controls even though another file contained the search term in its **body**. Every trial verified its search mode.

| Case | Staged P50 (ms) | Experimental P50 (ms) | Paired median reduction (ms) | Exact outcomes |
| --- | ---: | ---: | ---: | ---: |
| No filename match | 776.976 | 114.608 | 660.259 | 16/16 |
| Deep unique filename | 776.892 | 110.375 | 663.546 | 16/16 |

Timing goes from activating the native search action to the GTK panel's usable result state. The fixture submits the entry programmatically and does not time preview, external file open, physical keystrokes, or display presentation. Eight pairs are diagnostic, not sufficient for a formal tail/ranking claim. Each experiment was faster in 8/8 pairs for these fixtures; this is not a competitor comparison or evidence of a default change.

Exact branch commit `fbf2a6616d29f57983e3cf4d65d063e930dd8d6d`. [Job logs](https://github.com/beamiter/jwm/actions/runs/48301234728/job/148293765970) contain the `files-first-scope-v1` rows, each printed twice (command output then matched receipt); the companion `samples.json` lists each paired observation once. Artifact 16283757190, ZIP digest `sha256:04b0bd32afe5b96772d880ba4602e0301dc4c8aed91ba327808ef61ac57b01b2`.

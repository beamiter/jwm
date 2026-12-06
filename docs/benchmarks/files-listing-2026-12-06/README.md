# JWM Files listing first-paint baseline — 2026-12-06

[Exact benchmark run](https://github.com/beamiter/jwm/actions/runs/47672467139) · [Raw observations](./native-gtk.csv)

Six arms of 30 fresh GTK test clients each (180 successful observations), using warm synthetic folders with empty regular files on a single hosted Ubuntu 24.04 runner. Tested source `18f9181989bcb5b4d00e9c684dc87a0ea317e1b1` (tree `01b244ef9efef98ded751884c207adea244dd465`) adds only the diagnostic workflow to `88044aaf41ea58a42a41d6192b3d3e0ae1814706`. Observed AMD EPYC 9V45, Linux 7.0.0-1020-azure, GTK 4.14.5, rustc 1.100.1, Weston 13.0.0 and Xvfb 21.1.12. The test profile is unoptimized with debug information disabled. The measured test client is not the installed executable. Fixture directory resides on the runner's ext-family filesystem.

The first clock stops at GTK after-paint for the exact first row inside the viewport; the second stops at after-paint for committed listing identity and model. The paired gap is computed per sample before ranking, not by subtracting the two p95 values. RSS is the child process peak, not memory allocated for the listing itself.

| Display | Entries | First row p50/p95 (ms) | Committed p50/p95 (ms) | Paired gap p95 (ms) | RSS p95 (MiB) |
|---|---:|---:|---:|---:|---:|
| Xvfb / X11 | 100 | 129.2 / 132.8 | 138.5 / 157.5 | 9.5 | 141.1 |
| Weston / Wayland | 100 | 67.5 / 71.2 | 87.2 / 88.3 | 22.3 | 74.4 |
| Xvfb / X11 | 10,000 | 154.6 / 159.5 | 163.0 / 168.9 | 9.3 | 146.2 |
| Weston / Wayland | 10,000 | 68.2 / 72.7 | 108.7 / 113.8 | 45.9 | 79.7 |
| Xvfb / X11 | 100,000 | 168.4 / 193.9 | 431.1 / 465.5 | 305.2 | 172.4 |
| Weston / Wayland | 100,000 | 132.5 / 138.5 | 383.3 / 387.8 | 262.1 | 105.3 |

At 100K, the known first row appears well before the committed listing on both arms; the remaining action-ready delay is the next place to investigate. There was one notable X11 100-entry outlier of 1,814 ms (sample 1); it was retained in the maximum and raw data. One outlier cannot establish its cause. Because these are traced warm-cache test clients run sequentially, this is not a cold-disk measurement, backend or competitor ranking, launch-to-input guarantee, or physical display measurement. Do not infer release acceptance from these numbers alone.

The [CI artifact](https://github.com/beamiter/jwm/actions/runs/47672467139/artifacts/15997522523) SHA-256 is `b10febbd78058e76c10547ac2428fc8e990fe63575a63ca5faa37ee214af5ac2`. Rows and nearest-rank summaries were independently reproduced from the six raw logs before this report was written. Follow-up: run same-environment paired measurements of the 100K scan tail, model binding and committed frame, with an untraced control before comparing any runtime change.

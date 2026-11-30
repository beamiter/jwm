# Large directory loading in JWM Files

## What was measured

The November 29 benchmark launched a new GTK test process on a private display for every sample. It reused a warm directory, checked the backend, waited for the committed title and a mapped, allocated row with the fixture's exact label, requested a draw and acknowledged GDK after-paint. The parent timed process spawn through receipt of the acknowledgement. Each arm had five samples. With nearest-rank percentiles, its p95 is its maximum.

| Entries | Display | p50 (ms) | p95 (ms) |
| ---: | --- | ---: | ---: |
| 100 | Xvfb / X11 | 142.263 | 291.398 |
| 10,000 | Xvfb / X11 | 244.076 | 390.955 |
| 10,000 | Weston / native Wayland | 140.986 | 465.912 |

The same job measured a 100,000-entry **in-process** X11 switch at 459.670 / 469.290 ms. Process lifetime differs between these experiments. Neither endpoint measures physical presentation, input-to-photon latency, a cold disk or the production application's entire desktop launch sequence. Backend comparisons need paired repetitions on equivalent machines. [PR #417](https://github.com/beamiter/jwm/pull/417) · [original job log](https://github.com/beamiter/jwm/actions/runs/46264397370/job/141350996262)

## Production path

| Stage | Work and cost | Delivery and verification |
| --- | --- | --- |
| Start | A new client initializes GTK and registers the application. The window submits its first request as soon as it knows the active tab and hidden-file policy. The worker overlaps the remaining GTK window construction. | The worker stores replies before signalling the GTK context. Application registration precedes the scan. Worker activity overlaps GTK window construction and later main-loop work. |
| Enumerate | Open the requested directory, arm its watch, walk the pinned FD, filter dot entries and hidden names, retain native filename bytes. All names are needed to decide the globally first row. | Directory status comes from the dirent when available. An unknown type obtains a no-follow observation during enumeration. Its cost is included in enumeration. |
| Order | Directories precede other kinds. Within each group compare raw filename bytes. Sort runs of at most 1,024 keys and lazily merge the heads. Small inputs use one run. | Cancellation is checked between runs. Merge only enough keys to fill the next batch. Prefix publication can precede the merge of the tail. |
| Observe metadata | For at least 512 enumerated names, obtain 64 accepted rows for presentation. The worker continues the tail with batches of up to 256 keys. Pinned-parent no-follow stat supplies kind, identity, size and mtime. | Reuse observations from unknown types. Count failures or changed directory grouping as skipped. Reopen the displayed parent and check its identity before publishing the prefix and the completed snapshot. |
| Present | The primary list and grid show a separate read-only GTK selection model for the prefix. The final snapshot installs the full count, with on-demand row objects, a weak cache and recycled GTK factories. | A prefix carries no writable directory handle. The committed rows, selection and navigation history remain available for restoration. Reveal and automatic refresh wait for completion. |
| Draw | GTK binds viewport rows, formats escaped labels, lays out, and paints. A matching generation and complete snapshot enable normal file operations. | Diagnostic runs distinguish the first exact label in the primary viewport at after-paint from the confirmed full listing. Record whether the prefix actually won the race to a frame. |

Each window owns one scan worker, one replaceable pending request and bounded reply slots. Navigation increments the generation, cancels the active job and discards obsolete publications. A revisit to the same pathname gets a new generation. A complete reply already waiting for GTK takes precedence over a transient preview. GTK releases the browser borrow before replacing models because model-change notifications can run application code synchronously. Restoration and reveal use the snapshot's directory/name order to narrow identity checks to matching native names.

## Warm provider comparison

Each sample ran both the eager watched provider and staged watched provider in alternating order against the same fixture. The release harness warmed the directory, checked every completed FileEntry and verified each emitted prefix against the same reference outside the measurement. The legacy arm exposes its first rows when it returns the complete snapshot. The prefix timestamp is taken at callback entry. These are direct provider-function timings, including watch setup. They exclude GTK, process creation and widget allocation.

Linux 6.18.57, x86-64 Intel Xeon Platinum 8573C, ext4, Rust 1.92.0, optimized release, shared execution host. All entries were empty regular files. Each cell reports nearest-rank p50 / p95 from 20 samples per strategy and size. [Raw paired observations](provider-release.csv)

| Entries | Eager complete (ms) | Staged 64 rows ready (ms) | Staged complete (ms) |
| ---: | ---: | ---: | ---: |
| 100 | 0.154 / 0.283 | Single publication | 0.147 / 0.268 |
| 1,000 | 2.300 / 14.886 | 0.882 / 9.211 | 2.324 / 15.371 |
| 10,000 | 14.787 / 21.710 | 4.555 / 6.444 | 13.247 / 16.835 |
| 100,000 | 219.484 / 322.717 | 44.135 / 58.962 | 183.128 / 255.112 |

```sh
cargo run --locked --release --manifest-path crates/jwm_file_core/Cargo.toml \
  --example directory_latency -- --staged 20
```

In the 100k case, the staged strategy completed sooner in 19 of 20 pairs. The median of the paired complete-time differences was 32.905 ms on this host.

## GTK CI results for the implementation commit

The browser and core jobs passed on attempt 2 of run 46333247043, testing commit `ed6d78db720aa3f6e523fb37212f01078cb9769a`. The timed GTK test executable used the unoptimized test profile, GTK 4.14.5 and ext4. Every arm ran five fresh processes on its own private display. The untraced full-commit p50 / p95 was **118.816 / 260.184 ms** for Wayland 10k, **189.589 / 286.348 ms** for X11 10k and **124.522 / 212.039 ms** for X11 100. Both the title and the actual primary view's committed model must match. A separate warm, in-process X11 100k switch took **392.301 / 397.095 ms**. For a warm X11 10k switch, p95 was 174.035 ms in this run and 146.473 ms in the #417 run. The same job exercised the four-address burst and Back assertion. [GTK job and full log](https://github.com/beamiter/jwm/actions/runs/46333247043/job/141569015977) · [35 fresh process observations](gtk-ci.csv)

| Traced arm | First correct visible row, p50 / p95 (ms) | Confirmed committed listing, p50 / p95 (ms) | First observed frame showed the 64-row prefix |
| --- | ---: | ---: | ---: |
| Wayland 10k | 97.071 / 133.027 | 119.263 / 205.760 | 3 / 5 |
| X11 10k | 187.558 / 253.357 | 188.101 / 253.976 | 0 / 5 |
| Wayland 100k | 123.426 / 207.217 | 364.123 / 439.972 | 5 / 5 |
| X11 100k | 163.129 / 255.418 | 445.468 / 543.070 | 5 / 5 |

The complete model reported its expected count in all traced samples. The primary list contained 205 label widgets at full commit in every sample. These labels include GTK's realized buffer around the viewport. The prefix can remain purely internal when completion wins the race to a frame. At 100k it reached an earlier client paint in all ten processes. The first result measures availability for reading. File actions wait for the committed model.

| 100k stage median (ms) | Wayland | X11 |
| --- | ---: | ---: |
| GTK initialization | 1.513 | 37.593 |
| Application registration | 12.143 | 11.709 |
| Construct/open window | 9.163 | 16.026 |
| Enumerate native names | 45.609 | 43.966 |
| Sort runs | 34.223 | 34.454 |
| Merge keys, accumulated across complete scan | 61.835 | 62.004 |
| Observe prefix metadata | 0.106 | 0.102 |
| Observe tail metadata | 126.803 | 127.396 |
| Full model swap and synchronous change notification | 0.014 | 0.013 |
| Attach prefix to list and grid | 3.683 | 6.718 |
| Reattach full model to list and grid | 18.302 | 68.906 |
| Window return to committed row observation | 313.735 | 355.795 |
| Committed row observation to requested after-paint | 18.642 | 14.292 |

The backing-model swap and reattaching both views have separate costs. At 100k, GTK's synchronous full-model reattachment took 68.906 ms at the X11 median. A follow-up can benchmark retaining the prefix row objects, appending only the tail, and deferring work for the hidden view. This requires the same provisional-action and reentrant selection guarantees. The model-swap interval excludes GTK's later row binding, layout and paint. The window-to-row interval overlaps worker activity and GTK processing. All traced samples reported zero unknown-type fallbacks and zero skipped entries. Cross-job comparisons with #417 reflect both code and runner variability. The p95 of a five-sample experiment is its largest observation.

### Repetition on the fixture-fix commit

After the X11 terminal fixture was changed to wait for its short-lived xterm to exit, File Workspace also passed on `d4e65af`. That later master includes intervening commits. The 100k prefix again appeared first in 5/5 Wayland and 5/5 X11 processes, with 205 primary label widgets in each complete model. The traced first-row / committed p50 was 205.204 / 611.884 ms on Wayland and 277.251 / 756.731 ms on X11. The untraced 10k committed p50 / p95 was 189.934 / 390.762 ms on Wayland and 313.800 / 440.652 ms on X11. Both 10k medians exceed the #417 observations in this repetition. These two sets of runs demonstrate early paint at 100k and substantial between-run variation in absolute latency. A release claim needs an interleaved, same-host A/B. [Fixture-fix GTK job](https://github.com/beamiter/jwm/actions/runs/46333823803/job/141569464043)

## Correctness and follow-up experiments

The 100k sort oracle covers every index with mixed file/directory groups. The provider tests cover native bytes, symlinks, hard links, disappearance and replacement while hydrating, fallback classification, changing the displayed parent and cancellation after the first prefix. A controlled worker injects obsolete replies during A → B → A. The native UI pilot checks every name in a real 100k fixture, the latest committed location after a burst and Back navigation. List/grid tests cover shared object identity, an unselectable prefix and a reentrant model-change callback. Timed samples exclude these exhaustive correctness scans. [Native benchmark commands](../../file-workspace.md)

Use five samples per display for CI coverage. For a performance decision, interleave parent and candidate builds on the same host, repeat each arm at least 30 times and retain raw durations. Compare the legacy full-commit paint at 100 and 10k separately from first useful paint at 10k and 100k. Keep the untraced measurements for comparisons and use instrumented runs to attribute changes. Record the build profile, backend, GTK version, filesystem, cache preparation and fixture shape. A claim about an improved p95 needs repeated runs and uncertainty on the difference. Existing P0 product targets apply to their named endpoints.

The next decisions depend on the following measurements.

1. Compare flat files, mixed directory/symlink populations and a mount reporting unknown dirent types. Measure cold I/O on a disposable dedicated system separately. If classification dominates on that mount, quantify the cost of global directory-first order there.
2. Alternate two 100k directories, retain and replace a selected item, and scroll at the beginning, middle and end in list and grid. Record frame-clock gaps, p95 switch-to-input-ready, peak RSS, live widget count and the cost of dropping the outgoing committed snapshot. If destruction stalls GTK, retire that snapshot on the worker with a bounded queue.
3. If interactivity after the first 64 rows remains limiting, evaluate a compact full name index plus a bounded visible-range metadata queue. Key results by generation, parent identity, native name and observed item identity. Preserve action-time validation and disabled actions for unresolved rows. Compare against this two-publication implementation before increasing the number of GTK model changes.

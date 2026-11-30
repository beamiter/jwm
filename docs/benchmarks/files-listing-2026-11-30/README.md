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
| Start | A new client initializes GTK and registers the application. The window submits its first request as soon as it knows the active tab and hidden-file policy. The worker overlaps the remaining GTK window construction. | The worker stores replies before signalling the GTK context. Window construction, registration and worker time can overlap on the trace. |
| Enumerate | Open the requested directory, arm its watch, walk the pinned FD, filter dot entries and hidden names, retain native filename bytes. All names are needed to decide the globally first row. | Directory status comes from the dirent when available. An unknown type obtains a no-follow observation during enumeration. Its cost is included in enumeration. |
| Order | Directories precede other kinds. Within each group compare raw filename bytes. Sort runs of at most 1,024 keys and lazily merge the heads. Small inputs use one run. | Cancellation is checked between runs. Merge only enough keys to fill the next batch. Prefix publication can precede the merge of the tail. |
| Observe metadata | For at least 512 enumerated names, obtain 64 accepted rows for presentation. The worker continues the tail with batches of up to 256 keys. Pinned-parent no-follow stat supplies kind, identity, size and mtime. | Reuse observations from unknown types. Count failures or changed directory grouping as skipped. Reopen the displayed parent and check its identity before publishing the prefix and the completed snapshot. |
| Present | The primary list and grid show a separate read-only GTK selection model for the prefix. The final snapshot installs the full count, with on-demand row objects, a weak cache and recycled GTK factories. | A prefix carries no writable directory handle. The committed rows, selection and navigation history remain available for restoration. Reveal and automatic refresh wait for completion. |
| Draw | GTK binds viewport rows, formats escaped labels, lays out, and paints. A matching generation and complete snapshot enable normal file operations. | Diagnostic runs distinguish the first exact label in the primary viewport at after-paint from the confirmed full listing. Record whether the prefix actually won the race to a frame. |

Each window owns one scan worker, one replaceable pending request and bounded reply slots. Navigation increments the generation, cancels the active job and discards obsolete publications. A revisit to the same pathname gets a new generation. A complete reply already waiting for GTK takes precedence over a transient preview. GTK releases the browser borrow before replacing models because model-change notifications can run application code synchronously. Restoration and reveal use the snapshot's directory/name order to narrow identity checks to matching native names.

## Warm provider comparison

Each sample ran both the eager watched provider and staged watched provider in alternating order against the same fixture. The release harness warmed the directory, checked every completed FileEntry and verified each emitted prefix against the same reference outside the measurement. The legacy arm exposes its first rows when it returns the complete snapshot. These are direct worker-function timings, including watch setup. They exclude GTK, process creation and widget allocation.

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

## Correctness and follow-up experiments

The 100k sort oracle covers every index with mixed file/directory groups. The provider tests cover native bytes, symlinks, hard links, disappearance and replacement while hydrating, fallback classification, changing the displayed parent and cancellation after the first prefix. A controlled worker injects obsolete replies during A → B → A. The native UI pilot checks every name in a real 100k fixture, the latest committed location after a burst and Back navigation. List/grid tests cover shared object identity, an unselectable prefix and a reentrant model-change callback. Timed samples exclude these exhaustive correctness scans. [Native benchmark commands](../../file-workspace.md)

Use five samples per display for CI coverage. For a performance decision, interleave parent and candidate builds on the same host, repeat each arm at least 30 times and retain raw durations. Compare the legacy full-commit paint at 100 and 10k separately from first useful paint at 10k and 100k. Keep the untraced measurements for comparisons and use instrumented runs to attribute changes. Record the build profile, backend, GTK version, filesystem, cache preparation and fixture shape. A claim about an improved p95 needs repeated runs and uncertainty on the difference. Existing P0 product targets apply to their named endpoints.

The next decisions depend on the following measurements.

1. Compare flat files, mixed directory/symlink populations and a mount reporting unknown dirent types. Measure cold I/O on a disposable dedicated system separately. If classification dominates on that mount, quantify the cost of global directory-first order there.
2. Alternate two 100k directories, retain and replace a selected item, and scroll at the beginning, middle and end in list and grid. Record frame-clock gaps, p95 switch-to-input-ready, peak RSS, live widget count and the cost of dropping the outgoing committed snapshot. If destruction stalls GTK, retire that snapshot on the worker with a bounded queue.
3. If interactivity after the first 64 rows remains limiting, evaluate a compact full name index plus a bounded visible-range metadata queue. Key results by generation, parent identity, native name and observed item identity. Preserve action-time validation and disabled actions for unresolved rows. Compare against this two-publication implementation before increasing the number of GTK model changes.

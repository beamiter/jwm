# Music MPRIS source URI reuse (2027-01-01)

Baseline: `61869dc6cc6182b5bbbfd8c1613001434f72fb1a`.

Music publishes confirmed engine status on its existing 50 ms cadence.
The prior snapshot repeatedly constructed a GFile and generated a URI
from the same absolute source path. A per-source lazy OnceCell keeps
only that path-derived URI. An explicit open or gapless promotion
constructs a new occurrence. Relative paths remain uncached since GIO
can resolve them against the current working directory. The track ID,
live tags, duration, position, volume, capability and signals still
come from the original snapshot path; none is cached. Fallback title
borrows the path rather than first constructing a PathBuf.

## Evidence (local)

The exact candidate NowPlaying implementation and its unit regression
were extracted from app.rs, compiled with official SHA256-verified
Rust 1.101.0. The harness adapts only the GTK GIO wrapper to the real
installed libgio C API (GFile URI allocation and release). 4,096 source
identities × four alternating tag values = 16,384 exact URI/title
comparisons. Relative, Unicode, escaped, canonicalized, root and long
paths, lazy cache creation and same-path new occurrences tested.
A real PyGObject GIO call confirmed the new native smoke test's escaped
Chinese filename equals Python's independent Path.as_uri() oracle.

Two pinned CPUs, five cases, hot and first-publication modes; 16
AB/BA + 8 AA per case/mode/CPU, 480 raw pairs. Hot samples average
6,000 snapshots; cold samples average 128 distinct source instances.
Each iteration alternates empty and nonempty live title tags.
Numbers are nanoseconds per URI/title construction, median across
batches (not all of MPRIS publication or GUI latency).

| Path | CPU2 hot old → new | CPU6 hot old → new |
| --- | ---: | ---: |
| ASCII | 562 → 43 | 455 → 44 |
| Unicode | 500 → 48 | 448 → 47 |
| canonicalized absolute | 775 → 42 | 379 → 42 |
| deep | 9285 → 126 | 8527 → 131 |
| relative (uncached) | 2358 → 2109 | 2150 → 2001 |

Absolute hot: 127/128 pairs faster; GIO calls exactly zero after warmup,
versus one per old observation. Relative timings mixed, GIO calls
unchanged. First-publication overhead (extra copy to retain URI) is
visible: ASCII CPU2 378→414 ns, CPU6 401→424 ns; deep CPU2
12650→13288 ns, CPU6 7720→11176 ns. Cold P95 noisy, no cold speedup
claim. There is one retained URI per current source, not a catalog
cache. No whole-app speedup or memory saving claim.

GTK4 development/runtime display unavailable locally; full application
build, production GIO wrapper and real X11 Music smoke remain CI tests.
The existing smoke is strengthened: 16 exact Metadata reads on the
paused initial source, then 16 on an explicit Unicode/escaped source
with a distinct track ID but the same audio tag. Existing playback,
seek, queue and identity assertions retained.

## Reproduce

From this directory:

```sh
python3 extract.py ../../../crates/jwm_music/src/app.rs
rustc --edition 2024 --test ffi_bench.rs -o /tmp/music-uri-test
/tmp/music-uri-test
rustc --edition 2024 -O ffi_bench.rs -o /tmp/music-uri-bench
taskset -c 2 /tmp/music-uri-bench
taskset -c 6 /tmp/music-uri-bench
```

CSV: path case, cold, pair number, executed order, iterations, first
elapsed ns, second elapsed ns, first GIO calls, second GIO calls.
AB = original/candidate; BA = candidate/original; AA = original/original.

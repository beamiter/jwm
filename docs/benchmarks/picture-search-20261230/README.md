# Picture search · 2026-12-30

Source [f1243382](https://github.com/beamiter/jwm/commit/f124338216ba8708545a62426e6d65eeea951f86).
Compared with a34ad6a7b8eab9569c88d2819a8472885199105c, whose search, cache and decoder
source blobs equal those at [8ddeaf4](https://github.com/beamiter/jwm/commit/8ddeaf49873f8a3dd03145ff62f182682688fdd1).
The intervening master change 87c5812 is Music only. Measurements below are local,
in a shared Linux VM (Xeon Platinum 8573C, ext4, Rust 1.92.0, x86_64). All times in ms.

For this two-model fixture, the main repeat-query saving came from
skipping metadata decoding after version validation. The million-file
miss still required a full pass of filesystem checks. Improving the
first search needs a separate, bounded approach to isolated decoding.
Measure process startup and bytes read before considering parallelism.
Do not turn an index hit into permission to bypass file checks.

## What changed

- The 4 MiB / 4096-entry full-field LRU stays intact. A sequential pass over
  100,000 distinct versions can evict every useful entry before the next pass
  reaches it. In the baseline, the second full metadata query in each round
  observed zero LRU hits. The cold path in the shipping viewer launches an
  isolated decoder per cache miss, with a bounded prefix up to 8 MiB.
- A search worker now learns a **negative filter** as it sees verified
  metadata. Each position stores the full 56-byte FileVersion and 64 bits
  covering presence of five fields and a union of byte trigrams of the
  folded projections. Missing required bits disprove a match. Collisions,
  saturation, short words and matches across fields fall back to exact matching.
  `gps:yes` and `icc:yes` require presence only. An unqualified term satisfied by the
  name is removed before using this filter.
- The worker still opens each metadata candidate, compares regular-file
  descriptor and path identities, and rechecks both even on rejection.
  A changed version falls through to the versioned cache or isolated
  decoder. Unreadable files remain unavailable. The index never supplies
  a positive or authorizes opening a displayed row. Existing open-time
  session, revision, scope and selected-version checks remain in force.
- A complete explicit-name candidate bitmap can be reused only if every
  previous folded `name:` constraint is implied by a new explicit constraint.
  The set includes unreadable paths, metadata misses and rows beyond 512.
  Backspacing, unknown prefixes and changing metadata never prune on their
  own. On ASCII paths a byte search can reject a required name substring
  early. Unicode, controls, lossy paths and precise basename semantics still
  pass through the normal matcher whenever a hit is possible.
- New edits or closure wake the debounce wait. A refresh invalidates
  any waiting reply even at the same revision. Partial name candidates
  never replace a complete bitmap. Individually verified metadata records
  survive a cancelled scan for reuse inside that same dialog. Filesystem
  calls already blocked in the kernel remain non-preemptible.
- The extra index is transient. The entry arrays have a **separate 64 MiB
  process-wide** admission limit, allocated in pages of 256. Dense 100k and
  1M scopes require 6,406,144 and 64,012,288 entry bytes respectively.
  Page directories, occupancy bits, allocator overhead, path storage, cache
  and name bitmaps are additional. Two 1M name bitmaps total 250,000 bytes.
  Budget denial or an unindexed position falls back to the original exact
  path. Above 1,048,576 positions name reuse is disabled and metadata
  indexing stops at that prefix. No persistent index or new file watcher.

## Filename miss

The [historical four CSVs](../picture-empty-field-20261230/) contain 1,536
observations. Query 3 was `name:nonmatch` over mixed synthetic path strings,
without opening files. For the 100k CPU 2 AB run, B P50/P95 was
25.075888/47.345575. The AA medians were 24.530113 and 25.659363. Those
numbers cannot characterize EXIF work.

For the paired rerun, `paired.py` reuses the historical candidate as A,
extracts the new scanner as B, and aborts on decoder entry. Each pair uses
the same paths, alternating AB/BA, with a fresh scope. The AA control
runs the old scanner twice. Exclude iterations 0–3 of 24, take the median
and nearest-rank P95 (19th of 20). Raw rows include warmups.

| Run | Paths | A P50/P95 | B P50/P95 | B faster / 20 |
|---|---:|---:|---:|---:|
| names-aa-2 | 100000 | 25.407/95.368 | 25.431/46.652 | 9 |
| names-aa-2 | 1000000 | 277.824/377.137 | 260.686/317.688 | 11 |
| names-aa-6 | 100000 | 35.396/38.398 | 35.589/36.818 | 10 |
| names-aa-6 | 1000000 | 229.362/237.588 | 230.962/276.603 | 4 |
| names-ab-2 | 100000 | 41.516/80.511 | 28.672/48.046 | 18 |
| names-ab-2 | 1000000 | 442.432/741.975 | 317.219/588.999 | 15 |
| names-ab-6 | 100000 | 34.737/64.915 | 26.639/56.203 | 19 |
| names-ab-6 | 1000000 | 356.314/381.953 | 257.396/278.474 | 20 |

Those arms share a host and input order. Compare them within each row.
The historic 25.075888 and the new numbers come from separate runs. This
rerun does not establish a sub-25 ms target across machines.

An independent release test-binary run (`release-scan.csv`) used sequential
blocks, before then after on CPU 2, reversed on CPU 6. Each block has
24 observations with the first four excluded. The CPU 2 tail rose in
both sizes. Treat tails as variable on this shared host.

| CPU | Paths | Before P50/P95 | After P50/P95 |
|---|---:|---:|---:|
| 2 | 100,000 | 30.567/40.127 | 23.849/50.008 |
| 2 | 1,000,000 | 259.321/432.379 | 191.749/563.300 |
| 6 | 100,000 | 29.711/44.668 | 18.804/22.409 |
| 6 | 1,000,000 | 314.570/385.905 | 198.311/234.784 |

## GTK 3.24.49 client with real JPEGs

[Harness](../../../scripts/benchmark-picture-search-gtk.py) and
[Rust bridge](../../../crates/jwm_apps/src/viewer/search/bench.rs).
Programmatic Gtk.SearchEntry `changed` to the first GdkFrameClock
`after-paint` with both the updated tree and status drawn in the same
frame. Includes the 80 ms debounce, worker, 1 ms poll, JSON pipe, model
construction and drawing. The harness checks the GDK backend, revision,
query, completeness, zero unavailable, exact count, row order, EXIF summaries
and visible first row. Each GTK JSONL file preserves all observations with
the matching worker trace joined by revision. Timing excludes fixture setup.
No physical keyboard, first partial result, display scanout or frame-time
claim. Headless Weston logged GDK keyboard-seat assertions on Wayland
because there was no input seat. All recorded draw and content gates passed.

The shipping Picture UI uses winit, Cairo/Pango and softbuffer. This
separate GTK client invokes the actual PhotoSearch worker and real
in-process JPEG/EXIF parser under `cfg(test)`. Production decoder process
startup and the native viewer's paint cost are outside these timings.
Each file is a distinct inode, 1×1 JPEG, one of two EXIF payloads, camera
Orchid every hundredth and Cedar otherwise, lens 35 mm. The files have just
been written. The OS cache was not flushed. Longer metadata, high match
rates, rotated corpora, network mounts and cold physical storage can behave
very differently.

For 100,000 files, each arm runs seven queries in table order, one full
warmup round and five retained rounds. X11 ran before then after, Wayland
after then before. Independent process and fixtures per arm. P95 is the
maximum of five. This is a small, unpaired sample on a shared host.
Earlier three-round setup runs overlapped compilation and were excluded.
The X11 path used authenticated Xwayland 24.1.6 on headless Weston 14.0.2
Pixman. Wayland used the compositor directly. Xvfb was unavailable locally.

| Backend | Query | Before P50/P95 | After P50/P95 |
|---|---|---:|---:|
| x11 | `name:nonmatch` | 100.728/152.008 | 98.537/134.960 |
| x11 | `name:nonmatcher` | 103.715/111.094 | 86.146/95.711 |
| x11 | `camera:orchid` | 3397.318/4157.802 | 524.749/568.472 |
| x11 | `camera:orchid lens:35` | 4275.367/4696.214 | 497.203/631.512 |
| x11 | `camera:absent` | 3588.989/4059.511 | 580.228/789.204 |
| x11 | `name:take camera:orchid` | 510.127/832.385 | 178.733/253.400 |
| x11 | `name:take-0000 camera:orchid` | 111.280/133.070 | 92.247/95.416 |
| wayland | `name:nonmatch` | 107.082/122.437 | 99.726/107.686 |
| wayland | `name:nonmatcher` | 107.370/125.827 | 88.007/90.394 |
| wayland | `camera:orchid` | 3610.500/3730.969 | 617.533/675.258 |
| wayland | `camera:orchid lens:35` | 3537.436/4157.291 | 636.134/688.977 |
| wayland | `camera:absent` | 3404.576/4006.762 | 502.282/571.399 |
| wayland | `name:take camera:orchid` | 465.779/507.756 | 177.471/213.618 |
| wayland | `name:take-0000 camera:orchid` | 118.019/135.551 | 95.852/121.012 |

There is one first EXIF measurement per arm in the warmup, before any
metadata was indexed. X11 took 3,213.178 before and 3,560.077 after.
Wayland took 3,058.428 before and 3,135.231 after. Both cold observations
were slower with the patch. One observation cannot establish a cold regression
or a speedup. Initial indexing and full filesystem validation remain expensive.

On the warm `camera:absent` runs, all 100,000 versions were checked and
all 100,000 were rejected by the filter. On `camera:orchid`, the filter
rejected 99,000 and 1,000 matching versions fit in the original LRU.
The lens refinement preserves those same 1,000 matches. For the last
query 100 name-qualified files remain, 90 rejected and 10 displayed.
The reported scanned count includes logically excluded positions.

### One million files

A single seven-query sequence with the patch on each backend, zero warmup.
There is no 1M GTK baseline, percentile estimate or speedup claim. The first
name query can interrupt the initial empty scan. The first camera query
builds the filter. The next query has 10,000 positives, beyond the LRU limit.
The miss still reopens and verifies a million files. Disk residency can
dominate these runs even on the same machine.

| Query | X11 | Wayland |
|---|---:|---:|
| `name:nonmatch` | 578.192 | 275.157 |
| `name:nonmatcher` | 86.442 | 91.345 |
| `camera:orchid` | 52,931.287 | 212,797.894 |
| `camera:orchid lens:35` | 5,615.815 | 6,036.006 |
| `camera:absent` | 4,456.134 | 4,704.326 |
| `name:take camera:orchid` | 1,015.459 | 1,311.440 |
| `name:take-0000 camera:orchid` | 119.969 | 124.278 |

## Native viewer correctness

[native-x11.jsonl](native-x11.jsonl) records the before and after release
binary runs with the production isolated decoder. Ten 360×220 EXIF JPEGs,
private Xwayland, xdotool Ctrl+F, `camera:orchid`, Enter. Title and RGB
at (width/2, height/2+25) identify photo-7.jpg, green. A separate run
atomically replaced both the previous negative photo-3 (Cedar-3 → Orchid2)
and positive photo-7 (Orchid → Cedar-7). Appending 2 then backspacing
kept exactly one match. Enter selected photo-3.jpg, blue. File hashes
matched the expected final fixture bytes. This check did not time the UI.

### Isolated decoder past the LRU limit

[native.py](native.py) exercised two shipping release builds over 4,224
distinct files containing the same 24×16 Cedar EXIF JPEG, on authenticated
Xwayland. The temp folder here was tmpfs. The clock runs from starting
xdotool typing until the corresponding final worker trace is seen via
10 ms polling. This includes input dispatch and debounce and excludes any
wait for painting. Typing may start work on intermediate revisions.
The two runs overlapped large GTK fixture work on the shared host.
One sequence per binary, [raw samples](native-4224.jsonl).

| Query | Before | After |
|---|---:|---:|
| `camera:absent` | 59,070.501 | 52,072.951 |
| append `x` | 85,201.588 | 471.396 |

The refined miss had 0 baseline LRU hits. The patch
rejected 4,224 verified negatives. Both results were complete with
zero matches and zero unavailable files. Avoid extrapolating either time to
larger libraries. Cold out-of-process decoding still dominates this example.

## Reproduction

Use a fresh directory for measurements. The paired script writes four CSV
files into its working directory. It expects Linux CPUs 2 and 6. The small
extract emits unused-item warnings because the UI is absent. The production
crate was checked with warnings denied.

```bash
repo=$(git rev-parse --show-toplevel)
bench="$repo/docs/benchmarks/picture-search-20261230"
out=$(mktemp -d)
export RUSTUP_TOOLCHAIN=1.92.0
(cd "$out" && python3 "$bench/paired.py")
python3 "$bench/verify.py"
manifest=crates/jwm_apps/Cargo.toml
cargo test --locked --release --manifest-path "$manifest" --lib viewer::search::
cargo build --locked --release --manifest-path "$manifest" --bin jwm-image-viewer
/usr/bin/python3 "$bench/native.py" "$repo/crates/jwm_apps/target/release/jwm-image-viewer"
```

For the GTK client, install the native app build prerequisites, PyGObject
with GTK 3 and Cairo, Weston with headless backend and kiosk shell, Xwayland,
xauth and xdpyinfo. The production check also uses Pillow and xdotool.
Allow roughly one inode and one filesystem block per photo in TMPDIR.
Use `--backend x11 --xwayland` for the measured configuration.
The additional Xvfb option (omit `--xwayland`) needs a Unix socket listener.

```bash
export JWM_PHOTO_SEARCH_TRACE=1 JWM_PHOTO_BENCH_MODE=after
for display in x11 wayland; do
  options=()
  if [[ "$display" == x11 ]]; then options+=(--xwayland); fi
  /usr/bin/python3 scripts/benchmark-picture-search-gtk.py \
    --backend "$display" "${options[@]}" --count 100000 --warmup 1 --samples 5 \
    --output "$out/after-$display-100000.jsonl" 2>"$out/after-$display-100000.stderr"
done
```

For the 1M checks use `--count 1000000 --warmup 0 --samples 1` with a new
output path. Join `JWM_PHOTO_SEARCH` stderr lines to the JSON by revision,
excluding the automatic revision 0. To repeat the release scan blocks use
`taskset -c 2 cargo test --locked --release --manifest-path "$manifest" --lib viewer::search::bench::ordinary_miss -- --exact --ignored --nocapture --test-threads=1`
and repeat on CPU 6.

For the reference arm use a separate a34ad6a checkout. Copy only
`crates/jwm_apps/src/viewer/search/bench.rs` into the same location and
insert `#[cfg(test)]` and `mod bench;` before `mod cache;` in its search.rs.
Build the release library tests with `--no-run` and pass the resulting test
executable to the new GTK client via `--test-binary`. Set
`JWM_PHOTO_BENCH_MODE=before` for the label. This variable only labels the
recording. It does not change search behavior. This run used prebuilt
release library test binaries with these SHA-256 values.

- Before `bc6aa2a0b055944c1e0250be59dffc33acdc9b44d89e094a5740f5b45a022c68`
- After `d7efeab55d097fd85640449a96cd1942b5eafc2d74c99ef8fcdb8e1188e82b3e`

The final source adds one ASCII-only regression test after those binaries
were built. The scanner and bridge are identical. GTK configuration changes
outside the measured paths affect the untested Xvfb launcher and default mode label
only. Some runs overlapped other builds or checks in this VM. No CPU isolation
or storage reset was applied to the GTK timings.

Local validation passed 13 search tests, both benchmark entry points when
explicitly invoked, Rust 1.92.0 and stable formatting, and stable Clippy
with `--all-targets -- -D warnings`. The release library suite had 320 passes,
14 ignored and one failure. The same test on the baseline failed at
`host.rs:1018` in `refuses_renamed_wayland_socket_after_display_capture`
because the sandbox denied UnixListener::bind with EPERM. The GTK tests
use a private connected socket pair and authenticated loopback Xwayland.
No existing test was disabled or weakened.

[Picture search CI on f1243382](https://github.com/beamiter/jwm/actions/runs/52709277328/job/163127223068)
passed 13 search tests and the private X11 native acceptance. The four-file
search case confirmed combined metadata, opening the expected pixels,
latest-only results, cancellation preserving the displayed pixels, empty
field recovery, and refusing a replacement. The job identifies GTK as
the AT-SPI positive control. It is separate from the GTK timings above.
[CI evidence archive](https://github.com/beamiter/jwm/actions/runs/52709277328/artifacts/18223607618).

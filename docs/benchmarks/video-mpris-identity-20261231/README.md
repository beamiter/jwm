# Video: immutable per-source MPRIS identity

Baseline 3de2847b56ef16e8106476e4b4cc492f07051df8. The engine's
Source owns an immutable generation, media path/URI and display-path
policy; replacing the Source creates a fresh empty OnceLock. Cache only
the three immutable public identity strings (track object path, GIO URI,
and display title). Snapshot still clones the exact strings and queries
live position, duration, play state, capabilities, rate and volume.
D-Bus live property reads and seek confirmation are unchanged. A
verified descriptor-only source still has an empty public URI; remote
URI strings are not reinterpreted. No new dependencies or cache shared
between windows or generations.

## Local measurement scope

Verified official Rust 1.92 rustc, std and rustfmt components. The pilot
extracts the exact Source methods before/after and the actual FileVersion
and stamp implementations. It substitutes a minimal ABI wrapper around
the installed real libgio, libgobject and libglib for the GTK Rust GIO
binding: g_file_new_for_path, g_file_get_uri, g_object_unref and g_free.
It is not a GTK build, D-Bus service, Gst pipeline or end-to-end measure.

In a private scratch directory, save the baseline file lib.rs as base.rs
and candidate lib.rs as new.rs, and current content-core/lib.rs and
video/resume.rs as content-core.rs and resume-source.rs. Run:

```sh
python3 extract.py --before base.rs --after new.rs --content-core content-core.rs --resume resume-source.rs
rustc --edition=2024 --test ffi_bench.rs -o ffi_test
./ffi_test
rustc --edition=2024 -O ffi_bench.rs -o ffi_bench
taskset -c 4 ./ffi_bench > cpu4.csv
taskset -c 5 ./ffi_bench > cpu5.csv
taskset -c 4 ./ffi_bench --cold > cold4.csv
taskset -c 5 ./ffi_bench --cold > cold5.csv
```

Actual GIO URI library is Debian libgio-2.0.so.0. Independent source
identity test (the exact new production test function in this extraction)
passes. Independent generated controls compare 8,192 local/verified
sources, including non-UTF8 path bytes, and 16,384 cached observations
against exact baseline URI/title/ID; verified source URI remains empty.
Six benchmark cases additionally cover same path new ID, local ASCII,
Unicode, non-UTF8, deep path, remote and verified. Every measured
warm case validates unchanged exact outputs and call count. Actual
remote cases are strings only, never network access.

Each warm case has 24 AB/BA/AA pairs per CPU, means of 6,000 metadata
observations per arm with the same source after initial observation.
Cold controls use 128 separately constructed sources (construction
outside timing), first identity request only. Raw 576 pairs include
192 AA controls. The hot and cold trials are separate. Times are
nanoseconds per identity preparation; not whole UI timing or P95.

| Case | CPU 4 warm old → new ns | CPU 5 warm old → new ns |
|---|---:|---:|
| ASCII | 938.5 → 77.0 | 961.5 → 56.5 |
| Unicode | 1108 → 82 | 871.5 → 57 |
| Non-UTF8 | 1099.5 → 80 | 851 → 58 |
| Deep local path | 11865 → 147 | 9904.5 → 135.5 |
| Remote string | 162 → 63 | 229.5 → 65.5 |
| Verified blank URI | 190.5 → 45 | 230 → 44.5 |

190/192 warm A/B paired observations are faster. Original warm local
source URI observations call GIO once per observation; candidate zero
after the first. This removes repeated conversion/object allocation, but
still returns owned Snapshot strings. The absolute time savings are small
on ordinary paths (roughly one microsecond per metadata observation).

Cold first observation is intentionally not sold as a speedup: warming
the cache clones and retains three strings per observed source. ASCII
median 615.5→706 ns and 645→723 ns; deep 7117.5→10368.5 ns and
7061.5→9971.5 ns; remote 131.5→195 ns and 126→190 ns. The one-time
overhead is amortized by continued property reads/publication; the cache
is discarded when the source is replaced. No process RSS or memory peak
claim. No user-perceived multiplier.

## Native acceptance

The existing real private X11 GTK MPRIS test now repeats Metadata
property reads while paused, after restart and after focus changes,
requiring exact object path, URI and title of the correct live source
and retaining all existing seek, EOS, volume, playback and queue
assertions. The new Rust source-level exact URI/privacy test is included
in normal library tests. Locally the exact extracted test and GIO pilot
passed, rustfmt and Python syntax passed; Gtk4/GStreamer development
libraries and private X server are unavailable in this environment.
The actual product compile/Clippy and real GTK/MPRIS gate are pending
CI, not inferred from the ABI pilot.

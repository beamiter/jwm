# Optional watched filename search

This Linux build option is experimental and off by default. It changes only
the in-process filename search for an explicitly opened subdirectory search
panel. Open, reveal, and preview still validate the current root, parent and
file. It is not a file-content index and does not install or change a desktop
association.

Build the optional backend from the repository:

```sh
cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml \
  --bin jwm-files --features watched-name-search
JWM_FILES_WATCHED_SEARCH=1 crates/jwm_files/target/release/jwm-files /path/to/search-root
```

Launch a new process without `JWM_FILES_WATCHED_SEARCH=1` to use the existing
staged SQL search. A normal build without the feature always uses the staged
backend. No configuration file is changed.

The catalogue watches the explicitly selected scope and observes identities
for the bounded result page before presenting it. There are at most two live
or building catalogues per process; each has a 32 MiB bound on the requested
retained name and backing-vector capacities, not on the whole process or its
watch queues. Nested mounts, unsupported observations, covered resource limits
and a changed name snapshot cause a conservative staged fallback. Stale pages
never become new results for a path that happens to have the same spelling.

## Isolated performance evidence

The [pristine-master comparison](https://github.com/beamiter/jwm/actions/runs/47590894825)
built two independent release binaries and ran them in isolated X11 GTK
sessions. The reference was master `c1aeb1b74cba4f9b84894e24c80e3f8512faf747`; the opt-in
validation build was `7ff1705aa22e52544bb56c6266722b3492d359f3`. The
validation build included route logging not shipped with this backend.

Each size used 32 matched pairs, alternating run order and first target. Both
arms opened a second same-name document through the same panel. All 256
observations verified the visible parent paths, the exact opened file and
content SHA-256, and the GTK frame-clock after-paint receipt. Times are from
the search shortcut to document display (milliseconds):

| Corpus / search | Pristine master P50 / P95 | Opt-in P50 / P95 |
| --- | ---: | ---: |
| 10k / first | 510.5 / 518.3 | 425.5 / 451.8 |
| 10k / repeated | 412.3 / 415.6 | 412.2 / 418.1 |
| 100k / first | 1155.2 / 1235.3 | 555.6 / 612.9 |
| 100k / repeated | 406.8 / 435.9 | 407.2 / 436.9 |

The opt-in backend was faster in 32 of 32 first searches at each size;
repeated searches were roughly unchanged. Compare arms within one row,
because each size used a separate host. These runs do not measure Wayland
latency, idle CPU or memory, or performance against other file managers.
The [earlier same-binary experiment](benchmarks/files-search/2026-12-06/ci-47586443114/README.md)
is a separate result.

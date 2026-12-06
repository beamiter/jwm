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

The [earlier X11 benchmark](benchmarks/files-search/2026-12-06/ci-47586443114/README.md)
used a separate validation build to test the same design. It is not a
measurement of this build, of physical hardware, or of other file managers.

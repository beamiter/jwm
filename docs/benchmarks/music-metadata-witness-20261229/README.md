# Music metadata witness comparison (2026-12-29)

Baseline: `9949aec17c2dbb9fc98b3562765b24c2c31fc594`. Candidate: the
same scan and database schema with direct equality of the seven fields
already serialized by `identity` for *metadata-to-metadata* comparisons.
The path, descriptor, root and post-probe observations stay in the same
order; the persisted identity, FTS, queue and cancellation checks are
unchanged. Comparisons against stored text still use serialized identity.

Local Linux x86_64, official SHA-256-verified Rust/Cargo 1.101.0, locked
rusqlite 0.43.0 with bundled SQLite, release test binaries:
- baseline SHA256 `7cbf06032ff91d22e2e3246397e6cfb51a015cf2f44e9258632f44652d88551b`
- candidate SHA256 `5959c7cc78542ec2fc73f5ccc9720222c974d114724e3a6653ac6479cb2c0d2b`

The standalone allocator-counting microbenchmark (`micro.rs`, copied
exact comparison and encoding functions) compares one cached metadata
witness against the other, including the old observed string already
constructed outside the hot loop. 100,000 comparisons per arm, ABBA on
CPU 5. See `micro.tsv`. Old 40.34–41.87 ms vs new 0.287–0.337 ms;
allocation/reallocation calls per comparison 4 → 0, requested bytes
120 → 0 on this fixture. Requested bytes are not live or peak RSS.
No file syscall, SQLite or GUI time is included in this microbenchmark.

The actual `Library::scan_with_probe` benchmark uses real files and real
SQLite transactions; a deterministic synthetic metadata extractor seeds
the starting catalog, not a real audio/ffprobe workload. The measured
unchanged scan must never invoke the probe; all tracks count as unchanged.
Each scan checks the exact ordered 200-row search, unchanged queue ID,
and the run ends with the FTS integrity check. Both binaries execute the
same benchmark source. Each session makes a fresh DB, one initial scan,
then eight measured scans; discard the first two, report remaining six.
The JSON rows are [CPU, session, variant, sample, track count, elapsed ns].
Each experiment runs two private pinned CPU ABBA or BAAB sequences
(12 retained values per arm per CPU; nearest-rank P95).

| Fixture / order | CPU | baseline P50/P95 ms | candidate P50/P95 ms |
|---|---:|---:|---:|
| 10k ABBA | 2 | 105.515 / 226.706 | 80.009 / 99.155 |
| 10k ABBA | 6 | 86.622 / 108.778 | 116.115 / 260.393 |
| 10k BAAB | 2 | 94.049 / 123.792 | 85.989 / 114.023 |
| 10k BAAB | 6 | 96.997 / 155.612 | 79.786 / 126.699 |
| 50k ABBA | 2 | 518.619 / 667.865 | 497.181 / 730.953 |
| 50k ABBA | 6 | 463.659 / 758.037 | 516.453 / 660.432 |

End-to-end scan timings are mixed and noisy. This change removes redundant
formatting allocations but does not establish a stable complete scan P50
or P95 speedup, let alone a GUI or physical-device improvement. No
assertion was relaxed. Local locked release library tests: 37 pass,
15 ignored (explicit benchmark tests); strict no-default-feature
all-target Clippy and rustfmt pass. GTK/native acceptance not measured.

## Reproduce

Use two isolated copies of the exact base and candidate source trees. Copy
only the ignored `benchmark_scan_metadata_witnesses` test (from the candidate
lib.rs) into the baseline test module, without changing baseline production
code. Build each with `cargo test --locked --release --no-default-features
--lib --no-run` from crates/jwm_music. Create a dedicated temp directory
`$JWM_MUSIC_SCAN_FIXTURE/music` with 10,000 or 50,000 files named
`track-00000.wav` onward, each containing the bytes `fixture`. Do not use a
personal library. Set `JWM_MUSIC_SCAN_FIXTURE` to that temp directory.
Run the resulting test executables alternately, e.g.
`taskset -c 2 <test-binary> --exact tests::benchmark_scan_metadata_witnesses
--ignored --nocapture`; retain every SCAN_WITNESS line (the first is on the
test harness prefix). The test removes its private DB after checking it.
The microbenchmark uses `/tmp/music-scan-fixture/music/track-00000.wav`;
compile `rustc -O --edition 2024 micro.rs -o /tmp/witness-micro` and run in
the dedicated fixture. Its known fixed path is a synthetic fixture only.

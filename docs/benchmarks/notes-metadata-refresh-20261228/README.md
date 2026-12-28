# Notes metadata-only refresh — production reconciliation (2026-12-28)

Baseline source: f1a0a0f5ae0a1d4b0f7051711b52ca545b29c4b5. The original FTS5 external-content update trigger deletes/reinserts indexed text even for unchanged normalized content. Replace only the exact prior owned trigger, inside the existing reconciliation transaction. Index writes remain mandatory when rowid or normalized text changes. Original text/title/stamp/modified ordering, rereads, opened-file identity validation, transaction and cancellation checks are unchanged. Other trigger definitions are left alone. Fresh and existing recognized caches remain schema version 1; no source files are rewritten by the index.

The measured operation is production indexed reconciliation plus literal query and exact result validation, not a SQL-only microbenchmark or GUI latency. Each fixture owns 512 or 2,048 distinct notes with repeated mixed-script text (~1 KiB), one needle per 32 notes. Both arms open the same source tree and separate private real databases with legacy or optimized triggers. Every timed arm rereads all notes after a timestamp-only update, emits all 16/64 correct matches and compares exact result order/path/title/FileVersion with its paired arm. Source bytes do not change. A/A uses two legacy caches, with reconciliation outside the timed intervals to align their source revisions. FTS external-content integrity checks cover all three caches at the end. No source identity checks skipped.

Rust 1.92 locked optimized test binary SHA256 `f6377d5c99ca0e22a05b322f856c3601ccaf755e0c034158261852295807e645`; CPU 0 on AMD EPYC 9V74, SQLite bundled by rusqlite 0.43.0, private signed Debian dependencies. Two runs, one alongside Clippy and one after compiler completion. Each size/run: 14 alternating AB/BA pairs and 6 AA/AA pairs; first two reps excluded per group. Raw 80 pairs retained. P50 median, P95 nearest rank. Host tail is noisy (see A/A and the slower 2,048-note candidate arm); these are metadata-only all-files refreshes, not ordinary unchanged scans or mixed body edit workload.

| Run | Kind | Notes | n | Baseline/A P50 / P95 ms | Candidate/B P50 / P95 ms | Second faster |
|---|---|---:|---:|---:|---:|---:|
| compiler-overlap | AB | 512 | 12 | 105.028 / 172.178 | 19.113 / 20.530 | 12 |
| compiler-overlap | AB | 2048 | 12 | 498.504 / 1254.828 | 89.765 / 235.859 | 12 |
| compiler-overlap | AA | 512 | 4 | 94.671 / 122.455 | 139.052 / 237.866 | 0 |
| compiler-overlap | AA | 2048 | 4 | 781.013 / 1270.393 | 500.365 / 1180.496 | 2 |
| after-build | AB | 512 | 12 | 92.063 / 129.149 | 19.730 / 46.663 | 12 |
| after-build | AB | 2048 | 12 | 464.902 / 1574.069 | 71.731 / 654.544 | 11 |
| after-build | AA | 512 | 4 | 108.299 / 216.410 | 89.774 / 115.735 | 2 |
| after-build | AA | 2048 | 4 | 375.603 / 437.727 | 482.869 / 671.463 | 0 |

## Acceptance

* Locked optimized Notes tests 85 passed, eight ignored (including explicit benchmark). Real cache migration, rollback and unchanged/unknown trigger preservation; metadata-only and case-only edits preserve source bytes, order, identity and FTS results; genuine changed text, deletion, insertion and SQL rowid change preserve external-content integrity. A metadata update of the migrated trigger changes exactly one row in SQLite, without shadow-table writes.
* Strict all-target Clippy, rustfmt, 53 Python fixture/receipt tests and YAML/Bash validation passed.
* The new native paired X11 workflow uses the same existing 2,048 long-note fixture and exact visible order/2047-match/clipboard/editor/replacement gates. Each cycle changes only 128 bulk-note timestamps, preserving identities, full bytes and order, and pastes the full query with actual focused keyboard input; the final reconciled trace must show 128 rereads and 1920 reuses. ABBA six samples/arm, exact pinned baseline/candidate. Native results pending at publication. No physical-device claim.

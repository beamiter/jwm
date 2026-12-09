# Bounded metadata hydration for large Files listings

Status: **diagnostic only**. The shipping version remains serial at the reference revision. The product candidate [#550](https://github.com/beamiter/jwm/pull/550) is separate from this report; do not infer release or installation from this experiment.

The first 64 verified rows are unchanged. The candidate can admit one auxiliary worker per process only for the remaining names in a large local directory: at least 32,768 entries, known directory-entry types, and at least four schedulable CPUs. A contending scan or unsupported listing stays serial. The experiment retains descriptor-relative no-follow metadata, sorted output, verified entry identities and the final directory-route check.

## Frozen native GTK experiment

[Paired run and original evidence](https://github.com/beamiter/jwm/actions/runs/47691991234), job `146216345348`. Reference `6b496c3f324721f089ecd3a22c72ae6f7d317ed1`; candidate `38e91e014ae7292227ad23f089a126f5326dfa2f`. The receipt archive is `16005009108` with SHA-256 `2aa7416427f35faecc0536c27878a5c4f664926f2dee713ac0d66103c89a542d`.

One warm fixture of 100,000 rows per backend, fresh release client processes, 30 interleaved pairs each on private Xvfb/X11 and Sway/Wayland. First-correct means the expected row actually received a GTK client paint; it may be provisional and is not an input-readiness metric. Committed paint means the full model received its GTK client-paint receipt. CPU is process user plus system time through that receipt (100 ticks/s); it excludes the compositor. Memory is peak process RSS.

| Metric | X11 serial → bounded | Wayland serial → bounded |
| --- | ---: | ---: |
| First-correct paint P95 | 170.28 → 173.88 ms | 119.71 → 120.21 ms |
| Committed paint P95 | 402.62 → 328.17 ms | 310.81 → 242.08 ms |
| Committed paint paired median change | −66.14 ms | −67.80 ms |
| Faster committed paints | 30/30 pairs | 30/30 pairs |
| CPU through commit, paired median change | +20 ms | +10 ms |
| Peak RSS through commit, paired median change | +0.75 MiB | +0.54 MiB |

Each pair preserved the correct first and final native rows and complete entry count. The archive includes per-process receipts, raw child logs, source blobs and binary hashes. The helper-active trace occurred in the bounded arm, not the serial arm. These are same-backend comparisons, not an X11 versus Wayland ranking.

This does not demonstrate faster first paint, cold-cache throughput, physical display scanout, integrated package performance, or behavior on slower/mounted storage. A separate unbounded-by-process prototype is not the release candidate. Do not combine its timing numbers with this run.

# Notes search: mixed bodies after an ASCII header

Baseline `a49ee12f90847b82f62575f9efac1637e7097d60`.
The existing guarded ASCII matching path samples the first 256 bytes to
detect mixed-script notes, so a long ASCII heading or front matter can
hide the mixed body from this optimization. Widen only the admission
sample to the first 1,024 bytes (the existing minimum note length).
Keep the 256-byte positive proof, exact special mappings, dense-run fallback,
and full Unicode fallback. Admission is not a match: all eligible bytes
are still searched. Pure ASCII, non-ASCII queries, uppercase queries and
earlier mixed-prefix behavior retain the original matching semantics.
No FTS, ranking, stamp, cancellation, index, or editor changes.

## Matching only

Rust 1.92.0, opt-level 3, CPU 2 on the same cloud host. 7 fixture shapes
× 8 needles × 10 alternating AB pairs, 10 AA pairs (first two warm).
48 strings per arm. Each arm compares every returned bool with the
whole-string Unicode lowercase oracle. 560 AB and 560 AA pairs, 448
measured each. The host was shared and dependency downloads were active;
the A/A controls and all outliers are retained. P95 is nearest-rank
(maximum of eight measured samples). These are matcher-only timings,
not full query, database, file verification, or native UI latency.

| Fixture/query | Baseline P50/P95 ms | Candidate P50/P95 ms | Faster pairs |
|---|---:|---:|---:|
| ASCII header, mixed body, early case variant, needle | 21.305/36.098 | 0.200/0.297 | 8/8 |
| ASCII header, mixed body, late case variant, needle | 20.986/23.693 | 0.508/0.672 | 8/8 |
| ASCII header, mixed body, missing | 19.721/22.937 | 0.657/0.899 | 8/8 |
| ASCII header, late Kelvin+dotted I, ki | 21.631/31.454 | 1.116/3.985 | 8/8 |
| ASCII header, late Kelvin+dotted I, k | 21.630/29.350 | 1.443/2.132 | 8/8 |
| Pure ASCII, early fixture, missing | 0.257/0.377 | 0.314/0.474 | 3/8 |
| Pure ASCII, late fixture, missing | 0.237/0.309 | 0.244/0.530 | 4/8 |
| ASCII header, dense mapping run, ki | 20.355/26.357 | 19.195/23.448 | 5/8 |

The A/A early mixed needle P50 17.288→17.464 ms, late mixed needle
17.814→18.796 ms, late special ki 18.955→19.416 ms. Pure ASCII misses
are not a demonstrated improvement (early A/A 0.240→0.253 ms, late
0.246→0.276 ms); raw tails are noisy. An alternative full-body ASCII
admission scan was discarded due to extra work on pure ASCII misses.
No 100× whole-application claim.

Reproduce using exact production function extraction (name-only substitution):

```python
from pathlib import Path
import subprocess
def extract(s, name):
    start = s.index("fn contains_folded_literal")
    end = s.index("\nfn matches_query", start)
    return s[start:end].replace("fn contains_folded_literal", "fn " + name)
before = subprocess.check_output(["git", "show", "a49ee12f90847b82f62575f9efac1637e7097d60:crates/jwm_apps/src/notes_search.rs"], text=True)
after = Path("crates/jwm_apps/src/notes_search.rs").read_text()
probe = Path("docs/benchmarks/notes-ascii-header-20261229/probe.rs").read_text()
Path("/tmp/notes-ascii-header.rs").write_text(extract(before, "baseline") + extract(after, "candidate") + probe)
```

`rustc --edition 2024 -C opt-level=3 /tmp/notes-ascii-header.rs -o /tmp/notes-ascii-header`;
`taskset -c 2 /tmp/notes-ascii-header`; repeat with `--aa`.
The private X11 ABBA workflow applies the existing exact 2,048-note
fixture with an ASCII prefix and late Kİ/reversed decoy. It validates
that all 2,048 notes exercise the former 256-byte miss and the new
1-KiB admission, while preserving exact 2,047 matches, ordering, editor
bytes and same-name replacement refusal. Native measurement is pending.

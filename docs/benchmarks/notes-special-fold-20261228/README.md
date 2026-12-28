# Notes ASCII search across Kelvin sign and dotted capital I

Baseline `77c0f93230e9f04c67e61013a1b3de4ac195f496`.
The existing long mixed-prefix ASCII fast path already handles needles
that cannot be affected by non-ASCII lowercase mappings. For the remaining
ASCII-only lowercase needles, project exactly Kelvin sign → k and dotted
capital I → i followed by combining dot, then ASCII-lower the projected
string. All other non-ASCII characters remain separators for an ASCII
needle. Keep the original Unicode fallback for non-ASCII or uppercase
needles and all previously excluded shapes. Existing exhaustive scalar-map
guard checks that only these two non-ASCII mappings introduce ASCII.
No FTS schema, candidate ordering, file identity, cancellation, or editor
behavior changes.

The two independent char search iterators preserve original character
boundaries and their merge preserves order (including adjacent and repeated
special characters). A one-pass generic character scanner was also tried;
the two char iterators proved faster in the sparse-special matching case. A concentrated run of more than 512 mappings within a 4 KiB interval falls back to the standard Unicode implementation before projecting the full run. This avoids the earlier unguarded regression on repeated special characters.

## Matching stage, not full search

Rust 1.92.0, opt-level 3, pinned CPU 1 (shared cloud host).
128 strings/arm; all 56 case/needle groups, 14 alternating AB and 14 AA
pairs per group, first two warmups excluded, 672 measured AB and AA
pairs each. Every returned bool (including warmup) checked against the
unchanged baseline. Other build and adversarial-control work ran on the same machine, so
retain A/A noise and raw tails. P95 nearest-rank over 12 pairs.

| Fixture/needle | Before P50/P95 (ms) | After P50/P95 (ms) | Faster pairs |
|---|---:|---:|---:|
| Mixed dense specials, ki | 46.187/101.180 | 13.672/42.727 | 12/12 |
| Mixed dense specials, i k | 40.583/41.542 | 12.812/14.410 | 12/12 |
| Sparse late specials, english | 37.493/38.890 | 1.489/1.575 | 12/12 |
| Sparse late specials, k | 46.222/78.664 | 1.765/4.472 | 12/12 |
| Sparse late specials, i | 67.883/131.668 | 1.840/14.758 | 12/12 |
| Sparse late specials, ki | 35.098/40.701 | 1.508/1.653 | 12/12 |
| Sparse late specials, i k | 36.264/42.179 | 1.689/1.938 | 12/12 |

Sparse late ki A/A P50 36.382→36.885 ms and P95 57.807→61.018 ms;
dense ki A/A P50 86.347→87.936 ms and P95 108.370→156.811 ms.
Baseline tails are noisy. Other needle cases have mixed noise; no uniform
speedup claim. See raw-ab.csv/raw-aa.csv for controls. This measures matching
only, not file verification, SQLite, or native display.

The new private X11 ABBA fixture keeps the prior 2,048-note warm search,
exact 2,047 matches, editor bytes and replacement-refusal gates. Each positive
contains a late adjacent Kİ, and the high-ranked decoy has reversed İK.
The two-letter query is non-FTS; the fixture requires both mappings and
checks the exact match count. Native latency is pending.

Reproduce in a clean checkout by extracting the two exact functions,
renaming their definitions only:

```python
from pathlib import Path
import subprocess
def extract(s, name):
    start = s.index("fn contains_folded_literal")
    end = s.index("\nfn matches_query", start)
    return s[start:end].replace("fn contains_folded_literal", "fn " + name)
before = subprocess.check_output(["git", "show", "77c0f93230e9f04c67e61013a1b3de4ac195f496:crates/jwm_apps/src/notes_search.rs"], text=True)
after = Path("crates/jwm_apps/src/notes_search.rs").read_text()
probe = Path("docs/benchmarks/notes-special-fold-20261228/probe.rs").read_text()
Path("/tmp/notes-special-fold.rs").write_text(extract(before, "baseline") + extract(after, "candidate") + probe)
```

`rustc --edition 2024 -C opt-level=3 /tmp/notes-special-fold.rs -o /tmp/notes-special-fold`;
`taskset -c 1 /tmp/notes-special-fold` and `taskset -c 1 /tmp/notes-special-fold --aa`.

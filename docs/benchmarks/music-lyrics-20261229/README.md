# Music local LRC parser, 2026-12-29

The [original parser](https://github.com/beamiter/jwm/blob/ea2c175176c3d9bd5fe7ccc1e541cc0b55a1723e/crates/jwm_music/src/lyrics.rs) allocates a `Vec` for each line's time tags, a separate `Vec` for every timestamp split, and a temporary filtered string before the timed cue's `Arc<str>`. The candidate uses the existing 64-tag line bound for a fixed buffer, avoids double allocation for clean timed text, and decodes a checked two-digit minute/second ASCII timestamp directly; unusual forms retain the general allocation-free split parser. All existing byte, line, expanded text, cue and simultaneous lyric limits stay unchanged. Signed/variable-length timestamps, UTF-16 BOMs, offsets, stable source order, control-character filtering, blank/simultaneous cues, file identity and no-follow validation are preserved.

Run with Rust 1.92 from a checkout containing the pinned base:

```sh
taskset -c 8 python3 docs/benchmarks/music-lyrics-20261229/measure.py > timing.csv
taskset -c 8 python3 docs/benchmarks/music-lyrics-20261229/measure.py --count-allocations > allocations.csv
```

Choose an available CPU. The tool extracts the two parsers into one release `rustc -O` executable; the timing build has **no counting allocator**. Each pair alternates order, both test arms parse the identical synthetic fixture 12 times, including allocation/deallocation, and separately checks the entire returned Timed/Plain result or error. It checks 100,000 combinations of two-digit minutes/seconds and ten valid/invalid suffixes, plus explicit malformed and mixed input controls before timing. [Two timing runs](pairs-1.csv) ([second](pairs-2.csv)) each have 24 AB and 24 AA pairs per seven fixtures, first four pairs per group excluded from summary. Shared-host noise is visible. [Separate allocation run](allocations.csv) uses a counting system allocator; its timings are **not used** for speed claims. Count alloc/realloc requests and cumulative requested bytes per parse, not live/peak RSS. No user lyrics, media, GUI, file opening, or actual audio device in the timing experiment.

| Synthetic input | P50 old / new ms | P95 old / new ms | New faster | Alloc requests old / new | Cumulative requested bytes old / new |
|---|---:|---:|---:|---:|---:|
| 4096 single ASCII cues | 1.483 / 0.706 | 2.578 / 1.118 | 40/40 | 24600 / 4120 | 1404736 / 782144 |
| 4096 single Unicode cues | 1.762 / 0.897 | 4.000 / 1.481 | 40/40 | 24600 / 4120 | 1482560 / 859968 |
| 8192 cues (128×64 tags) | 1.108 / 0.529 | 3.554 / 0.797 | 40/40 | 9370 / 154 | 1740864 / 1082432 |
| long Unicode | 0.778 / 0.414 | 1.102 / 0.706 | 40/40 | 6932 / 788 | 992064 / 531264 |
| mixed controls | 0.839 / 0.521 | 1.194 / 0.795 | 35/40 | 12312 / 6168 | 1017664 / 689984 |
| plain | 0.380 / 0.233 | 0.680 / 0.281 | 39/40 | 9013 / 3013 | 490511 / 382511 |
| simultaneous | 0.404 / 0.306 | 0.553 / 0.428 | 34/40 | 7953 / 3857 | 477888 / 355008 |

40 paired medians, nearest-rank P95. For the dense 8192-cue case AA P50 was 1.170 / 1.036 ms and P95 2.251 / 2.037 ms. AB median improves about 2.09× (0.579 ms absolute), allocation request count falls about 60.8×. This is the parser stage only, not library search, playback latency or application performance. Actual worker tests cover atomic dense sidecar replacement (8192 admitted, 8193 refused, 8192 recovery), full ordered cues and unchanged source bytes; existing native GTK lyrics fixture now covers dense sidecar refresh, paused source/position, current and next labels, refusal and recovery. Native display execution is a distinct CI gate, not asserted by these numbers.

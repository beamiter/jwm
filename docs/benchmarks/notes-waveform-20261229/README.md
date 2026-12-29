# Notes: bounded PCM waveform reduction

The original reducer at [489b884](https://github.com/beamiter/jwm/commit/489b8846f40d0733bbca5a77bcac95d6c54d95eb) assigns each sample to `floor(index * count / samples)` and stores a floating-point peak. At 4,096 or more samples, the new reducer visits the same bins using their exact inverse boundaries and finds the integer absolute maximum before converting once per bin. The quotient/remainder boundary formula does not multiply the full sample count by the bin index. Short inputs use the unchanged reducer. Signed PCM (including -32768), a trailing incomplete byte, the 96-bin order, source-version and cancellation checks, FFmpeg protocol restrictions and the first-30-seconds limit are unchanged.

Run from a checkout containing the baseline commit with Rust 1.92:

```sh
taskset -c 8 python3 docs/benchmarks/notes-waveform-20261229/measure.py > result.csv
```

Use an available CPU number. The script extracts both actual reducers into a single `rustc -O` binary. Preflight compares output for all byte lengths through 8,500, every 4,093 bytes thereafter and the last eleven lengths up to 480,001. For each deterministic PCM prefix, the two 24-pair AB/AA runs alternate execution order; the first four pairs in each group are warmup. Each timed arm includes allocation and reduction, excludes FFmpeg, file I/O and UI, and normalizes elapsed time by repeated calls. Each timed arm's output is checked again against the baseline. The [first run](pairs-1.csv) was collected while an independent build was finishing; the [second run](pairs-2.csv) after it finished, on the same CPU affinity. Shared-host scheduling noise is substantial.

Combined measured AB seconds converted to **microseconds per reduction** (40 pairs per row, P95 nearest rank):

| PCM bytes | Old P50 / P95 | New P50 / P95 | New faster |
|---:|---:|---:|---:|
| 8,190 (unchanged path) | 16.465 / 28.449 | 16.083 / 37.102 | 22/40 |
| 8,192 | 15.716 / 23.383 | 1.309 / 1.574 | 40/40 |
| 8,194 | 15.799 / 34.450 | 1.304 / 10.033 | 40/40 |
| 16,000 | 32.356 / 55.632 | 1.221 / 1.616 | 40/40 |
| 16,002 | 30.668 / 80.115 | 1.237 / 3.258 | 40/40 |
| 480,000 (30 seconds at 8 kHz) | 1310.262 / 1864.553 | 17.907 / 73.861 | 40/40 |
| 480,001 (incomplete trailing word) | 1367.782 / 4518.578 | 20.415 / 135.427 | 40/40 |

The 480,000-byte AA P50/P95 was 1478.225/2106.427 vs 1450.668/2311.940 µs. The corresponding AB medians differ by about 73.2× (1.29 ms absolute); the tail ratio is about 25.2×. The below-threshold row is unchanged code and has no supported speedup. This is a reducer-stage result, not an audio decode, playback, file access or application latency measurement. No performance claim about physical input, sound output or native GUI is made.

`long_waveform_bins_match_per_sample_reference` validates edge lengths, odd bytes, and full-scale impulse ownership at both boundaries of all 96 bins on three nontrivial lengths. The existing real FFmpeg media test also includes a nonzero 31-second WAV with independent expected values for each bin; full-scale PCM in the last second must not enter the bounded preview. It checks decoded peaks, total duration, preview duration and unchanged source bytes. These are production decoder and reducer checks, not physical audio or display validation.

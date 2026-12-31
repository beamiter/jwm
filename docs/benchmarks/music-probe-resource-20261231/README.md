# Music: memory cost of bounded parallel metadata extraction

The production change in a3896860fe8098ff3ce16cec42a07525d19c1d3f
runs at most two pinned-file ffprobe children on hosts with at least
four available CPUs. This follow-up measures the cost rather than
assuming the speedup is free. It changes no production code.

## Reproduction and scope

Baseline d4c90b9ee4e046dbef155b5a080149b7b62f3905; candidate
bbcef3f6514512b27eb24b779d15d1a62371a5f0 (same production Music
source as a3896860). Both release CLIs were built using official Rust
1.92.0 (component hashes verified), the same locked dependency
identities, and `--locked --release --no-default-features --bin
jwm-music-library`. Original Music lock SHA256
`ff174397b3d4e0a7b0f09b331233bcdd1644eec968d58df056ed56ca7e7ded1e`.
The binaries' digests are in binaries.sha256. FFmpeg/ffprobe
7.1.6-0+deb13u1, actual executable SHA256 respectively
51ed6e2755d9e0a99607670e0783784be02bde417c933e7fc41ec5693b450983 and
026397cbb06826b42acfaf121526b77b4b08645ef4dd394a43ac0d0b8233f5b1.

Run on a private Linux host with CPUs 2,3,6,7,8 available, real ffmpeg and
ffprobe in PATH, SQLite, Python and taskset:

```sh
python3 resource_pair.py --base /path/to/base --candidate /path/to/candidate --output memory-raw.csv
python3 pss_pair.py --base /path/to/base --candidate /path/to/candidate --output pss-raw.csv
```

Each script creates 24 actual generated WAV/FLAC/MP3/Ogg files, runs
fresh databases in alternating ABBA order (twice for RSS), then replaces
two unqueued files and repeats from a cloned original catalog. Exact
row identities, metadata, FTS, queue rows, cursor, epoch and paused
checkpoint are checked across each respective workload. Serial control
pins the scan to CPUs 2,3; parallel admission uses CPUs 2,3,6,7. The
observer is pinned to CPU 8. Both original and candidate actually ran
ffprobe; child count must equal the expected one or two in each trial.

The RSS pass samples /proc status of the owned scanner and direct
children approximately every 2 ms (actual maximum sample gap 129.18
ms); sums may count shared pages more than once. The independent
rollup pass samples Rss, Pss and Private_Clean+Private_Dirty from
/proc/PID/smaps_rollup approximately every 5 ms. Actual maximum sample
gap 146.49 ms, maximum observation span 94.39 ms; individual processes
are read sequentially, not atomically. No guarantee of capturing the
true peak. The initial children pseudo-file observer returned zero
children in this sandbox and was rejected, not included in the data.
No machine-wide peak, cgroup peak, swap or OOM measurement. Sampling
overhead and host contention affect elapsed times, especially tails;
these runs are not the uninstrumented speed measurement.

## Measured observations

Median of each arm's maximum observed sum, KiB. 4 retained observations
per arm for the RSS pass, 2 per arm for independent PSS/private pass.

| Workload and affinity | RSS baseline → candidate | PSS baseline → candidate | Private baseline → candidate |
|---|---:|---:|---:|
| First scan, four CPUs | 37370 → 69082 | 35569 → 49372 | 35346 → 40614 |
| Two changed, four CPUs | 36992 → 63238 | 34508.5 → 47036.5 | 33678 → 39578 |
| First scan, two CPUs | 37398 → 37408 | 35633 → 35724.5 | 35388 → 35480 |
| Two changed, two CPUs | 36898 → 37076 | 34823 → 33636.5 | 33990 → 32190 |

On the four-CPU first scan the sampled sum of RSS rose from roughly
36.5 to 67.5 MiB, and independently sampled PSS from 34.7 to 48.2 MiB
(about 39% more). Two-CPU serial fallback stayed near the original
memory footprint. Actual samples in the CSVs are retained; the PSS
pass uses fewer observations and does not claim a robust P95 or
absolute peak. Do not interpret the individual per-child 512 MiB
address-space limit as a measured RSS bound or an aggregate limit.

The four-CPU RSS pass elapsed median for the first scan was 4.228→2.859
seconds and changed-two 0.612→0.468 seconds; instrumented serial
controls are noisy. No general performance or tail claim. The local
unmeasured-memory timing comparison remains in
../music-parallel-probe-20261231.

Separate native acceptance at bbcef3f:
[Native GTK job](https://github.com/beamiter/jwm/actions/runs/52943510074/job/163915298151)
actually held two distinct pinned metadata children simultaneously in
the 10,000-entry scenario; XTEST Cancel reaped both in 207.7 ms before
the fixture deadline, exact earlier queue/paused state and FTS remained,
fresh retry indexed both once and no-op barrier passed. This is private
Xvfb input, not physical input, and the held shims do not establish the
memory footprint of ffprobe. The actual resource trials above use
unmodified real ffprobe, not those shims.

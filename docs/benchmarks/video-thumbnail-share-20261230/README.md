# Video thumbnail packet ownership

The previous code made a fresh pixel allocation in `decode_result` via
`split_off`, then cloned the entire pixel vector when remembering the
thumbnail. The new code validates the same envelope, dimensions, requested
and actual time, then retains the immutable exact boxed packet with its
24-byte header. The exposed slice starts at byte 24, and cloning a thumbnail
shares ownership. The existing GTK MemoryTexture path's
`glib::Bytes::from_owned` retains the entire owner until the consumer releases
it. Cache count, source/executable checks, validation child, latest epoch
and cancellation/close gates are unchanged.

## Measurements

Baseline: `87249ef221468a828bd834056707bfdb4ad553cb`.
The two Rust modules here contain the actual extracted FrameCache, Thumbnail,
and decode_result routines before and after, with the same synthetic request,
source identity stub and benchmark driver appended. The exact packet is
160×90 RGBA, all pixels compared in the untimed oracle. Each timed group
executes 1,024 decode+remember or cached take+remember cycles (including
input packet allocation for cold, and eight seed frames for cache hits).
The driver checks sums in every timed pair. This excludes decoder process,
validation child, GTK drawing, OS input and physical display.

Verified official Rust 1.92.0 (SHA-256 checked), optimized build, AMD EPYC
same cloud host, CPUs 2 and 6 separately pinned. Per CPU 24 groups, first
four warm, each group 8 AB and 8 AA pairs per case, alternating before/after
arm order. 160 retained pairs of each kind per case/CPU. AA is the
unchanged baseline control. Raw CSV contains all 768 rows per CPU.

| CPU / workload | P50 before → after (ms) | P95 before → after (ms) | AB faster |
|---|---:|---:|---:|
| 2 decode+remember | 6.298 → 2.131 | 12.876 → 4.500 | 158/160 |
| 2 take+remember | 2.154 → 0.097 | 4.667 → 0.511 | 159/160 |
| 6 decode+remember | 5.328 → 1.684 | 8.942 → 3.676 | 156/160 |
| 6 take+remember | 1.746 → 0.082 | 4.619 → 0.835 | 159/160 |

Cumulative requested Rust allocator bytes per 1,024 cycles, not resident
memory: decode+remember 176,972,468 → 59,040,244; take+remember
60,365,684 → 461,748 (including seed setup). Allocation/reallocation calls
3,078 → 2,054 and 1,054 → 22. The bounded cache retains eight immutable
packets instead of eight copied payloads plus separately owned display
copies. In the isolated cache path this eliminates duplicate pixel allocations,
not the real source-version child validation latency.

The actual extracted new regression and old cache invalidation test also
passed using real GLib GBytes C ABI ownership/free callbacks and a lightweight
FileVersion witness (no Rust GTK binding or mapped window). Pixel pointer
was unchanged through decode, clone, cache take and GBytes access after
cache retirement, and complete bytes and malformed packets were checked.
The repository's Rust test uses the actual gtk::glib::Bytes and executes in
the existing content-suite native CI. Full application verification is not
claimed from this local benchmark.

## Reproduce

In this directory with Rust 1.92:

```bash
rustc --edition 2024 -O bench.rs -o /tmp/thumb-share-bench
taskset -c 2 /tmp/thumb-share-bench > /tmp/cpu2.csv
rustc --edition 2024 --test -A dead_code lifetime.rs \
  -C link-arg=-l:libglib-2.0.so.0 -o /tmp/thumb-share-test
/tmp/thumb-share-test
```

Use available CPU IDs on the benchmark host. Measure the real native
preview separately using existing hover, latest-only/source replacement and
continuous-motion acceptance, without relaxing those gates.

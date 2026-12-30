# Photo search: empty explicit field
Base e4b8996cd39fb563a2b2e0b02f9ae6954d42e30a. An explicit field with an empty value cannot match a name or metadata. The original scan rejected every member before opening its file but still folded every name, checked cancellation and iterated. The new path produces the identical final zero-match result, with scanned=scope size, using the same final cancellation/revision/trace path. It omits intermediate empty progress updates. Ordinary terms, unknown prefixes, empty (no terms) searches and file validation are unchanged. No new files are read.

## Paired CPU measurement
Rust 1.92.0, release -O, same host, CPUs 2 and 6, alternated arm order, 24 pairs per scope/query/CPU/AB or AA, first 4 warmup pairs excluded (20 retained). Run `rustc --edition 2024 -O empty-bench.rs -o /tmp/picture-empty-bench`, then `taskset -c 2 /tmp/picture-empty-bench ab` and `aa`, repeat on CPU 6. Raw CSV gzip files retain all observations. Compile `rustc --edition 2024 --test empty-bench.rs -o /tmp/picture-empty-test`, run the extracted actual regression. Harness includes the actual pre/post scan, file-version/descriptor checks and cache; metadata decoder is a stub that is never reached by these cases. Synthetic paths (mixed ASCII, uppercase and Unicode), no real directory traversal or metadata decoding. Query ID 0 camera:, 1 name:花 camera:, 2 orchid icc:, 3 name:nonmatch (ordinary miss control). All final counts matched the original and cancellation was checked. Native display is not measured here; submicrosecond measurements approach overhead and must not be used as whole-app multiplier.

100,000 queued paths, milliseconds:
| CPU | Query | A P50/P95 | B P50/P95 | B faster |
|---|---|---|---|---|
|2|camera:|19.367251/29.668240|0.000266/0.000801|20/20|
|2|name:花 camera:|24.991722/30.014987|0.000310/0.000741|20/20|
|2|orchid icc:|22.958162/25.655102|0.000325/0.000842|20/20|
|2|name:nonmatch|26.179429/43.244285|25.075888/47.345575|12/20|
|6|camera:|21.803573/30.806125|0.000291/0.000621|20/20|
|6|name:花 camera:|21.782777/38.557534|0.000376/0.000871|20/20|
|6|orchid icc:|22.300678/26.701089|0.000286/0.000841|20/20|
|6|name:nonmatch|24.876596/52.319639|26.055229/30.896211|10/20|

Ordinary name-only miss controls are effectively unchanged at this scale with variable tails; no general search-speed claim. Two broader experiments (defer metadata-only name fold and omitted-row summary allocation, then const-dispatch variant) had mixed tails, so neither was adopted. The narrow impossible-query path is the only production change.

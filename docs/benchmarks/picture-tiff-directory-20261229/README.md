# Large classic TIFF directory validation (2026-12-29)

Baseline: `77e1e7b46e25941fd5b6ec49539417ff67e0c609`; candidate branch changes only the second independent directory table read. Both full table extent checks, byte and block budgets, cancellation, sample type/layout, decoder limits, pinned source checks and full chunk expansion remain intact. Ordinary LONG arrays of at least 4,096 entries with sufficient remaining metadata credit use the library’s packed ValueBuffer; other layouts and small directories use the original path. No additional source bytes are admitted.

Dot-owned Linux, official Rust 1.92.0, locked tiff 0.11.3, release build with both source versions in one executable, CPU 4 affinity, warm OS filesystem, file open excluded. Two final groups, per fixture/mode 12 AB and 12 AA pairs each, first two per group discarded, alternating order. Total 768 exact output pairs including warmups, 320 measured AB and 320 measured AA. All comparisons include dimensions, region bytes, read/block receipts or admission metadata, independently calculated RGB sample formula, and unchanged caller cursor. Probe returns geometry, not a decoded image. Shared host scheduling is noisy; medium-region and smaller-table latency do not support a broad speedup claim.

Times in microseconds; P95 nearest-rank over 20 samples per arm. Raw CSV includes warmups. AA uses baseline in both arms and is a noise control.

| Fixture | Work | AB P50 before → after | AB P95 before → after | Faster pairs | AA P50 arm 0 → 1 | AA P95 arm 0 → 1 |
|---|---|---:|---:|---:|---:|---:|
| large16641.tif | assess | 545.49 → 346.69 | 847.55 → 686.28 | 18/20 | 535.32 → 556.67 | 1295.38 → 959.79 |
| large16641.tif | medium | 1749.12 → 1261.82 | 2709.12 → 2917.90 | 16/20 | 1936.53 → 1822.85 | 7501.55 → 5105.20 |
| large16641.tif | probe | 618.58 → 334.80 | 1384.41 → 575.10 | 19/20 | 688.52 → 797.82 | 1417.21 → 1155.48 |
| large16641.tif | small | 330.89 → 179.68 | 539.67 → 282.89 | 19/20 | 325.63 → 299.81 | 432.16 → 359.20 |
| large4225.tif | assess | 81.09 → 49.87 | 111.14 → 231.79 | 17/20 | 80.78 → 80.65 | 113.65 → 110.13 |
| large4225.tif | medium | 425.01 → 380.86 | 730.71 → 750.94 | 9/20 | 440.55 → 457.57 | 641.28 → 2157.06 |
| large4225.tif | probe | 79.37 → 50.92 | 257.26 → 80.91 | 19/20 | 81.15 → 80.00 | 167.23 → 193.14 |
| large4225.tif | small | 86.19 → 56.46 | 129.81 → 240.30 | 15/20 | 90.94 → 84.15 | 192.17 → 474.06 |
| large65536.tif | assess | 2952.74 → 1675.85 | 4916.79 → 4882.22 | 15/20 | 3056.32 → 3803.76 | 4371.81 → 5746.25 |
| large65536.tif | medium | 3217.10 → 1795.54 | 5300.31 → 3240.05 | 14/20 | 2797.90 → 3351.15 | 9740.02 → 9326.84 |
| large65536.tif | probe | 3688.72 → 2174.15 | 9796.83 → 5468.16 | 20/20 | 3180.56 → 4306.85 | 5630.02 → 8347.15 |
| large65536.tif | small | 2675.97 → 1478.20 | 5362.75 → 3178.55 | 16/20 | 3681.07 → 3753.74 | 9779.87 → 26384.44 |
| small512.tif | assess | 18.52 → 17.99 | 21.04 → 36.62 | 18/20 | 18.26 → 18.42 | 18.69 → 18.85 |
| small512.tif | medium | 338.46 → 384.23 | 973.78 → 1463.18 | 10/20 | 302.32 → 306.09 | 1065.64 → 607.47 |
| small512.tif | probe | 18.58 → 18.30 | 115.47 → 38.17 | 13/20 | 18.08 → 18.11 | 22.82 → 23.07 |
| small512.tif | small | 65.23 → 68.41 | 245.18 → 198.37 | 6/20 | 67.88 → 65.05 | 171.62 → 407.50 |

Fixtures (generated with the committed script; owned deterministic data, no external images):

| File | Geometry / table size | SHA-256 |
|---|---|---|
| small512.tif | 8003×4001, 256×256 Deflate, little endian, 512 | 6170f7f26f7fc198000102e7f7d0594d4c63e5f244a0c2ced5327187ed1f1635 |
| large4225.tif | 1025×1027, 16×16 raw, big endian, 4225 | e5be1256cfe0d2525ac87b2b4dea90f6c1da839569de62beb87ad27e2f624af7 |
| large16641.tif | 2049×2049, 16×16 Deflate, little endian, 16641 | af7757267ab9bd25f1457778afe4dece368cf1b8f669102bb8445563d8ef3074 |
| large65536.tif | 4096×4096, 16×16 raw, little endian, 65536 | b7a46f2308a64a6eb2133d5fe7060b04668741db1591f910f757a69d0a2d5cee |

Reproduce from an independent checkout of this commit. Fetch the baseline and use its exact source as a local module; never replace working product code.

```sh
git fetch origin 77e1e7b46e25941fd5b6ec49539417ff67e0c609
cd crates/jwm_tiff_region
mkdir -p examples/table_local
cp examples/large_table_pair.rs.in examples/table_local/main.rs
git show 77e1e7b46e25941fd5b6ec49539417ff67e0c609:crates/jwm_tiff_region/src/lib.rs > examples/table_local/before.rs
mkdir -p /tmp/jwm-tiff-tables
python3 examples/make_table_fixture.py /tmp/jwm-tiff-tables/small512.tif 8003 4001 256 --deflate
python3 examples/make_table_fixture.py /tmp/jwm-tiff-tables/large4225.tif 1025 1027 16 --big
python3 examples/make_table_fixture.py /tmp/jwm-tiff-tables/large16641.tif 2049 2049 16 --deflate
python3 examples/make_table_fixture.py /tmp/jwm-tiff-tables/large65536.tif 4096 4096 16
cargo build --locked --release --example table_local
taskset -c 4 target/release/examples/table_local /tmp/jwm-tiff-tables/*.tif > pairs-1.csv
taskset -c 4 target/release/examples/table_local /tmp/jwm-tiff-tables/*.tif > pairs-2.csv
```

11 actual locked release integration tests and strict standalone all-target Clippy passed. Regression checks 511, 512, 4095, 4096 and 4225 entries in both byte orders, step-1 and step-2 exact pixels, complete-directory rejection for unrequested last-block invalid offsets and zero size, pre-cancel, and cursor preservation. Original native TIFF scenario retained; a second private X11 scenario uses 4,500 128×128 tiles on the same 72MP geometry and same 256×256 marker interiors, verifies fit, return, pan, replacement refusal and clean exit. Native acceptance is pending at publication; no physical GUI or cold-disk timing measured locally.

Local fixture-only check executed the actual native driver's TIFF generation for both variants, then the production Rust `probe`, `plan_overview`, `assemble_overview` and `read_region` entry points. Original 1,134 and dense 4,500 blocks both yielded nine partitions and a 1,000 × 282 fit with both exact distant RGB markers; both 48 × 48 center/pan source patches matched every RGBA byte. This does not exercise child-process publication, X11/Wayland presentation or input. Benchmark executable SHA-256: `80bbc6e8588013c47213f7b327fcc0299d0673a4d507e9f78807b3b994322fd3`.

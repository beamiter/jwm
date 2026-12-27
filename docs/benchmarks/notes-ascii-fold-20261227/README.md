# Mixed-script Notes ASCII literal matching: exact-source replay

Before: `dae87fcbe20c328a706a5f5a5f37b1d12e7f445f`, after: this commit. Actual functions extracted from `crates/jwm_apps/src/notes_search.rs`, renamed only; one compiled executable, Rust 1.92.0, opt-level 3, pinned CPU 0 (AMD EPYC 9V74). 128 synthetic strings per timed arm; 48 groups, alternating arm order, two runs of 24 measured pairs + 2 warmups; 8 A/A pairs + 2 warmups per group. Every result compared to prior implementation including warmup. 2,304 measured actual pairs, 384 A/A; 2,976 total pairs including warmup. This is matching stage only, not SQL, file reconciliation, GUI, or physical display. Other build work occurred on the same machine; report medians, nearest-rank P95, and A/A; no excluded samples.

For a lowercase ASCII needle, non-ASCII case conversion can introduce ASCII only via Kelvin sign or dotted capital I. If one can matter to the needle, use the original whole-string Unicode lowercase. The fast path is restricted to existing long mixed-prefix branch (no new path for ASCII-only or short text). Full Unicode scalar-map regression and live SQLite index test cover the invariant and exceptions. The new private X11 workflow compares 2,048 long notes with a late two-byte uppercase marker, 2,047 exact matches and non-FTS witness; native result is pending. No schema/cache/FTS changes.

| Case | Needle | Before P50/P95 ms | After P50/P95 ms | Faster | A/A P50 A/B ms |
|---|---|---:|---:|---:|---:|
| early | needle | 0.6004/0.7495 | 0.6056/0.7450 | 27/48 | 0.5989/0.5895 |
| early | zz | 0.8187/0.9295 | 0.8195/1.0493 | 20/48 | 0.8193/0.8192 |
| early | a | 0.0021/0.0021 | 0.0020/0.0021 | 39/48 | 0.0021/0.0021 |
| early | english | 0.5986/0.7862 | 0.5975/0.7602 | 25/48 | 0.5952/0.5942 |
| early | k | 0.0012/0.0012 | 0.0013/0.0013 | 0/48 | 0.0012/0.0012 |
| early | i | 0.0019/0.0019 | 0.0021/0.0021 | 0/48 | 0.0017/0.0017 |
| late | needle | 0.8505/1.0320 | 0.8465/1.0615 | 24/48 | 0.8254/0.8346 |
| late | zz | 0.8331/1.0392 | 0.8423/0.9933 | 19/48 | 0.8235/0.8422 |
| late | a | 0.0016/0.0016 | 0.0017/0.0017 | 1/48 | 0.0016/0.0016 |
| late | english | 0.6215/0.7785 | 0.6042/0.7992 | 26/48 | 0.6022/0.6003 |
| late | k | 0.0014/0.0015 | 0.0015/0.0016 | 0/48 | 0.0013/0.0013 |
| late | i | 0.0012/0.0013 | 0.0013/0.0013 | 2/48 | 0.0012/0.0012 |
| absent | needle | 0.8396/1.2027 | 0.8608/1.1084 | 21/48 | 0.8199/0.8249 |
| absent | zz | 0.8296/1.0880 | 0.8294/1.0428 | 29/48 | 0.8371/0.8329 |
| absent | a | 0.0018/0.0019 | 0.0018/0.0019 | 12/48 | 0.0019/0.0018 |
| absent | english | 0.6417/0.9746 | 0.6774/1.8450 | 22/48 | 0.5910/0.5940 |
| absent | k | 0.0017/0.0028 | 0.0017/0.0031 | 6/48 | 0.0016/0.0016 |
| absent | i | 0.0014/0.0015 | 0.0015/0.0015 | 2/48 | 0.0014/0.0014 |
| mixed | needle | 22.0415/25.4464 | 0.8253/1.0358 | 48/48 | 22.1620/21.2729 |
| mixed | zz | 21.9078/28.8479 | 0.8139/1.0564 | 48/48 | 22.5307/21.8686 |
| mixed | a | 22.9683/30.1978 | 1.3121/1.9185 | 48/48 | 22.8101/22.2984 |
| mixed | english | 0.1873/0.2690 | 0.1929/0.2821 | 14/48 | 0.1874/0.1878 |
| mixed | k | 0.0015/0.0016 | 0.0015/0.0016 | 0/48 | 0.0022/0.0022 |
| mixed | i | 0.0014/0.0014 | 0.0015/0.0015 | 0/48 | 0.0014/0.0014 |
| mixed-clean | needle | 21.6023/26.9984 | 0.8431/1.0886 | 48/48 | 20.2906/20.2898 |
| mixed-clean | zz | 22.5642/29.0364 | 0.9050/1.1765 | 48/48 | 20.6663/20.5202 |
| mixed-clean | a | 22.3821/26.2252 | 1.3013/1.6247 | 48/48 | 20.7334/20.5656 |
| mixed-clean | english | 0.1924/0.3142 | 0.1932/0.3709 | 16/48 | 0.1923/0.1924 |
| mixed-clean | k | 0.0014/0.0015 | 0.0015/0.0016 | 2/48 | 0.0015/0.0015 |
| mixed-clean | i | 0.4323/0.7079 | 0.4563/0.7810 | 21/48 | 0.4394/0.4274 |
| mixed-late | needle | 20.0683/29.7492 | 0.8589/1.0624 | 48/48 | 18.1200/17.8384 |
| mixed-late | zz | 20.2451/22.4300 | 0.8495/1.1708 | 48/48 | 18.1243/18.8969 |
| mixed-late | a | 21.3621/28.9571 | 1.2921/2.6770 | 48/48 | 18.4658/19.6036 |
| mixed-late | english | 20.2540/26.7588 | 1.0261/1.7650 | 48/48 | 17.8059/17.6297 |
| mixed-late | k | 0.0017/0.0019 | 0.0018/0.0021 | 3/48 | 0.0019/0.0019 |
| mixed-late | i | 20.2701/25.7348 | 1.4697/2.1640 | 48/48 | 18.0333/18.0106 |
| mixed-special | needle | 23.2148/28.3367 | 0.4656/0.7174 | 48/48 | 24.0325/24.5020 |
| mixed-special | zz | 22.8397/31.0707 | 0.4468/0.7318 | 48/48 | 22.7833/23.1999 |
| mixed-special | a | 23.8429/37.1271 | 0.6802/0.9624 | 48/48 | 22.7573/23.3002 |
| mixed-special | english | 24.1459/34.4064 | 24.7283/38.7729 | 17/48 | 23.1399/22.3318 |
| mixed-special | k | 23.8857/32.6561 | 23.8612/39.6517 | 27/48 | 22.2402/23.1959 |
| mixed-special | i | 24.4047/30.8425 | 24.0953/38.4501 | 23/48 | 22.7002/23.5568 |
| dense | needle | 0.8484/1.1841 | 0.8532/1.0102 | 19/48 | 0.8661/0.8501 |
| dense | zz | 0.8477/1.5740 | 0.8423/1.0194 | 25/48 | 0.8822/0.8865 |
| dense | a | 0.8954/1.1381 | 0.8897/1.0830 | 29/48 | 0.8907/0.9008 |
| dense | english | 0.8492/1.0324 | 0.8493/1.3119 | 21/48 | 0.8258/0.8806 |
| dense | k | 1.4001/1.8049 | 1.4081/1.6706 | 29/48 | 1.4117/1.4138 |
| dense | i | 0.0015/0.0017 | 0.0016/0.0017 | 2/48 | 0.0015/0.0015 |

Reproduce from a clean checkout: extract each function without changing its body; prepend them to probe.rs (rename only). Example:

```python
from pathlib import Path
import subprocess
def extract(s, name):
    start = s.index("fn contains_folded_literal")
    end = s.index("\nfn matches_query", start)
    return s[start:end].replace("fn contains_folded_literal", "fn " + name)
before = subprocess.check_output(["git","show","dae87fcbe20c328a706a5f5a5f37b1d12e7f445f:crates/jwm_apps/src/notes_search.rs"], text=True)
after = Path("crates/jwm_apps/src/notes_search.rs").read_text()
probe = Path("docs/benchmarks/notes-ascii-fold-20261227/probe.rs").read_text()
Path("/tmp/notes-fold-probe.rs").write_text(extract(before,"baseline")+extract(after,"candidate")+probe)
```

`rustc --edition 2024 -C opt-level=3 /tmp/notes-fold-probe.rs -o /tmp/notes-fold-probe; taskset -c 0 /tmp/notes-fold-probe`. For A/A, replace the else candidate call in main with baseline and 0..26 with 0..10. All raw timings in raw-1.csv, raw-2.csv and raw-aa.csv.

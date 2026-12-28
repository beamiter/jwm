fn main() {
    use std::{hint::black_box, time::Instant};
    let aa = std::env::args().any(|x| x == "--aa");
    let mut fixtures = vec![];
    for case in [
        "early",
        "late",
        "absent",
        "mixed",
        "mixed-clean",
        "mixed-late",
        "mixed-special",
        "dense",
    ] {
        let docs: Vec<_> = (0..128)
            .map(|i| {
                let body = match case {
                    "dense" => "A very different ANCHOR A ABCD AA AA ABC".repeat(1700),
                    "mixed" => "Notebook Word English 中文 Σ K İ ".repeat(1400),
                    "mixed-clean" => "Notebook Word ENGLISH 中文 Σ ".repeat(1750),
                    "mixed-late" => "中文 Notebook Words Σ ".repeat(2000),
                    "mixed-special" => "中文 ΟΣ ".repeat(2000),
                    _ => "Notebook Word English text, some details. ".repeat(1600),
                };
                match case {
                    "early" => format!("NeEdLe {i} {body}"),
                    "late" | "mixed-late" => format!("{body} NeEdLe {i}"),
                    "mixed-special" => format!("{body} K İ {i}"),
                    _ => format!("{i} {body}"),
                }
            })
            .collect();
        fixtures.push((case, docs));
    }
    for (case, docs) in fixtures {
        for needle in ["needle", "zz", "english", "k", "i", "ki", "i k"] {
            let expected: Vec<_> = docs.iter().map(|d| baseline(d, needle)).collect();
            for d in &docs {
                assert_eq!(baseline(d, needle), candidate(d, needle));
            }
            for i in 0..14 {
                let mut t = [0.; 2];
                for a in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    for (d, want) in docs.iter().zip(&expected) {
                        let got = if a == 0 || aa {
                            baseline(black_box(d), black_box(needle))
                        } else {
                            candidate(black_box(d), black_box(needle))
                        };
                        assert_eq!(got, *want);
                    }
                    t[a] = start.elapsed().as_secs_f64() * 1000.;
                }
                println!("{case},{needle},{i},{},{}", t[0], t[1]);
            }
        }
    }
}

use std::hint::black_box;
use std::time::Instant;
fn run(f: fn(&str, &str) -> bool, texts: &[String], needle: &str) -> (u128, Vec<bool>) {
    let t = Instant::now();
    let r = texts
        .iter()
        .map(|s| black_box(f(black_box(s), black_box(needle))))
        .collect();
    (t.elapsed().as_nanos(), r)
}
fn main() {
    let aa = std::env::args().any(|a| a == "--aa");
    println!("case,needle,pair,warmup,baseline_ns,candidate_ns");
    for (name, header, body, tail) in [
        ("ascii-early", "TITLE NeEdLe ", " ASCII body and Text ", ""),
        ("ascii-late", "TITLE ", " ASCII body and Text ", "NeEdLe"),
        ("mixed-late", "TITLE ", " ASCII body and 中文 ΟΣ ", "NeEdLe"),
        (
            "mixed-early",
            "TITLE NeEdLe ",
            " ASCII body and 中文 ΟΣ ",
            "",
        ),
        (
            "ascii-prefix-mixed",
            "A very long ASCII header ",
            " English body and 中文 ΟΣ ",
            "Kİ",
        ),
        (
            "ascii-prefix-dense",
            "A very long ASCII header ",
            " KİKİKİKİKİ ",
            "",
        ),
        (
            "mixed-prefix",
            "中文 TITLE ",
            " ASCII body and 中文 ΟΣ ",
            "Kİ",
        ),
    ] {
        let texts: Vec<_> = (0..48)
            .map(|i| {
                format!(
                    "{header}{}{} {i}{tail}",
                    " xYz ".repeat(64),
                    body.repeat(2400)
                )
            })
            .collect();
        for needle in ["needle", "body", "missing", "ki", "k", "i", "ος", "Needle"] {
            let expected: Vec<_> = texts
                .iter()
                .map(|s| s.to_lowercase().contains(needle))
                .collect();
            for i in 0..10 {
                let f = if aa { baseline } else { candidate };
                let (a, b) = if i % 2 == 0 {
                    (run(baseline, &texts, needle), run(f, &texts, needle))
                } else {
                    let b = run(f, &texts, needle);
                    (run(baseline, &texts, needle), b)
                };
                assert_eq!(a.1, expected);
                assert_eq!(b.1, expected);
                println!("{name},{needle},{i},{},{},{}", i < 2, a.0, b.0);
            }
        }
    }
}

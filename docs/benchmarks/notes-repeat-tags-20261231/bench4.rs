#[path = "baseline.rs"]
mod baseline;
#[path = "candidate4.rs"]
mod candidate;
#[path = "candidate2.rs"]
mod candidate2;
use std::{hint::black_box, time::Instant};
fn main() {
    let distinct = (0..64).map(|n| format!("#t{n} ")).collect::<String>();
    let late = (0..63).map(|n| format!("#t{n} ")).collect::<String>()
        + &"#t0 #t1 #t2 ".repeat(8192)
        + "#t63";
    let cases = [
        ("repeated", "#rust #notes #开发 #tag #notes ".repeat(4096)),
        ("mixedcase", "#Rust #NOTES #开发 #İ #K #rust ".repeat(4096)),
        (
            "unique-early",
            distinct.clone() + &"#late #忽略 ".repeat(4096),
        ),
        ("late", late),
        (
            "sparse",
            "long body 中文 with no markup ".repeat(4096) + " #tag #new",
        ),
        (
            "invalid",
            format!(
                "{}{}{}",
                " #123 #-abc #/bad #_ ".repeat(4096),
                "#".repeat(2000),
                " #valid"
            ),
        ),
        ("code", " `#invisible` #rust #notes #开发 ".repeat(4096)),
        (
            "comment",
            "#rust #tags #开发 #tag ".repeat(4096) + "\n<!-- jwm-tags: rust,comment -->\n",
        ),
        ("short", "title\n#rust #notes".into()),
        (
            "unique-small",
            (0..24).map(|n| format!("#tag{n} ")).collect::<String>(),
        ),
    ];
    let funcs: [fn(&str) -> std::collections::BTreeSet<String>; 3] =
        [baseline::tags, candidate::tags, candidate2::tags];
    for (name, text) in cases {
        let expected = baseline::tags(&text);
        assert_eq!(expected, candidate::tags(&text));
        assert_eq!(expected, candidate2::tags(&text));
        let repeats = if text.len() < 1024 { 8000 } else { 30 };
        for trial in 0..16 {
            for pair in [(0, 1), (0, 2), (0, 0)] {
                let mut ms = [0.; 2];
                let order = if trial % 2 == 0 { [0, 1] } else { [1, 0] };
                for k in order {
                    let start = Instant::now();
                    for _ in 0..repeats {
                        black_box(funcs[if k == 0 { pair.0 } else { pair.1 }](black_box(
                            &text,
                        )));
                    }
                    ms[k] = start.elapsed().as_secs_f64() * 1e6 / repeats as f64;
                }
                println!(
                    "{name},{trial},{},{:.6},{:.6},{}",
                    pair.1,
                    ms[0],
                    ms[1],
                    expected.len()
                );
            }
        }
    }
}

#[path = "metadata-after.rs"]
mod after;
#[path = "metadata-before.rs"]
mod before;
use std::{hint::black_box, time::Instant};
fn main() {
    let fragments = [
        "",
        "plain 中文",
        "`",
        "``",
        "```",
        "~~~",
        "#",
        "#Rust",
        " #中文/组",
        "#123",
        "x#x",
        "（#x",
        "，#İ",
        "\n",
        "\r\n",
        "    ",
        "<!-- jwm-tags: Work -->\n",
        "<!-- jwm-tags: x y -->\n",
        "---\n",
        "tags: [foo, bar]\n",
        "`inline #x`",
        "\n~~~rust\n",
        "\n```\n",
        "é\u{301} Σ K",
    ];
    let mut seed = 0x4132d7f0b5aa4c3du64;
    let mut checked = 0;
    for a in fragments {
        for b in fragments {
            for c in fragments {
                let text = format!("{a}{b}{c}");
                assert_eq!(
                    before::outside_code_spans(&text),
                    after::outside_code_spans(&text),
                    "spans {text:?}"
                );
                assert_eq!(before::tags(&text), after::tags(&text), "tags {text:?}");
                checked += 1;
            }
        }
    }
    for _ in 0..100_000 {
        let mut text = String::new();
        for _ in 0..20 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            text.push_str(fragments[(seed >> 32) as usize % fragments.len()]);
        }
        assert_eq!(
            before::outside_code_spans(&text),
            after::outside_code_spans(&text),
            "spans {text:?}"
        );
        assert_eq!(before::tags(&text), after::tags(&text), "tags {text:?}");
        checked += 1;
    }
    println!("differential,{checked}");
    let workloads = [
        (
            "long-comment",
            format!(
                "Title\n{}<!-- jwm-tags: Work, 中文 -->\n",
                "Long notebook paragraph, punctuation, 中文 and repeated words.\n".repeat(1024)
            ),
            128,
        ),
        (
            "long-inline",
            format!(
                "# Heading\n{} #work #中文/组\n",
                "Long notebook paragraph, punctuation, 中文 and repeated words.\n".repeat(1024)
            ),
            128,
        ),
        (
            "long-no-tags",
            "Long notebook paragraph, punctuation, 中文 and repeated words.\n".repeat(1024),
            128,
        ),
        (
            "long-fences",
            "before 中文 #work\n```python\nprint('#no')\n```\nafter `code #no` #keep\n"
                .repeat(1024),
            32,
        ),
        (
            "long-dense",
            "one `x` #tag ``y`` #中文/复盘 plain #no.\n".repeat(2048),
            32,
        ),
        (
            "short",
            "---\ntags: [Work, 中文]\n---\n# Header\nshort body #tag `#no`\n".to_owned(),
            2048,
        ),
    ];
    for (name, text, reps) in workloads {
        let expected = before::tags(&text);
        assert_eq!(expected, after::tags(&text));
        let run = |new: bool| {
            let start = Instant::now();
            for _ in 0..reps {
                let v = if new {
                    after::tags(black_box(&text))
                } else {
                    before::tags(black_box(&text))
                };
                assert_eq!(v, expected);
                black_box(v);
            }
            start.elapsed().as_secs_f64() * 1000.
        };
        for control in [false, true] {
            for pair in 0..if control { 10 } else { 26 } {
                let (a, b) = if pair % 2 == 0 {
                    (run(false), run(!control))
                } else {
                    let b = run(!control);
                    (run(false), b)
                };
                println!(
                    "{name},{},{reps},{control},{pair},{a:.6},{b:.6}",
                    text.len()
                );
            }
        }
    }
}

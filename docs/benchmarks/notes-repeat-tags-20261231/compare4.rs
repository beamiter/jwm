#[path = "baseline.rs"]
mod baseline;
#[path = "candidate4.rs"]
mod candidate;
#[path = "candidate2.rs"]
mod candidate2;
fn main() {
    let parts = [
        "#rust ",
        "#Rust ",
        "#K ",
        "#k ",
        "#İ ",
        "#i\u{307} ",
        "#中文 ",
        "#123 ",
        "#-abc ",
        "#/abc ",
        "#a.b ",
        "#abcd ",
        "#_a ",
        "#a\u{301} ",
        "#a\u{370} ",
        "#",
        "##tag ",
        " #𐐀 ",
        "#ß ",
        "#Σ ",
        "[#[tag] ",
        "\n<!-- jwm-tags: rust,comment -->\n",
        "`#hidden` ",
        "\n~~~\n#hidden\n~~~\n",
        "\n---\ntags: [rust, other]\n---\n",
    ];
    let mut state = 0x123456789abcdefu64;
    for i in 0..10000 {
        let mut text = String::new();
        if i % 3 == 0 {
            text.push_str("---\ntags: [rust,other]\n---\n");
        }
        for _ in 0..(i % 80 + 1) {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            text.push_str(parts[(state >> 32) as usize % parts.len()]);
        }
        if i % 7 == 0 {
            text.push('#');
            text.push_str(&"a".repeat(i % 68));
            text.push(' ');
        }
        if i % 11 == 0 {
            for n in 0..70 {
                text.push_str(&format!("#t{n} "));
            }
        }
        let want = baseline::tags(&text);
        assert_eq!(want, candidate::tags(&text), "{i}");
        assert_eq!(want, candidate2::tags(&text), "{i}");
    }
    println!("10000 exact baseline checks");
}

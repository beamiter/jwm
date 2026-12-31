#![allow(dead_code)]
mod base {
    include!("base-parser.rs");
}
mod candidate {
    include!("candidate-parser.rs");
}
fn oracle(bytes: &[u8]) {
    assert_eq!(
        base::parse(bytes).map(|x| format!("{x:?}")),
        candidate::parse(bytes).map(|x| format!("{x:?}"))
    );
}
fn one(seed: u64) -> Vec<u8> {
    let mut random = seed;
    let mut next = || {
        random = random
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (random >> 32) as usize
    };
    let mut input = String::new();
    let lines = next() % (if seed % 3 == 0 { 20 } else { 60 });
    for _ in 0..lines {
        for _ in 0..next() % 5 {
            let tag = [
                "00:00",
                "00:00.0",
                "00:01",
                "00:02",
                "01:02:03.345",
                "ar:Artist",
                "OFFSET:-500",
                "00:01.1",
                "00:01.001",
                "00:60",
                "title:unknown",
            ];
            if next() % 13 != 0 {
                input.push_str(&format!(
                    "[{}]",
                    tag[next()
                        % if seed % 5 == 0 {
                            tag.len()
                        } else {
                            tag.len() - 2
                        }]
                ));
            }
        }
        let text = [
            "",
            "alpha",
            "译文",
            "\u{0001}",
            "中\t文",
            "\u{2028}",
            "\u{0085}",
            " [x] ",
            "\u{0000}A",
            "\r",
            "x\r\t",
            "\u{feff}",
        ];
        for _ in 0..next() % 7 {
            input.push_str(text[next() % text.len()]);
        }
        input.push_str(if next() % 2 == 0 { "\r\n" } else { "\n" });
    }
    if seed % 4 == 0 {
        [0xff, 0xfe]
            .into_iter()
            .chain(input.encode_utf16().flat_map(u16::to_le_bytes))
            .collect()
    } else if seed % 4 == 1 {
        [0xfe, 0xff]
            .into_iter()
            .chain(input.encode_utf16().flat_map(u16::to_be_bytes))
            .collect()
    } else {
        input.into_bytes()
    }
}
fn main() {
    for i in 0..20000 {
        oracle(&one(i));
    }
    for count in 0..=20 {
        for len in [0, 1, 512, 513, 8191, 8192] {
            let line = format!("[00:02]{}\n", "a".repeat(len));
            oracle(line.repeat(count).as_bytes());
        }
    }
    for bytes in [
        &[0xff, 0xfe, 1][..],
        &[0xff, 0xff][..],
        &[0xfe, 0xff, 0xd8, 0][..],
    ] {
        oracle(bytes);
    }
    println!(
        "20000 random UTF-8/UTF-16 documents, 126 exact boundary cases and 3 malformed encodings matched"
    );
}

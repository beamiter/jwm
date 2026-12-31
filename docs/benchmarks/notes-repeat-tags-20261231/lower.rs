fn main() {
    let mut count = 0;
    for scalar in 0..=0x10ffff {
        if let Some(ch) = char::from_u32(scalar) {
            let lower = ch.to_string().to_lowercase();
            assert_eq!(lower, lower.to_lowercase());
            count += 1;
        }
    }
    for value in [
        "ΟΣ",
        "ΣΣ",
        "ΟΣ'Σ",
        "ΟΣ\u{301}Σ",
        "Σ\u{301}",
        "İΣ",
        "𐐀Σ",
        "ΣK",
        "Σ_Σ",
    ] {
        let lower = value.to_lowercase();
        assert_eq!(lower, lower.to_lowercase());
    }
    println!("{count} scalar lowercase idempotence plus context probes");
}

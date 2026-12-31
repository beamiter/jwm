#[path="base.rs"] mod base;
#[path="candidate.rs"] mod candidate;
fn main() {
    let atoms = ["#TAG", "#Täg", "#ABC", "#ＡＢＣ", "#ΣΟΣ", "#Σ", "#İ", "#Title_A", "#tag", "#Tag", "#a/b", "#123", "#/bad", "#-bad", "#a.b", "#a\u{301}", "#ß", "#中", "#😀", "abc#TAG", " # TAG", "(　#TAG", "`#TAG`", "~~~\n#TAG\n~~~\n", "<!-- jwm-tags: a, b -->\n", "#𐐀", "#K", "#ſ"];
    let mut rng=17_u64; let mut total=0;
    for i in 0..24000 {
        let mut s=if i%4==0 {String::from("---\ntags: [Tag, Σ, İ]\n---\n")} else {String::new()};
        let count=if i%4==1 {400} else {120};
        for j in 0..count {
            rng^=rng<<13; rng^=rng>>7; rng^=rng<<17;
            let idx=(rng as usize)%atoms.len();
            s.push_str(atoms[idx]); s.push_str(if j%7==0 {"\n"} else {" "});
        }
        assert_eq!(base::tags(&s),candidate::tags(&s),"{i}");
        assert_eq!(base::outside_code_spans(&s),candidate::outside_code_spans(&s));
        total+=1;
    }
    for i in 0..512 {
        let p=atoms[i%atoms.len()];
        let mut s=p.repeat(0);
        for j in 0..4000 {s.push_str(p);s.push_str(if j%7==0 {"\n"} else {" "});}
        assert_eq!(base::tags(&s),candidate::tags(&s));
        total+=1;
    }
    println!("exact {total} documents");
}

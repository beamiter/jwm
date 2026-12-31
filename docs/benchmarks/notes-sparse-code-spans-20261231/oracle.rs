#[path="base.rs"] mod base;
#[path="candidate.rs"] mod next;
fn main() {
 let atoms=["","\n","\r\n","x","#tag"," #中文","\u{2003}#space","[#tag","\n#Heading","\n# Heading","##bad","#abc_", "a#x","\n`#hidden`","\n``#hidden\n``","\n```\n#hidden\n```\n","\n~~~\n#hidden\n~~~\n","\n    ~~~\n#open", "\n<!-- jwm-tags: comment -->\n","\n<!-- jwm-tags: wrong value -->\n","---\ntags: [a, b]\n---\n","\n<!-- jwm-tags: İ, K -->\r\n","\n<!-- jwm-tags: x --> suffix\n","\n`","\n``","\n\t#tab"];
 let verify=|s:&str| {assert_eq!(base::tags(s),next::tags(s),"{s:?}");assert_eq!(base::outside_code_spans(s),next::outside_code_spans(s),"{s:?}");};
 let mut n=0;
 for a in atoms {for b in atoms {for c in atoms {for d in atoms {verify(&format!("{a}{b}{c}{d}"));n+=1;}}}}
 let mut x=123456789u64;
 for _ in 0..10000 {let mut s=String::new();for _ in 0..64 {x=x.wrapping_mul(6364136223846793005).wrapping_add(1);s.push_str(atoms[((x>>32) as usize)%atoms.len()]);} verify(&s);n+=1;}
 println!("{n} exact tag sets and public spans");
}

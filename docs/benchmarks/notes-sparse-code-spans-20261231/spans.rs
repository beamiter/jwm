#[path="base_stats.rs"] mod baseline;
#[path="candidate_stats.rs"] mod candidate;
fn main(){let plain="ordinary line with 中文 and metadata.\n"; for (label,body) in [
 ("sparse",format!("`#hidden` #early\n{}\n~~~rust\n#hidden\n~~~\n{}\n#late\n",plain.repeat(2048),plain.repeat(2048))),
 ("dense","ordinary line `#hidden` #actual\n".repeat(4096)),
 ("short-lines",format!("`#hidden`\n{}#late","x\n".repeat(30000))),
 ] {assert_eq!(baseline::tags(&body),candidate::tags(&body));println!("{label} {:?} {:?}",baseline::stats(&body),candidate::stats(&body));}}

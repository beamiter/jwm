#[path="base.rs"] mod base;
#[path="candidate.rs"] mod candidate;
use std::{hint::black_box, time::Instant, collections::BTreeSet};
type Parse = fn(&str)->BTreeSet<String>;
fn trial(f:Parse,s:&str,n:usize)->u128 {
    let t=Instant::now(); for _ in 0..n {black_box(f(black_box(s)));} t.elapsed().as_nanos()/n as u128
}
fn main() {
    let fixtures=[
        ("upper_single", "#REPEATED\n".repeat(8000)),
        ("upper_pair", "#REPEATED #OTHER\n".repeat(4000)),
        ("upper_four", "#ONE #TWO #THREE #FOUR\n".repeat(3000)),
        ("unicode_pair", "#İSTANBUL #ΣΟΣ\n".repeat(4000)),
        ("unicode_four", "#İSTANBUL #ΣΟΣ #Kelvin #TÄG\n".repeat(2500)),
        ("lower_pair", "#repeated #other\n".repeat(4000)),
        ("lower_four", "#one #two #three #four\n".repeat(3000)),
        ("ordinary", "ordinary line 中文\n".repeat(4000)),
        ("mixed_ordinary", "ordinary #one line 中文\n".repeat(3000)),
        ("saturated", (0..11000).map(|i| format!("#Tag{i} ")).collect::<String>()),
        ("short", "#ONE #TWO #one #other".repeat(4)),
        ("code", "`#HIDDEN` #REPEATED #OTHER\n".repeat(3000)),
        ("rare_upper", ("#ONE ".to_owned()+&"#lower #other\n".repeat(4000))),
    ];
    println!("fixture,index,kind,first_ns,second_ns");
    for (name,s) in fixtures {
        assert_eq!(base::tags(&s),candidate::tags(&s));
        let n = if name=="short"||name=="saturated" {1000} else {12};
        for f in [base::tags as Parse,candidate::tags as Parse] {trial(f,&s,n);}
        for i in 0..24 {
            let (kind,a,b)=match i%6 {
                0 | 3=>("AB",base::tags as Parse,candidate::tags as Parse),
                1 | 4=>("BA",candidate::tags as Parse,base::tags as Parse),
                _=>("AA",base::tags as Parse,base::tags as Parse),
            };
            let na=trial(a,&s,n); let nb=trial(b,&s,n);
            println!("{name},{i},{kind},{na},{nb}");
        }
    }
}

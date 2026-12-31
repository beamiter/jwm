#[path="base.rs"] mod base;
#[path="candidate.rs"] mod next;
use std::hint::black_box;
use std::time::Instant;
fn main() {
 let plain="ordinary line with 中文 and metadata.\n";
 let sparse=format!("`#hidden` #early\n{}\n~~~rust\n#hidden\n~~~\n{}\n#late\n",plain.repeat(2048),plain.repeat(2048));
 let dense="ordinary line `#hidden` #actual\n".repeat(4096);
 let comments=format!("~~~\n#hidden\n~~~\n{}\n<!-- jwm-tags: work, 中文 -->\n{}\n#late",plain.repeat(2048),plain.repeat(2048));
 let no_code=format!("{}\n#late",plain.repeat(4096));
 let many_short=format!("`#hidden`\n{}#late","x\n".repeat(30000));
 let short="#tag `#hidden` #next\nplain\n".to_string();
 let cases=[("sparse",sparse),("dense",dense),("comment",comments),("ordinary",no_code),("short-lines",many_short),("short",short)];
 for round in 0..40 {
    for (label,text) in &cases {
       let old=base::tags(text);assert_eq!(old,next::tags(text));
       assert_eq!(base::outside_code_spans(text),next::outside_code_spans(text));
       let ab=round%4>=2;
       let run=|new:bool|{
          let start=Instant::now();
          for _ in 0..16 {black_box(if new {next::tags(black_box(text))}else{base::tags(black_box(text))});}
          start.elapsed().as_secs_f64()*1e6/16.
       };
       let (a,b)=if round%2==0{(run(false),run(ab))}else{let b=run(ab);(run(false),b)};
       println!("{round},{label},{},{a:.6},{b:.6}",if ab{"AB"}else{"AA"});
    }
 }
}

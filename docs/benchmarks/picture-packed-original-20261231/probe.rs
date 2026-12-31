use jwm_content_image::{PreviewFormat, PreviewSize, decode_preview_image};
use std::{io::Write,time::Instant};
fn main() {
    let args:Vec<_>=std::env::args().collect();
    let bytes=std::fs::read(&args[1]).unwrap();
    let t=Instant::now();
    let image=decode_preview_image(&bytes,PreviewFormat::Png,PreviewSize::Original,&||false).unwrap();
    eprintln!("{} {} {}", t.elapsed().as_nanos(),image.image.width,image.image.height);
    std::io::stdout().write_all(&image.image.rgba).unwrap();
}

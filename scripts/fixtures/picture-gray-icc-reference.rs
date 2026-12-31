// Build only in the pinned baseline checkout. This test helper receives
// one synthetic PNG and writes a bounded, dimensioned straight RGBA raster.
use jwm_content_image::{PreviewFormat, SampleLayout, decode_viewer_samples};
use std::{fs, io::Write};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let source = args.next().expect("synthetic PNG path");
    let output = args.next().expect("raw reference path");
    assert!(args.next().is_none());
    let encoded = fs::read(source).unwrap();
    let decoded = decode_viewer_samples(&encoded, PreviewFormat::Png, &|| false).unwrap();
    let mut out = fs::File::create(output).unwrap();
    out.write_all(&decoded.width.to_le_bytes()).unwrap();
    out.write_all(&decoded.height.to_le_bytes()).unwrap();
    match decoded.layout {
        SampleLayout::Rgba => out.write_all(&decoded.bytes).unwrap(),
        SampleLayout::Rgb => {
            let mut rgba = Vec::with_capacity(decoded.width as usize * decoded.height as usize * 4);
            for rgb in decoded.bytes.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out.write_all(&rgba).unwrap();
        }
        _ => panic!("expected a color-managed grayscale source"),
    }
}

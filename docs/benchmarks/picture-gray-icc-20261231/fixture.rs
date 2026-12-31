#[cfg(test)]
mod real_gray_png {
    use super::*;
    use crate::{PreviewFormat, decode_viewer_samples};
    #[test]
    #[ignore = "private fixture process"]
    fn generate() {
        let dir = std::path::PathBuf::from(std::env::var_os("JWM_PRIVATE_ICC_DIR").unwrap());
        let profile = ColorProfile::new_gray_with_gamma(1.).encode().unwrap();
        for (w, h) in [(3840u32, 2160u32), (1920, 1080), (1024, 8192), (127, 8192)] {
            for (color, cn) in [
                (png::ColorType::Grayscale, 1),
                (png::ColorType::GrayscaleAlpha, 2),
            ] {
                let path = dir.join(format!("{w}-{h}-{cn}.png"));
                let mut info = png::Info::with_size(w, h);
                info.color_type = color;
                info.icc_profile = Some(profile.clone().into());
                let data: Vec<_> = (0..w as usize * h as usize * cn)
                    .map(|i| ((i * 79 + i / 251) % 256) as u8)
                    .collect();
                let file = std::fs::File::create(path).unwrap();
                png::Encoder::with_info(file, info)
                    .unwrap()
                    .write_header()
                    .unwrap()
                    .write_image_data(&data)
                    .unwrap();
            }
        }
    }
    #[test]
    #[ignore = "private fixture process"]
    fn decode() {
        let path = std::env::var_os("JWM_PRIVATE_ICC_INPUT").unwrap();
        let output = std::env::var_os("JWM_PRIVATE_ICC_OUTPUT").unwrap();
        let bytes = std::fs::read(path).unwrap();
        let start = std::time::Instant::now();
        let image = decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap();
        println!(
            "RECEIPT,{},{},{:?},{},{:.6}",
            image.width,
            image.height,
            image.layout,
            image.bytes.len(),
            start.elapsed().as_secs_f64() * 1000.
        );
        std::fs::write(output, image.bytes).unwrap();
    }
}

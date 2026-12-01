use image::{ImageFormat, Rgba, RgbaImage};
use std::{
    fs::{self, File},
    path::Path,
    process::{Command, Output, Stdio},
};

fn request(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jwm-image-viewer"))
        .env_clear()
        .arg("--isolated-image-decode")
        .arg(std::process::id().to_string())
        .args(args)
        .stdin(Stdio::from(File::open(path).unwrap()))
        .output()
        .unwrap()
}

fn worker(path: &Path, extension: &str, budget: &str) -> Output {
    request(path, &[budget, extension])
}

#[test]
fn installed_entry_decodes_supported_formats_from_descriptors_and_bounds_replies() {
    let directory =
        std::env::temp_dir().join(format!("jwm-image-decode-worker-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let rgba = RgbaImage::from_pixel(32, 24, Rgba([0x12, 0x34, 0x56, 0xff]));
    for (extension, format) in [
        ("png", ImageFormat::Png),
        ("jpg", ImageFormat::Jpeg),
        ("gif", ImageFormat::Gif),
        ("webp", ImageFormat::WebP),
        ("bmp", ImageFormat::Bmp),
        ("tif", ImageFormat::Tiff),
        ("ico", ImageFormat::Ico),
        ("pam", ImageFormat::Pnm),
    ] {
        let source = directory.join(extension);
        image::DynamicImage::from(rgba.clone())
            .save_with_format(&source, format)
            .unwrap();
        let output = worker(&source, extension, "full");
        assert!(output.status.success(), "{extension}: {output:?}");
        assert_eq!(
            &output.stdout[..12],
            b"IMG1\x20\0\0\0\x18\0\0\0",
            "{extension}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(output.stdout.len(), 12 + 32 * 24 * 4);
        if format == ImageFormat::Png {
            assert_eq!(&output.stdout[12..16], &0xff123456_u32.to_ne_bytes());
        }
    }
    let source = directory.join("oversized.ppm");
    fs::write(&source, b"P6\n3000 2000\n255\n").unwrap();
    let output = worker(&source, "ppm", "33554432");
    assert!(output.status.success() && output.stdout.starts_with(b"ERR1"));
    assert!(String::from_utf8_lossy(&output.stdout[12..]).contains("预取内存预算"));
    fs::write(&source, b"invalid image input").unwrap();
    let output = worker(&source, "ppm", "full");
    assert!(output.status.success() && output.stdout.starts_with(b"ERR1"));
    assert!(output.stdout.len() <= 1036);

    let wide = directory.join("wide.png");
    image::RgbImage::from_pixel(640, 320, image::Rgb([0x23, 0x45, 0x67]))
        .save(&wide)
        .unwrap();
    let thumb = request(&wide, &["full", "png", "thumbnail"]);
    assert!(thumb.status.success());
    assert_eq!(&thumb.stdout[..12], b"IMG1\xc0\0\0\0\x60\0\0\0");
    assert_eq!(thumb.stdout.len(), 12 + 192 * 96 * 4);
    assert_eq!(&thumb.stdout[12..16], &0xff234567_u32.to_ne_bytes());
}

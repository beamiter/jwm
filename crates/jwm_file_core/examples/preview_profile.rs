//! Profile the production, bounded file reader and decoder without GTK.
//! Usage: preview_profile FILE [TRIALS [FIT_WIDTH FIT_HEIGHT]]
//! Each trial reopens and validates the same regular file; this is a warm
//! filesystem-cache experiment, not a cold-storage benchmark.
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, PreviewFormat, PreviewSize, decode_preview_image,
};
use std::{
    collections::hash_map::DefaultHasher, env, error::Error, fs, hash::Hasher,
    os::unix::fs::MetadataExt, path::PathBuf, time::Instant,
};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("pass FILE [TRIALS [FIT_WIDTH FIT_HEIGHT]]")?,
    );
    let number = |value: Option<std::ffi::OsString>, default| -> Result<u32, Box<dyn Error>> {
        Ok(match value {
            Some(value) => value.to_str().ok_or("expected an integer")?.parse()?,
            None => default,
        })
    };
    let trials = number(args.next(), 9)?;
    let width = number(args.next(), 640)?;
    let height = number(args.next(), 480)?;
    if args.next().is_some() || !(1..=100).contains(&trials) || width == 0 || height == 0 {
        return Err("invalid trial count or viewport".into());
    }
    let path = if path.is_absolute() {
        path
    } else {
        env::current_dir()?.join(path)
    };
    let parent_path = path.parent().ok_or("missing parent directory")?;
    let name = path.file_name().ok_or("missing file name")?;
    let metadata = fs::symlink_metadata(&path)?;
    let identity = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let parent = DirectoryHandle::open(parent_path)?;
    let format = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
    {
        PreviewFormat::Png
    } else {
        PreviewFormat::Jpeg
    };
    let fit = PreviewSize::Fit { width, height };
    for trial in 1..=trials {
        let mut order = [(fit, "fit"), (PreviewSize::Original, "original")];
        if trial % 2 == 0 {
            order.reverse();
        }
        for (size, mode) in order {
            let cancel = Cancellation::default();
            let start = Instant::now();
            let source = parent.open_preview_source(parent_path, name, identity, &cancel)?;
            let open_us = start.elapsed().as_micros();
            let read_start = Instant::now();
            let bytes = source.read_image_bytes(&cancel)?;
            let read_us = read_start.elapsed().as_micros();
            let decoded = decode_preview_image(&bytes, format, size, &cancel)?;
            let total_us = start.elapsed().as_micros();
            // Diagnostic fingerprint, outside the measured interval. Use the
            // same Rust build for A/B comparison; this is not a security hash.
            let mut checksum = DefaultHasher::new();
            checksum.write(&decoded.image.rgba);
            let t = &decoded.timings;
            println!(
                "preview_profile trial={trial} mode={mode} backend={} source={}x{} raster={}x{} compressed_bytes={} rgba_bytes={} open_us={open_us} read_us={read_us} header_us={} alloc_us={} decode_us={} orient_us={} resize_us={} total_us={total_us} rgba_fingerprint={:016x}",
                t.backend,
                decoded.source_width,
                decoded.source_height,
                decoded.image.width,
                decoded.image.height,
                bytes.len(),
                decoded.image.rgba.len(),
                t.header.as_micros(),
                t.allocate.as_micros(),
                t.decode.as_micros(),
                t.orient.as_micros(),
                t.resize.as_micros(),
                checksum.finish()
            );
        }
    }
    Ok(())
}

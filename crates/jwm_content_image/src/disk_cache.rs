//! Private, replaceable raster records shared by the native image applications.
//! Callers own source authorization and revalidation; cache records only supply pixels.
use super::{
    ImageDecodeError, ImagePreview, ImageSamples, PreviewDecodeTimings, PreviewFormat, PreviewSize,
    SampleLayout, SizedImagePreview, decode_preview_image, decode_viewer_samples,
    fit_viewer_samples,
};
use jwm_content_core::FileVersion;
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, Stat},
    io::Errno,
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

const DIRECTORY: &str = "jwm-image-rasters-v1";
const LOCK: &str = "lock";
const STAGING: &str = "raster.pending";
const MAGIC: &[u8; 8] = b"JWMRAS1\0";
const KEY_LEN: usize = 67;
const META_LEN: usize = 17;
const TAG_LEN: usize = 32;
const DATA_OFFSET: usize = MAGIC.len() + KEY_LEN + META_LEN;
const HEADER_LEN: usize = DATA_OFFSET + TAG_LEN;
pub const MAX_RASTER_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_DIRECTORY_RECORDS: usize = 2048;

pub struct RasterCache {
    root: OwnedFd,
    max_bytes: u64,
    max_entries: usize,
}

#[derive(Clone, Copy)]
enum Recipe {
    ViewerOriginal,
    Preview(PreviewSize),
}

struct Key([u8; KEY_LEN]);

impl Key {
    fn new(version: FileVersion, format: PreviewFormat, recipe: Recipe) -> Self {
        let mut bytes = [0; KEY_LEN];
        bytes[..56].copy_from_slice(&version.cache_key_bytes());
        bytes[56] = match format {
            PreviewFormat::Png => 1,
            PreviewFormat::Jpeg => 2,
        };
        match recipe {
            // Color-managed recipes share the bounded cache with earlier ones
            // without resolving any raster decoded before ICC normalization.
            Recipe::ViewerOriginal => bytes[57] = 17,
            Recipe::Preview(PreviewSize::Original) => bytes[57] = 18,
            Recipe::Preview(PreviewSize::Fit { width, height }) => {
                bytes[57] = 19;
                bytes[58] = u8::from(format == PreviewFormat::Jpeg && cfg!(jwm_scaled_jpeg));
                bytes[59..63].copy_from_slice(&width.to_le_bytes());
                bytes[63..67].copy_from_slice(&height.to_le_bytes());
            }
        }
        Self(bytes)
    }

    fn name(&self) -> String {
        format!("raster-{:x}", Sha256::digest(self.0))
    }
}

struct Raster {
    source_width: u32,
    source_height: u32,
    image: ImageSamples,
}

impl RasterCache {
    /// Disk persistence is opt-in because pixels remain after the app exits.
    /// An unavailable, busy or unsafe cache behaves as a miss.
    pub fn for_user() -> Option<Self> {
        if std::env::var_os("JWM_IMAGE_DISK_CACHE").is_none_or(|value| value != "1") {
            return None;
        }
        let directory = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".cache"))
            })?;
        Self::open(&directory).ok()
    }

    fn open(base: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(base)?;
        let directory_flags =
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let base = fs::open(base, directory_flags, Mode::empty())?;
        match fs::mkdirat(&base, DIRECTORY, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let root = fs::openat(&base, DIRECTORY, directory_flags, Mode::empty())?;
        let stat = fs::fstat(&root)?;
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self {
            root,
            max_bytes: MAX_CACHE_BYTES,
            max_entries: MAX_ENTRIES,
        })
    }

    pub fn load_original(
        &self,
        version: FileVersion,
        format: PreviewFormat,
    ) -> Option<ImageSamples> {
        let raster = self.read(&Key::new(version, format, Recipe::ViewerOriginal))?;
        (raster.source_width == raster.image.width && raster.source_height == raster.image.height)
            .then_some(raster.image)
    }

    pub fn store_original(
        &self,
        version: FileVersion,
        format: PreviewFormat,
        samples: &ImageSamples,
    ) {
        let key = Key::new(version, format, Recipe::ViewerOriginal);
        let _ = self.write(
            &key,
            (samples.width, samples.height),
            (samples.width, samples.height),
            samples.layout,
            &samples.bytes,
        );
    }

    pub fn load_preview(
        &self,
        version: FileVersion,
        format: PreviewFormat,
        size: PreviewSize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<SizedImagePreview>, ImageDecodeError> {
        if cancel() {
            return Err(ImageDecodeError::Cancelled);
        }
        if let Some(raster) = self.read(&Key::new(version, format, Recipe::Preview(size)))
            && raster.image.layout == SampleLayout::Rgba
            && size.dimensions(raster.source_width, raster.source_height)
                == Ok((raster.image.width, raster.image.height))
        {
            if cancel() {
                return Err(ImageDecodeError::Cancelled);
            }
            let ImageSamples {
                width,
                height,
                bytes,
                ..
            } = raster.image;
            return Ok(Some(SizedImagePreview {
                source_width: raster.source_width,
                source_height: raster.source_height,
                image: ImagePreview {
                    width,
                    height,
                    rgba: bytes,
                },
                timings: PreviewDecodeTimings {
                    backend: "disk-preview",
                    ..Default::default()
                },
            }));
        }
        // A fitted JPEG may use native reduced IDCT with a different raster.
        // Use its own recipe cache and preserve that decoder path.
        if can_share_original(format, size)
            && let Some(samples) = self.load_original(version, format)
        {
            return Ok(Some(fit_viewer_samples(samples, size, cancel)?));
        }
        Ok(None)
    }

    /// Decode verified bytes on a disk miss, promoting compatible original
    /// samples and the exact Files preview recipe as their sizes permit.
    pub fn decode_preview(
        &self,
        version: FileVersion,
        bytes: &[u8],
        format: PreviewFormat,
        size: PreviewSize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<SizedImagePreview, ImageDecodeError> {
        let started = Instant::now();
        if can_share_original(format, size)
            && let Ok(samples) = decode_viewer_samples(bytes, format, cancel)
        {
            if cancel() {
                return Err(ImageDecodeError::Cancelled);
            }
            let fits = samples.bytes.len() <= MAX_RASTER_BYTES;
            if fits {
                self.store_original(version, format, &samples);
            }
            let mut result = fit_viewer_samples(samples, size, cancel)?;
            result.timings.backend = match format {
                PreviewFormat::Png => "png",
                PreviewFormat::Jpeg => "zune-jpeg",
            };
            result.timings.decode = started.elapsed();
            if !fits
                || (result.source_width, result.source_height)
                    != (result.image.width, result.image.height)
            {
                self.store_preview(version, format, size, &result);
            }
            return Ok(result);
        }
        let result = decode_preview_image(bytes, format, size, cancel)?;
        if !cancel() {
            self.store_preview(version, format, size, &result);
        }
        Ok(result)
    }

    fn store_preview(
        &self,
        version: FileVersion,
        format: PreviewFormat,
        size: PreviewSize,
        image: &SizedImagePreview,
    ) {
        let key = Key::new(version, format, Recipe::Preview(size));
        let _ = self.write(
            &key,
            (image.source_width, image.source_height),
            (image.image.width, image.image.height),
            SampleLayout::Rgba,
            &image.image.rgba,
        );
    }

    fn lock(&self) -> io::Result<File> {
        let lock = self.open_file(LOCK, OFlags::CREATE | OFlags::RDWR)?;
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        Ok(lock)
    }

    fn open_file(&self, name: &str, flags: OFlags) -> io::Result<File> {
        let file = fs::openat(
            &self.root,
            name,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        if !private_regular(&fs::fstat(&file)?) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file.into())
    }

    fn read(&self, key: &Key) -> Option<Raster> {
        let _lock = self.lock().ok()?;
        let name = key.name();
        let mut file = self.open_file(&name, OFlags::RDONLY).ok()?;
        match read_raster(&mut file, key) {
            Ok(raster) => {
                let _ = file.set_modified(SystemTime::now());
                Some(raster)
            }
            Err(_) => {
                let _ = fs::unlinkat(&self.root, name.as_str(), AtFlags::empty());
                None
            }
        }
    }

    fn write(
        &self,
        key: &Key,
        source: (u32, u32),
        size: (u32, u32),
        layout: SampleLayout,
        pixels: &[u8],
    ) -> io::Result<()> {
        if pixel_bytes(size, layout) != Some(pixels.len())
            || !valid_dims(source)
            || size.0 > source.0
            || size.1 > source.1
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let length = (HEADER_LEN + pixels.len()) as u64;
        let _lock = self.lock()?;
        remove_if_present(&self.root, STAGING)?;
        let name = key.name();
        self.make_room(&name, length)?;
        let mut header = [0; HEADER_LEN];
        header[..MAGIC.len()].copy_from_slice(MAGIC);
        header[MAGIC.len()..MAGIC.len() + KEY_LEN].copy_from_slice(&key.0);
        let metadata = &mut header[MAGIC.len() + KEY_LEN..DATA_OFFSET];
        for (field, value) in metadata[..16]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip([source.0, source.1, size.0, size.1])
        {
            *field = value.to_le_bytes();
        }
        metadata[16] = layout.channels() as u8;
        let tag = checksum(&header[..DATA_OFFSET], pixels);
        header[DATA_OFFSET..].copy_from_slice(&tag);
        let result = (|| {
            let mut pending =
                self.open_file(STAGING, OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)?;
            pending.write_all(&header)?;
            pending.write_all(pixels)?;
            fs::renameat(&self.root, STAGING, &self.root, name.as_str())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = remove_if_present(&self.root, STAGING);
        }
        result
    }

    fn make_room(&self, destination: &str, incoming: u64) -> io::Result<()> {
        if incoming > self.max_bytes || self.max_entries == 0 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let mut entries = Vec::new();
        let mut bytes = 0_u64;
        let directory = Dir::read_from(&self.root)?;
        for (index, entry) in directory.enumerate() {
            if index >= MAX_DIRECTORY_RECORDS {
                return Err(io::ErrorKind::StorageFull.into());
            }
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Some(suffix) = name.strip_prefix("raster-") else {
                continue;
            };
            if suffix.len() != 64 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let stat = fs::statat(&self.root, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if !private_regular(&stat) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let size = u64::try_from(stat.st_size).map_err(|_| io::ErrorKind::InvalidData)?;
            bytes = bytes.saturating_add(size);
            // Evict the old version of the destination first if a new staging
            // file would otherwise exceed the quota during atomic publication.
            entries.push((
                name != destination,
                stat.st_mtime,
                stat.st_mtime_nsec,
                name.to_owned(),
                size,
            ));
        }
        let count = entries.len();
        entries.sort_unstable();
        for (removed, (_, _, _, name, size)) in entries.into_iter().enumerate() {
            if bytes <= self.max_bytes - incoming && count - removed < self.max_entries {
                break;
            }
            fs::unlinkat(&self.root, name.as_str(), AtFlags::empty())?;
            bytes -= size;
        }
        Ok(())
    }
}

fn can_share_original(format: PreviewFormat, size: PreviewSize) -> bool {
    format == PreviewFormat::Png || size == PreviewSize::Original
}

fn checksum(header: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut checksum = Sha256::new();
    checksum.update(header);
    checksum.update(bytes);
    checksum.finalize().into()
}

fn private_regular(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == geteuid().as_raw()
        && stat.st_mode & 0o077 == 0
        && stat.st_nlink == 1
}

fn remove_if_present(root: &OwnedFd, name: &str) -> io::Result<()> {
    match fs::unlinkat(root, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn valid_dims((width, height): (u32, u32)) -> bool {
    (1..=super::IMAGE_PREVIEW_AXIS_LIMIT).contains(&width)
        && (1..=super::IMAGE_PREVIEW_AXIS_LIMIT).contains(&height)
}

fn pixel_bytes(size: (u32, u32), layout: SampleLayout) -> Option<usize> {
    valid_dims(size)
        .then(|| size.0 as usize * size.1 as usize * layout.channels())
        .filter(|&bytes| bytes <= MAX_RASTER_BYTES)
}

fn read_raster(file: &mut File, key: &Key) -> io::Result<Raster> {
    let length = file.metadata()?.len();
    let invalid = io::ErrorKind::InvalidData;
    if !(HEADER_LEN as u64..=(HEADER_LEN + MAX_RASTER_BYTES) as u64).contains(&length) {
        return Err(invalid.into());
    }
    let mut header = [0; HEADER_LEN];
    file.read_exact(&mut header)?;
    if &header[..MAGIC.len()] != MAGIC || header[MAGIC.len()..MAGIC.len() + KEY_LEN] != key.0 {
        return Err(invalid.into());
    }
    let metadata = &header[MAGIC.len() + KEY_LEN..DATA_OFFSET];
    let [source_width, source_height, width, height] =
        <[[u8; 4]; 4]>::try_from(metadata[..16].as_chunks::<4>().0)
            .unwrap()
            .map(u32::from_le_bytes);
    let layout = match metadata[16] {
        1 => SampleLayout::Gray,
        2 => SampleLayout::GrayAlpha,
        3 => SampleLayout::Rgb,
        4 => SampleLayout::Rgba,
        _ => return Err(invalid.into()),
    };
    if !valid_dims((source_width, source_height)) || width > source_width || height > source_height
    {
        return Err(invalid.into());
    }
    let bytes = pixel_bytes((width, height), layout)
        .filter(|&bytes| (HEADER_LEN + bytes) as u64 == length)
        .ok_or(invalid)?;
    let mut pixels = vec![0; bytes];
    file.read_exact(&mut pixels)?;
    if checksum(&header[..DATA_OFFSET], &pixels) != header[DATA_OFFSET..] {
        return Err(invalid.into());
    }
    Ok(Raster {
        source_width,
        source_height,
        image: ImageSamples {
            width,
            height,
            layout,
            bytes: pixels,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-image-disk-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn version(&self, name: &str) -> FileVersion {
            let path = self.0.join(name);
            FileVersion::from(&File::create(path).unwrap().metadata().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pixel() -> ImageSamples {
        ImageSamples {
            width: 1,
            height: 1,
            layout: SampleLayout::Rgb,
            bytes: vec![25, 74, 123],
        }
    }

    #[test]
    fn earlier_unmanaged_recipes_do_not_supply_managed_pixels() {
        let fixture = Fixture::new();
        let version = fixture.version("profiled");
        let cache = RasterCache::open(&fixture.0).unwrap();
        let format = PreviewFormat::Png;
        let mut old = Key::new(version, format, Recipe::ViewerOriginal);
        old.0[57] = 1;
        cache
            .write(&old, (1, 1), (1, 1), SampleLayout::Rgb, &[64, 64, 64])
            .unwrap();
        assert!(cache.load_original(version, format).is_none());
        cache.store_original(version, format, &pixel());
        assert_eq!(
            cache.load_original(version, format).unwrap().bytes,
            pixel().bytes
        );
    }

    #[test]
    fn png_pixels_survive_a_new_consumer_and_rebuild_after_corruption() {
        let fixture = Fixture::new();
        let version = fixture.version("source");
        let cache = RasterCache::open(&fixture.0).unwrap();
        let format = PreviewFormat::Png;
        cache.store_original(version, format, &pixel());
        drop(cache);
        let consumer = RasterCache::open(&fixture.0).unwrap();
        let size = PreviewSize::Fit {
            width: 80,
            height: 60,
        };
        let hit = consumer
            .load_preview(version, format, size, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(hit.image.rgba, [25, 74, 123, 255]);
        assert_eq!(hit.timings.backend, "disk-original");
        assert!(
            consumer
                .load_original(fixture.version("replacement"), format)
                .is_none()
        );
        let key = Key::new(version, format, Recipe::ViewerOriginal);
        let path = fixture.0.join(DIRECTORY).join(key.name());
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 0x10;
        fs::write(&path, bytes).unwrap();
        assert!(consumer.load_original(version, format).is_none());
        assert!(!path.exists());

        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&pixel().bytes)
                .unwrap();
        }
        let rebuilt = consumer
            .decode_preview(version, &encoded, format, size, &|| false)
            .unwrap();
        assert_eq!(rebuilt.image.rgba, [25, 74, 123, 255]);
        assert_eq!(
            consumer.load_original(version, format).unwrap().bytes,
            pixel().bytes
        );
    }

    #[test]
    fn entry_quota_eviction_preserves_recent_reads_and_skips_busy_writes() {
        let fixture = Fixture::new();
        let first = fixture.version("first");
        let second = fixture.version("second");
        let third = fixture.version("third");
        let mut cache = RasterCache::open(&fixture.0).unwrap();
        let format = PreviewFormat::Png;
        cache.max_entries = 2;
        cache.max_bytes = 2 * (HEADER_LEN + 3) as u64;
        cache.store_original(first, format, &pixel());
        cache.store_original(second, format, &pixel());
        let older = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for version in [first, second] {
            cache
                .open_file(
                    &Key::new(version, format, Recipe::ViewerOriginal).name(),
                    OFlags::RDONLY,
                )
                .unwrap()
                .set_modified(older)
                .unwrap();
        }
        assert!(cache.load_original(first, format).is_some());
        let lock = cache.lock().unwrap();
        cache.store_original(third, format, &pixel());
        drop(lock);
        assert!(cache.load_original(third, format).is_none());
        cache.store_original(third, format, &pixel());
        assert!(cache.load_original(third, format).is_some());
        assert!(cache.load_original(first, format).is_some());
        assert!(cache.load_original(second, format).is_none());
    }

    #[test]
    fn an_untrusted_directory_or_entry_never_exposes_target_bytes() {
        let fixture = Fixture::new();
        let version = fixture.version("source");
        let format = PreviewFormat::Png;
        let cache = RasterCache::open(&fixture.0).unwrap();
        let entry = fixture
            .0
            .join(DIRECTORY)
            .join(Key::new(version, format, Recipe::ViewerOriginal).name());
        let target = fixture.0.join("sentinel");
        fs::write(&target, b"other file").unwrap();
        symlink(&target, &entry).unwrap();
        assert!(cache.load_original(version, format).is_none());
        cache.store_original(version, format, &pixel());
        assert_eq!(fs::read(&target).unwrap(), b"other file");
        fs::set_permissions(fixture.0.join(DIRECTORY), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(RasterCache::open(&fixture.0).is_err());
        assert!(pixel_bytes((u32::MAX, u32::MAX), SampleLayout::Rgba).is_none());
    }

    #[test]
    fn jpeg_fitted_raster_uses_its_exact_recipe_and_no_space_preserves_decode() {
        let fixture = Fixture::new();
        let version = fixture.version("source");
        let mut cache = RasterCache::open(&fixture.0).unwrap();
        let bytes = include_bytes!("../tests/fixtures/preview-oriented-quadrants.jpg");
        let format = PreviewFormat::Jpeg;
        let original = decode_viewer_samples(bytes, format, &|| false).unwrap();
        cache.store_original(version, format, &original);
        let size = PreviewSize::Fit {
            width: 9,
            height: 14,
        };
        assert!(
            cache
                .load_preview(version, format, size, &|| false)
                .unwrap()
                .is_none()
        );
        let decoded = cache
            .decode_preview(version, bytes, format, size, &|| false)
            .unwrap();
        let fitted = cache
            .load_preview(version, format, size, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(decoded.image, fitted.image);
        assert_eq!(fitted.timings.backend, "disk-preview");
        assert_eq!(fitted.source_width, original.width);
        assert_eq!(fitted.source_height, original.height);

        let another = fixture.version("another");
        cache.max_bytes = 1;
        let decoded_without_space = cache
            .decode_preview(another, bytes, format, size, &|| false)
            .unwrap();
        assert_eq!(decoded_without_space.image, fitted.image);
        assert!(
            cache
                .load_preview(another, format, size, &|| false)
                .unwrap()
                .is_none()
        );
    }
}

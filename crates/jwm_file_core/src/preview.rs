mod wave;

pub use wave::{WAVE_PREVIEW_BYTE_LIMIT, WavePreview};

use crate::{Cancellation, DirectoryHandle, FileIdentity, FileKind};
pub use jwm_content_core::FileVersion as PreviewVersion;
use jwm_content_image::ImageDecodeError;
use jwm_content_image::disk_cache::RasterCache;
pub use jwm_content_image::{
    IMAGE_PREVIEW_BYTE_LIMIT, ImagePreview, PreviewDecodeTimings, PreviewFormat, SizedImagePreview,
};
use rustix::{
    fd::AsRawFd,
    fs::{self, FileType, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

pub const TEXT_PREVIEW_LIMIT: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewSize {
    Fit { width: u32, height: u32 },
    Original,
}

impl PreviewSize {
    fn shared(self) -> jwm_content_image::PreviewSize {
        match self {
            Self::Original => jwm_content_image::PreviewSize::Original,
            Self::Fit { width, height } => jwm_content_image::PreviewSize::Fit { width, height },
        }
    }

    pub fn dimensions(self, width: u32, height: u32) -> Result<(u32, u32), PreviewError> {
        Ok(self.shared().dimensions(width, height)?)
    }
}

impl From<ImageDecodeError> for PreviewError {
    fn from(error: ImageDecodeError) -> Self {
        match error {
            ImageDecodeError::NotStaticPng => Self::NotStaticPng,
            ImageDecodeError::NotJpeg => Self::NotJpeg,
            ImageDecodeError::ImageLimit => Self::ImageLimit,
            ImageDecodeError::ColorProfile => Self::ColorProfile,
            ImageDecodeError::Cancelled => Self::Cancelled,
        }
    }
}

/// Readable descriptor pinned to the validated, non-symlink regular file.
/// Cache hits must still obtain this handle to recheck identity and access.
pub struct PreviewSource {
    input: File,
    version: PreviewVersion,
}

impl PreviewSource {
    pub fn version(&self) -> PreviewVersion {
        self.version
    }

    pub fn clone_input(&self) -> io::Result<File> {
        self.input.try_clone()
    }

    /// Hash this validated descriptor without reopening its display path.
    pub fn sha256(mut self, cancel: &Cancellation) -> Result<crate::FileDigest, PreviewError> {
        self.verify(cancel)?;
        let expected = self.version.byte_len();
        let mut digest = crate::checksum::Sha256::new();
        let mut total = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        {
            let mut bounded = Read::by_ref(&mut self.input).take(expected.saturating_add(1));
            loop {
                ensure_active(cancel)?;
                let got = bounded.read(&mut buffer).map_err(PreviewError::Io)?;
                if got == 0 {
                    break;
                }
                total = total.saturating_add(got as u64);
                digest.update(&buffer[..got]);
            }
        }
        self.verify(cancel)?;
        if total != expected {
            return Err(PreviewError::Changed);
        }
        Ok(crate::FileDigest {
            sha256: digest.finalize(),
            bytes: total,
        })
    }

    pub fn read_text(self, cancel: &Cancellation) -> Result<TextPreview, PreviewError> {
        decode_preview_text(self.read(TEXT_PREVIEW_LIMIT, cancel)?)
    }

    pub fn image_disk_cache(&self) -> Option<ImageDiskCache> {
        RasterCache::for_user().map(|cache| ImageDiskCache {
            cache,
            version: self.version,
        })
    }

    pub fn verify(&self, cancel: &Cancellation) -> Result<(), PreviewError> {
        ensure_active(cancel)?;
        if PreviewVersion::from(&self.input.metadata().map_err(PreviewError::Io)?) != self.version {
            return Err(PreviewError::Changed);
        }
        Ok(())
    }

    pub fn read_image_bytes(self, cancel: &Cancellation) -> Result<Vec<u8>, PreviewError> {
        ensure_active(cancel)?;
        if self.version.byte_len() > IMAGE_PREVIEW_BYTE_LIMIT as u64 {
            return Err(PreviewError::ImageLimit);
        }
        let content = self.read(IMAGE_PREVIEW_BYTE_LIMIT, cancel)?;
        if content.len() > IMAGE_PREVIEW_BYTE_LIMIT {
            return Err(PreviewError::ImageLimit);
        }
        Ok(content)
    }

    fn read(mut self, limit: usize, cancel: &Cancellation) -> Result<Vec<u8>, PreviewError> {
        let mut content =
            Vec::with_capacity(self.version.byte_len().min((limit + 1) as u64) as usize);
        let mut buffer = [0_u8; 8192];
        while content.len() <= limit {
            ensure_active(cancel)?;
            let cap = (limit + 1 - content.len()).min(buffer.len());
            let count = match self.input.read(&mut buffer[..cap]) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(PreviewError::Io)?,
            };
            if count == 0 {
                break;
            }
            content.extend_from_slice(&buffer[..count]);
        }
        self.verify(cancel)?;
        Ok(content)
    }
}

/// Image cache scoped to a version obtained through a verified file descriptor.
/// Callers revalidate the descriptor and its displayed location before use.
pub struct ImageDiskCache {
    cache: RasterCache,
    version: PreviewVersion,
}

impl ImageDiskCache {
    pub fn load(
        &self,
        format: PreviewFormat,
        size: PreviewSize,
        cancel: &Cancellation,
    ) -> Result<Option<SizedImagePreview>, PreviewError> {
        Ok(self
            .cache
            .load_preview(self.version, format, size.shared(), &|| {
                cancel.check().is_err()
            })?)
    }

    pub fn decode(
        &self,
        bytes: &[u8],
        format: PreviewFormat,
        size: PreviewSize,
        cancel: &Cancellation,
    ) -> Result<SizedImagePreview, PreviewError> {
        Ok(self
            .cache
            .decode_preview(self.version, bytes, format, size.shared(), &|| {
                cancel.check().is_err()
            })?)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct TextPreview {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum PreviewError {
    InvalidName,
    Changed,
    NotRegular,
    NotText,
    NotStaticPng,
    NotJpeg,
    NotPcmWave,
    WaveLimit,
    ImageLimit,
    ColorProfile,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => out.write_str("expected one file name"),
            Self::Changed => out.write_str("preview source moved or changed"),
            Self::NotRegular => out.write_str("only regular files can be previewed"),
            Self::NotText => out.write_str("not a supported plain UTF-8 text file"),
            Self::NotStaticPng => out.write_str("not a supported static PNG"),
            Self::NotJpeg => out.write_str("not a supported JPEG"),
            Self::NotPcmWave => out.write_str("not a supported 16- or 24-bit PCM WAVE file"),
            Self::WaveLimit => out.write_str("WAVE exceeds quick preview size limits"),
            Self::ImageLimit => out.write_str("image exceeds quick preview size limits"),
            Self::ColorProfile => out.write_str("could not convert embedded image colors"),
            Self::Cancelled => out.write_str("preview cancelled"),
            Self::Io(err) => err.fmt(out),
        }
    }
}

impl std::error::Error for PreviewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

fn ensure_active(cancel: &Cancellation) -> Result<(), PreviewError> {
    cancel.check().map_err(|_| PreviewError::Cancelled)
}

fn io_error(error: Errno) -> PreviewError {
    PreviewError::Io(error.into())
}

/// Decode a UTF-8 preview prefix. Read up to `TEXT_PREVIEW_LIMIT + 1` bytes
/// to distinguish a complete prefix from a truncated file.
pub fn decode_preview_text(mut bytes: Vec<u8>) -> Result<TextPreview, PreviewError> {
    let truncated = bytes.len() > TEXT_PREVIEW_LIMIT;
    bytes.truncate(TEXT_PREVIEW_LIMIT);
    if bytes
        .iter()
        .any(|byte| *byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t'))
        || bytes.contains(&0x7f)
    {
        return Err(PreviewError::NotText);
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let edge = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(edge);
            String::from_utf8(bytes).map_err(|_| PreviewError::NotText)?
        }
        Err(_) => return Err(PreviewError::NotText),
    };
    Ok(TextPreview { text, truncated })
}

impl DirectoryHandle {
    /// Read a capped plain-text preview without following a child symlink.
    /// No content is interpreted as markup or loaded through an external API.
    pub fn read_text_preview(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<TextPreview, PreviewError> {
        self.open_preview_source(displayed_parent, name, expected, cancel)?
            .read_text(cancel)
    }

    /// Read a capped raw byte slice for safe hex preview without following symlinks.
    pub fn read_hex_preview(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<(Vec<u8>, bool), PreviewError> {
        let mut bytes = self
            .open_preview_source(displayed_parent, name, expected, cancel)?
            .read(limit, cancel)?;
        let truncated = bytes.len() > limit;
        if truncated {
            bytes.truncate(limit);
        }
        Ok((bytes, truncated))
    }

    /// Read a bounded, render-only WAVE preview from the pinned regular file.
    pub fn read_wave_preview(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<WavePreview, PreviewError> {
        let source = self.open_preview_source(displayed_parent, name, expected, cancel)?;
        if source.version.byte_len() > WAVE_PREVIEW_BYTE_LIMIT as u64 {
            return Err(PreviewError::WaveLimit);
        }
        let bytes = source.read(WAVE_PREVIEW_BYTE_LIMIT, cancel)?;
        wave::decode(&bytes, cancel)
    }

    pub fn read_png_preview(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<ImagePreview, PreviewError> {
        let bytes = self
            .open_preview_source(displayed_parent, name, expected, cancel)?
            .read_image_bytes(cancel)?;
        Ok(decode_preview_image(&bytes, PreviewFormat::Png, PreviewSize::Original, cancel)?.image)
    }

    pub fn read_jpeg_preview(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<ImagePreview, PreviewError> {
        let bytes = self
            .open_preview_source(displayed_parent, name, expected, cancel)?
            .read_image_bytes(cancel)?;
        Ok(decode_preview_image(&bytes, PreviewFormat::Jpeg, PreviewSize::Original, cancel)?.image)
    }

    pub fn open_preview_source(
        &self,
        displayed_parent: &Path,
        name: &OsStr,
        expected: FileIdentity,
        cancel: &Cancellation,
    ) -> Result<PreviewSource, PreviewError> {
        ensure_active(cancel)?;
        if !crate::mkdir::single_name(name) {
            return Err(PreviewError::InvalidName);
        }
        let current = Self::open(displayed_parent).map_err(PreviewError::Io)?;
        if current.identity() != self.identity() {
            return Err(PreviewError::Changed);
        }
        let pin = fs::openat(
            &self.fd,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let stat = fs::fstat(&pin).map_err(io_error)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(PreviewError::NotRegular);
        }
        if stat.st_ino != expected.inode || stat.st_dev != expected.device {
            return Err(PreviewError::Changed);
        }
        let reopened = fs::open(
            format!("/proc/self/fd/{}", pin.as_raw_fd()),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io_error)?;
        let input = File::from(reopened);
        let version = PreviewVersion::from(&input.metadata().map_err(PreviewError::Io)?);
        if version.identity() != (expected.device, expected.inode) {
            return Err(PreviewError::Changed);
        }
        Ok(PreviewSource { input, version })
    }
}

/// Open a read-only preview descriptor from an indexed observation. Both
/// the route and the identity of the ordinary file are checked within the
/// witnessed root and mount before returning the pinned descriptor.
pub fn open_indexed_preview(
    root: &Path,
    root_identity: FileIdentity,
    relative: &Path,
    parent_identity: FileIdentity,
    item_identity: FileIdentity,
    cancel: &Cancellation,
) -> Result<PreviewSource, PreviewError> {
    ensure_active(cancel)?;
    let parent = crate::index_walk::open_indexed_parent(
        root,
        root_identity,
        relative,
        parent_identity,
        item_identity,
        FileKind::Regular,
        cancel,
    )
    .map_err(|_| PreviewError::Changed)?;
    let name = relative.file_name().ok_or(PreviewError::InvalidName)?;
    let displayed = root.join(relative);
    let source = parent.open_preview_source(
        displayed.parent().ok_or(PreviewError::InvalidName)?,
        name,
        item_identity,
        cancel,
    )?;
    crate::validate_indexed_regular(
        root,
        root_identity,
        relative,
        parent_identity,
        item_identity,
        cancel,
    )
    .map_err(|_| PreviewError::Changed)?;
    source.verify(cancel)?;
    Ok(source)
}

pub fn decode_preview_image(
    bytes: &[u8],
    format: PreviewFormat,
    size: PreviewSize,
    cancel: &Cancellation,
) -> Result<SizedImagePreview, PreviewError> {
    Ok(jwm_content_image::decode_preview_image(
        bytes,
        format,
        size.shared(),
        &|| cancel.check().is_err(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preview_bounds_input_and_drops_only_truncated_utf8_tail() {
        let mut content = vec![b'a'; TEXT_PREVIEW_LIMIT - 1];
        content.extend("你好".as_bytes());
        let preview = decode_preview_text(content).unwrap();
        assert!(preview.truncated);
        assert_eq!(preview.text.len(), TEXT_PREVIEW_LIMIT - 1);
        for bytes in [vec![0, b'a'], vec![0xff], vec![0xe4]] {
            assert!(matches!(
                decode_preview_text(bytes),
                Err(PreviewError::NotText)
            ));
        }
        assert_eq!(
            decode_preview_text("Markdown # title".into()).unwrap().text,
            "Markdown # title"
        );
    }
}

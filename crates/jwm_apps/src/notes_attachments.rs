//! Content-addressed, private, descriptor-pinned notebook attachments.
use super::storage::{anchored, child, private, rename};
use image::ImageEncoder;
use jwm_content_core::FileVersion;
use pulldown_cmark::{Event, Parser, Tag};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path},
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const TOTAL_OBJECTS: usize = 1024;
const PREVIEW: usize = 32 * 1024;
const DIRECTORY: &str = ".jwm-attachments";

pub(super) struct PinnedSource {
    file: File,
    version: FileVersion,
    pub label: String,
}
impl PinnedSource {
    pub fn open(path: &Path) -> Result<Self, String> {
        let selected = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !selected.is_file() || selected.len() > MAX_BYTES {
            return Err("请选择不超过 64 MiB 的普通附件文件。".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| e.to_string())?;
        let opened = file.metadata().map_err(|e| e.to_string())?;
        if !opened.is_file() || FileVersion::from(&opened) != FileVersion::from(&selected) {
            return Err("附件源在打开期间已被替换。".into());
        }
        let label = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        Ok(Self {
            file,
            version: FileVersion::from(&opened),
            label,
        })
    }
}
struct Store {
    root: File,
    directory: File,
    lock: File,
}
impl Store {
    fn open(root: &Path, identity: (u64, u64), create: bool) -> Result<Self, String> {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)
            .map_err(|e| e.to_string())?;
        if FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?).identity() != identity
        {
            return Err("笔记本目录已被替换。".into());
        }
        let directory = child(&opened, DIRECTORY, create)?;
        if create {
            opened.sync_all().map_err(|e| e.to_string())?;
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            // A portable notebook contains the objects without a runtime lock.
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(anchored(&directory, ".lock"))
            .map_err(|e| e.to_string())?;
        private(&lock.metadata().map_err(|e| e.to_string())?, false)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(attachment_lock_error(std::io::Error::last_os_error()));
        }
        Ok(Self {
            root: opened,
            directory,
            lock,
        })
    }
    fn usage(&self) -> Result<(usize, u64), String> {
        let mut count = 0;
        let mut bytes = 0;
        for entry in fs::read_dir(anchored(&self.directory, ".")).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if valid_digest(&name) || name.starts_with(".pending-") {
                let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
                private(&metadata, false)?;
                if metadata.len() > MAX_BYTES {
                    return Err("附件存储包含超出 64 MiB 的对象，已保留。".into());
                }
                count += 1;
                bytes += metadata.len();
                if count >= TOTAL_OBJECTS || bytes >= TOTAL_BYTES {
                    return Ok((count, bytes));
                }
            }
        }
        Ok((count, bytes))
    }
    fn object(&self, digest: &str) -> Result<(File, FileVersion), String> {
        open_object(&self.directory, digest)
    }
}

fn open_object(directory: &File, digest: &str) -> Result<(File, FileVersion), String> {
    if !valid_digest(digest) {
        return Err("附件摘要无效。".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(anchored(directory, digest))
        .map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    private(&metadata, false)?;
    if metadata.len() > MAX_BYTES {
        return Err("附件超过读取上限。".into());
    }
    Ok((file, FileVersion::from(&metadata)))
}

impl Drop for Store {
    fn drop(&mut self) {
        // The owning operation has ended. A concurrent fork may still hold a
        // duplicate of this open file description until exec or close, so
        // closing only our descriptor needlessly extends the exclusive lock.
        // Unlock explicitly here; close remains the fallback on an OS error.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn attachment_lock_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::WouldBlock {
        "附件存储正在更新，请稍后重试。".into()
    } else {
        format!("附件存储锁定失败：{error}")
    }
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn stream_until(
    file: &File,
    version: FileVersion,
    cancelled: &AtomicBool,
    mut chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(String, Vec<u8>), String> {
    if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version {
        return Err("附件内容已改变。".into());
    }
    let mut buffer = [0_u8; 64 * 1024];
    let mut offset = 0;
    let mut hash = Sha256::new();
    let mut preview = Vec::new();
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err("附件任务已取消。".into());
        }
        let count = file
            .read_at(&mut buffer, offset)
            .map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        offset += count as u64;
        if offset > MAX_BYTES || offset > version.byte_len() {
            return Err("附件实际内容超过初始大小或 64 MiB 上限。".into());
        }
        hash.update(&buffer[..count]);
        preview.extend_from_slice(&buffer[..count.min(PREVIEW.saturating_sub(preview.len()))]);
        chunk(&buffer[..count])?;
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("附件任务已取消。".into());
    }
    if offset != version.byte_len()
        || FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version
    {
        return Err("附件在读取期间已修改。".into());
    }
    Ok((format!("{:x}", hash.finalize()), preview))
}

#[cfg(test)]
fn stream(
    file: &File,
    version: FileVersion,
    chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(String, Vec<u8>), String> {
    stream_until(file, version, &AtomicBool::new(false), chunk)
}

pub(super) fn import(
    root: &Path,
    identity: (u64, u64),
    source: &PinnedSource,
) -> Result<String, String> {
    import_until(root, identity, source, &AtomicBool::new(false))
}

/// Encode RGBA received from the clipboard on the attachment worker. No
/// temporary pathname is published, and the normal store owns deduplication.
pub(super) fn import_clipboard(
    root: &Path,
    identity: (u64, u64),
    image: arboard::ImageData<'static>,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    const MAX_PIXELS: usize = 16 * 1024 * 1024;
    if cancelled.load(Ordering::Relaxed) {
        return Err("图片粘贴已取消。".into());
    }
    let pixels = image
        .width
        .checked_mul(image.height)
        .filter(|&pixels| pixels > 0 && pixels <= MAX_PIXELS);
    if image.width > 16384
        || image.height > 16384
        || pixels.and_then(|pixels| pixels.checked_mul(4)) != Some(image.bytes.len())
    {
        return Err("剪贴板图片尺寸或像素无效，最多支持 1600 万像素。".into());
    }
    // SAFETY: memfd_create returns a newly owned descriptor without a pathname.
    let fd = unsafe {
        libc::memfd_create(
            c"jwm-notes-clipboard".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(format!(
            "无法创建图片编码缓冲区：{}",
            io::Error::last_os_error()
        ));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    let writer = ClipboardWriter {
        file: &mut file,
        cancelled,
        written: 0,
    };
    image::codecs::png::PngEncoder::new_with_quality(
        writer,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    )
    .write_image(
        &image.bytes,
        image.width as u32,
        image.height as u32,
        image::ExtendedColorType::Rgba8,
    )
    .map_err(|error| format!("无法编码剪贴板图片：{error}"))?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("图片粘贴已取消。".into());
    }
    // The hash and the second streaming pass read the same immutable bytes.
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(format!(
            "无法封存图片编码缓冲区：{}",
            io::Error::last_os_error()
        ));
    }
    let version = FileVersion::from(&file.metadata().map_err(|error| error.to_string())?);
    let source = PinnedSource {
        file,
        version,
        label: "粘贴图片.png".into(),
    };
    import_until(root, identity, &source, cancelled)
}

struct ClipboardWriter<'a> {
    file: &'a mut File,
    cancelled: &'a AtomicBool,
    written: u64,
}

impl Write for ClipboardWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::other("图片粘贴已取消"));
        }
        if bytes.len() as u64 > MAX_BYTES.saturating_sub(self.written) {
            return Err(io::Error::other("PNG 编码超过 64 MiB 上限"));
        }
        let count = self.file.write(bytes)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) fn import_until(
    root: &Path,
    identity: (u64, u64),
    source: &PinnedSource,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let (digest, _) = stream_until(&source.file, source.version, cancelled, |_| Ok(()))?;
    let store = Store::open(root, identity, true)?;
    if anchored(&store.directory, &digest).exists()
        || anchored(&store.directory, &digest).is_symlink()
    {
        let (file, version) = store.object(&digest)?;
        if stream_until(&file, version, cancelled, |_| Ok(()))?.0 != digest {
            return Err("已有附件摘要不匹配，已保留。".into());
        }
        return Ok(digest);
    }
    let (count, bytes) = store.usage()?;
    if count >= TOTAL_OBJECTS || bytes + source.version.byte_len() > TOTAL_BYTES {
        return Err("附件存储达到 1024 个对象或 256 MiB 上限，当前笔记已保留。".into());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pending = format!(".pending-{}-{now}", std::process::id());
    let path = anchored(&store.directory, &pending);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| e.to_string())?;
    let pending_id = FileVersion::from(&file.metadata().map_err(|e| e.to_string())?).identity();
    let result = (|| {
        let copied = stream_until(&source.file, source.version, cancelled, |chunk| {
            file.write_all(chunk).map_err(|e| e.to_string())
        })?
        .0;
        if copied != digest {
            return Err("附件在复制期间改变，当前笔记已保留。".into());
        }
        file.sync_all().map_err(|e| e.to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o400))
            .and_then(|()| file.sync_all())
            .map_err(|e| e.to_string())?;
        rename(&store.directory, &pending, &digest)?;
        store.directory.sync_all().map_err(|e| e.to_string())?;
        store.root.sync_all().map_err(|e| e.to_string())?;
        Ok(digest)
    })();
    if result.is_err()
        && fs::symlink_metadata(&path)
            .ok()
            .is_some_and(|m| m.is_file() && FileVersion::from(&m).identity() == pending_id)
    {
        let _ = fs::remove_file(path);
    }
    result
}
fn prefix(root: &Path, note: &Path) -> Result<String, String> {
    let parent = note
        .parent()
        .ok_or("笔记没有父目录。")?
        .strip_prefix(root)
        .map_err(|_| "笔记不在当前笔记本内。")?;
    let mut result = String::new();
    for component in parent.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err("笔记路径无效。".into());
        }
        result.push_str("../");
    }
    result.push_str(DIRECTORY);
    result.push('/');
    Ok(result)
}
/// Resolve only this note's authored attachment prefix. This helper performs
/// no I/O, including for parent-relative links in a nested notebook directory.
pub(crate) fn image_digest(root: &Path, note: &Path, destination: &str) -> Option<String> {
    let prefix = prefix(root, note).ok()?;
    let destination = destination.strip_prefix("./").unwrap_or(destination);
    destination
        .strip_prefix(&prefix)
        .filter(|digest| valid_digest(digest))
        .map(str::to_owned)
}

/// Hash the pinned object before handing it to a native image decoder.
pub(crate) fn verified_image(
    root: &Path,
    identity: (u64, u64),
    digest: &str,
    cancelled: &AtomicBool,
) -> Result<(File, FileVersion), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("图片预览已取消。".into());
    }
    if !valid_digest(digest) {
        return Err("附件摘要无效。".into());
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(|error| error.to_string())?;
    let metadata = directory.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_dir() || FileVersion::from(&metadata).identity() != identity {
        return Err("笔记本目录已被替换。".into());
    }
    // The notebook itself can be a shared directory such as /tmp. Only the
    // attachment subdirectory and its objects require private ownership.
    // Preview reads existing immutable objects without creating a lock file or
    // competing with an attachment import for the store's exclusive lock.
    let objects = child(&directory, DIRECTORY, false)?;
    let object_directory =
        FileVersion::from(&objects.metadata().map_err(|error| error.to_string())?).identity();
    let (file, version) = open_object(&objects, digest)?;
    if stream_until(&file, version, cancelled, |_| Ok(()))?.0 != digest {
        return Err("图片附件摘要校验失败。".into());
    }
    let named_root = fs::symlink_metadata(root).map_err(|error| error.to_string())?;
    let named_directory =
        fs::symlink_metadata(anchored(&directory, DIRECTORY)).map_err(|error| error.to_string())?;
    let named_object =
        fs::symlink_metadata(anchored(&objects, digest)).map_err(|error| error.to_string())?;
    private(&named_directory, true)?;
    private(&named_object, false)?;
    if !named_root.is_dir()
        || FileVersion::from(&named_root).identity() != identity
        || FileVersion::from(&named_directory).identity() != object_directory
        || FileVersion::from(&named_object) != version
    {
        return Err("图片附件在读取期间已被替换。".into());
    }
    Ok((file, version))
}

pub(super) fn markdown(
    root: &Path,
    note: &Path,
    digest: &str,
    label: &str,
) -> Result<String, String> {
    if !valid_digest(digest) {
        return Err("附件摘要无效。".into());
    }
    let mut escaped = String::new();
    for character in label.chars() {
        if character.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(if character.is_control() {
            ' '
        } else {
            character
        });
    }
    let image = if crate::image_path(Path::new(label)) {
        "!"
    } else {
        ""
    };
    Ok(format!(
        "{image}[{escaped}](<{}{digest}>)",
        prefix(root, note)?
    ))
}
pub(super) fn reference(
    root: &Path,
    note: &Path,
    text: &str,
    cursor: usize,
) -> Option<(String, String)> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let mut label = String::new();
    let mut selected = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. })
                if range.start <= cursor && cursor <= range.end =>
            {
                if let Some(digest) = image_digest(root, note, &dest_url) {
                    selected = Some(digest);
                    label.clear();
                }
            }
            Event::Text(text) | Event::Code(text) if selected.is_some() => label.push_str(&text),
            Event::End(pulldown_cmark::TagEnd::Link | pulldown_cmark::TagEnd::Image)
                if selected.is_some() =>
            {
                break;
            }
            _ => (),
        }
    }
    selected.map(|digest| (digest, label))
}
pub(crate) struct Preview {
    pub title: String,
    pub body: String,
    pub digest: String,
    pub bytes: u64,
    file: File,
    version: FileVersion,
}

impl Preview {
    /// Hand off the descriptor whose bytes were hashed, never a path from the link label.
    pub(crate) fn into_media(self) -> Result<crate::notes_media::MediaPreview, String> {
        crate::notes_media::MediaPreview::from_verified(
            Path::new(&self.title),
            self.file,
            self.version,
        )
    }
}
pub(super) fn preview(
    root: &Path,
    identity: (u64, u64),
    digest: &str,
    label: String,
) -> Result<Preview, String> {
    preview_until(root, identity, digest, label, &AtomicBool::new(false))
}

pub(super) fn preview_until(
    root: &Path,
    identity: (u64, u64),
    digest: &str,
    label: String,
    cancelled: &AtomicBool,
) -> Result<Preview, String> {
    let store = Store::open(root, identity, false)?;
    let (file, version) = store.object(digest)?;
    let (actual, bytes) = stream_until(&file, version, cancelled, |_| Ok(()))?;
    if actual != digest {
        return Err("附件摘要校验失败，当前笔记已保留。".into());
    }
    let body = if !bytes.contains(&0) {
        match std::str::from_utf8(&bytes) {
            Ok(text) => Some(text.to_owned()),
            Err(error) if error.error_len().is_none() => {
                Some(String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned())
            }
            _ => None,
        }
    } else {
        None
    };
    let body = body.unwrap_or_else(|| {
        bytes[..bytes.len().min(256)]
            .chunks(16)
            .enumerate()
            .map(|(index, row)| {
                format!(
                    "{:08x}  {}",
                    index * 16,
                    row.iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(Preview {
        title: label,
        body,
        digest: digest.into(),
        bytes: version.byte_len(),
        version,
        file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-attachments-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn identity(&self) -> (u64, u64) {
            FileVersion::from(&self.0.metadata().unwrap()).identity()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn clipboard_image() -> arboard::ImageData<'static> {
        arboard::ImageData {
            width: 2,
            height: 2,
            bytes: std::borrow::Cow::Owned(vec![
                255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0, 255, 255, 255, 255,
            ]),
        }
    }

    #[test]
    fn clipboard_png_roundtrips_pixels_deduplicates_and_keeps_private_storage() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        let digest = import_clipboard(
            &fixture.0,
            fixture.identity(),
            clipboard_image(),
            &cancelled,
        )
        .unwrap();
        let bytes = fs::read(fixture.0.join(DIRECTORY).join(&digest)).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap().into_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(
            decoded.as_raw().as_slice(),
            clipboard_image().bytes.as_ref()
        );
        assert_eq!(digest, format!("{:x}", Sha256::digest(&bytes)));
        assert_eq!(
            import_clipboard(
                &fixture.0,
                fixture.identity(),
                clipboard_image(),
                &cancelled
            )
            .unwrap(),
            digest
        );
        let object = fixture.0.join(DIRECTORY).join(&digest);
        assert_eq!(object.metadata().unwrap().mode() & 0o777, 0o400);
        assert!(
            !fs::read_dir(fixture.0.join(DIRECTORY))
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".pending-"))
        );
        let store = Store::open(&fixture.0, fixture.identity(), false).unwrap();
        assert_eq!(store.usage().unwrap(), (1, bytes.len() as u64));
        // Native preview can read an existing object during an import lock.
        let (_, version) =
            verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).unwrap();
        assert_eq!(version.byte_len(), bytes.len() as u64);
        drop(store);
        fs::remove_file(fixture.0.join(DIRECTORY).join(".lock")).unwrap();
        verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).unwrap();
        assert!(!fixture.0.join(DIRECTORY).join(".lock").exists());
        fs::set_permissions(&fixture.0, fs::Permissions::from_mode(0o777)).unwrap();
        verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).unwrap();
        assert!(!fixture.0.join(DIRECTORY).join(".lock").exists());
        assert!(verified_image(&fixture.0, (0, 0), &digest, &cancelled).is_err());
        fs::set_permissions(&object, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).is_err());
    }

    #[test]
    fn clipboard_invalid_and_cancelled_images_leave_no_attachment_store() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(true);
        assert!(
            import_clipboard(
                &fixture.0,
                fixture.identity(),
                clipboard_image(),
                &cancelled
            )
            .is_err()
        );
        cancelled.store(false, Ordering::Relaxed);
        let mut image = clipboard_image();
        image.width = usize::MAX;
        assert!(import_clipboard(&fixture.0, fixture.identity(), image, &cancelled).is_err());
        let mut image = clipboard_image();
        image.bytes = std::borrow::Cow::Owned(vec![0; 3]);
        assert!(import_clipboard(&fixture.0, fixture.identity(), image, &cancelled).is_err());
        assert!(!fixture.0.join(DIRECTORY).exists());
        let mut file = File::create(fixture.0.join("writer")).unwrap();
        let mut writer = ClipboardWriter {
            file: &mut file,
            cancelled: &cancelled,
            written: MAX_BYTES,
        };
        assert!(writer.write_all(b"overflow").is_err());
        writer.written = 0;
        cancelled.store(true, Ordering::Relaxed);
        assert!(writer.write_all(b"cancelled").is_err());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn image_references_are_portable_and_verified_reads_never_create_or_trust_replacements() {
        let fixture = Fixture::new();
        let note = fixture.0.join("nested/deeper/note.md");
        let digest = "ab".repeat(32);
        assert!(
            verified_image(
                &fixture.0,
                fixture.identity(),
                &digest,
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(!fixture.0.join(DIRECTORY).exists());
        for label in ["照片 [新].PNG", "image.jpg"] {
            let markdown = markdown(&fixture.0, &note, &digest, label).unwrap();
            assert!(markdown.starts_with("!["));
            assert_eq!(
                reference(&fixture.0, &note, &markdown, markdown.len()),
                Some((digest.clone(), label.into()))
            );
            let example = format!("`{markdown}`");
            assert!(reference(&fixture.0, &note, &example, example.len() - 1).is_none());
            let legacy = markdown.strip_prefix('!').unwrap();
            assert_eq!(
                reference(&fixture.0, &note, legacy, legacy.len()),
                Some((digest.clone(), label.into()))
            );
        }
        let target = format!("../../{DIRECTORY}/{digest}");
        assert_eq!(
            image_digest(&fixture.0, &note, &target),
            Some(digest.clone())
        );
        assert_eq!(
            image_digest(&fixture.0, &note, &format!("./{target}")),
            Some(digest.clone())
        );
        for invalid in [
            format!("../../../{DIRECTORY}/{digest}"),
            format!("../../{DIRECTORY}/{digest}/extra"),
            format!("../../{DIRECTORY}/{}", digest.to_uppercase()),
            format!("https://example.invalid/{digest}"),
            format!("../../{DIRECTORY}/../{digest}"),
        ] {
            assert!(image_digest(&fixture.0, &note, &invalid).is_none());
        }
        let cancelled = AtomicBool::new(false);
        let digest = import_clipboard(
            &fixture.0,
            fixture.identity(),
            clipboard_image(),
            &cancelled,
        )
        .unwrap();
        let object = fixture.0.join(DIRECTORY).join(&digest);
        fs::set_permissions(&object, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&object, b"changed bytes").unwrap();
        assert!(verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).is_err());
        fs::remove_file(&object).unwrap();
        std::os::unix::fs::symlink(fixture.0.join("outside"), &object).unwrap();
        assert!(verified_image(&fixture.0, fixture.identity(), &digest, &cancelled).is_err());
    }

    #[test]
    fn content_hash_dedup_private_reopen_and_standard_markdown_ranges() {
        let fixture = Fixture::new();
        let first = fixture.0.join("source [one].txt");
        let second = fixture.0.join("other.txt");
        let body = b"Owned attachment content\n";
        fs::write(&first, body).unwrap();
        fs::write(&second, body).unwrap();
        assert!(
            import_until(
                &fixture.0,
                fixture.identity(),
                &PinnedSource::open(&first).unwrap(),
                &AtomicBool::new(true)
            )
            .is_err()
        );
        assert!(!fixture.0.join(DIRECTORY).exists());
        let digest = import(
            &fixture.0,
            fixture.identity(),
            &PinnedSource::open(&first).unwrap(),
        )
        .unwrap();
        assert_eq!(digest, format!("{:x}", Sha256::digest(body)));
        assert_eq!(
            import(
                &fixture.0,
                fixture.identity(),
                &PinnedSource::open(&second).unwrap()
            )
            .unwrap(),
            digest
        );
        let store = Store::open(&fixture.0, fixture.identity(), false).unwrap();
        assert_eq!(store.usage().unwrap(), (1, body.len() as u64));
        drop(store);
        let object = fixture.0.join(DIRECTORY).join(&digest);
        assert_eq!(object.metadata().unwrap().mode() & 0o777, 0o400);
        assert_eq!(
            fixture.0.join(DIRECTORY).metadata().unwrap().mode() & 0o777,
            0o700
        );
        let nested = fixture.0.join("nested/note.md");
        let link = markdown(&fixture.0, &nested, &digest, "source [one].txt").unwrap();
        assert!(link.contains("../.jwm-attachments/"));
        assert_eq!(
            reference(&fixture.0, &nested, &link, link.len()),
            Some((digest.clone(), "source [one].txt".into()))
        );
        assert!(reference(&fixture.0, &nested, &format!("`{link}`"), link.len()).is_none());
        assert!(
            reference(
                &fixture.0,
                &nested,
                &format!("```\n{link}\n```"),
                link.len()
            )
            .is_none()
        );
        assert!(reference(&fixture.0, &nested, "[escape](<../../outside>)", 10).is_none());
        let opened = preview(&fixture.0, fixture.identity(), &digest, "owned".into()).unwrap();
        assert_eq!(opened.body, String::from_utf8(body.to_vec()).unwrap());
    }

    #[test]
    fn only_contention_is_reported_as_an_attachment_store_busy() {
        let busy = attachment_lock_error(std::io::Error::from_raw_os_error(libc::EWOULDBLOCK));
        assert_eq!(busy, "附件存储正在更新，请稍后重试。");
        for errno in [libc::EINTR, libc::EBADF, libc::ENOLCK] {
            let error = std::io::Error::from_raw_os_error(errno);
            let expected = error.to_string();
            let message = attachment_lock_error(error);
            assert_ne!(message, busy);
            assert!(message.contains(&expected));
        }
    }

    #[test]
    fn ended_store_releases_lock_even_with_inherited_description() {
        let fixture = Fixture::new();
        let store = Store::open(&fixture.0, fixture.identity(), true).unwrap();
        // dup shares the open file description just as a concurrent fork can.
        // Keep it alive across Store drop; a different open must still exclude
        // concurrent writers until the owning Store ends.
        let inherited = store.lock.try_clone().unwrap();
        let lock = fixture.0.join(DIRECTORY).join(".lock");
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock)
            .unwrap();
        assert_eq!(
            (
                contender.metadata().unwrap().dev(),
                contender.metadata().unwrap().ino()
            ),
            (
                inherited.metadata().unwrap().dev(),
                inherited.metadata().unwrap().ino()
            )
        );
        assert_ne!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(store);
        let reopened = Store::open(&fixture.0, fixture.identity(), false)
            .expect("ended Store must release its lock despite an inherited descriptor");
        drop(inherited);
        assert_ne!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(reopened);
        assert_eq!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
    }

    #[test]
    fn previews_portable_attachment_before_any_import() {
        let fixture = Fixture::new();
        let body = b"Exported notebook attachment\n";
        let digest = format!("{:x}", Sha256::digest(body));
        let directory = fixture.0.join(DIRECTORY);
        assert!(preview(&fixture.0, fixture.identity(), &digest, "exported".into()).is_err());
        assert!(!directory.exists());

        // A portable notebook ships its private digest object and relative
        // link, with the lock left for the first Notes session to create.
        let root = File::open(&fixture.0).unwrap();
        let objects = child(&root, DIRECTORY, true).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(anchored(&objects, &digest))
            .unwrap()
            .write_all(body)
            .unwrap();
        let lock = directory.join(".lock");
        assert!(!lock.exists());
        let note = fixture.0.join("Field Notes/experiment.md");
        let link = markdown(&fixture.0, &note, &digest, "exported [record]").unwrap();
        let (digest, title) = reference(&fixture.0, &note, &link, link.len()).unwrap();
        let opened = preview(&fixture.0, fixture.identity(), &digest, title).unwrap();
        assert_eq!(opened.title, "exported [record]");
        assert_eq!(opened.body.as_bytes(), body);
        assert_eq!(lock.metadata().unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn substitutions_and_in_place_source_mutation_are_rejected() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source.txt");
        fs::write(&source, b"selected").unwrap();
        let pinned = PinnedSource::open(&source).unwrap();
        let replacement = fixture.0.join("replacement");
        fs::write(&replacement, b"other").unwrap();
        fs::rename(replacement, &source).unwrap();
        let after_rename = FileVersion::from(&pinned.file.metadata().unwrap());
        let selection = import(&fixture.0, fixture.identity(), &pinned);
        // Renaming over a path can change the unlinked descriptor's ctime.
        // Import accepts exactly the pinned version and reads its descriptor.
        if after_rename == pinned.version {
            let digest = selection.unwrap();
            assert_eq!(digest, format!("{:x}", Sha256::digest(b"selected")));
            assert_eq!(
                fs::read(fixture.0.join(DIRECTORY).join(digest)).unwrap(),
                b"selected"
            );
        } else {
            assert!(selection.is_err());
            assert!(!fixture.0.join(DIRECTORY).exists());
        }
        assert_eq!(fs::read(&source).unwrap(), b"other");
        let mut oversized = OpenOptions::new().write(true).open(&source).unwrap();
        oversized.set_len(128 * 1024).unwrap();
        oversized.write_all(b"prefix").unwrap();
        drop(oversized);
        let pinned = PinnedSource::open(&source).unwrap();
        let mut changed = false;
        assert!(
            stream(&pinned.file, pinned.version, |_| {
                if !changed {
                    changed = true;
                    fs::write(&source, b"changed").unwrap();
                }
                Ok(())
            })
            .is_err()
        );
        fs::write(&source, b"owned").unwrap();
        let digest = import(
            &fixture.0,
            fixture.identity(),
            &PinnedSource::open(&source).unwrap(),
        )
        .unwrap();
        let outside = fixture.0.join("outside");
        fs::write(&outside, b"outside remains").unwrap();
        let object = fixture.0.join(DIRECTORY).join(&digest);
        fs::remove_file(&object).unwrap();
        std::os::unix::fs::symlink(&outside, &object).unwrap();
        assert!(preview(&fixture.0, fixture.identity(), &digest, "bad".into()).is_err());
        assert!(
            import(
                &fixture.0,
                fixture.identity(),
                &PinnedSource::open(&source).unwrap()
            )
            .is_err()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"outside remains");
        assert!(PinnedSource::open(&object).is_err());
    }
    #[test]
    fn sparse_oversized_source_and_full_store_leave_original_bytes_untouched() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&source)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(PinnedSource::open(&source).is_err());
        fs::write(&source, b"small").unwrap();
        let store = Store::open(&fixture.0, fixture.identity(), true).unwrap();
        for number in 0..4 {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(anchored(&store.directory, &format!("{number:064x}")))
                .unwrap()
                .set_len(MAX_BYTES)
                .unwrap();
        }
        drop(store);
        assert!(
            import(
                &fixture.0,
                fixture.identity(),
                &PinnedSource::open(&source).unwrap()
            )
            .is_err()
        );
        assert_eq!(fs::read(&source).unwrap(), b"small");
    }
}

//! Content-addressed, private, descriptor-pinned notebook attachments.
use super::storage::{anchored, child, private, rename};
use jwm_content_core::FileVersion;
use pulldown_cmark::{Event, Parser, Tag};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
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
        if !valid_digest(digest) {
            return Err("附件摘要无效。".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(anchored(&self.directory, digest))
            .map_err(|e| e.to_string())?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        private(&metadata, false)?;
        if metadata.len() > MAX_BYTES {
            return Err("附件超过读取上限。".into());
        }
        Ok((file, FileVersion::from(&metadata)))
    }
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
pub(super) fn markdown(
    root: &Path,
    note: &Path,
    digest: &str,
    label: &str,
) -> Result<String, String> {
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
    Ok(format!("[{escaped}](<{}{digest}>)", prefix(root, note)?))
}
pub(super) fn reference(
    root: &Path,
    note: &Path,
    text: &str,
    cursor: usize,
) -> Option<(String, String)> {
    let prefix = prefix(root, note).ok()?;
    let mut label = String::new();
    let mut selected = None;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::Link { dest_url, .. })
                if range.start <= cursor && cursor <= range.end =>
            {
                let target = dest_url.strip_prefix("./").unwrap_or(&dest_url);
                if let Some(digest) = target
                    .strip_prefix(&prefix)
                    .filter(|digest| valid_digest(digest))
                {
                    selected = Some(digest.to_owned());
                    label.clear();
                }
            }
            Event::Text(text) if selected.is_some() => label.push_str(&text),
            Event::End(pulldown_cmark::TagEnd::Link) if selected.is_some() => break,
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
    _file: File,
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
        _file: file,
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

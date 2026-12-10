//! Verified local sources for the knowledge workspace.

pub mod editor;
pub(crate) mod rename;

use jwm_content_core::FileVersion;
use jwm_file_core::{
    Cancellation, FileIdentity, PreviewError, PreviewSource, open_indexed_preview,
};
use rustix::fs::{self, AtFlags, CWD, Mode, OFlags, ResolveFlags, StatxFlags};
use std::{
    fmt,
    fs::File,
    io,
    os::unix::{ffi::OsStrExt, fs::FileExt},
    path::Path,
};

pub(crate) const WITHIN_ROOT: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

pub(crate) const METADATA_BYTES: usize = 56;
pub(crate) const FINGERPRINT_BYTES: usize = METADATA_BYTES + 32;

/// A filesystem observation, separate from a persistent knowledge document ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalIdentity {
    pub device: u64,
    pub inode: u64,
    pub birth_time: Option<(i64, u32)>,
}

impl LocalIdentity {
    pub(crate) const KEY_BYTES: usize = 29;

    /// Encode exact identity evidence for storage, including birth-time availability.
    pub fn key_bytes(self) -> [u8; Self::KEY_BYTES] {
        let mut bytes = [0; Self::KEY_BYTES];
        bytes[..8].copy_from_slice(&self.device.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.inode.to_le_bytes());
        if let Some((seconds, nanoseconds)) = self.birth_time {
            bytes[16] = 1;
            bytes[17..25].copy_from_slice(&seconds.to_le_bytes());
            bytes[25..].copy_from_slice(&nanoseconds.to_le_bytes());
        }
        bytes
    }

    pub(crate) fn file_identity(self) -> FileIdentity {
        FileIdentity {
            device: self.device,
            inode: self.inode,
        }
    }
}

pub(crate) fn source_fingerprint(
    version: FileVersion,
    digest: [u8; 32],
) -> [u8; FINGERPRINT_BYTES] {
    let mut fingerprint = [0; FINGERPRINT_BYTES];
    fingerprint[..METADATA_BYTES].copy_from_slice(&version.cache_key_bytes());
    fingerprint[METADATA_BYTES..].copy_from_slice(&digest);
    fingerprint
}

#[cfg(any(feature = "image-reader", feature = "pdf-reader"))]
pub(crate) fn same_fingerprinted_bytes(current: &[u8; FINGERPRINT_BYTES], captured: &[u8]) -> bool {
    captured.get(METADATA_BYTES..) == Some(&current[METADATA_BYTES..])
}

/// Bind to the exact fingerprint when the filesystem cannot distinguish inode reuse.
pub(crate) fn source_key(
    identity: LocalIdentity,
    fingerprint: &[u8; FINGERPRINT_BYTES],
) -> Vec<u8> {
    let mut key = identity.key_bytes().to_vec();
    if identity.birth_time.is_none() {
        key.extend_from_slice(fingerprint);
    }
    key
}

pub(crate) fn split_source_key(encoded: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let (identity, suffix) = encoded.split_at_checked(LocalIdentity::KEY_BYTES)?;
    match suffix.len() {
        0 => Some((identity, None)),
        FINGERPRINT_BYTES => Some((identity, Some(suffix))),
        _ => None,
    }
}

#[derive(Debug)]
pub struct LocalText {
    pub identity: LocalIdentity,
    pub version: FileVersion,
    pub text: String,
}

#[derive(Debug)]
pub enum LocalSourceError {
    InvalidPath,
    Changed,
    NotRegular,
    TooLarge { max_bytes: usize },
    NotText,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for LocalSourceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => out.write_str("invalid local knowledge source path"),
            Self::Changed => out.write_str("local knowledge source changed during verification"),
            Self::NotRegular => out.write_str("local knowledge source must be a regular file"),
            Self::TooLarge { max_bytes } => write!(out, "local text exceeds {max_bytes} bytes"),
            Self::NotText => out.write_str("local knowledge source is not UTF-8 text"),
            Self::Cancelled => out.write_str("local knowledge source read cancelled"),
            Self::Io(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for LocalSourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for LocalSourceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rustix::io::Errno> for LocalSourceError {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}

impl From<PreviewError> for LocalSourceError {
    fn from(error: PreviewError) -> Self {
        match error {
            PreviewError::Cancelled => Self::Cancelled,
            PreviewError::Io(error) => Self::Io(error),
            _ => Self::Changed,
        }
    }
}

pub(crate) fn file_identity(file: &File, version: FileVersion) -> LocalIdentity {
    let (device, inode) = version.identity();
    let birth_time = fs::statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME)
        .ok()
        .filter(|stat| stat.stx_mask & StatxFlags::BTIME.bits() != 0)
        .map(|stat| (stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec));
    LocalIdentity {
        device,
        inode,
        birth_time,
    }
}

pub(crate) fn open_root(root: &Path) -> Result<(File, LocalIdentity), LocalSourceError> {
    let tail = root
        .as_os_str()
        .as_bytes()
        .strip_prefix(b"/")
        .ok_or(LocalSourceError::InvalidPath)?;
    if !tail.is_empty() && !valid_relative(tail) {
        return Err(LocalSourceError::InvalidPath);
    }
    let file = File::from(fs::openat2(
        CWD,
        root,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let identity = file_identity(&file, FileVersion::from(&file.metadata()?));
    Ok((file, identity))
}

fn valid_relative(path: &[u8]) -> bool {
    path.split(|byte| *byte == b'/')
        .all(|component| !matches!(component, b"" | b"." | b"..") && !component.contains(&0))
}

/// Observe a selected absolute directory with no symlink components. Run on a worker.
pub fn root_identity(root: &Path) -> Result<LocalIdentity, LocalSourceError> {
    open_root(root).map(|(_, identity)| identity)
}

struct Witness {
    // Keep both inodes alive for the entire read, including the final path check.
    _parent: File,
    _leaf: File,
    parent_identity: FileIdentity,
    identity: LocalIdentity,
    version: FileVersion,
}

fn observe(root: &File, relative: &Path) -> Result<Witness, LocalSourceError> {
    let parent_path = relative.parent().ok_or(LocalSourceError::InvalidPath)?;
    let name = relative.file_name().ok_or(LocalSourceError::InvalidPath)?;
    let parent_path = if parent_path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent_path
    };
    let parent = File::from(fs::openat2(
        root,
        parent_path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )?);
    let (device, inode) = FileVersion::from(&parent.metadata()?).identity();
    let leaf = File::from(fs::openat2(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )?);
    let metadata = leaf.metadata()?;
    if !metadata.is_file() {
        return Err(LocalSourceError::NotRegular);
    }
    let version = FileVersion::from(&metadata);
    Ok(Witness {
        parent_identity: FileIdentity { device, inode },
        identity: file_identity(&leaf, version),
        version,
        _parent: parent,
        _leaf: leaf,
    })
}

/// Read a complete UTF-8 file from an explicitly observed root. Paths use
/// ordinary raw-byte components. The read stays on the root's mount, and
/// the route and metadata are checked afterwards. Run on a worker.
pub fn read_text(
    root: &Path,
    expected_root: LocalIdentity,
    relative: &Path,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    read(root, expected_root, relative, None, max_bytes, cancel)
}

/// Verify that the name still refers to the file selected in the Files view.
pub fn read_selected_text(
    root: &Path,
    expected_root: LocalIdentity,
    relative: &Path,
    expected_file: FileIdentity,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    read(
        root,
        expected_root,
        relative,
        Some(Binding::Selection(expected_file)),
        max_bytes,
        cancel,
    )
}

/// Read a previously recorded source. Compare its identity and optional exact
/// version with the path-only observation before opening a content descriptor.
/// Require a version for persisted bindings that lack filesystem birth time.
pub fn read_bound_text(
    root: &Path,
    expected_root: LocalIdentity,
    relative: &Path,
    expected_identity_key: &[u8],
    expected_version_key: Option<&[u8]>,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    read(
        root,
        expected_root,
        relative,
        Some(Binding::Saved {
            identity_key: expected_identity_key,
            version_key: expected_version_key,
        }),
        max_bytes,
        cancel,
    )
}

/// Read from the exact descriptor confirmed by the selected index hit.
#[cfg(feature = "text-index")]
pub(crate) fn read_indexed_text(
    root: &Path,
    expected_root: LocalIdentity,
    relative: &Path,
    source: PreviewSource,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    read(
        root,
        expected_root,
        relative,
        Some(Binding::Indexed(source)),
        max_bytes,
        cancel,
    )
}

pub(crate) enum Binding<'a> {
    Selection(FileIdentity),
    #[cfg(feature = "text-index")]
    Indexed(PreviewSource),
    Saved {
        identity_key: &'a [u8],
        version_key: Option<&'a [u8]>,
    },
}

impl Binding<'_> {
    fn matches(&self, witness: &Witness) -> bool {
        match self {
            Self::Selection(expected) => *expected == witness.identity.file_identity(),
            #[cfg(feature = "text-index")]
            Self::Indexed(source) => source.version() == witness.version,
            Self::Saved {
                identity_key,
                version_key,
            } => {
                *identity_key == witness.identity.key_bytes()
                    && version_key.map_or_else(
                        || witness.identity.birth_time.is_some(),
                        |key| key == witness.version.cache_key_bytes(),
                    )
            }
        }
    }
}

pub(crate) struct PinnedFile<'a> {
    root: &'a Path,
    expected_root: LocalIdentity,
    relative: &'a Path,
    _held_root: File,
    witness: Witness,
    source: PreviewSource,
}

impl PinnedFile<'_> {
    pub(crate) fn identity(&self) -> LocalIdentity {
        self.witness.identity
    }

    pub(crate) fn version(&self) -> FileVersion {
        self.witness.version
    }

    pub(crate) fn clone_input(&self) -> io::Result<File> {
        self.source.clone_input()
    }

    pub(crate) fn read_bytes(
        &self,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> Result<Vec<u8>, LocalSourceError> {
        let file = self.clone_input()?;
        let mut content = Vec::new();
        let mut buffer = [0; 8192];
        loop {
            cancel.check().map_err(|_| LocalSourceError::Cancelled)?;
            let remaining = max_bytes - content.len();
            let cap = remaining.saturating_add(1).min(buffer.len());
            let count = match file.read_at(&mut buffer[..cap], content.len() as u64) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            if count > remaining {
                return Err(LocalSourceError::TooLarge { max_bytes });
            }
            content.extend_from_slice(&buffer[..count]);
        }
        self.verify(cancel)?;
        if content.len() as u64 != self.version().byte_len() {
            return Err(LocalSourceError::Changed);
        }
        Ok(content)
    }

    pub(crate) fn read_text(
        &self,
        max_bytes: usize,
        cancel: &Cancellation,
    ) -> Result<LocalText, LocalSourceError> {
        let content = self.read_bytes(max_bytes, cancel)?;
        if content.contains(&0) {
            return Err(LocalSourceError::NotText);
        }
        Ok(LocalText {
            identity: self.identity(),
            version: self.version(),
            text: String::from_utf8(content).map_err(|_| LocalSourceError::NotText)?,
        })
    }

    /// Recheck both the held descriptor and the current named route before publishing data.
    pub(crate) fn verify(&self, cancel: &Cancellation) -> Result<(), LocalSourceError> {
        self.source.verify(cancel)?;
        let (current_root, identity) = open_root(self.root)?;
        if identity != self.expected_root {
            return Err(LocalSourceError::Changed);
        }
        let current = observe(&current_root, self.relative)?;
        if current.identity != self.witness.identity
            || current.parent_identity != self.witness.parent_identity
            || current.version != self.witness.version
        {
            return Err(LocalSourceError::Changed);
        }
        cancel.check().map_err(|_| LocalSourceError::Cancelled)
    }
}

pub(crate) fn pin<'a>(
    root: &'a Path,
    expected_root: LocalIdentity,
    relative: &'a Path,
    binding: Option<Binding<'_>>,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<PinnedFile<'a>, LocalSourceError> {
    if !valid_relative(relative.as_os_str().as_bytes()) {
        return Err(LocalSourceError::InvalidPath);
    }
    cancel.check().map_err(|_| LocalSourceError::Cancelled)?;
    let (held_root, current_root) = open_root(root)?;
    if current_root != expected_root {
        return Err(LocalSourceError::Changed);
    }
    let witness = observe(&held_root, relative)?;
    if binding
        .as_ref()
        .is_some_and(|binding| !binding.matches(&witness))
    {
        return Err(LocalSourceError::Changed);
    }
    if witness.version.byte_len() > max_bytes as u64 {
        return Err(LocalSourceError::TooLarge { max_bytes });
    }
    let source = match binding {
        #[cfg(feature = "text-index")]
        Some(Binding::Indexed(source)) => source,
        _ => open_indexed_preview(
            root,
            expected_root.file_identity(),
            relative,
            witness.parent_identity,
            witness.identity.file_identity(),
            cancel,
        )?,
    };
    if source.version() != witness.version {
        return Err(LocalSourceError::Changed);
    }
    source.verify(cancel)?;
    Ok(PinnedFile {
        root,
        expected_root,
        relative,
        _held_root: held_root,
        witness,
        source,
    })
}

fn read(
    root: &Path,
    expected_root: LocalIdentity,
    relative: &Path,
    binding: Option<Binding<'_>>,
    max_bytes: usize,
    cancel: &Cancellation,
) -> Result<LocalText, LocalSourceError> {
    let pinned = pin(root, expected_root, relative, binding, max_bytes, cancel)?;
    pinned.read_text(max_bytes, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        fs,
        os::unix::{ffi::OsStrExt, fs::symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "jwm-knowledge-local-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn read(&self, relative: &Path, max_bytes: usize) -> Result<LocalText, LocalSourceError> {
            read_text(
                &self.0,
                root_identity(&self.0).unwrap(),
                relative,
                max_bytes,
                &Cancellation::default(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn reads_complete_utf8_with_a_raw_filename_and_reports_its_version() {
        let fixture = Fixture::new();
        let name = Path::new(OsStr::from_bytes(b"references/\xff.md"));
        fs::create_dir(fixture.0.join("references")).unwrap();
        let path = fixture.0.join(name);
        let text = "# 研究\r\n\tExact bytes\r\n";
        fs::write(&path, text).unwrap();
        let document = fixture.read(name, text.len()).unwrap();
        assert_eq!(document.text, text);
        assert_eq!(
            document.version,
            FileVersion::from(&fs::metadata(&path).unwrap())
        );
        assert_eq!(
            (document.identity.device, document.identity.inode),
            document.version.identity()
        );
        fs::rename(&path, fixture.0.join("old.md")).unwrap();
        fs::write(&path, text).unwrap();
        let replacement = fixture.read(name, text.len()).unwrap();
        assert_ne!(
            replacement.identity.key_bytes(),
            document.identity.key_bytes()
        );
        assert_ne!(replacement.version, document.version);
        fs::write(&path, "A longer revision\n").unwrap();
        let edited = fixture.read(name, 100).unwrap();
        assert_eq!(edited.identity, replacement.identity);
        assert_ne!(edited.version, replacement.version);
    }

    #[test]
    fn rejects_symlinks_nonregular_members_and_an_observed_root_replacement() {
        let fixture = Fixture::new();
        let root = fixture.0.join("root");
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("note.md"), "Example").unwrap();
        symlink(&root, fixture.0.join("alias")).unwrap();
        symlink("note.md", root.join("link.md")).unwrap();
        rustix::fs::mkfifoat(CWD, root.join("pipe.txt"), Mode::RUSR | Mode::WUSR).unwrap();
        assert!(root_identity(&fixture.0.join("alias")).is_err());
        assert!(root_identity(&fixture.0.join("alias/subdir")).is_err());
        assert!(fixture.read(Path::new("alias/note.md"), 1024).is_err());
        for path in ["root/link.md", "root/pipe.txt", "root"] {
            assert!(matches!(
                fixture.read(Path::new(path), 1024),
                Err(LocalSourceError::NotRegular)
            ));
        }
        let witnessed = root_identity(&root).unwrap();
        fs::rename(&root, fixture.0.join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("note.md"), "Example").unwrap();
        assert!(matches!(
            read_text(
                &root,
                witnessed,
                Path::new("note.md"),
                1024,
                &Cancellation::default()
            ),
            Err(LocalSourceError::Changed)
        ));
    }

    #[test]
    fn refuses_oversized_binary_and_escaping_sources() {
        let fixture = Fixture::new();
        let path = fixture.0.join("document.txt");
        fs::write(&path, "abc中文").unwrap();
        assert!(matches!(
            fixture.read(Path::new("document.txt"), 8),
            Err(LocalSourceError::TooLarge { max_bytes: 8 })
        ));
        for data in [&b"example\0"[..], &b"\xff"[..]] {
            fs::write(&path, data).unwrap();
            assert!(matches!(
                fixture.read(Path::new("document.txt"), 64),
                Err(LocalSourceError::NotText)
            ));
        }
        for path in [
            "",
            "../document.txt",
            "/etc/passwd",
            "document.txt/",
            "folder/./document.txt",
            "folder//document.txt",
        ] {
            assert!(matches!(
                fixture.read(Path::new(path), 64),
                Err(LocalSourceError::InvalidPath)
            ));
        }
    }

    #[test]
    fn a_bound_read_refuses_a_replacement_or_stale_revision_before_reading_contents() {
        let fixture = Fixture::new();
        let relative = Path::new("note.md");
        let path = fixture.0.join(relative);
        fs::write(&path, "abc").unwrap();
        let original = fixture.read(relative, 64).unwrap();
        let root = root_identity(&fixture.0).unwrap();
        let cancel = Cancellation::default();
        let read_original = |max_bytes| {
            read_bound_text(
                &fixture.0,
                root,
                relative,
                &original.identity.key_bytes(),
                Some(&original.version.cache_key_bytes()),
                max_bytes,
                &cancel,
            )
        };
        assert_eq!(read_original(3).unwrap().text, "abc");
        fs::write(&path, "changed in place").unwrap();
        assert!(matches!(read_original(3), Err(LocalSourceError::Changed)));
        if original.identity.birth_time.is_some() {
            let updated = read_bound_text(
                &fixture.0,
                root,
                relative,
                &original.identity.key_bytes(),
                None,
                64,
                &cancel,
            )
            .unwrap();
            assert_eq!(updated.identity, original.identity);
            assert_eq!(updated.text, "changed in place");
        }
        fs::rename(&path, fixture.0.join("old.md")).unwrap();
        fs::write(&path, "a replacement").unwrap();
        assert!(matches!(
            read_bound_text(
                &fixture.0,
                root,
                relative,
                &original.identity.key_bytes(),
                None,
                3,
                &cancel,
            ),
            Err(LocalSourceError::Changed)
        ));
    }
}

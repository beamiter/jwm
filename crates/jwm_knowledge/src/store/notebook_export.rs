//! Export the managed Notes tree in the format Notes already opens.

#[cfg(test)]
#[path = "notebook_export_tests.rs"]
mod tests;

use super::{PendingBundle, Result, StoreError, check, hex, private_directory, private_file};
use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use rustix::{
    fs::{self as unix, Dir, Mode, OFlags, ResolveFlags},
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{File, Metadata, TryLockError},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const HISTORY: &str = ".jwm-history";
const ATTACHMENTS: &str = ".jwm-attachments";
const NOTE_LIMIT: u64 = 8 * 1024 * 1024;
const ATTACHMENT_LIMIT: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;
const MAX_DEPTH: usize = 32;
const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NotebookExportSummary {
    pub notes: usize,
    pub attachments: usize,
    pub history_versions: usize,
    pub bytes_copied: u64,
}

/// Copy a local managed Notes notebook into a new directory. Its note paths,
/// managed attachment objects and version history remain readable by Notes.
pub fn export_notebook(
    source: &Path,
    destination: &Path,
    cancel: &Cancellation,
) -> Result<NotebookExportSummary> {
    check(cancel)?;
    let source = std::path::absolute(source)?;
    let root = open_root(&source)?;
    let destination = std::path::absolute(destination)?;
    let parent = destination
        .parent()
        .ok_or(StoreError::Invalid("Choose a new notebook directory"))?;
    let bundle = PendingBundle::in_parent(&destination, open_root(parent)?)?;
    let _locks = [
        lock_if_present(&root, HISTORY, cancel)?,
        lock_if_present(&root, ATTACHMENTS, cancel)?,
    ];
    let volume = FileVersion::from(&root.metadata()?);
    let mut snapshot = Snapshot {
        cancel,
        entries: 0,
        versions: Vec::new(),
        summary: NotebookExportSummary::default(),
    };
    snapshot.visit(&root, Path::new(""), &bundle.path, Area::Notes, 0)?;
    snapshot.confirm(&root)?;
    if FileVersion::from(&open_root(&source)?.metadata()?) != volume {
        return Err(changed());
    }
    let named_parent = open_root(parent)?.metadata()?;
    let held_parent = bundle.parent.metadata()?;
    if (named_parent.dev(), named_parent.ino()) != (held_parent.dev(), held_parent.ino()) {
        return Err(StoreError::Invalid(
            "The notebook destination changed during export",
        ));
    }
    check(cancel)?;
    bundle.publish()?;
    Ok(snapshot.summary)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Area {
    Notes,
    Attachments,
    History,
}

impl Area {
    fn managed(self) -> bool {
        self != Self::Notes
    }

    fn for_entry(self, parent: &Path, name: &OsStr) -> Option<Self> {
        if self.managed() {
            return (name != ".lock").then_some(self);
        }
        if parent.as_os_str().is_empty() {
            if name == ATTACHMENTS {
                return Some(Self::Attachments);
            }
            if name == HISTORY {
                return Some(Self::History);
            }
        }
        (!name.as_bytes().starts_with(b".")).then_some(Self::Notes)
    }
}

enum Entry {
    Note,
    Backup,
    Attachment(String),
    HistoryVersion(String),
    HistoryMetadata,
}

impl Entry {
    fn recognize(area: Area, name: &OsStr) -> Option<Self> {
        match area {
            Area::Notes if note_name(name.as_bytes()) => Some(Self::Note),
            Area::Notes if name.as_bytes().strip_suffix(b"~").is_some_and(note_name) => {
                Some(Self::Backup)
            }
            Area::Notes => None,
            Area::Attachments => name
                .to_str()
                .filter(|name| digest_name(name))
                .map(|name| Self::Attachment(name.to_owned())),
            Area::History => {
                let name = name.to_str()?;
                if let Some(digest) = history_digest(name) {
                    Some(Self::HistoryVersion(digest.to_owned()))
                } else if name.starts_with(".alias-") {
                    Some(Self::HistoryMetadata)
                } else {
                    None
                }
            }
        }
    }

    fn digest(&self) -> Option<&str> {
        match self {
            Self::Attachment(digest) | Self::HistoryVersion(digest) => Some(digest),
            _ => None,
        }
    }
}

struct Snapshot<'a> {
    cancel: &'a Cancellation,
    entries: usize,
    versions: Vec<(PathBuf, FileVersion)>,
    summary: NotebookExportSummary,
}

impl Snapshot<'_> {
    fn visit(
        &mut self,
        source: &File,
        relative: &Path,
        output: &Path,
        area: Area,
        depth: usize,
    ) -> Result<()> {
        check(self.cancel)?;
        if depth > MAX_DEPTH {
            return Err(StoreError::Invalid(
                "Notes export exceeded the notebook depth limit",
            ));
        }
        let version = FileVersion::from(&source.metadata()?);
        if !relative.as_os_str().is_empty() {
            self.versions.push((relative.to_owned(), version));
        }
        for entry in Dir::read_from(source).map_err(io::Error::from)? {
            check(self.cancel)?;
            let entry = entry.map_err(io::Error::from)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(StoreError::Invalid(
                    "Notes export exceeded the notebook entry limit",
                ));
            }
            let Some(child_area) = area.for_entry(relative, name) else {
                continue;
            };
            let witness = match opened(source, name, OFlags::PATH | OFlags::NOFOLLOW) {
                Ok(witness) => witness,
                Err(Errno::XDEV) if !child_area.managed() => continue,
                Err(error) => return Err(io::Error::from(error).into()),
            };
            let metadata = witness.metadata()?;
            if child_area.managed() {
                require_private(&metadata)?;
                if !area.managed() && !metadata.is_dir() {
                    return Err(StoreError::Invalid("Expected a managed Notes directory"));
                }
            }
            let path = relative.join(name);
            let target = output.join(name);
            let observed = FileVersion::from(&metadata);
            if metadata.is_dir() {
                let child =
                    open_checked(source, name, OFlags::RDONLY | OFlags::DIRECTORY, observed)?;
                private_directory(&target)?;
                self.visit(&child, &path, &target, child_area, depth + 1)?;
            } else if metadata.is_file()
                && let Some(kind) = Entry::recognize(child_area, name)
            {
                if matches!(kind, Entry::Backup) && !has_note_for_backup(source, name)? {
                    continue;
                }
                self.copy(source, name, path, &target, observed, kind)?;
            }
        }
        if FileVersion::from(&source.metadata()?) != version {
            return Err(changed());
        }
        File::open(output)?.sync_all()?;
        Ok(())
    }

    fn copy(
        &mut self,
        parent: &File,
        name: &OsStr,
        relative: PathBuf,
        target: &Path,
        version: FileVersion,
        kind: Entry,
    ) -> Result<()> {
        let limit = if matches!(kind, Entry::Attachment(_)) {
            ATTACHMENT_LIMIT
        } else {
            NOTE_LIMIT
        };
        if version.byte_len() > limit {
            return Err(StoreError::Invalid(
                "A notebook file exceeds the Notes size limit",
            ));
        }
        let file = open_checked(parent, name, OFlags::RDONLY | OFlags::NONBLOCK, version)?;
        let mut output = private_file(target)?;
        let mut input = (&file).take(version.byte_len());
        let mut buffer = [0; 64 * 1024];
        let digest = kind.digest();
        let mut hash = digest.map(|_| Sha256::new());
        while input.limit() > 0 {
            check(self.cancel)?;
            let count = input.read(&mut buffer)?;
            if count == 0 {
                return Err(changed());
            }
            output.write_all(&buffer[..count])?;
            if let Some(hash) = &mut hash {
                hash.update(&buffer[..count]);
            }
        }
        if FileVersion::from(&file.metadata()?) != version {
            return Err(changed());
        }
        if let Some((expected, hash)) = digest.zip(hash)
            && expected != hex(&hash.finalize())
        {
            return Err(StoreError::Invalid(
                "A managed Notes object's digest did not match",
            ));
        }
        output.sync_all()?;
        self.versions.push((relative, version));
        self.summary.bytes_copied += version.byte_len();
        match kind {
            Entry::Note => self.summary.notes += 1,
            Entry::Attachment(_) => self.summary.attachments += 1,
            Entry::HistoryVersion(_) => self.summary.history_versions += 1,
            Entry::Backup | Entry::HistoryMetadata => {}
        }
        Ok(())
    }

    fn confirm(&self, source: &File) -> Result<()> {
        for (path, version) in &self.versions {
            check(self.cancel)?;
            open_checked(
                source,
                path.as_os_str(),
                OFlags::PATH | OFlags::NOFOLLOW,
                *version,
            )?;
        }
        Ok(())
    }
}

fn note_name(name: &[u8]) -> bool {
    let path = Path::new(OsStr::from_bytes(name));
    path.extension().is_some_and(|extension| {
        ["md", "markdown", "txt"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn digest_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn history_digest(name: &str) -> Option<&str> {
    let name = name
        .strip_prefix(".pending-")
        .unwrap_or(name)
        .strip_suffix(".v")?;
    let (version, digest) = name.rsplit_once('-')?;
    let (timestamp, reason) = version.split_once('-')?;
    (timestamp.len() == 20
        && timestamp.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(reason, "save" | "restore" | "legacy")
        && digest_name(digest))
    .then_some(digest)
}

fn has_note_for_backup(parent: &File, name: &OsStr) -> Result<bool> {
    let note_name = OsStr::from_bytes(name.as_bytes().strip_suffix(b"~").unwrap());
    match opened(parent, note_name, OFlags::PATH | OFlags::NOFOLLOW) {
        Ok(file) => Ok(file.metadata()?.is_file()),
        Err(Errno::NOENT | Errno::XDEV) => Ok(false),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn open_root(path: &Path) -> io::Result<File> {
    unix::openat2(
        unix::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map(File::from)
    .map_err(io::Error::from)
}

fn opened(parent: &File, name: &OsStr, flags: OFlags) -> rustix::io::Result<File> {
    unix::openat2(
        parent,
        name,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        RESOLVE,
    )
    .map(File::from)
}

fn open_checked(parent: &File, name: &OsStr, flags: OFlags, expected: FileVersion) -> Result<File> {
    let opened = opened(parent, name, flags).map_err(io::Error::from)?;
    if FileVersion::from(&opened.metadata()?) != expected {
        return Err(changed());
    }
    Ok(opened)
}

fn require_private(metadata: &Metadata) -> Result<()> {
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || !(metadata.is_dir() || metadata.is_file() && metadata.nlink() == 1)
    {
        return Err(StoreError::Invalid(
            "Managed Notes storage contains a link or nonprivate entry",
        ));
    }
    Ok(())
}

fn lock_if_present(root: &File, store: &str, cancel: &Cancellation) -> Result<Option<File>> {
    let lock = Path::new(store).join(".lock");
    let file = match opened(root, lock.as_os_str(), OFlags::RDONLY | OFlags::NONBLOCK) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(io::Error::from(error).into()),
    };
    require_private(&file.metadata()?)?;
    if !file.metadata()?.is_file() {
        return Err(StoreError::Invalid("Expected a regular Notes storage lock"));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        check(cancel)?;
        match file.try_lock_shared() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20))
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("Notes storage stayed busy during export").into());
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

fn changed() -> StoreError {
    io::Error::other("The notebook changed during export").into()
}

//! Bounded immutable predecessor snapshots, published before managed note writes.
use super::{
    MAX_TEXT_BYTES, read_limited,
    storage::{anchored, child, private, rename},
};
use jwm_content_core::FileVersion;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const PER_DOCUMENT: usize = 20;
const TOTAL_VERSIONS: usize = 2048;
const TOTAL_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static HISTORY_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn scan_count() -> usize {
    HISTORY_SCANS.with(std::cell::Cell::get)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Reason {
    Save,
    Restore,
    Legacy,
}
impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Restore => "restore",
            Self::Legacy => "legacy",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Save => "保存前",
            Self::Restore => "恢复前",
            Self::Legacy => "旧版备份",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Version {
    group: String,
    name: String,
    pub timestamp: u64,
    pub bytes: u64,
    pub reason: Reason,
    digest: String,
    stamp: FileVersion,
    pending: bool,
}

pub(super) struct Store {
    root: File,
    history: File,
    _lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // flock belongs to the open-file description, not the fd number.
        // A concurrent process launch may inherit it until exec; explicit
        // owner release prevents that unrelated lifetime extending our lock.
        // After SIGKILL the kernel still releases it when the last fd closes.
        loop {
            if unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) } == 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }
}
fn valid_group(name: &str) -> bool {
    name.len() == 66
        && (name.starts_with("p-") || name.starts_with("d-"))
        && name[2..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}
pub(super) fn keys(
    root: &Path,
    path: &Path,
    identity: Option<&str>,
) -> Result<(String, String), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "笔记不在当前笔记本范围内。")?;
    let legacy = format!("p-{:x}", Sha256::digest(relative.as_os_str().as_bytes()));
    Ok((
        identity
            .map(|identity| format!("d-{:x}", Sha256::digest(identity.as_bytes())))
            .unwrap_or_else(|| legacy.clone()),
        legacy,
    ))
}
fn parse(group: &str, name: &str, metadata: &fs::Metadata) -> Option<Version> {
    let (pending, name_body) = name
        .strip_prefix(".pending-")
        .map(|name| (true, name))
        .unwrap_or((false, name));
    let mut fields = name_body.strip_suffix(".v")?.split('-');
    let timestamp = fields.next()?;
    let reason = match fields.next()? {
        "save" => Reason::Save,
        "restore" => Reason::Restore,
        "legacy" => Reason::Legacy,
        _ => return None,
    };
    let digest = fields.next()?;
    if fields.next().is_some()
        || timestamp.len() != 20
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return None;
    }
    Some(Version {
        group: group.into(),
        name: name.into(),
        timestamp: timestamp.parse().ok()?,
        bytes: metadata.len(),
        reason,
        digest: digest.into(),
        stamp: FileVersion::from(metadata),
        pending,
    })
}
impl Store {
    pub fn open(root: &Path, identity: (u64, u64)) -> Result<Self, String> {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)
            .map_err(|e| e.to_string())?;
        if FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?).identity() != identity
        {
            return Err("笔记本目录已被替换。".into());
        }
        let history = child(&opened, ".jwm-history", true)?;
        opened.sync_all().map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(anchored(&history, ".lock"))
            .map_err(|e| e.to_string())?;
        private(&lock.metadata().map_err(|e| e.to_string())?, false)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("版本历史正在由另一个窗口更新，请稍后重试。".into());
        }
        Ok(Self {
            root: opened,
            history,
            _lock: lock,
        })
    }
    fn group(&self, name: &str, create: bool) -> Result<File, String> {
        if !valid_group(name) {
            return Err("版本历史文档键无效。".into());
        }
        child(&self.history, name, create)
    }
    fn all(&self) -> Result<Vec<Version>, String> {
        #[cfg(test)]
        HISTORY_SCANS.with(|count| count.set(count.get() + 1));
        let mut versions = Vec::new();
        for entry in fs::read_dir(anchored(&self.history, ".")).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let Some(group) = entry
                .file_name()
                .to_str()
                .filter(|name| valid_group(name))
                .map(str::to_owned)
            else {
                continue;
            };
            let opened = self.group(&group, false)?;
            for file in fs::read_dir(anchored(&opened, ".")).map_err(|e| e.to_string())? {
                let file = file.map_err(|e| e.to_string())?;
                // DirEntry metadata is non-following and on Linux uses the
                // already-open directory rather than resolving /proc/self/fd
                // for every snapshot. Keep all private-file and size checks.
                let metadata = file.metadata().map_err(|e| e.to_string())?;
                let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if let Some(version) = parse(&group, &name, &metadata) {
                    private(&metadata, false)?;
                    if metadata.len() > MAX_TEXT_BYTES {
                        return Err("历史快照超过 8 MiB，已保留并停止改写。".into());
                    }
                    versions.push(version);
                }
            }
        }
        versions.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(versions)
    }
    fn related(&self, primary: &str, legacy: &str) -> Result<Vec<String>, String> {
        let mut groups = vec![primary.to_owned(), legacy.to_owned()];
        if anchored(&self.history, primary).exists() {
            let opened = self.group(primary, false)?;
            for entry in fs::read_dir(anchored(&opened, ".")).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                if let Some(alias) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(".alias-"))
                    .filter(|name| valid_group(name) && name.starts_with("p-"))
                {
                    let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
                    private(&metadata, false)?;
                    if metadata.len() != 0 {
                        return Err("历史别名已更改。".into());
                    }
                    groups.push(alias.into());
                }
            }
        }
        groups.sort();
        groups.dedup();
        Ok(groups)
    }
    pub fn list(&self, primary: &str, legacy: &str) -> Result<Vec<Version>, String> {
        let groups = self.related(primary, legacy)?;
        let mut versions: Vec<_> = self
            .all()?
            .into_iter()
            .filter(|version| !version.pending && groups.contains(&version.group))
            .collect();
        versions.reverse();
        versions.truncate(PER_DOCUMENT);
        Ok(versions)
    }
    pub fn read(&self, version: &Version) -> Result<Vec<u8>, String> {
        let group = self.group(&version.group, false)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(anchored(&group, &version.name))
            .map_err(|e| e.to_string())?;
        let before = file.metadata().map_err(|e| e.to_string())?;
        private(&before, false)?;
        if FileVersion::from(&before) != version.stamp {
            return Err("历史快照已被替换或修改，请重新打开历史。".into());
        }
        let bytes = read_limited(&file)?;
        if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version.stamp
            || format!("{:x}", Sha256::digest(&bytes)) != version.digest
        {
            return Err("历史快照校验失败，当前文件已保留。".into());
        }
        Ok(bytes)
    }
    fn remove(&self, version: &Version) -> Result<(), String> {
        self.read(version)?;
        let group = self.group(&version.group, false)?;
        let retired = format!(".retire-{}", version.name);
        rename(&group, &version.name, &retired)?;
        let path = anchored(&group, &retired);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| e.to_string())?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if FileVersion::from(&metadata).identity() != version.stamp.identity()
            || format!("{:x}", Sha256::digest(read_limited(&file)?)) != version.digest
        {
            let _ = rename(&group, &retired, &version.name);
            return Err(format!(
                "历史快照在清理期间被替换，已保留：{}",
                path.display()
            ));
        }
        fs::remove_file(path).map_err(|e| e.to_string())?;
        group.sync_all().map_err(|e| e.to_string())
    }
    fn cleanup_empty(&self) -> Result<(), String> {
        for entry in fs::read_dir(anchored(&self.history, ".")).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .filter(|name| valid_group(name))
                .map(str::to_owned)
            else {
                continue;
            };
            let group = self.group(&name, false)?;
            let entries: Vec<_> = fs::read_dir(anchored(&group, "."))
                .map_err(|e| e.to_string())?
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?;
            let mut aliases = Vec::new();
            let mut empty = true;
            for item in entries {
                let metadata = fs::symlink_metadata(item.path()).map_err(|e| e.to_string())?;
                if item
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(".alias-"))
                    .is_some_and(valid_group)
                    && private(&metadata, false).is_ok()
                    && metadata.len() == 0
                {
                    aliases.push(item.path());
                } else {
                    empty = false;
                    break;
                }
            }
            if empty {
                for alias in aliases {
                    fs::remove_file(alias).map_err(|e| e.to_string())?;
                }
                match fs::remove_dir(anchored(&self.history, &name)) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => (),
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
        self.history.sync_all().map_err(|e| e.to_string())
    }
    pub fn capture(
        &self,
        primary: &str,
        legacy: &str,
        bytes: &[u8],
        reason: Reason,
    ) -> Result<(), String> {
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            return Err("历史快照超过 8 MiB。".into());
        }
        let mut versions = self.all()?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        let groups = self.related(primary, legacy)?;
        if let Some(version) = versions
            .iter()
            .rev()
            .find(|version| !version.pending && version.group == primary)
            && version.digest == digest
        {
            self.read(version)?;
            return Ok(());
        }
        let mut count = versions.len();
        let mut total: u64 = versions.iter().map(|version| version.bytes).sum();
        let mut own = versions
            .iter()
            .filter(|version| !version.pending && groups.contains(&version.group))
            .count();
        for version in &versions {
            if count < TOTAL_VERSIONS
                && total + bytes.len() as u64 <= TOTAL_BYTES
                && own < PER_DOCUMENT
            {
                break;
            }
            if version.pending {
                continue;
            }
            let global_full = count >= TOTAL_VERSIONS || total + bytes.len() as u64 > TOTAL_BYTES;
            let document_full = own >= PER_DOCUMENT && groups.contains(&version.group);
            if !(global_full || document_full) {
                continue;
            }
            self.remove(version)?;
            count -= 1;
            total -= version.bytes;
            if groups.contains(&version.group) {
                own -= 1;
            }
        }
        if count >= TOTAL_VERSIONS || total + bytes.len() as u64 > TOTAL_BYTES {
            return Err("历史空间已满，未完成快照已保留，当前文件未改写。".into());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let next = versions.pop().map_or(Ok(now), |version| {
            version
                .timestamp
                .checked_add(1)
                .map(|next| now.max(next))
                .ok_or("历史时间序号已满。")
        })?;
        self.cleanup_empty()?;
        let group = self.group(primary, true)?;
        self.history.sync_all().map_err(|e| e.to_string())?;
        let name = format!("{next:020}-{}-{digest}.v", reason.name());
        let pending = format!(".pending-{name}");
        let file_path = anchored(&group, &pending);
        let mut pending_identity = None;
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&file_path)
                .map_err(|e| e.to_string())?;
            pending_identity =
                Some(FileVersion::from(&file.metadata().map_err(|e| e.to_string())?).identity());
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|e| e.to_string())?;
            rename(&group, &pending, &name)?;
            group.sync_all().map_err(|e| e.to_string())?;
            if primary != legacy && anchored(&self.history, legacy).exists() {
                let alias = anchored(&group, &format!(".alias-{legacy}"));
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&alias)
                {
                    Ok(file) => {
                        file.sync_all().map_err(|e| e.to_string())?;
                        group.sync_all().map_err(|e| e.to_string())?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(alias).map_err(|e| e.to_string())?;
                        private(&metadata, false)?;
                        if metadata.len() != 0 {
                            return Err("历史别名已更改。".into());
                        }
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            self.root.sync_all().map_err(|e| e.to_string())?;
            Ok(())
        })();
        if result.is_err()
            && pending_identity.is_some()
            && fs::symlink_metadata(&file_path)
                .ok()
                .is_some_and(|metadata| {
                    Some(FileVersion::from(&metadata).identity()) == pending_identity
                        && metadata.is_file()
                })
        {
            let _ = fs::remove_file(file_path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-history-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn store(&self) -> Store {
            Store::open(
                &self.0,
                FileVersion::from(&self.0.metadata().unwrap()).identity(),
            )
            .unwrap()
        }
        fn keys(&self, id: Option<&str>) -> (String, String) {
            keys(&self.0, &self.0.join("note.md"), id).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn history_entry_metadata_preserves_order_versions_and_nonfollowing_checks() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let (key, _) = fixture.keys(None);
        let group = store.group(&key, true).unwrap();
        let digest = "a".repeat(64);
        let names = [
            format!("00000000000000000003-save-{digest}.v"),
            format!(".pending-00000000000000000002-save-{digest}.v"),
            format!("00000000000000000001-save-{digest}.v"),
        ];
        for name in &names {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(anchored(&group, name))
                .unwrap()
                .set_len(12)
                .unwrap();
        }
        let all = store.all().unwrap();
        assert_eq!(
            all.iter().map(|v| v.timestamp).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            all.iter().map(|v| v.pending).collect::<Vec<_>>(),
            [false, true, false]
        );
        for v in &all {
            let metadata = fs::symlink_metadata(anchored(&group, &v.name)).unwrap();
            assert_eq!(v.stamp, FileVersion::from(&metadata));
            assert_eq!(v.bytes, metadata.len());
        }
        let path = anchored(&group, &names[0]);
        let outside = fixture.0.join("outside");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&outside)
            .unwrap()
            .write_all(b"protected")
            .unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(store.all().is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert!(store.all().is_err());
        fs::remove_file(&path).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .set_len(MAX_TEXT_BYTES + 1)
            .unwrap();
        assert!(store.all().is_err());
        assert_eq!(fs::read(outside).unwrap(), b"protected");
    }

    #[test]
    fn normal_release_does_not_depend_on_an_inherited_open_description_closing() {
        let fixture = Fixture::new();
        let store = fixture.store();
        // A concurrent fork before exec can hold this same open-file description.
        let retained = store._lock.try_clone().unwrap();
        let identity = FileVersion::from(&fixture.0.metadata().unwrap()).identity();
        assert!(Store::open(&fixture.0, identity).is_err());
        drop(store);
        let next = fixture.store();
        // Closing the old description must not release the next owner's lock.
        drop(retained);
        assert!(Store::open(&fixture.0, identity).is_err());
        drop(next);
        drop(fixture.store());
    }

    #[test]
    fn bounded_private_versions_deduplicate_and_reject_snapshot_substitution() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let (key, legacy) = fixture.keys(None);
        for number in 0..24 {
            store
                .capture(
                    &key,
                    &legacy,
                    format!("Version {number}").as_bytes(),
                    Reason::Save,
                )
                .unwrap();
        }
        let versions = store.list(&key, &legacy).unwrap();
        assert_eq!(versions.len(), PER_DOCUMENT);
        assert_eq!(store.read(&versions[0]).unwrap(), b"Version 23");
        store
            .capture(&key, &legacy, b"Version 23", Reason::Save)
            .unwrap();
        assert_eq!(store.all().unwrap().len(), PER_DOCUMENT);
        let group = store.group(&key, false).unwrap();
        let source = anchored(&group, &versions[0].name);
        assert_eq!(source.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(group.metadata().unwrap().mode() & 0o777, 0o700);
        let outside = fixture.0.join("outside");
        fs::write(&outside, b"foreign data").unwrap();
        fs::remove_file(&source).unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();
        assert!(store.read(&versions[0]).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"foreign data");
    }

    #[test]
    fn unfinished_snapshots_count_toward_budget_and_preserve_their_bytes() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let (key, legacy) = fixture.keys(None);
        let group = store.group(&key, true).unwrap();
        for number in 0..32 {
            let name = format!(".pending-{number:020}-save-{}.v", "0".repeat(64));
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(anchored(&group, &name))
                .unwrap()
                .set_len(MAX_TEXT_BYTES)
                .unwrap();
        }
        assert!(store.capture(&key, &legacy, b"new", Reason::Save).is_err());
        assert_eq!(store.all().unwrap().len(), 32);
        assert_eq!(
            store
                .all()
                .unwrap()
                .iter()
                .map(|version| version.bytes)
                .sum::<u64>(),
            TOTAL_BYTES
        );
    }

    #[test]
    #[ignore = "child process entry for SIGKILL recovery acceptance"]
    fn killed_child_after_snapshot() {
        let Some(root) = std::env::var_os("JWM_HISTORY_CHILD_ROOT").map(PathBuf::from) else {
            return;
        };
        let store = Store::open(
            &root,
            FileVersion::from(&root.metadata().unwrap()).identity(),
        )
        .unwrap();
        let (key, legacy) = keys(&root, &root.join("note.md"), None).unwrap();
        store
            .capture(&key, &legacy, b"original", Reason::Save)
            .unwrap();
        fs::write(root.join("ready"), b"durable snapshot before publication").unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn process_death_after_snapshot_releases_lock_and_preserves_original_and_history() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("note.md"), b"original").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "notes::history::tests::killed_child_after_snapshot",
                "--nocapture",
            ])
            .env("JWM_HISTORY_CHILD_ROOT", &fixture.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.0.join("ready").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let ready = fixture.0.join("ready").exists();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready);
        let store = fixture.store();
        let (key, legacy) = fixture.keys(None);
        assert_eq!(fs::read(fixture.0.join("note.md")).unwrap(), b"original");
        let versions = store.list(&key, &legacy).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(store.read(&versions[0]).unwrap(), b"original");
    }
}

//! Read-only OpenSSH subsystem transport. Callers must recheck saved grants.
//! SFTP v3 has no inode/change token: verification compares size, seconds-level
//! mtime, mode and ownership; reads remain pinned to their opened remote handle.
mod askpass;
mod protocol;
mod transport;
use crate::remote_location::{RemoteEntry, RemoteEntryKind};
use gtk4::{gio, prelude::*};
pub(crate) use protocol::MAX_READ;
use protocol::{Packet, Values};
use std::{
    ffi::{OsStr, OsString},
    fmt,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
pub(crate) fn run_askpass_if_requested() -> Option<std::process::ExitCode> {
    askpass::run()
}
#[derive(Debug)]
pub(crate) enum Error {
    Io(std::io::Error),
    Protocol(&'static str),
    Eof,
    NotFound,
    PermissionDenied,
    Disconnected,
    Cancelled,
    Timeout,
    HostKey,
    Status(u32),
}
impl Error {
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound)
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(s) => f.write_str(s),
            Self::Io(e) => write!(f, "SSH 传输失败（{:?}）。", e.kind()),
            Self::Eof => f.write_str("文件已结束。"),
            Self::NotFound => f.write_str("远端文件不存在。"),
            Self::PermissionDenied => f.write_str("远端访问被拒绝。"),
            Self::Disconnected => f.write_str("SSH 连接已断开或认证失败。"),
            Self::Cancelled => f.write_str("操作已取消。"),
            Self::Timeout => f.write_str("SSH 操作超时。"),
            Self::HostKey => f.write_str("SSH 主机密钥未获信任或已更改。请核对主机指纹。"),
            Self::Status(code) => write!(f, "SFTP 操作失败（状态 {code}）。"),
        }
    }
}
impl std::error::Error for Error {}
pub(crate) type Trust = Arc<dyn Fn(String) -> bool + Send + Sync>;
pub(crate) type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Metadata {
    pub(crate) kind: RemoteEntryKind,
    pub(crate) size: Option<u64>,
    pub(crate) modified: Option<SystemTime>,
    permissions: Option<u32>,
    owner: Option<(u32, u32)>,
    accessed: Option<u32>,
}
impl Metadata {
    fn agrees(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.size == other.size
            && self.modified == other.modified
            && self.permissions == other.permissions
            && self.owner == other.owner
    }
}
struct Session {
    transport: transport::Transport,
    id: u32,
}
impl Session {
    fn request(
        &mut self,
        kind: u8,
        build: impl FnOnce(&mut Packet) -> Result<()>,
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>> {
        self.id = self.id.wrapping_add(1);
        let id = self.id;
        let mut packet = Packet::new(kind);
        packet.u32(id);
        build(&mut packet)?;
        let bytes = self.transport.exchange(&packet.finish(), cancel)?;
        let mut values = Values::new(&bytes);
        values.byte()?;
        if values.u32()? != id {
            self.transport.poison();
            return Err(Error::Protocol("SFTP 响应编号不匹配。"));
        }
        Ok(bytes)
    }
    fn attrs(&mut self, kind: u8, value: &[u8], cancel: &gio::Cancellable) -> Result<Metadata> {
        let bytes = self.request(kind, |p| p.string(value), cancel)?;
        let mut v = Values::new(&bytes);
        let kind = v.byte()?;
        v.u32()?;
        if kind == 101 {
            protocol::status(&mut v)?;
            return Err(Error::Protocol("SFTP 缺少文件属性。"));
        }
        if kind != 105 {
            return Err(Error::Protocol("SFTP 文件属性响应无效。"));
        }
        let attrs = v.metadata()?;
        v.end()?;
        Ok(attrs)
    }
    fn handle(
        &mut self,
        kind: u8,
        build: impl FnOnce(&mut Packet) -> Result<()>,
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>> {
        let bytes = self.request(kind, build, cancel)?;
        let mut v = Values::new(&bytes);
        let kind = v.byte()?;
        v.u32()?;
        if kind == 101 {
            protocol::status(&mut v)?;
            return Err(Error::Protocol("SFTP 缺少文件句柄。"));
        }
        if kind != 102 {
            return Err(Error::Protocol("SFTP 文件句柄响应无效。"));
        }
        let handle = v.string()?.to_vec();
        if handle.is_empty() || handle.len() > protocol::MAX_HANDLE {
            return Err(Error::Protocol("SFTP 文件句柄长度无效。"));
        }
        v.end()?;
        Ok(handle)
    }
    fn close(&mut self, handle: &[u8], cancel: &gio::Cancellable) -> Result<()> {
        let bytes = self.request(4, |p| p.string(handle), cancel)?;
        let mut v = Values::new(&bytes);
        if v.byte()? != 101 {
            return Err(Error::Protocol("SFTP 关闭响应无效。"));
        }
        v.u32()?;
        protocol::status(&mut v)
    }
    fn ancestors(&mut self, path: &Path, cancel: &gio::Cancellable) -> Result<()> {
        let mut current = std::path::PathBuf::from("/");
        if self.attrs(7, b"/", cancel)?.kind != RemoteEntryKind::Directory {
            return Err(Error::PermissionDenied);
        }
        if let Some(parent) = path.parent() {
            for component in parent.components() {
                if let Component::Normal(part) = component {
                    current.push(part);
                    if self.attrs(7, current.as_os_str().as_bytes(), cancel)?.kind
                        != RemoteEntryKind::Directory
                    {
                        return Err(Error::PermissionDenied);
                    }
                }
            }
        }
        Ok(())
    }
}
fn path_bytes(path: &Path) -> Result<&[u8]> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute()
        || bytes.len() > 4096
        || bytes.contains(&0)
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err(Error::Protocol("远端路径必须是安全的绝对路径。"));
    }
    Ok(bytes)
}
#[derive(Clone)]
pub(crate) struct Client {
    session: Arc<Mutex<Session>>,
}
impl Client {
    pub(crate) fn connect(
        argv: Vec<OsString>,
        password: Option<&str>,
        cancel: &gio::Cancellable,
    ) -> Result<Self> {
        Self::connect_mode(argv, password, cancel, None)
    }
    /// Callback is explicit approval for an OpenSSH-generated first-host fingerprint.
    /// It must handle UI cancellation; broker stops waiting after 85s or cancellation.
    pub(crate) fn connect_interactive(
        argv: Vec<OsString>,
        password: Option<&str>,
        cancel: &gio::Cancellable,
        trust: Trust,
    ) -> Result<Self> {
        Self::connect_mode(argv, password, cancel, Some(trust))
    }
    fn connect_mode(
        argv: Vec<OsString>,
        password: Option<&str>,
        cancel: &gio::Cancellable,
        trust: Option<Trust>,
    ) -> Result<Self> {
        let interactive = trust.is_some();
        let mut transport = transport::Transport::connect(argv, password, cancel, trust)?;
        if interactive {
            transport.timeout = Duration::from_secs(90);
        }
        let mut packet = Packet::new(1);
        packet.u32(3);
        let bytes = transport.exchange(&packet.finish(), cancel)?;
        let mut values = Values::new(&bytes);
        if values.byte()? != 2 || values.u32()? != 3 {
            return Err(Error::Protocol("服务器不支持 SFTP v3。"));
        }
        let mut count = 0;
        while !values.bytes.is_empty() {
            values.string()?;
            values.string()?;
            count += 1;
            if count > 128 {
                return Err(Error::Protocol("SFTP 扩展过多。"));
            }
        }
        transport.timeout = Duration::from_secs(20);
        Ok(Self {
            session: Arc::new(Mutex::new(Session { transport, id: 0 })),
        })
    }
    fn lock(&self, cancel: &gio::Cancellable) -> Result<MutexGuard<'_, Session>> {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            match self.session.try_lock() {
                Ok(s) => return Ok(s),
                Err(std::sync::TryLockError::Poisoned(_)) => return Err(Error::Disconnected),
                Err(_) => {
                    if Instant::now() >= end {
                        return Err(Error::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    pub(crate) fn is_usable(&self) -> bool {
        match self.session.try_lock() {
            Ok(mut session) => session.transport.is_usable(),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(_) => false,
        }
    }
    pub(crate) fn lstat(&self, path: &Path, cancel: &gio::Cancellable) -> Result<Metadata> {
        self.lock(cancel)?.attrs(7, path_bytes(path)?, cancel)
    }
    /// Refuse symlink ancestors. Callers can use this before granting a root.
    pub(crate) fn verify_ancestors(&self, path: &Path, cancel: &gio::Cancellable) -> Result<()> {
        path_bytes(path)?;
        self.lock(cancel)?.ancestors(path, cancel)
    }
    pub(crate) fn list(&self, path: &Path, cancel: &gio::Cancellable) -> Result<Vec<RemoteEntry>> {
        let raw = path_bytes(path)?;
        let mut s = self.lock(cancel)?;
        s.ancestors(path, cancel)?;
        if s.attrs(7, raw, cancel)?.kind != RemoteEntryKind::Directory {
            return Err(Error::PermissionDenied);
        }
        let handle = s.handle(11, |p| p.string(raw), cancel)?;
        let result = (|| {
            let mut entries = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut pages = 0;
            loop {
                pages += 1;
                if pages > 4096 || Instant::now() >= deadline {
                    return Err(Error::Timeout);
                }
                let bytes = s.request(12, |p| p.string(&handle), cancel)?;
                let mut v = Values::new(&bytes);
                let kind = v.byte()?;
                v.u32()?;
                if kind == 101 {
                    match protocol::status(&mut v) {
                        Err(Error::Eof) => break,
                        Err(e) => return Err(e),
                        Ok(()) => return Err(Error::Protocol("SFTP 目录响应缺少条目。")),
                    }
                }
                if kind != 104 {
                    return Err(Error::Protocol("SFTP 目录响应无效。"));
                }
                let count = v.u32()? as usize;
                if count > 8192 || entries.len() + count > 120000 {
                    return Err(Error::Protocol("远端目录条目过多。"));
                }
                for _ in 0..count {
                    let name = v.string()?;
                    v.string()?;
                    let attrs = v.metadata()?;
                    if name == b"." || name == b".." {
                        continue;
                    }
                    if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
                        return Err(Error::Protocol("远端文件名无效。"));
                    }
                    entries.push(RemoteEntry {
                        name: OsStr::from_bytes(name).to_os_string(),
                        kind: attrs.kind,
                        size: attrs.size,
                        modified: attrs.modified,
                    });
                }
                v.end()?;
            }
            if s.attrs(7, raw, cancel)?.kind != RemoteEntryKind::Directory {
                return Err(Error::PermissionDenied);
            }
            Ok(entries)
        })();
        let closed = s.close(&handle, cancel);
        match result {
            Ok(entries) => {
                closed?;
                Ok(entries)
            }
            Err(e) => Err(e),
        }
    }
    pub(crate) fn visit_directory(
        &self,
        path: &Path,
        cancel: &gio::Cancellable,
        mut visitor: impl FnMut(RemoteEntry) -> bool,
    ) -> Result<bool> {
        let raw = path_bytes(path)?;
        let mut s = self.lock(cancel)?;
        s.ancestors(path, cancel)?;
        if s.attrs(7, raw, cancel)?.kind != RemoteEntryKind::Directory {
            return Err(Error::PermissionDenied);
        }
        let handle = s.handle(11, |p| p.string(raw), cancel)?;
        let result = (|| {
            let mut complete = true;
            let deadline = Instant::now() + Duration::from_secs(180);
            let mut pages = 0;
            loop {
                pages += 1;
                if pages > 1_000_000 || Instant::now() >= deadline {
                    return Err(Error::Timeout);
                }
                let bytes = s.request(12, |p| p.string(&handle), cancel)?;
                let mut v = Values::new(&bytes);
                let kind = v.byte()?;
                v.u32()?;
                if kind == 101 {
                    match protocol::status(&mut v) {
                        Err(Error::Eof) => break,
                        Err(e) => return Err(e),
                        Ok(()) => return Err(Error::Protocol("SFTP 目录响应缺少条目。")),
                    }
                }
                if kind != 104 {
                    return Err(Error::Protocol("SFTP 目录响应无效。"));
                }
                let count = v.u32()? as usize;
                if count > 8192 {
                    return Err(Error::Protocol("远端目录条目过多。"));
                }
                for _ in 0..count {
                    let name = v.string()?;
                    v.string()?;
                    let attrs = v.metadata()?;
                    if name == b"." || name == b".." {
                        continue;
                    }
                    if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
                        return Err(Error::Protocol("远端文件名无效。"));
                    }
                    if cancel.is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                    if !visitor(RemoteEntry {
                        name: OsStr::from_bytes(name).to_os_string(),
                        kind: attrs.kind,
                        size: attrs.size,
                        modified: attrs.modified,
                    }) {
                        complete = false;
                        break;
                    }
                }
                if !complete {
                    break;
                }
                v.end()?;
            }
            if s.attrs(7, raw, cancel)?.kind != RemoteEntryKind::Directory {
                return Err(Error::PermissionDenied);
            }
            Ok(complete)
        })();
        let closed = s.close(&handle, cancel);
        match result {
            Ok(complete) => {
                closed?;
                Ok(complete)
            }
            Err(e) => Err(e),
        }
    }
    pub(crate) fn open(&self, path: &Path, cancel: &gio::Cancellable) -> Result<Reader> {
        let raw = path_bytes(path)?;
        let mut s = self.lock(cancel)?;
        s.ancestors(path, cancel)?;
        let expected = s.attrs(7, raw, cancel)?;
        if expected.kind != RemoteEntryKind::File || expected.size.is_none() {
            return Err(Error::PermissionDenied);
        }
        let handle = s.handle(
            3,
            |p| {
                p.string(raw)?;
                p.u32(1);
                p.u32(0);
                Ok(())
            },
            cancel,
        )?;
        let actual = s.attrs(8, &handle, cancel)?;
        if !expected.agrees(&actual) {
            let _ = s.close(&handle, cancel);
            return Err(Error::Protocol("远端文件在打开时发生变化。"));
        }
        Ok(Reader {
            client: self.clone(),
            handle,
            path: path.to_path_buf(),
            expected,
            closed: false,
        })
    }
}
pub(crate) struct Reader {
    client: Client,
    handle: Vec<u8>,
    path: std::path::PathBuf,
    expected: Metadata,
    closed: bool,
}
impl Reader {
    pub(crate) fn len(&self) -> Result<u64> {
        self.expected
            .size
            .ok_or(Error::Protocol("远端文件大小未知。"))
    }
    pub(crate) fn verify(&self, cancel: &gio::Cancellable) -> Result<()> {
        let mut s = self.client.lock(cancel)?;
        self.verify_locked(&mut s, cancel)
    }
    fn verify_locked(&self, s: &mut Session, cancel: &gio::Cancellable) -> Result<()> {
        if self.closed {
            return Err(Error::Disconnected);
        }
        s.ancestors(&self.path, cancel)?;
        if !self
            .expected
            .agrees(&s.attrs(7, path_bytes(&self.path)?, cancel)?)
            || !self.expected.agrees(&s.attrs(8, &self.handle, cancel)?)
        {
            return Err(Error::Protocol("远端文件已发生变化，请重新打开。"));
        }
        Ok(())
    }
    pub(crate) fn read_at(
        &self,
        offset: u64,
        length: usize,
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if length > MAX_READ {
            return Err(Error::Protocol("单次远端读取超过 64 KiB。"));
        }
        let length = length.min(self.len()?.saturating_sub(offset) as usize);
        if length == 0 {
            return Ok(Vec::new());
        }
        let mut s = self.client.lock(cancel)?;
        self.verify_locked(&mut s, cancel)?;
        let bytes = s.request(
            5,
            |p| {
                p.string(&self.handle)?;
                p.u64(offset);
                p.u32(length as u32);
                Ok(())
            },
            cancel,
        )?;
        let mut v = Values::new(&bytes);
        let kind = v.byte()?;
        v.u32()?;
        if kind == 101 {
            protocol::status(&mut v)?;
            return Err(Error::Protocol("远端文件提前结束。"));
        }
        if kind != 103 {
            return Err(Error::Protocol("SFTP 读取响应无效。"));
        }
        let data = v.string()?.to_vec();
        v.end()?;
        if data.is_empty() || data.len() > length {
            return Err(Error::Protocol("SFTP 读取超出请求范围。"));
        }
        self.verify_locked(&mut s, cancel)?;
        Ok(data)
    }
    pub(crate) fn close(&mut self, cancel: &gio::Cancellable) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let mut session = self.client.lock(cancel)?;
        self.closed = true;
        session.close(&self.handle, cancel)
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        if !self.closed {
            if let Ok(mut s) = self.client.session.try_lock() {
                let timeout = s.transport.timeout;
                s.transport.timeout = Duration::from_millis(200);
                let _ = s.close(&self.handle, &gio::Cancellable::new());
                s.transport.timeout = timeout;
            }
            self.closed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unsafe_paths_and_cancelled_connect() {
        assert!(path_bytes(Path::new("relative")).is_err());
        assert!(path_bytes(Path::new("/a/../b")).is_err());
        let cancel = gio::Cancellable::new();
        cancel.cancel();
        assert!(matches!(
            Client::connect(vec!["invalid".into()], None, &cancel),
            Err(Error::Cancelled)
        ));
    }
    #[test]
    #[ignore = "private large-directory streaming fixture only"]
    fn native_profile_sftp_streams_beyond_retained_inventory_and_directory_cap() {
        let args: Vec<String> =
            serde_json::from_str(&std::env::var("JWM_PROFILE_SFTP_TEST_ARGV").unwrap()).unwrap();
        let root =
            std::path::PathBuf::from(std::env::var_os("JWM_PROFILE_SFTP_TEST_ROOT").unwrap())
                .join("history");
        let cancel = gio::Cancellable::new();
        let client =
            Client::connect(args.into_iter().map(Into::into).collect(), None, &cancel).unwrap();
        let mut count = 0usize;
        let mut late = false;
        assert!(
            client
                .visit_directory(&root, &cancel, |entry| {
                    assert_eq!(entry.kind, RemoteEntryKind::File);
                    count += 1;
                    late |= entry.name == "file-120049.md";
                    true
                })
                .unwrap()
        );
        assert_eq!(count, 120050);
        assert!(late);
        assert!(client.is_usable());
        let mut stopped = 0;
        assert!(
            !client
                .visit_directory(&root, &cancel, |_| {
                    stopped += 1;
                    stopped < 11
                })
                .unwrap()
        );
        assert_eq!(stopped, 11);
        assert!(client.is_usable());
        let mut rows = 0;
        let interrupted = gio::Cancellable::new();
        assert!(matches!(
            client.visit_directory(&root, &interrupted, |_| {
                rows += 1;
                if rows == 11 {
                    interrupted.cancel();
                }
                true
            }),
            Err(Error::Cancelled)
        ));
        assert!(!client.is_usable());
    }

    #[test]
    #[ignore = "private first-host trust fixture only"]
    fn native_interactive_first_host_trust() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let args = || -> Vec<OsString> {
            serde_json::from_str::<Vec<String>>(&std::env::var("JWM_PROFILE_TRUST_ARGV").unwrap())
                .unwrap()
                .into_iter()
                .map(Into::into)
                .collect()
        };
        let known = std::path::PathBuf::from(std::env::var_os("JWM_PROFILE_TRUST_KNOWN").unwrap());
        let cancel = gio::Cancellable::new();
        let seen = Arc::new(AtomicUsize::new(0));
        let called = seen.clone();
        let result = Client::connect_interactive(
            args(),
            None,
            &cancel,
            Arc::new(move |_| {
                called.fetch_add(1, Ordering::SeqCst);
                false
            }),
        );
        assert!(matches!(result, Err(Error::HostKey)));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert!(std::fs::read(&known).unwrap().is_empty());
        let pending_cancel = gio::Cancellable::new();
        let worker_cancel = pending_cancel.clone();
        let pending_args = args();
        let (shown, visible) = std::sync::mpsc::sync_channel(1);
        let (release, wait) = std::sync::mpsc::sync_channel(1);
        let wait = Mutex::new(wait);
        let worker = std::thread::spawn(move || {
            Client::connect_interactive(
                pending_args,
                None,
                &worker_cancel,
                Arc::new(move |_| {
                    let _ = shown.send(());
                    let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(3));
                    false
                }),
            )
        });
        visible.recv_timeout(Duration::from_secs(3)).unwrap();
        let start = Instant::now();
        pending_cancel.cancel();
        assert!(matches!(worker.join().unwrap(), Err(Error::Cancelled)));
        assert!(start.elapsed() < Duration::from_secs(1));
        let _ = release.send(());
        assert!(std::fs::read(&known).unwrap().is_empty());
        let fingerprint = std::env::var("JWM_PROFILE_TRUST_FINGERPRINT").unwrap();
        let called = seen.clone();
        let expected = fingerprint.clone();
        let client = Client::connect_interactive(
            args(),
            None,
            &cancel,
            Arc::new(move |prompt| {
                called.fetch_add(1, Ordering::SeqCst);
                prompt.contains(&expected)
                    && prompt.starts_with("The authenticity of host '[127.0.0.1]:")
            }),
        )
        .unwrap();
        assert!(client.is_usable());
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        assert!(!std::fs::read(&known).unwrap().is_empty());
        drop(client);
        let changed: Vec<String> =
            serde_json::from_str(&std::env::var("JWM_PROFILE_CHANGED_ARGV").unwrap()).unwrap();
        let called = seen.clone();
        let result = Client::connect_interactive(
            changed.into_iter().map(Into::into).collect(),
            None,
            &cancel,
            Arc::new(move |_| {
                called.fetch_add(1, Ordering::SeqCst);
                false
            }),
        );
        assert!(matches!(result, Err(Error::HostKey)));
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }
    #[test]
    #[ignore = "private loopback OpenSSH fixture only"]
    fn native_profile_sftp_loopback() {
        let args: Vec<String> = serde_json::from_str(
            &std::env::var("JWM_PROFILE_SFTP_TEST_ARGV").expect("fixture argv"),
        )
        .unwrap();
        let path =
            std::path::PathBuf::from(std::env::var_os("JWM_PROFILE_SFTP_TEST_ROOT").unwrap());
        let cancel = gio::Cancellable::new();
        let client =
            Client::connect(args.into_iter().map(Into::into).collect(), None, &cancel).unwrap();
        assert!(client.is_usable());
        assert_eq!(
            client.lstat(&path, &cancel).unwrap().kind,
            RemoteEntryKind::Directory
        );
        assert!(
            client
                .lstat(&path.join("missing"), &cancel)
                .unwrap_err()
                .is_not_found()
        );
        let entries = client.list(&path, &cancel).unwrap();
        assert!(entries.iter().any(|entry| entry.name == "report.md"));
        let mut reader = client.open(&path.join("report.md"), &cancel).unwrap();
        assert_eq!(reader.len().unwrap(), 25);
        assert_eq!(reader.read_at(6, 6, &cancel).unwrap(), b"needle");
        reader.verify(&cancel).unwrap();
        reader.close(&cancel).unwrap();
        assert!(client.open(&path.join("link.md"), &cancel).is_err());
        assert!(client.list(&path.join("linked-dir"), &cancel).is_err());
        if let Ok(args) = std::env::var("JWM_PROFILE_SFTP_TEST_JUMP_ARGV") {
            let args: Vec<String> = serde_json::from_str(&args).unwrap();
            let via_jump =
                Client::connect(args.into_iter().map(Into::into).collect(), None, &cancel).unwrap();
            assert_eq!(
                via_jump
                    .open(&path.join("report.md"), &cancel)
                    .unwrap()
                    .read_at(0, 5, &cancel)
                    .unwrap(),
                b"mixed"
            );
        }
        let unknown: Vec<String> =
            serde_json::from_str(&std::env::var("JWM_PROFILE_SFTP_TEST_UNKNOWN_ARGV").unwrap())
                .unwrap();
        assert!(matches!(
            Client::connect(unknown.into_iter().map(Into::into).collect(), None, &cancel),
            Err(Error::HostKey)
        ));
    }
}

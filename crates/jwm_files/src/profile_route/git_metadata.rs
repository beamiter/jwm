//! Index-only capability. Never expose a caller-chosen arbitrary above-grant read.
use super::*;
use std::{ffi::OsStr, path::Component};
const INDEX_LIMIT: usize = 32 * 1024 * 1024;
const LINK_LIMIT: usize = 4096;
struct Lease {
    root: RemoteLocation,
    profile: Profile,
    key: Key,
    password: Option<Arc<Password>>,
    started: std::time::Instant,
}
impl Lease {
    fn new(uri: &str) -> Result<Self, String> {
        let root = parse(uri)?;
        let (profile, path) = checked(&root, Access::Data)?.ok_or("SSH 来源无效。")?;
        if path != Path::new(profile.root()) || root.uri() != profile.root_uri() {
            return Err("Git 元数据只允许从当前保存的 SSH 根目录检查。".into());
        }
        let key = key(&profile.alias())?;
        let password = state()
            .lock()
            .map_err(|_| "无法核对 SSH 会话。")?
            .passwords
            .get(&key)
            .cloned();
        Ok(Self {
            root,
            profile,
            key,
            password,
            started: std::time::Instant::now(),
        })
    }
    fn check(&self, cancel: &gio::Cancellable) -> Result<(), String> {
        if self.started.elapsed() > std::time::Duration::from_secs(45) {
            cancel.cancel();
            return Err("Git 元数据读取超时。".into());
        }
        if cancel.is_cancelled() {
            return Err("已取消 Git 元数据检查。".into());
        }
        let (profile, path) = checked(&self.root, Access::Data)?.ok_or("SSH 来源已移除。")?;
        if profile != self.profile
            || path != Path::new(self.profile.root())
            || key(&profile.alias())? != self.key
        {
            return Err("SSH 来源配置已改变。".into());
        }
        let state = state().lock().map_err(|_| "无法核对 SSH 会话。")?;
        let same = match (&self.password, state.passwords.get(&self.key)) {
            (None, None) => true,
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            _ => false,
        };
        if !same {
            return Err("SSH 连接凭据已更新，请重新检查 Git 元数据。".into());
        }
        Ok(())
    }
}
fn ordinary(
    client: &profile_sftp::Client,
    path: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    verify_directories(client, path, cancel)
}
fn read(
    lease: &Lease,
    client: &profile_sftp::Client,
    path: &Path,
    limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    lease.check(cancel)?;
    let mut reader = client.open(path, cancel).map_err(message)?;
    let len = reader.len().map_err(message)?;
    if len > limit as u64 {
        return Err("Git 元数据超出读取限制。".into());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    while bytes.len() < len as usize {
        lease.check(cancel)?;
        let chunk = reader
            .read_at(
                bytes.len() as u64,
                (len as usize - bytes.len()).min(profile_sftp::MAX_READ),
                cancel,
            )
            .map_err(message)?;
        if chunk.is_empty() {
            return Err("Git 元数据在读取时改变。".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    reader.verify(cancel).map_err(message)?;
    reader.close(cancel).map_err(message)?;
    lease.check(cancel)?;
    Ok(bytes)
}
fn line(bytes: &[u8]) -> Result<&str, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "Git 工作树地址不是 UTF-8。")?
        .trim_end_matches(['\r', '\n']);
    if text.is_empty() || text.contains(['\0', '\r', '\n']) {
        return Err("Git 工作树地址无效。".into());
    }
    Ok(text)
}
fn resolve(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let mut path = if Path::new(raw).is_absolute() {
        PathBuf::from("/")
    } else {
        base.to_path_buf()
    };
    for part in Path::new(raw).components() {
        match part {
            Component::RootDir => path = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if !path.pop() {
                    return Err("Git 工作树地址越界。".into());
                }
            }
            Component::Normal(name) => path.push(name),
            _ => return Err("Git 工作树地址无效。".into()),
        }
    }
    if !path.is_absolute()
        || path.as_os_str().as_encoded_bytes().len() > 4096
        || path.components().count() > 48
    {
        return Err("Git 工作树地址超出限制。".into());
    }
    Ok(path)
}
fn worktree_common(target: &Path) -> Result<PathBuf, String> {
    let worktrees = target
        .parent()
        .filter(|path| path.file_name() == Some(OsStr::new("worktrees")))
        .ok_or("仅允许常规 .git/worktrees 工作树元数据。")?;
    let common = worktrees
        .parent()
        .filter(|path| path.file_name() == Some(OsStr::new(".git")))
        .ok_or("工作树 Git 公共目录无效。")?;
    if target.file_name().is_none() {
        return Err("工作树 Git 地址无效。".into());
    }
    Ok(common.to_path_buf())
}
fn index(
    lease: &Lease,
    client: &profile_sftp::Client,
    git: &Path,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    ordinary(client, git, cancel)?;
    let bytes = read(lease, client, &git.join("index"), INDEX_LIMIT, cancel)?;
    if bytes.len() < 12
        || &bytes[..4] != b"DIRC"
        || !matches!(u32::from_be_bytes(bytes[4..8].try_into().unwrap()), 2..=4)
        || u32::from_be_bytes(bytes[8..12].try_into().unwrap()) > 160000
    {
        return Err("Git 索引格式无效或超出限制。".into());
    }
    ordinary(client, git, cancel)?;
    Ok(bytes)
}
pub(super) fn probe(
    uri: &str,
    ancestor: &Path,
    cancel: &gio::Cancellable,
) -> Result<Option<Vec<u8>>, String> {
    let lease = Lease::new(uri)?;
    lease.check(cancel)?;
    if !ancestor.is_absolute()
        || !Path::new(lease.profile.root()).starts_with(ancestor)
        || ancestor
            .components()
            .any(|part| !matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return Err("Git 探测路径必须是已授权根目录的祖先。".into());
    }
    let client = connect(&lease.profile, cancel, true, None)?;
    ordinary(&client, Path::new(lease.profile.root()), cancel)?;
    ordinary(&client, ancestor, cancel)?;
    let marker = ancestor.join(".git");
    let kind = match client.lstat(&marker, cancel) {
        Ok(value) => value.kind,
        Err(error) if error.is_not_found() => {
            ordinary(&client, ancestor, cancel)?;
            ordinary(&client, Path::new(lease.profile.root()), cancel)?;
            lease.check(cancel)?;
            return Ok(None);
        }
        Err(error) => return Err(message(error)),
    };
    let bytes = match kind {
        RemoteEntryKind::Directory => index(&lease, &client, &marker, cancel)?,
        RemoteEntryKind::File => {
            let link = read(&lease, &client, &marker, LINK_LIMIT, cancel)?;
            let raw = line(&link)?
                .strip_prefix("gitdir: ")
                .filter(|raw| !raw.is_empty())
                .ok_or("Git 工作树声明无效。")?;
            let target = resolve(ancestor, raw)?;
            let common = worktree_common(&target)?;
            ordinary(&client, &common, cancel)?;
            ordinary(&client, &target, cancel)?;
            let reverse_path = target.join("gitdir");
            let reverse = read(&lease, &client, &reverse_path, LINK_LIMIT, cancel)?;
            if resolve(&target, line(&reverse)?)? != marker {
                return Err("Git 工作树反向声明不匹配。".into());
            }
            let common_path = target.join("commondir");
            let declared_common = read(&lease, &client, &common_path, LINK_LIMIT, cancel)?;
            if resolve(&target, line(&declared_common)?)? != common {
                return Err("Git 工作树公共目录声明不匹配。".into());
            }
            let bytes = index(&lease, &client, &target, cancel)?;
            if read(&lease, &client, &marker, LINK_LIMIT, cancel)? != link
                || read(&lease, &client, &reverse_path, LINK_LIMIT, cancel)? != reverse
                || read(&lease, &client, &common_path, LINK_LIMIT, cancel)? != declared_common
            {
                return Err("Git 工作树声明在读取时改变。".into());
            }
            bytes
        }
        _ => return Err("Git 元数据路径不能是符号链接。".into()),
    };
    ordinary(&client, ancestor, cancel)?;
    ordinary(&client, Path::new(lease.profile.root()), cancel)?;
    lease.check(cancel)?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_paths_are_restricted_to_conventional_worktrees() {
        assert_eq!(
            worktree_common(Path::new("/repo/.git/worktrees/review")).unwrap(),
            PathBuf::from("/repo/.git")
        );
        assert!(worktree_common(Path::new("/etc/private")).is_err());
        assert!(worktree_common(Path::new("/repo/.git/modules/lib")).is_err());
        assert_eq!(
            resolve(Path::new("/repo/.git/worktrees/review"), "../..").unwrap(),
            PathBuf::from("/repo/.git")
        );
        assert!(resolve(Path::new("/"), "../../etc").is_err());
        assert!(line(b"/repo/.git\n/etc/passwd").is_err());
    }
}

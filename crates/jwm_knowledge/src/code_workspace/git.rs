//! Git plumbing uses a held repository directory and a read-only child policy.

mod sandbox;

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use rustix::fs::{Mode, OFlags, openat2};

use crate::{
    code_anchors::{GitRevision, well_formed_oid},
    local_source::{self, LocalIdentity, WITHIN_ROOT},
    store::Root,
    text_workspace::MAX_TEXT_BYTES,
};

const MAX_METADATA: usize = 16 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) fn capture(
    root: &Root,
    relative: &Path,
    displayed: &[u8],
    cancel: &Cancellation,
) -> Option<GitRevision> {
    let (root_fd, root_id) = local_source::open_root(&root.path).ok()?;
    if root.identity != root_id.key_bytes() {
        return None;
    }
    for parent in relative.parent()?.ancestors() {
        cancel.check().ok()?;
        let repository = match Repository::open_at(&root_fd, parent) {
            Ok(repository) => repository,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let path = relative.strip_prefix(parent).ok()?;
        let commit = repository.commit("HEAD", cancel)?;
        let blob = repository.blob(&commit, path, cancel)?;
        if repository.bytes(&blob, cancel)? != displayed || !repository.verify(root, parent) {
            return None;
        }
        return Some(GitRevision {
            commit,
            blob,
            repository: parent.as_os_str().as_bytes().to_vec(),
            path: path.as_os_str().as_bytes().to_vec(),
            repository_identity: repository.identity.key_bytes().to_vec(),
        });
    }
    None
}

pub(super) fn reopen(
    roots: &[Root],
    captured: &Path,
    revision: &GitRevision,
    cancel: &Cancellation,
) -> Option<Vec<u8>> {
    let parent = revision.repository_path();
    let path = revision.path();
    let root = roots
        .iter()
        .find(|root| root.path.join(parent).join(path) == captured)?;
    let (root_fd, root_id) = local_source::open_root(&root.path).ok()?;
    if root.identity != root_id.key_bytes() {
        return None;
    }
    let repository = Repository::open_at(&root_fd, parent).ok()?;
    if repository.identity.key_bytes().as_slice() != revision.repository_identity
        || repository.commit(&revision.commit, cancel)? != revision.commit
        || repository.blob(&revision.commit, path, cancel)? != revision.blob
    {
        return None;
    }
    let bytes = repository.bytes(&revision.blob, cancel)?;
    repository.verify(root, parent).then_some(bytes)
}

struct Repository {
    directory: File,
    identity: LocalIdentity,
    policy: sandbox::ReadOnlyGit,
}

impl Repository {
    fn open_at(root: &File, relative: &Path) -> io::Result<Self> {
        let directory = File::from(openat2(
            root,
            relative.join(".git"),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )?);
        let metadata = directory.metadata()?;
        let identity = local_source::file_identity(&directory, FileVersion::from(&metadata));
        if !metadata.is_dir() || identity.birth_time.is_none() {
            return Err(io::Error::other("Unverified Git directory"));
        }
        let policy = sandbox::ReadOnlyGit::new(&directory)?;
        Ok(Self {
            directory,
            identity,
            policy,
        })
    }

    fn verify(&self, root: &Root, relative: &Path) -> bool {
        let Ok((root_fd, root_id)) = local_source::open_root(&root.path) else {
            return false;
        };
        if root_id.key_bytes().as_slice() != root.identity {
            return false;
        }
        let Ok(directory) = openat2(
            &root_fd,
            relative.join(".git"),
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        ) else {
            return false;
        };
        let directory = File::from(directory);
        directory.metadata().is_ok_and(|metadata| {
            local_source::file_identity(&directory, FileVersion::from(&metadata)) == self.identity
        })
    }

    fn commit(&self, reference: &str, cancel: &Cancellation) -> Option<String> {
        let revision = format!("{reference}^{{commit}}");
        let bytes = self.git(["rev-parse", "--verify", &revision], MAX_METADATA, cancel)?;
        let commit = std::str::from_utf8(bytes.strip_suffix(b"\n")?).ok()?;
        well_formed_oid(commit).then(|| commit.to_owned())
    }

    fn blob(&self, commit: &str, path: &Path, cancel: &Cancellation) -> Option<String> {
        let args = ["ls-tree", "--full-tree", "-z", commit, "--"].map(OsStr::new);
        let response = self.git(
            args.into_iter().chain([path.as_os_str()]),
            MAX_METADATA,
            cancel,
        )?;
        let entry = response.strip_suffix(b"\0")?;
        let separator = entry.iter().position(|byte| *byte == b'\t')?;
        let header = &entry[..separator];
        let matched = &entry[separator + 1..];
        if matched != path.as_os_str().as_bytes() {
            return None;
        }
        let header = std::str::from_utf8(header).ok()?;
        let (kind, blob) = header.rsplit_once(' ')?;
        (matches!(kind, "100644 blob" | "100755 blob")
            && well_formed_oid(blob)
            && blob.len() == commit.len())
        .then(|| blob.to_owned())
    }

    fn bytes(&self, blob: &str, cancel: &Cancellation) -> Option<Vec<u8>> {
        self.git(["cat-file", "blob", blob], MAX_TEXT_BYTES, cancel)
    }

    fn git(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        limit: usize,
        cancel: &Cancellation,
    ) -> Option<Vec<u8>> {
        cancel.check().ok()?;
        use std::os::fd::AsRawFd;
        let mut command = Command::new(self.policy.git_path());
        command
            .env_clear()
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .args([
                "--git-dir=.",
                "--no-pager",
                "--literal-pathspecs",
                "--no-replace-objects",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "protocol.allow=never",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let git_dir = self.directory.as_raw_fd();
        let ruleset = self.policy.raw_fd();
        // SAFETY: the referenced fds stay live through spawn. Child setup uses
        // only fchdir, prctl and the Landlock syscall before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(git_dir) < 0 {
                    return Err(io::Error::last_os_error());
                }
                sandbox::restrict(ruleset)
            });
        }
        let mut child = GitChild(command.spawn().ok()?);
        let mut stdout = child.0.stdout.take()?;
        let fd = stdout.as_raw_fd();
        // stdout is the fresh read endpoint of a private child pipe.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return None;
        }
        let deadline = Instant::now() + GIT_TIMEOUT;
        let mut bytes = Vec::new();
        let mut buffer = [0; 8192];
        while Instant::now() < deadline {
            cancel.check().ok()?;
            match stdout.read(&mut buffer) {
                Ok(0) => {
                    if let Some(status) = child.0.try_wait().ok()? {
                        return status.success().then_some(bytes);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(count) if count <= limit - bytes.len() => {
                    bytes.extend_from_slice(&buffer[..count])
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                _ => return None,
            }
        }
        None
    }
}

struct GitChild(Child);

impl Drop for GitChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

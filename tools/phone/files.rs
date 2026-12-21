//! Bidirectional drop folders. A phone can publish one regular file at a
//! time to Inbox and fetch only regular files deliberately placed in Outbox.
//! The wire never contains local paths, even in an error response.
use super::session::Reply;
use base64::prelude::*;
use jwm::remote::relay_setup::ensure_private_dir;
use serde::Deserialize;
use serde_json::json;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tempfile::NamedTempFile;

const CHUNK: usize = 128 * 1024;
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_SESSION: u64 = MAX_FILE * 4;
const MAX_FILES: usize = 64;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Action {
    List {},
    Download {
        name: String,
        version: String,
        offset: u64,
    },
    Begin {
        name: String,
        size: u64,
    },
    Append {
        id: u32,
        offset: u64,
        data: String,
    },
    Finish {
        id: u32,
    },
    Cancel {
        id: u32,
    },
}

#[derive(Default)]
pub(super) struct Files {
    upload: Option<Upload>,
    published: usize,
    bytes: u64,
}

struct Upload {
    id: u32,
    name: String,
    size: u64,
    offset: u64,
    file: NamedTempFile,
}

fn safe_name(value: &str) -> bool {
    (1..=240).contains(&value.len())
        && value.trim() == value
        && !value.starts_with('.')
        && !value.chars().any(|c| {
            c.is_control()
                || matches!(c,
            '/' | '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub(super) fn root() -> io::Result<PathBuf> {
    let path = crate::backup::download_dir()?.join("JWM Remote");
    // A symlink in place of Inbox or Outbox must not expand the grant.
    for directory in [&path, &path.join("Inbox"), &path.join("Outbox")] {
        ensure_private_dir(directory)?;
    }
    Ok(path)
}

fn allowed(metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.nlink() == 1
        && metadata.len() <= MAX_FILE
        && metadata.uid() == unsafe { libc::geteuid() }
}

fn version(metadata: &Metadata) -> String {
    format!(
        "{:x}-{:x}-{:x}-{:x}-{:x}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

fn list(path: &Path) -> io::Result<Reply> {
    let mut files = Vec::new();
    for entry in fs::read_dir(path)?.take(1024).flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !safe_name(&name) || !allowed(&metadata) {
            continue;
        }
        files.push(json!({"name": name, "size": metadata.len(), "version": version(&metadata)}));
        if files.len() == MAX_FILES {
            break;
        }
    }
    files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(Reply::Json(serde_json::to_vec(&json!({"files": files}))?))
}

fn download(path: &Path, name: String, expected: String, offset: u64) -> io::Result<Reply> {
    if !safe_name(&name) {
        return Ok(Reply::Status(422));
    }
    let path = path.join(name);
    if !fs::symlink_metadata(&path).is_ok_and(|m| allowed(&m)) {
        return Ok(Reply::Status(404));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !allowed(&metadata) || version(&metadata) != expected || offset > metadata.len() {
        return Ok(Reply::Status(409));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; (metadata.len() - offset).min(CHUNK as u64) as usize];
    file.read_exact(&mut bytes)?;
    if version(&file.metadata()?) != expected {
        return Ok(Reply::Status(409));
    }
    Ok(Reply::Json(serde_json::to_vec(&json!({
        "data": BASE64_STANDARD.encode(bytes), "size": metadata.len()
    }))?))
}

impl Files {
    pub fn handle(&mut self, action: Action, revoked: &AtomicBool) -> io::Result<Reply> {
        self.run(action, &root()?, revoked)
    }

    fn run(&mut self, action: Action, root: &Path, revoked: &AtomicBool) -> io::Result<Reply> {
        if revoked.load(Ordering::Acquire) {
            return Ok(Reply::Status(401));
        }
        let inbox = root.join("Inbox");
        match action {
            Action::List {} => list(&root.join("Outbox")),
            Action::Download {
                name,
                version,
                offset,
            } => download(&root.join("Outbox"), name, version, offset),
            Action::Begin { name, size } => {
                if !safe_name(&name) {
                    return Ok(Reply::Status(422));
                }
                if size > MAX_FILE || self.bytes + size > MAX_SESSION || self.published >= MAX_FILES
                {
                    return Ok(Reply::Status(413));
                }
                if fs::symlink_metadata(inbox.join(&name)).is_ok() {
                    return Ok(Reply::Status(409));
                }
                let id = rand::random::<u32>().max(1);
                self.upload = Some(Upload {
                    id,
                    name,
                    size,
                    offset: 0,
                    file: NamedTempFile::new_in(&inbox)?,
                });
                Ok(Reply::Json(serde_json::to_vec(
                    &json!({"id": id, "chunk": CHUNK}),
                )?))
            }
            Action::Append { id, offset, data } => {
                let Some(upload) = self
                    .upload
                    .as_mut()
                    .filter(|u| u.id == id && u.offset == offset)
                else {
                    return Ok(Reply::Status(409));
                };
                let Ok(bytes) = BASE64_STANDARD.decode(data) else {
                    return Ok(Reply::Status(422));
                };
                if bytes.is_empty()
                    || bytes.len() > CHUNK
                    || upload.offset + bytes.len() as u64 > upload.size
                {
                    return Ok(Reply::Status(413));
                }
                if let Err(error) = upload.file.write_all(&bytes) {
                    self.upload = None;
                    return Err(error);
                }
                upload.offset += bytes.len() as u64;
                // Charge writes even if the transfer is canceled, replaced
                // by another Begin, or collides with an existing file.
                self.bytes += bytes.len() as u64;
                Ok(Reply::Status(204))
            }
            Action::Finish { id } => {
                if !self
                    .upload
                    .as_ref()
                    .is_some_and(|u| u.id == id && u.offset == u.size)
                {
                    return Ok(Reply::Status(409));
                }
                let upload = self.upload.take().unwrap();
                upload.file.as_file().sync_all()?;
                if revoked.load(Ordering::Acquire) {
                    return Ok(Reply::Status(401));
                }
                match upload.file.persist_noclobber(inbox.join(upload.name)) {
                    Ok(_) => {
                        self.published += 1;
                        File::open(inbox)?.sync_all()?;
                        Ok(Reply::Status(204))
                    }
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        Ok(Reply::Status(409))
                    }
                    Err(error) => Err(error.error),
                }
            }
            Action::Cancel { id } => {
                if self.upload.as_ref().is_some_and(|u| u.id == id) {
                    self.upload = None;
                }
                Ok(Reply::Status(204))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_a_single_visible_basename_is_accepted() {
        for name in [
            "",
            "../token",
            "a/b",
            "a\\b",
            " /tmp",
            ".hidden",
            "evil\u{202e}exe",
            "a\0b",
            "..",
            "  ",
        ] {
            assert!(!safe_name(name), "{name:?}");
        }
        assert!(safe_name("手机 笔记 1.txt"));
    }

    #[test]
    fn canceled_writes_count_toward_the_session_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        ensure_private_dir(&root.join("Inbox")).unwrap();
        let mut files = Files {
            bytes: MAX_SESSION - 2,
            ..Files::default()
        };
        let revoked = AtomicBool::new(false);
        let begin = || Action::Begin {
            name: "test".into(),
            size: 2,
        };
        files.run(begin(), root, &revoked).unwrap();
        let id = files.upload.as_ref().unwrap().id;
        let append = Action::Append {
            id,
            offset: 0,
            data: BASE64_STANDARD.encode(b"x"),
        };
        assert!(matches!(
            files.run(append, root, &revoked).unwrap(),
            Reply::Status(204)
        ));
        files.run(Action::Cancel { id }, root, &revoked).unwrap();
        assert_eq!(files.bytes, MAX_SESSION - 1);
        assert!(matches!(
            files.run(begin(), root, &revoked).unwrap(),
            Reply::Status(413)
        ));
    }

    #[test]
    fn upload_is_private_atomic_bounded_and_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let inbox = root.join("Inbox");
        ensure_private_dir(&inbox).unwrap();
        let mut files = Files::default();
        let revoked = AtomicBool::new(false);
        let begin = || Action::Begin {
            name: "test".into(),
            size: 2,
        };
        assert!(matches!(
            files.run(begin(), root, &revoked).unwrap(),
            Reply::Json(_)
        ));
        let id = files.upload.as_ref().unwrap().id;
        let send = |offset, data| Action::Append {
            id,
            offset,
            data: BASE64_STANDARD.encode(data),
        };
        assert!(matches!(
            files.run(send(1, b"aa"), root, &revoked).unwrap(),
            Reply::Status(409)
        ));
        assert!(matches!(
            files.run(Action::Finish { id }, root, &revoked).unwrap(),
            Reply::Status(409)
        ));
        assert!(matches!(
            files.run(send(0, b"ok"), root, &revoked).unwrap(),
            Reply::Status(204)
        ));
        assert!(!inbox.join("test").exists());
        fs::write(inbox.join("test"), b"keep").unwrap();
        assert!(matches!(
            files.run(Action::Finish { id }, root, &revoked).unwrap(),
            Reply::Status(409)
        ));
        assert_eq!(fs::read(inbox.join("test")).unwrap(), b"keep");
        fs::remove_file(inbox.join("test")).unwrap();
        files.run(begin(), root, &revoked).unwrap();
        let id = files.upload.as_ref().unwrap().id;
        revoked.store(true, Ordering::Release);
        assert!(matches!(
            files.run(Action::Finish { id }, root, &revoked).unwrap(),
            Reply::Status(401)
        ));
        drop(files);
        assert!(fs::read_dir(inbox).unwrap().next().is_none());
    }

    #[test]
    fn outbox_refuses_links_and_changed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("note"), b"safe").unwrap();
        let version = version(&fs::metadata(root.join("note")).unwrap());
        let get = |name: &str| download(root, name.into(), version.clone(), 0).unwrap();
        assert!(matches!(get("note"), Reply::Json(_)));
        symlink(root.join("note"), root.join("link")).unwrap();
        assert!(matches!(get("link"), Reply::Status(404)));
        fs::write(root.join("note"), b"changed").unwrap();
        assert!(matches!(get("note"), Reply::Status(409)));
        fs::hard_link(root.join("note"), root.join("hard")).unwrap();
        assert!(matches!(get("hard"), Reply::Status(404)));
    }
}

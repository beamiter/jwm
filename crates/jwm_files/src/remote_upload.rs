//! Read an ordinary local file through the Files identity-checked input path.

use crate::remote_copy::Input;
use gtk4::{gio, prelude::*};
use jwm_file_core::{Cancellation, DirectoryHandle, FileIdentity, PreviewSource};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone)]
pub(super) struct SelectedSource {
    path: PathBuf,
    identity: Option<(FileIdentity, FileIdentity)>,
}

impl SelectedSource {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            identity: None,
        }
    }

    pub(super) fn observed(path: PathBuf, parent: FileIdentity, file: FileIdentity) -> Self {
        Self {
            path,
            identity: Some((parent, file)),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) struct Source {
    witness: PreviewSource,
    pub(super) input: File,
}

impl Source {
    pub(super) fn open(selected: &SelectedSource) -> Result<Self, String> {
        let path = selected.path();
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err("请选择一个本地文件。".into());
        };
        if !path.is_absolute() {
            return Err("请选择一个本地文件。".into());
        }
        let directory = DirectoryHandle::open(parent).map_err(|error| error.to_string())?;
        let expected = match selected.identity {
            Some((parent, file)) if directory.identity() == parent => file,
            Some(_) => return Err("本地源文件夹已变化，请重新选择文件。".into()),
            None => {
                let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
                if !metadata.is_file() {
                    return Err("只能上传普通文件。".into());
                }
                FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                }
            }
        };
        let witness = directory
            .open_preview_source(parent, name, expected, &Cancellation::default())
            .map_err(|error| error.to_string())?;
        let input = witness.clone_input().map_err(|error| error.to_string())?;
        Ok(Self { witness, input })
    }

    pub(super) fn length(&self) -> u64 {
        self.witness.version().byte_len()
    }

    pub(super) fn verify(&self) -> Result<(), String> {
        self.witness
            .verify(&Cancellation::default())
            .map_err(|error| error.to_string())
    }
}

impl Input for Source {
    fn length(&self) -> u64 {
        Source::length(self)
    }

    fn read(&mut self, buffer: &mut [u8], cancel: &gio::Cancellable) -> Result<usize, String> {
        loop {
            if cancel.is_cancelled() {
                return Err("已取消上传。".into());
            }
            match self.input.read(buffer) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                result => return result.map_err(|error| error.to_string()),
            }
        }
    }

    fn verify(&mut self, cancel: &gio::Cancellable) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("已取消上传。".into());
        }
        Source::verify(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_source_rejects_replaced_files_and_rebound_parents() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-upload-observation-{}",
            gtk4::glib::uuid_string_random()
        )));
        let parent = fixture.0.join("parent");
        let path = parent.join("source");
        fs::create_dir_all(&parent).unwrap();
        fs::write(&path, b"original").unwrap();
        let observe = || {
            let stat = fs::symlink_metadata(&path).unwrap();
            let file = FileIdentity {
                device: stat.dev(),
                inode: stat.ino(),
            };
            let parent_id = DirectoryHandle::open(&parent).unwrap().identity();
            SelectedSource::observed(path.clone(), parent_id, file)
        };
        let selected = observe();
        assert_eq!(Source::open(&selected).unwrap().length(), 8);

        let replacement = parent.join("replacement");
        fs::write(&replacement, b"replacement").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(Source::open(&selected).is_err());

        let selected = observe();
        let moved = fixture.0.join("moved");
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir(&parent).unwrap();
        // The leaf is still the exact same inode, on the same device. The
        // observation must also bind the parent that contained it.
        fs::hard_link(moved.join("source"), &path).unwrap();
        assert!(Source::open(&selected).is_err());

        let mut input = Source::open(&SelectedSource::new(path)).unwrap().input;
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"replacement");
    }
}

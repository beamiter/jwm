//! Read an ordinary local file through the Files identity-checked input path.

use jwm_file_core::{Cancellation, DirectoryHandle, FileIdentity, PreviewSource};
use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::Path,
};

pub(super) struct Source {
    witness: PreviewSource,
    pub(super) input: File,
}

impl Source {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err("请选择一个本地文件。".into());
        };
        if !path.is_absolute() {
            return Err("请选择一个本地文件。".into());
        }
        let directory = DirectoryHandle::open(parent).map_err(|error| error.to_string())?;
        let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("只能上传普通文件。".into());
        }
        let expected = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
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

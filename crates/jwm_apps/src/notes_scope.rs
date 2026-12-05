//! The explicit, local notebook chosen by a Notes launcher.

use jwm_content_core::FileVersion;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub(crate) const CHANGED: &str = "笔记本目录已被替换，请重新打开。";

#[derive(Clone, Debug)]
pub(crate) struct NotebookScope {
    root: PathBuf,
    identity: (u64, u64),
    directory: Arc<File>,
}

impl NotebookScope {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
        let mut root = PathBuf::from("/");
        let mut directory = open_directory(Path::new("/"))?;
        // Observe every named component before reducing a parent component.
        // This rejects directories reached through aliases or symlinks.
        for part in absolute.components() {
            match part {
                Component::RootDir | Component::CurDir => continue,
                Component::ParentDir => root.pop(),
                Component::Normal(name) => {
                    directory = open_directory(&descriptor_path(&directory).join(name))?;
                    root.push(name);
                    continue;
                }
                _ => return Err("请选择本地笔记本目录。".into()),
            };
            directory = open_directory(&descriptor_path(&directory).join(".."))?;
        }
        let scope = Self {
            root,
            identity: directory_identity(&directory)?,
            directory: Arc::new(directory),
        };
        scope.verify()?;
        Ok(scope)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn identity(&self) -> (u64, u64) {
        self.identity
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        let mut directory = open_directory(Path::new("/"))?;
        for part in self.root.components() {
            if let Component::Normal(name) = part {
                directory =
                    open_directory(&descriptor_path(&directory).join(name)).map_err(|_| CHANGED)?;
            }
        }
        if directory_identity(&directory)? != self.identity {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn directory(&self) -> Result<File, String> {
        self.verify()?;
        self.directory
            .try_clone()
            .map_err(|error| error.to_string())
    }

    pub(crate) fn member_path(&self, path: &Path) -> Result<PathBuf, String> {
        let path = self.root.join(path);
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| "文件不在所选笔记本中。")?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("文件路径超出所选笔记本。".into());
        }
        // Rebuild the checked components to canonicalize ordinary path separators.
        Ok(self.root.join(relative.components().collect::<PathBuf>()))
    }

    pub(crate) fn member_parent(&self, path: &Path) -> Result<File, String> {
        let member = self.member_path(path)?;
        let parent = member.parent().ok_or("找不到笔记所在目录。")?;
        let relative = parent
            .strip_prefix(&self.root)
            .map_err(|_| "文件不在所选笔记本中。")?;
        let mut directory = self.directory()?;
        for component in relative.components() {
            directory = open_directory(&descriptor_path(&directory).join(component.as_os_str()))?;
        }
        self.verify()?;
        Ok(directory)
    }

    pub(crate) fn application_id(&self, base: &str) -> String {
        let mut digest = Sha256::new();
        digest.update(self.identity.0.to_le_bytes());
        digest.update(self.identity.1.to_le_bytes());
        // Winit prefers a named Wayland display when XWayland is also present.
        // The unused DISPLAY must not give an integrated launch a different host.
        let wayland = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|display| !display.is_empty());
        let (backend, display) = match wayland {
            Some(display) => ("wayland", Some(display.into())),
            None => ("x11", std::env::var_os("DISPLAY")),
        };
        for value in [
            Some(self.root.as_os_str().to_owned()),
            std::env::var_os("XDG_RUNTIME_DIR"),
            std::env::var_os("XDG_SESSION_ID"),
            Some(backend.into()),
            display,
        ] {
            let bytes = value.as_deref().map_or_else(|| &[][..], OsStrExt::as_bytes);
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        }
        format!("{base}.Notebook{:x}", digest.finalize())
    }
}

pub(crate) fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_directory(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("无法打开笔记本目录：{error}"))
}

fn directory_identity(file: &File) -> Result<(u64, u64), String> {
    file.metadata()
        .map(|metadata| FileVersion::from(&metadata).identity())
        .map_err(|error| error.to_string())
}

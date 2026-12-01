//! Private descriptor-relative storage primitives shared by Notes data stores.
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
};
pub(super) fn anchored(directory: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name)
}
pub(super) fn private(metadata: &fs::Metadata, directory: bool) -> Result<(), String> {
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }
    {
        return Err("本地存储包含非私有目录、链接或异常文件，已保留。".into());
    }
    Ok(())
}
pub(super) fn child(parent: &File, name: &str, create: bool) -> Result<File, String> {
    let path = anchored(parent, name);
    if create {
        let name = CString::new(name).map_err(|e| e.to_string())?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.to_string());
            }
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| e.to_string())?;
    private(&file.metadata().map_err(|e| e.to_string())?, true)?;
    Ok(file)
}
pub(super) fn rename(parent: &File, old: &str, new: &str) -> Result<(), String> {
    let old = CString::new(old).map_err(|e| e.to_string())?;
    let new = CString::new(new).map_err(|e| e.to_string())?;
    if unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            old.as_ptr(),
            parent.as_raw_fd(),
            new.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd, RawFd},
    path::{Path, PathBuf},
};

use rustix::fs::{Mode, OFlags, open};

// linux/landlock.h. ABI 1 handles file writes and namespace operations. Newer
// ABIs also block cross-directory rename, truncate and TCP access.
const ABI_VERSION: libc::c_uint = 1;
const PATH_BENEATH: libc::c_int = 1;
const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const FS_V1: u64 = (1 << 13) - 1;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const TCP_BIND_AND_CONNECT: u64 = 3;

#[repr(C)]
struct Ruleset {
    filesystem: u64,
    network: u64,
}

#[repr(C, packed)]
struct PathRule {
    access: u64,
    parent_fd: RawFd,
}

pub(super) struct ReadOnlyGit {
    executable: PathBuf,
    ruleset: File,
}

impl ReadOnlyGit {
    pub(super) fn new(repository: &File) -> io::Result<Self> {
        // SAFETY: ABI discovery takes a null attribute and zero size.
        let abi = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<Ruleset>(),
                0_usize,
                ABI_VERSION,
            )
        };
        if abi < 1 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = Ruleset {
            filesystem: FS_V1,
            network: 0,
        };
        if abi >= 2 {
            attributes.filesystem |= REFER;
        }
        if abi >= 3 {
            attributes.filesystem |= TRUNCATE;
        }
        let bytes = if abi >= 4 {
            attributes.network = TCP_BIND_AND_CONNECT;
            size_of::<Ruleset>()
        } else {
            size_of::<u64>()
        };
        // SAFETY: the initialized attributes match the negotiated ABI size.
        let fd =
            unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attributes, bytes, 0_u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: create_ruleset returned a new CLOEXEC descriptor.
        let ruleset = unsafe { File::from_raw_fd(fd as RawFd) };
        allow(&ruleset, repository, READ_FILE | READ_DIR)?;
        let executable = [Path::new("/usr/bin/git"), Path::new("/bin/git")]
            .into_iter()
            .find_map(|file| file.canonicalize().ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "Local Git executable not found")
            })?;
        allow(&ruleset, &path_fd(&executable)?, EXECUTE | READ_FILE)?;
        // The dynamic linker and system libraries are trusted platform files.
        for path in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
            if let Ok(directory) = path_fd(Path::new(path)) {
                allow(&ruleset, &directory, EXECUTE | READ_FILE | READ_DIR)?;
            }
        }
        // Git opens /dev/null read-write during descriptor initialization.
        allow(
            &ruleset,
            &path_fd(Path::new("/dev/null"))?,
            READ_FILE | WRITE_FILE,
        )?;
        if let Ok(cache) = path_fd(Path::new("/etc/ld.so.cache")) {
            allow(&ruleset, &cache, READ_FILE)?;
        }
        Ok(Self {
            executable,
            ruleset,
        })
    }

    pub(super) fn git_path(&self) -> &Path {
        &self.executable
    }

    pub(super) fn raw_fd(&self) -> RawFd {
        self.ruleset.as_raw_fd()
    }
}

fn path_fd(path: &Path) -> io::Result<File> {
    Ok(File::from(open(
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

fn allow(ruleset: &File, path: &File, access: u64) -> io::Result<()> {
    let rule = PathRule {
        access,
        parent_fd: path.as_raw_fd(),
    };
    // SAFETY: the path rule matches the packed kernel ABI and both fds are live.
    let result = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            PATH_BENEATH,
            &rule,
            0_u32,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn restrict(ruleset: RawFd) -> io::Result<()> {
    // SAFETY: called in the Git child before exec, with a live ruleset fd.
    let result = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0_u32) == 0
    };
    if result {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

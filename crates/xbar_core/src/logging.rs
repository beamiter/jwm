//! Optional frontend logging initialization.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use flexi_logger::{Cleanup, Criterion, Duplicate, FileSpec, Logger, LoggerHandle, Naming};

mod queued;

/// Initialize the process-global logger used by bar frontends.
///
/// Logs use an owner-only per-user directory below `/var/tmp` or the temporary
/// directory. If neither is safe, logging falls back to stderr. `shared_path` is included in
/// the basename so one frontend process per monitor receives a distinct file.
pub fn init(program_name: &str, shared_path: &str) -> Result<()> {
    start(program_name, shared_path, false).map(drop)
}

/// Start a bounded file writer for an event loop that must stay responsive
/// during filesystem stalls. Keep the handle until shutdown. Flush the logger
/// explicitly before replacing the process with `exec`.
pub fn init_queued(program_name: &str, shared_path: &str) -> Result<LoggerHandle> {
    start(program_name, shared_path, true)
}

fn start(program_name: &str, shared_path: &str, queued: bool) -> Result<LoggerHandle> {
    let log_spec = std::env::var("RUST_LOG").unwrap_or_else(|_| "debug".to_owned());
    let logger = Logger::try_with_str(log_spec)?;
    let override_dir = std::env::var_os("JWM_LOG_DIR");
    if override_dir.as_deref().is_some_and(|path| path.is_empty()) {
        return Ok(logger.start()?);
    }
    let log_dir = match preferred_log_directory(override_dir.as_deref().map(Path::new)) {
        Ok(directory) => directory,
        Err(error) => {
            let handle = logger.start()?;
            log::warn!("Private log directory unavailable; logging to stderr: {error}");
            return Ok(handle);
        }
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let log_filename = format!(
        "{}_{}_p{}",
        frontend_basename(program_name, shared_path),
        timestamp,
        std::process::id()
    );
    let spec = FileSpec::default()
        .directory(&log_dir)
        .basename(log_filename)
        .suffix("log");
    let logger = logger
        .format_for_stderr(flexi_logger::colored_opt_format)
        .duplicate_to_stdout(Duplicate::Info);
    let rotation = Criterion::Size(10_000_000);
    let cleanup = Cleanup::KeepLogFiles(5);
    let logger = if queued {
        let (file, handle) = flexi_logger::writers::FileLogWriter::builder(spec)
            .rotate(rotation, Naming::Numbers, cleanup)
            .cleanup_in_background_thread(false)
            .try_build_with_handle()?;
        logger.log_to_writer(Box::new(queued::QueuedFile::new(file, handle)?))
    } else {
        logger
            .format_for_files(flexi_logger::detailed_format)
            .log_to_file(spec)
            .rotate(rotation, Naming::Numbers, cleanup)
    };
    let handle = logger.start()?;

    log::info!("Log directory: {}", log_dir.display());
    Ok(handle)
}

#[cfg(unix)]
fn private_log_directory(path: &Path, uid: u32) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != uid
        || metadata.permissions().mode() & 0o777 != 0o700
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "log directory must be a real directory owned by this user with mode 0700",
        ));
    }
    Ok(path.to_owned())
}

#[cfg(unix)]
fn preferred_log_directory(explicit: Option<&Path>) -> std::io::Result<PathBuf> {
    // SAFETY: geteuid has no preconditions and does not mutate process state.
    let uid = unsafe { libc::geteuid() };
    if let Some(path) = explicit {
        if !path.is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "JWM_LOG_DIR must be an absolute path",
            ));
        }
        return private_log_directory(path, uid);
    }
    let name = format!("jwm-logs-{uid}");
    private_log_directory(&Path::new("/var/tmp").join(&name), uid)
        .or_else(|_| private_log_directory(&std::env::temp_dir().join(name), uid))
}

#[cfg(not(unix))]
fn preferred_log_directory(_explicit: Option<&Path>) -> std::io::Result<PathBuf> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "owner-only file logging is not implemented on this platform",
    ))
}

fn frontend_basename(program_name: &str, shared_path: &str) -> String {
    if shared_path.is_empty() {
        return program_name.to_owned();
    }

    Path::new(shared_path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| format!("{program_name}_{name}"))
        .unwrap_or_else(|| program_name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::frontend_basename;

    #[test]
    fn basename_distinguishes_shared_monitor_paths() {
        assert_eq!(frontend_basename("xbar", ""), "xbar");
        assert_eq!(
            frontend_basename("xbar", "/dev/shm/jwm_bar_p4242_mon_2"),
            "xbar_jwm_bar_p4242_mon_2"
        );
    }
    #[cfg(unix)]
    #[test]
    fn private_directory_rejects_symlinks_and_unsafe_permissions() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "jwm-log-test-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let private = root.join("private");
        assert_eq!(
            super::private_log_directory(&private, uid).unwrap(),
            private
        );
        assert!(super::private_log_directory(&private, uid).is_ok());
        assert_eq!(
            super::preferred_log_directory(Some(&private)).unwrap(),
            private
        );
        assert!(super::preferred_log_directory(Some(std::path::Path::new("relative"))).is_err());
        assert!(super::private_log_directory(&private, uid.wrapping_add(1)).is_err());
        let link = root.join("link");
        symlink(&private, &link).unwrap();
        assert!(super::private_log_directory(&link, uid).is_err());
        assert!(super::preferred_log_directory(Some(&link)).is_err());
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::private_log_directory(&private, uid).is_err());
        assert_eq!(
            std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let file = root.join("file");
        std::fs::write(&file, "unchanged").unwrap();
        assert!(super::private_log_directory(&file, uid).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "unchanged");
        std::fs::remove_dir_all(root).unwrap();
    }
}

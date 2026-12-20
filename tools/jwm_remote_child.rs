//! The lifetime of a temporary host or route check belongs to its Hub window.
use jwm::remote::relay::ShareProgress;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

/// One local, non-blocking datagram per change. Keep host diagnostics on
/// stderr and never derive the viewer's grant from logs or relay presence.
pub(super) fn watch_progress(command: &mut Command) -> io::Result<UnixDatagram> {
    let (reader, writer) = UnixDatagram::pair()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    command
        .arg("--foreground-status")
        .stdout(std::os::fd::OwnedFd::from(writer));
    Ok(reader)
}

pub(super) fn report_progress(state: ShareProgress) {
    use std::io::Write;
    if let Ok(mut message) = serde_json::to_vec(&state) {
        message.push(b'\n');
        let _ = io::stdout().lock().write_all(&message);
    }
}

pub(super) fn latest_progress(reader: &UnixDatagram) -> io::Result<Option<ShareProgress>> {
    let mut latest = None;
    let mut buf = [0; 128];
    for _ in 0..16 {
        match reader.recv(&mut buf) {
            Ok(n) => latest = Some(serde_json::from_slice(&buf[..n])?),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(latest)
}

/// An open Hub can outlive an atomic upgrade. On Linux its executable
/// name then ends in " (deleted)". Never persist that name in a service or
/// spawn a different binary that happens to have taken the original path.
pub(super) fn installed_executable() -> io::Result<PathBuf> {
    let reopen = || {
        io::Error::other("Remote Control was updated or moved. Close and reopen Remote Control.")
    };
    let path = std::env::current_exe().map_err(|_| reopen())?;
    let file = std::fs::metadata(&path).map_err(|_| reopen())?;
    if !file.is_file() || file.mode() & 0o111 == 0 {
        return Err(reopen());
    }
    #[cfg(target_os = "linux")]
    {
        let running = std::fs::metadata("/proc/self/exe").map_err(|_| reopen())?;
        if (file.dev(), file.ino()) != (running.dev(), running.ino()) {
            return Err(reopen());
        }
    }
    Ok(path)
}

/// Reap the exact child we started, even when the display or JWM goes away.
pub(super) struct Foreground(Child);

impl Drop for Foreground {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            // SAFETY: an unreaped child cannot have its PID reused.
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM) };
            for _ in 0..50 {
                if self.0.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl Foreground {
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let parent = std::process::id();
            // SAFETY: between fork and exec use only async-signal-safe operations.
            // Check for a parent exit before prctl installed the death signal.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(io::Error::from_raw_os_error(libc::ECANCELED));
                    }
                    Ok(())
                });
            }
        }
        command.spawn().map(Self)
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.0.try_wait()
    }
}

//! OpenSSH's native JWM prompt entry point. Only the answer goes to stdout.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::ExitCode;

/// OpenSSH re-executes this binary as SSH_ASKPASS, with its prompt as one argument.
pub fn maybe_run() -> Option<ExitCode> {
    if std::env::var_os("JWM_REMOTE_ASKPASS").as_deref() != Some(std::ffi::OsStr::new("1"))
        || std::env::var_os("SSH_ASKPASS_REQUIRE").as_deref() != Some(std::ffi::OsStr::new("force"))
    {
        return None;
    }
    Some(match run() {
        Ok(true) => ExitCode::SUCCESS,
        // Do not echo prompts or answers on failure. They may contain secrets.
        Ok(false) | Err(_) => ExitCode::FAILURE,
    })
}

fn run() -> jwm::remote::RemoteResult<bool> {
    let executable = std::env::current_exe()?;
    if std::env::var_os("SSH_ASKPASS").as_deref() != Some(executable.as_os_str()) {
        return Ok(false);
    }
    let mut arguments = std::env::args_os().skip(1);
    let Some(message) = arguments.next().and_then(|value| value.into_string().ok()) else {
        return Ok(false);
    };
    if arguments.next().is_some() || message.len() > 16 * 1024 || message.contains('\0') {
        return Ok(false);
    }
    // Closing or killing SSH must also close its pending native prompt.
    let parent = unsafe { libc::getppid() };
    // SAFETY: these calls have no memory-safety preconditions.
    unsafe {
        if parent == 1 || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return Ok(false);
        }
        if libc::getppid() != parent {
            return Ok(false);
        }
    }
    if std::env::var_os("SSH_ASKPASS_PROMPT").as_deref() == Some(std::ffi::OsStr::new("confirm"))
        || host_key_confirmation(&message)
    {
        if !super::picker_ui::confirm("SSH host identity", &message)? {
            return Ok(false);
        }
        io::stdout().lock().write_all(b"yes\n")?;
        return Ok(true);
    }
    let ssh = ssh_parent_handle(parent);
    let Some(answer) = super::picker_ui::secret_prompt("SSH authentication", &message)? else {
        if let Some(ssh) = ssh {
            // OpenSSH can interpret a failed askpass as an empty password and
            // retry. Cancel just this SSH process, keeping its identity pinned.
            // SAFETY: the pidfd stays open for this syscall; no siginfo is supplied.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    ssh.as_raw_fd(),
                    libc::SIGTERM,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                );
            }
        }
        return Ok(false);
    };
    if answer.contains(['\n', '\r', '\0']) || answer.len() > 4096 {
        return Ok(false);
    }
    let mut output = io::stdout().lock();
    output.write_all(answer.as_bytes())?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(true)
}

fn ssh_parent_handle(parent: libc::pid_t) -> Option<OwnedFd> {
    let exe = std::fs::read_link(format!("/proc/{parent}/exe")).ok()?;
    if exe.file_name()?.to_str()? != "ssh" {
        return None;
    }
    // SAFETY: pidfd_open returns a fresh owned descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, parent, 0u32) };
    if fd < 0 {
        return None;
    }
    let handle = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    (unsafe { libc::getppid() } == parent).then_some(handle)
}

fn host_key_confirmation(message: &str) -> bool {
    // OpenSSH's host-key question can use an echoed askpass request without a hint.
    matches!(
        message.lines().last().map(str::trim),
        Some(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?"
                | "Are you sure you want to continue connecting (yes/no)?"
                | "Please type 'yes', 'no' or the fingerprint:"
                | "Please type 'yes' or 'no':"
        )
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_ssh_host_key_prompt_can_lack_confirmation_hint() {
        let message = "Remote host key is SHA256:example.\n\
            Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert!(super::host_key_confirmation(message));
        assert!(!super::host_key_confirmation(&format!(
            "{message}\nPassword: "
        )));
    }
}

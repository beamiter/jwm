//! Private same-UID askpass broker. Password bytes exist only in process memory.
use super::{Error, Result};
use std::{
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    process::{Command, ExitCode},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
const MARKER: &str = "JWM_PROFILE_SFTP_ASKPASS";
pub(super) struct Broker {
    dir: PathBuf,
    token: String,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
fn same_uid(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&cred) as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && cred.uid == libc::geteuid()
    }
}
impl Broker {
    #[cfg(test)]
    pub(super) fn new(password: &str) -> Result<Self> {
        Self::interactive(Some(password), None, gtk4::gio::Cancellable::new())
    }
    pub(super) fn interactive(
        password: Option<&str>,
        trust: Option<super::Trust>,
        cancel: gtk4::gio::Cancellable,
    ) -> Result<Self> {
        use gtk4::prelude::*;
        let has_password = password.is_some();
        let password = password.unwrap_or("");
        if password.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') || password.len() > 16384 {
            return Err(Error::Protocol("密码包含不支持的字符或长度。"));
        }
        let mut random = [0; 24];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let token = random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let dir = std::env::temp_dir().join(format!("jwm-profile-askpass-{token}"));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let listener = UnixListener::bind(dir.join("socket"))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let expected = token.clone();
        let mut secret = password.as_bytes().to_vec();
        let thread = thread::spawn(move || {
            while !running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                        if !same_uid(&stream) {
                            continue;
                        }
                        let mut key = [0; 48];
                        if stream.read_exact(&mut key).is_err() || key != expected.as_bytes() {
                            continue;
                        }
                        let mut mode = [0];
                        if stream.read_exact(&mut mode).is_err() {
                            continue;
                        }
                        let mut len = [0; 4];
                        if stream.read_exact(&mut len).is_err() {
                            continue;
                        }
                        let len = u32::from_be_bytes(len) as usize;
                        if len > 4096 {
                            continue;
                        }
                        let mut prompt = vec![0; len];
                        if stream.read_exact(&mut prompt).is_err() {
                            continue;
                        }
                        let prompt = match String::from_utf8(prompt) {
                            Ok(prompt) => prompt,
                            Err(_) => continue,
                        };
                        if mode[0] == 1 {
                            let Some(trust) = trust.as_ref() else {
                                continue;
                            };
                            if !valid_host_prompt(&prompt) {
                                continue;
                            }
                            let callback = trust.clone();
                            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                            thread::spawn(move || {
                                let _ = sender.send(callback(prompt));
                            });
                            let deadline = std::time::Instant::now() + Duration::from_secs(85);
                            let approved = loop {
                                if running.load(Ordering::Relaxed)
                                    || cancel.is_cancelled()
                                    || std::time::Instant::now() >= deadline
                                {
                                    break false;
                                }
                                match receiver.recv_timeout(Duration::from_millis(50)) {
                                    Ok(value) => break value,
                                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                        break false;
                                    }
                                    Err(_) => {}
                                }
                            };
                            if approved
                                && !cancel.is_cancelled()
                                && !running.load(Ordering::Relaxed)
                            {
                                let _ = stream.write_all(&3u32.to_be_bytes());
                                let _ = stream.write_all(b"yes");
                            }
                            continue;
                        }
                        let lower = prompt.to_ascii_lowercase();
                        if mode[0] != 0
                            || !has_password
                            || !(lower.ends_with("password: ")
                                || lower.ends_with("password:")
                                || lower.starts_with("enter passphrase for key "))
                            || lower.contains("yes/no")
                        {
                            continue;
                        }
                        let _ = stream.write_all(&(secret.len() as u32).to_be_bytes());
                        let _ = stream.write_all(&secret);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20))
                    }
                    Err(_) => break,
                }
            }
            secret.fill(0);
        });
        Ok(Self {
            dir,
            token,
            stop,
            thread: Some(thread),
        })
    }
    pub(super) fn configure(&self, command: &mut Command) -> Result<()> {
        command
            .env(MARKER, "1")
            .env("JWM_PROFILE_SFTP_SOCKET", self.dir.join("socket"))
            .env("JWM_PROFILE_SFTP_TOKEN", &self.token)
            .env("SSH_ASKPASS", std::env::current_exe()?)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", ":jwm-private");
        #[cfg(test)]
        if let Some(app) = std::env::var_os("JWM_PROFILE_ASKPASS_TEST_APP") {
            command.env("SSH_ASKPASS", app);
        }
        Ok(())
    }
}
impl Drop for Broker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(self.dir.join("socket"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}
fn valid_host_prompt(prompt: &str) -> bool {
    prompt.starts_with("The authenticity of host '")
        && prompt.contains(" can't be established.")
        && prompt.contains(" key fingerprint is SHA256:")
        && prompt.contains("Are you sure you want to continue connecting (yes/no/[fingerprint])?")
        && !prompt.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        && !prompt
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\r')
}
pub(crate) fn run() -> Option<ExitCode> {
    if std::env::var_os(MARKER).as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    let result = (|| -> std::io::Result<()> {
        let path = PathBuf::from(
            std::env::var_os("JWM_PROFILE_SFTP_SOCKET")
                .ok_or(std::io::ErrorKind::PermissionDenied)?,
        );
        let metadata =
            std::fs::symlink_metadata(path.parent().ok_or(std::io::ErrorKind::PermissionDenied)?)?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o777 != 0o700 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let token = std::env::var("JWM_PROFILE_SFTP_TOKEN").unwrap_or_default();
        if token.len() != 48 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let prompt = std::env::args().nth(1).unwrap_or_default();
        if prompt.len() > 4096 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut stream = UnixStream::connect(path)?;
        if !same_uid(&stream) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        stream.set_read_timeout(Some(Duration::from_secs(90)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(token.as_bytes())?;
        // Some OpenSSH versions leave SSH_ASKPASS_PROMPT unset for host-key
        // verification. Only its complete local authenticity template is
        // promoted to the distinct confirmation channel; the broker repeats
        // validation and still requires explicit UI approval.
        let confirm = std::env::var("SSH_ASKPASS_PROMPT").as_deref() == Ok("confirm")
            || valid_host_prompt(&prompt);
        stream.write_all(&[u8::from(confirm)])?;
        stream.write_all(&(prompt.len() as u32).to_be_bytes())?;
        stream.write_all(prompt.as_bytes())?;
        let mut len = [0; 4];
        stream.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > 16384 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut secret = vec![0; len];
        stream.read_exact(&mut secret)?;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&secret)?;
        stdout.write_all(b"\n")?;
        secret.fill(0);
        Ok(())
    })();
    Some(if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires built Files executable with early askpass hook"]
    fn native_askpass_private_process() {
        let executable = std::env::var_os("JWM_PROFILE_ASKPASS_TEST_APP").expect("built Files app");
        let broker = Broker::new("fixture-private-password").unwrap();
        let directory = broker.dir.clone();
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        let mut command = Command::new(&executable);
        broker.configure(&mut command).unwrap();
        let result = command.arg("fixture password:").output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"fixture-private-password\n");
        assert!(result.stderr.is_empty());
        let mut command = Command::new(executable);
        broker.configure(&mut command).unwrap();
        let result = command
            .arg("Are you sure you want to continue connecting (yes/no)?")
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        if let Ok(args) = std::env::var("JWM_PROFILE_ASKPASS_TEST_SSH_ARGV") {
            let args: Vec<String> = serde_json::from_str(&args).unwrap();
            let broker = Broker::new("fixture-passphrase").unwrap();
            let mut ssh = Command::new("/usr/bin/ssh");
            broker.configure(&mut ssh).unwrap();
            ssh.env(
                "SSH_ASKPASS",
                std::env::var_os("JWM_PROFILE_ASKPASS_TEST_APP").unwrap(),
            );
            ssh.args([
                "-s",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
            ]);
            ssh.args(args)
                .arg("sftp")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = ssh.spawn().unwrap();
            let mut input = child.stdin.take().unwrap();
            input.write_all(&[0, 0, 0, 5, 1, 0, 0, 0, 3]).unwrap();
            let mut version = [0; 9];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut version)
                .unwrap();
            assert_eq!(&version[4..9], &[2, 0, 0, 0, 3]);
            drop(input);
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
        }
        drop(broker);
        assert!(!directory.exists());
    }
}

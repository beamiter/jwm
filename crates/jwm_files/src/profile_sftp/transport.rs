use super::{Error, Result};
use gtk4::{gio, prelude::*};
use std::{
    ffi::OsString,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

pub(super) struct Transport {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    errors: ChildStderr,
    diagnostic: Vec<u8>,
    usable: bool,
    pub(super) timeout: Duration,
    _broker: Option<super::askpass::Broker>,
}
impl Transport {
    pub(super) fn connect(
        argv: Vec<OsString>,
        password: Option<&str>,
        cancel: &gio::Cancellable,
        trust: Option<super::Trust>,
    ) -> Result<Self> {
        if argv.is_empty() {
            return Err(Error::Protocol("缺少 SSH 目标。"));
        }
        let mut command = Command::new("/usr/bin/ssh");
        command.args([
            "-s",
            "-o",
            if trust.is_some() {
                "StrictHostKeyChecking=ask"
            } else {
                "StrictHostKeyChecking=yes"
            },
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "FingerprintHash=sha256",
            "-o",
            "VerifyHostKeyDNS=no",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "RequestTTY=no",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "RemoteCommand=none",
            "-o",
            "NumberOfPasswordPrompts=1",
            "-o",
            "ConnectTimeout=10",
            "-o",
            if password.is_some() || trust.is_some() {
                "BatchMode=no"
            } else {
                "BatchMode=yes"
            },
        ]);
        command
            .args(argv)
            .arg("sftp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let broker = if password.is_some() || trust.is_some() {
            let broker = super::askpass::Broker::interactive(password, trust, cancel.clone())?;
            broker.configure(&mut command)?;
            Some(broker)
        } else {
            None
        };
        command.env("LC_ALL", "C");
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let errors = child.stderr.take().unwrap();
        for fd in [input.as_raw_fd(), output.as_raw_fd(), errors.as_raw_fd()] {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::last_os_error().into());
                }
            }
        }
        let transport = Self {
            child,
            input,
            output,
            errors,
            diagnostic: Vec::new(),
            usable: true,
            timeout: Duration::from_secs(20),
            _broker: broker,
        };
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(transport)
    }
    pub(super) fn is_usable(&mut self) -> bool {
        self.usable && matches!(self.child.try_wait(), Ok(None))
    }
    fn check(&mut self, cancel: &gio::Cancellable, end: Instant) -> Result<()> {
        let mut buffer = [0; 1024];
        loop {
            match self.errors.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    let room = 4096usize.saturating_sub(self.diagnostic.len());
                    self.diagnostic.extend_from_slice(&buffer[..n.min(room)]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        if cancel.is_cancelled() {
            self.poison();
            return Err(Error::Cancelled);
        }
        if Instant::now() >= end {
            self.poison();
            return Err(Error::Timeout);
        }
        if !self.is_usable() {
            let message = String::from_utf8_lossy(&self.diagnostic);
            return Err(
                if message.contains("Host key verification failed")
                    || message.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
                {
                    Error::HostKey
                } else {
                    Error::Disconnected
                },
            );
        }
        Ok(())
    }
    fn pause(
        &mut self,
        fd: i32,
        event: i16,
        cancel: &gio::Cancellable,
        end: Instant,
    ) -> Result<()> {
        self.check(cancel, end)?;
        let mut p = libc::pollfd {
            fd,
            events: event,
            revents: 0,
        };
        unsafe {
            libc::poll(&mut p, 1, 25);
        };
        Ok(())
    }
    pub(super) fn exchange(
        &mut self,
        request: &[u8],
        cancel: &gio::Cancellable,
    ) -> Result<Vec<u8>> {
        let end = Instant::now() + self.timeout;
        let result = (|| {
            let mut written = 0;
            while written < request.len() {
                self.check(cancel, end)?;
                match self.input.write(&request[written..]) {
                    Ok(0) => return Err(Error::Disconnected),
                    Ok(n) => written += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        self.pause(self.input.as_raw_fd(), libc::POLLOUT, cancel, end)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let mut header = [0; 4];
            self.read_exact(&mut header, cancel, end)?;
            let length = u32::from_be_bytes(header) as usize;
            if length == 0 || length > super::protocol::MAX_PACKET {
                return Err(Error::Protocol("SFTP 数据包长度无效。"));
            }
            let mut body = vec![0; length];
            self.read_exact(&mut body, cancel, end)?;
            Ok(body)
        })();
        if result.is_err() {
            self.poison();
        }
        result
    }
    fn read_exact(
        &mut self,
        bytes: &mut [u8],
        cancel: &gio::Cancellable,
        end: Instant,
    ) -> Result<()> {
        let mut done = 0;
        while done < bytes.len() {
            self.check(cancel, end)?;
            match self.output.read(&mut bytes[done..]) {
                Ok(0) => {
                    self.check(cancel, end)?;
                    return Err(Error::Disconnected);
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.pause(self.output.as_raw_fd(), libc::POLLIN, cancel, end)?
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
    pub(super) fn poison(&mut self) {
        self.usable = false;
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
        }
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
        };
        let _ = self.child.wait();
    }
}

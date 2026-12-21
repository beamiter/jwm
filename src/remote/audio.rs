//! Capture only the PulseAudio sink monitor, including PipeWire's Pulse
//! server. There is deliberately no fallback to the default recording source.
use super::child::Foreground;
use nix::poll::{PollFd, PollFlags, poll};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::process::{ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

// 20 ms of signed 16-bit mono at 24 kHz. No timestamp or sample fragment
// can survive a disconnect. The browser caps scheduled audio independently.
pub const BLOCK: usize = 960;

pub struct Monitor {
    _child: Foreground,
    output: ChildStdout,
}

impl Monitor {
    pub fn start() -> io::Result<Self> {
        let mut child = Foreground::spawn(
            Command::new("parec")
                .args([
                    "--device=@DEFAULT_MONITOR@",
                    "--client-name=JWM Remote",
                    "--stream-name=JWM system audio",
                    "--raw",
                    "--format=s16le",
                    "--rate=24000",
                    "--channels=1",
                    "--latency-msec=45",
                    "--process-time-msec=20",
                    "--property=node.dont-reconnect=true",
                    "--property=node.dont-fallback=true",
                    "--property=node.dont-move=true",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        let output = child
            .take_stdout()
            .ok_or_else(|| io::Error::other("no monitor pipe"))?;
        Ok(Self {
            _child: child,
            output,
        })
    }

    pub fn read(&mut self, active: impl Fn() -> bool, block: &mut [u8; BLOCK]) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut used = 0;
        while used < BLOCK {
            if !active() || Instant::now() >= deadline {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let mut fds = [PollFd::new(self.output.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, 80u16) {
                Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
                Ok(_) => {}
                Err(error) => return Err(error.into()),
            }
            let bytes = self.output.read(&mut block[used..])?;
            if bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            used += bytes;
        }
        Ok(())
    }
}

/// A viewer must never hold up video decoding or remote key release because
/// an audio device stopped consuming samples. Each block fits in PIPE_BUF.
pub(super) struct Player {
    _child: Foreground,
    input: std::process::ChildStdin,
}

impl Player {
    pub(super) fn start() -> io::Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let mut child = Foreground::spawn(
            Command::new("paplay")
                .args([
                    "--client-name=JWM Remote",
                    "--stream-name=Remote desktop",
                    "--raw",
                    "--format=s16le",
                    "--rate=24000",
                    "--channels=1",
                    "--latency-msec=65",
                    "--process-time-msec=20",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )?;
        let input = child
            .take_stdin()
            .ok_or_else(|| io::Error::other("no playback pipe"))?;
        fcntl(&input, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        Ok(Self {
            _child: child,
            input,
        })
    }

    pub(super) fn play(&mut self, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        match self.input.write(data) {
            Ok(BLOCK) => Ok(()),
            Ok(_) => Err(io::ErrorKind::WriteZero.into()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

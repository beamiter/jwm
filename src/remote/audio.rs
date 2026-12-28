//! Capture only the PulseAudio sink monitor, including PipeWire's Pulse
//! server. There is deliberately no fallback to the default recording source.
use super::child::Foreground;
use crate::external_command::output_with_limits;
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

// On some PipeWire Pulse servers @DEFAULT_MONITOR@ can follow the first
// monitor instead of the default output. Resolve the sink while the grant
// is live and only use its advertised monitor, never a recording default.
fn output_monitor(default: &[u8], listing: &[u8]) -> io::Result<String> {
    #[derive(serde::Deserialize)]
    struct Sink {
        name: String,
        monitor_source: Option<String>,
    }

    let invalid = || io::Error::other("cannot identify the default output monitor");
    let name = std::str::from_utf8(default.strip_suffix(b"\n").unwrap_or(default))
        .map_err(|_| invalid())?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(invalid());
    }
    let sinks: Vec<Sink> = serde_json::from_slice(listing).map_err(|_| invalid())?;
    let mut matches = sinks.into_iter().filter(|sink| sink.name == name);
    let monitor = matches
        .next()
        .and_then(|sink| sink.monitor_source)
        .ok_or_else(invalid)?;
    if matches.next().is_some() || monitor.strip_suffix(".monitor") != Some(name) {
        return Err(invalid());
    }
    Ok(monitor)
}

impl Monitor {
    pub fn start() -> io::Result<Self> {
        Self::start_while(|| true)
    }

    pub fn start_while(active: impl Fn() -> bool) -> io::Result<Self> {
        let query = |args: &[&str], limit| {
            if !active() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let result = output_with_limits("pactl", args, Duration::from_secs(1), limit)?;
            if !result.status.success() {
                return Err(io::Error::other("cannot query desktop sound outputs"));
            }
            Ok(result.stdout)
        };
        let sinks = query(&["--format=json", "list", "sinks"], 1024 * 1024)?;
        let default = query(&["get-default-sink"], 1024)?;
        let monitor = output_monitor(&default, &sinks)?;
        if !active() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let mut child = Foreground::spawn(
            Command::new("parec")
                .arg(format!("--device={monitor}"))
                .args([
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_follows_the_default_output_instead_of_the_first_monitor() {
        let sinks = br#"[
            {"name":"other","monitor_source":"other.monitor"},
            {"name":"alsa_output.pci-0000_00_1f.3.analog-stereo",
             "monitor_source":"alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"}
        ]"#;
        assert_eq!(
            output_monitor(b"alsa_output.pci-0000_00_1f.3.analog-stereo\n", sinks).unwrap(),
            "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"
        );
        assert_eq!(output_monitor(b"other", sinks).unwrap(), "other.monitor");
    }

    #[test]
    fn sound_never_guesses_a_missing_or_ambiguous_monitor() {
        for listing in [
            "[]",
            r#"[{"name":"out","monitor_source":null}]"#,
            r#"[{"name":"out","monitor_source":"microphone"}]"#,
            r#"[{"name":"out","monitor_source":"@DEFAULT_SOURCE@"}]"#,
            r#"[{"name":"out","monitor_source":"other.monitor"}]"#,
            r#"[{"name":"out","monitor_source":"out.monitor"},{"name":"out"}]"#,
            r#"[{"name":"out","monitor_source":"out.monitor"}"#,
        ] {
            assert!(output_monitor(b"out", listing.as_bytes()).is_err());
        }
        let sinks = br#"[{"name":"out","monitor_source":"out.monitor"}]"#;
        for name in ["", "output", "out\nother", "out\0", "@DEFAULT_SOURCE@"] {
            assert!(output_monitor(name.as_bytes(), sinks).is_err());
        }
    }

    #[test]
    fn cancelled_sound_never_starts_an_output_query() {
        assert!(matches!(
            Monitor::start_while(|| false),
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted
        ));
    }
}

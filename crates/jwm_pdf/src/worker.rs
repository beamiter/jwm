use crate::PdfError;
use std::{
    fs::File,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const MAX_ACTIVE: usize = 2;
const MAX_WALL: Duration = Duration::from_secs(8);
const MAX_STDERR: usize = 64 * 1024;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub(crate) const INPUT: &str = "/proc/self/fd/0";

#[derive(Clone, Copy)]
pub(crate) enum Tool {
    Info,
    Labels,
    Text,
    Render,
}

impl Tool {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Info => "pdfinfo",
            Self::Labels => "qpdf",
            Self::Text => "pdftotext",
            Self::Render => "pdftoppm",
        }
    }
}

pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) body: Vec<u8>,
    pub(crate) diagnostics: Vec<u8>,
}

struct Permit;

impl Permit {
    fn acquire() -> Result<Self, PdfError> {
        #[allow(
            deprecated,
            reason = "MSRV 1.92 predates AtomicUsize::try_update; preserve the bounded atomic update"
        )]
        let acquired = ACTIVE.fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
            (active < MAX_ACTIVE).then_some(active + 1)
        });
        acquired.map(|_| Self).map_err(|_| PdfError::Busy)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Release);
    }
}

struct Running(Option<(Child, Permit)>);

impl Drop for Running {
    fn drop(&mut self) {
        let Some((mut child, permit)) = self.0.take() else {
            return;
        };
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        let _ = child.kill();
        let (send, receive) = mpsc::sync_channel::<(Child, Permit)>(1);
        let _ = thread::Builder::new()
            .name("jwm-pdf-reaper".into())
            .spawn(move || {
                if let Ok((mut child, _permit)) = receive.recv() {
                    let _ = child.wait();
                }
            });
        if let Err(mpsc::SendError((mut child, _permit))) = send.send((child, permit)) {
            let _ = child.wait();
        }
    }
}

struct Pipe<F> {
    input: F,
    bytes: Vec<u8>,
    max: usize,
    eof: bool,
}

impl<F: AsRawFd + Read> Pipe<F> {
    fn new(input: F, max: usize) -> io::Result<Self> {
        let fd = input.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            input,
            bytes: Vec::new(),
            max,
            eof: false,
        })
    }

    fn read(&mut self) -> Result<(), PdfError> {
        if self.eof {
            return Ok(());
        }
        let mut chunk = [0; 16 * 1024];
        match self.input.read(&mut chunk) {
            Ok(0) => self.eof = true,
            Ok(count) if count <= self.max - self.bytes.len() => {
                self.bytes.extend_from_slice(&chunk[..count]);
            }
            Ok(_) => return Err(PdfError::OutputLimit),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn poll_fd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: if self.eof { -1 } else { self.input.as_raw_fd() },
            events: libc::POLLIN,
            revents: 0,
        }
    }
}

pub(crate) fn run(
    tool: Tool,
    input: File,
    args: &[&str],
    max_output: usize,
    cancel: &impl Fn() -> bool,
) -> Result<Output, PdfError> {
    crate::active(cancel)?;
    let permit = Permit::acquire()?;
    let mut command = Command::new(format!("/usr/bin/{}", tool.name()));
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("XDG_CACHE_HOME", "/dev/null")
        .current_dir("/")
        .args(args)
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let parent = std::process::id();
    // The setup only invokes async-signal-safe Linux primitives between fork and exec.
    unsafe { command.pre_exec(move || restrict(parent)) };
    let child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            PdfError::ToolUnavailable(tool.name())
        } else {
            error.into()
        }
    })?;
    let mut running = Running(Some((child, permit)));
    let (child, _) = running.0.as_mut().unwrap();
    let mut stdout = Pipe::new(child.stdout.take().unwrap(), max_output)?;
    let mut stderr = Pipe::new(child.stderr.take().unwrap(), MAX_STDERR)?;
    let started = Instant::now();
    loop {
        crate::active(cancel)?;
        if started.elapsed() >= MAX_WALL {
            return Err(PdfError::Timeout);
        }
        stdout.read()?;
        stderr.read()?;
        if stdout.eof
            && stderr.eof
            && let Some(status) = child.try_wait()?
        {
            return Ok(Output {
                status,
                body: stdout.bytes,
                diagnostics: stderr.bytes,
            });
        }
        let mut fds = [stdout.poll_fd(), stderr.poll_fd()];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 16) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }
}

fn restrict(parent: u32) -> io::Result<()> {
    let limits = [
        (libc::RLIMIT_AS, 768 * 1024 * 1024),
        (libc::RLIMIT_CPU, 5),
        (libc::RLIMIT_FSIZE, 0),
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_NPROC, 0),
    ];
    for (resource, value) in limits {
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        || unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::getppid() } as u32 != parent {
        unsafe { libc::_exit(125) };
    }
    // Preserve the Command error pipe until exec while excluding inherited app descriptors.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3_u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

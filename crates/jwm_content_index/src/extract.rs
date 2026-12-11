use super::{Kind, RESEARCH_TAG_SOURCE_BYTES, TEXT_BODY_INDEX_BYTES};
pub(crate) mod pdf;
use jwm_content_metadata::{ColorProfile, PhotoMetadata};
use jwm_file_core::{Cancellation, PreviewSource, TEXT_PREVIEW_LIMIT};
pub(crate) use pdf::pdf_extract;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{fs::FileExt, process::CommandExt},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const OUTPUT_LIMIT: usize = 64 * 1024;
const PROBE_TIME: Duration = Duration::from_secs(3);
static PROBES: AtomicUsize = AtomicUsize::new(0);
pub const PHOTO_WORKER_ARGUMENT: &str = "--jwm-content-index-photo-worker";

#[derive(Default)]
pub(crate) struct Fields {
    pub title: String,
    pub source_title: String,
    pub detail: String,
    pub body: String,
    pub enriched: bool,
}

pub(crate) fn extract(kind: Kind, source: PreviewSource, cancel: &Cancellation) -> Fields {
    match kind {
        Kind::Note | Kind::Code | Kind::Log => source
            .read_text(cancel)
            .map(|value| text_fields(kind, &value.text, 64 * 1024, !value.truncated))
            .unwrap_or_default(),
        Kind::Image => source
            .clone_input()
            .ok()
            .and_then(|file| {
                let mut command = Command::new("/proc/self/exe");
                command.env_clear().arg(PHOTO_WORKER_ARGUMENT);
                run(command, file, cancel)
            })
            .and_then(|bytes| serde_json::from_slice::<PhotoMetadata>(&bytes).ok())
            .filter(|_| source.verify(cancel).is_ok())
            .map(photo)
            .unwrap_or_default(),
        Kind::Music | Kind::Video => source
            .clone_input()
            .ok()
            .and_then(|file| probe(file, kind, cancel))
            .filter(|_| source.verify(cancel).is_ok())
            .unwrap_or_default(),
        // The research catalog stores PDF pages and coverage separately.
        Kind::Pdf => Fields::default(),
    }
}

/// Read the research body independently of the smaller interactive preview.
/// The descriptor stays pinned and its version is checked after the bounded read.
pub(crate) fn research_text(
    kind: Kind,
    source: PreviewSource,
    cancel: &Cancellation,
) -> Option<Fields> {
    let length = source.version().byte_len();
    let text = if length <= TEXT_PREVIEW_LIMIT as u64 {
        source.read_text(cancel).ok()?.text
    } else {
        let bytes = read_prefix(&source, TEXT_BODY_INDEX_BYTES, cancel)?;
        decode_body(bytes, length > TEXT_BODY_INDEX_BYTES as u64)?
    };
    Some(text_fields(
        kind,
        &text,
        TEXT_BODY_INDEX_BYTES,
        length <= TEXT_BODY_INDEX_BYTES as u64,
    ))
}

/// Authored tags retain their complete-note budget, independently of body coverage.
pub(crate) fn research_markdown(
    source: PreviewSource,
    cancel: &Cancellation,
) -> Option<(Fields, BTreeSet<String>)> {
    let length = source.version().byte_len();
    if length <= TEXT_PREVIEW_LIMIT as u64 || length > RESEARCH_TAG_SOURCE_BYTES as u64 {
        let fields = research_text(Kind::Note, source, cancel)?;
        let tags = if length <= TEXT_PREVIEW_LIMIT as u64 {
            jwm_markdown::metadata::tags(&fields.body)
        } else {
            BTreeSet::new()
        };
        return Some((fields, tags));
    }

    let bytes = read_prefix(&source, RESEARCH_TAG_SOURCE_BYTES, cancel)?;
    let body_length = bytes.len().min(TEXT_BODY_INDEX_BYTES);
    let text = decode_body(bytes[..body_length].to_vec(), length > body_length as u64)?;
    let tags = String::from_utf8(bytes)
        .ok()
        .map_or_else(BTreeSet::new, |text| jwm_markdown::metadata::tags(&text));
    cancel.check().ok()?;
    Some((
        text_fields(
            Kind::Note,
            &text,
            TEXT_BODY_INDEX_BYTES,
            length <= TEXT_BODY_INDEX_BYTES as u64,
        ),
        tags,
    ))
}

fn read_prefix(source: &PreviewSource, limit: usize, cancel: &Cancellation) -> Option<Vec<u8>> {
    cancel.check().ok()?;
    let file = source.clone_input().ok()?;
    let length = source.version().byte_len().min(limit as u64) as usize;
    let mut bytes = vec![0; length];
    let mut offset = 0;
    while offset < bytes.len() {
        cancel.check().ok()?;
        let end = (offset + 8192).min(bytes.len());
        match file.read_at(&mut bytes[offset..end], offset as u64) {
            Ok(0) => return None,
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    source.verify(cancel).ok()?;
    Some(bytes)
}

fn decode_body(bytes: Vec<u8>, truncated: bool) -> Option<String> {
    if bytes
        .iter()
        .any(|byte| *byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t'))
        || bytes.contains(&0x7f)
    {
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let edge = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(edge);
            String::from_utf8(bytes).ok()
        }
        Err(_) => None,
    }
}

fn text_fields(kind: Kind, text: &str, body_limit: usize, complete: bool) -> Fields {
    let body = bounded(text, body_limit);
    let lines = || body.lines().map(str::trim).filter(|line| !line.is_empty());
    let (title, source_title, first_detail) = if kind == Kind::Note {
        let line = body.split_inclusive('\n').find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with("<!--")
        });
        let title = line
            .unwrap_or_default()
            .trim()
            .trim_start_matches('#')
            .trim();
        let source_title = if line
            .is_some_and(|line| line.ends_with('\n') || (complete && body.len() == text.len()))
        {
            title.to_owned()
        } else {
            String::new()
        };
        (
            label(title, 180),
            source_title,
            lines().find(|line| !line.starts_with(['#', '<'])),
        )
    } else {
        (String::new(), String::new(), lines().next())
    };
    let detail = first_detail.map_or_else(String::new, |line| label(line, 240));
    Fields {
        title,
        source_title,
        detail,
        body,
        enriched: true,
    }
}

fn bounded(value: &str, max: usize) -> String {
    let mut edge = value.len().min(max);
    while !value.is_char_boundary(edge) {
        edge -= 1;
    }
    value[..edge].to_owned()
}

fn label(value: &str, max: usize) -> String {
    bounded(value, max)
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

fn photo(value: PhotoMetadata) -> Fields {
    let color = match value.color_profile {
        ColorProfile::Embedded { color_space, .. } => Some(format!("ICC {color_space}")),
        _ => None,
    };
    let detail = [value.camera, value.lens, value.captured_at, color]
        .into_iter()
        .flatten()
        .map(|value| label(&value, 200))
        .collect::<Vec<_>>()
        .join(" · ");
    let location = value
        .location
        .map(|(lat, lon)| format!("GPS {lat:.6},{lon:.6}"))
        .unwrap_or_default();
    Fields {
        detail,
        body: location,
        enriched: true,
        ..Fields::default()
    }
}

fn probe(file: File, kind: Kind, cancel: &Cancellation) -> Option<Fields> {
    let mut command = Command::new("ffprobe");
    command
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .args([
            "-v", "error",
            "-protocol_whitelist", "pipe",
            "-format_whitelist", "mov,matroska,mp3,flac,ogg,wav,aac,avi,mpegts",
            "-show_entries", "format=duration:format_tags=title,artist,album:stream=codec_type,codec_name,width,height",
            "-of", "json",
            "-i", "pipe:0",
        ]);
    let raw = run(command, file, cancel)?;
    let data: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let expected = if kind == Kind::Music {
        "audio"
    } else {
        "video"
    };
    let stream = data["streams"]
        .as_array()?
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some(expected))?;
    let tags = data["format"]["tags"].as_object();
    let tag = |key: &str| -> Option<String> {
        let (_, value) = tags?
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))?;
        value
            .as_str()
            .map(|s| label(s, 200))
            .filter(|s| !s.is_empty())
    };
    let dimensions = stream["width"]
        .as_u64()
        .zip(stream["height"].as_u64())
        .map(|(w, h)| format!("{w}×{h}"));
    let codec = stream["codec_name"].as_str().map(|s| label(s, 48));
    let duration = data["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.)
        .map(|value| format!("{value:.1} s"));
    let detail = [tag("artist"), tag("album"), codec, dimensions, duration]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    Some(Fields {
        title: tag("title").unwrap_or_default(),
        detail,
        enriched: true,
        ..Fields::default()
    })
}

struct ProbePermit;

impl ProbePermit {
    fn acquire() -> Option<Self> {
        #[allow(
            deprecated,
            reason = "MSRV 1.92 predates AtomicUsize::try_update; preserve the bounded atomic update"
        )]
        let acquired = PROBES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < 4).then_some(count + 1)
        });
        acquired.ok().map(|_| Self)
    }
}

impl Drop for ProbePermit {
    fn drop(&mut self) {
        PROBES.fetch_sub(1, Ordering::Release);
    }
}

fn retire(mut child: Child, permit: ProbePermit) {
    let _ = child.kill();
    let _ = thread::Builder::new()
        .name("content-index-child-reaper".into())
        .spawn(move || {
            let _permit = permit;
            let _ = child.wait();
        });
}

fn run(mut command: Command, input: File, cancel: &Cancellation) -> Option<Vec<u8>> {
    cancel.check().ok()?;
    let permit = ProbePermit::acquire()?;
    command
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let parent = std::process::id();
    unsafe {
        command.pre_exec(move || {
            let memory = libc::rlimit {
                rlim_cur: 512 * 1024 * 1024,
                rlim_max: 512 * 1024 * 1024,
            };
            let cpu = libc::rlimit {
                rlim_cur: 2,
                rlim_max: 2,
            };
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
                || libc::setrlimit(libc::RLIMIT_AS, &memory) != 0
                || libc::setrlimit(libc::RLIMIT_CPU, &cpu) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                libc::_exit(125);
            }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let mut output = child.stdout.take().unwrap();
    let fd = output.as_raw_fd();
    if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        retire(child, permit);
        return None;
    }
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    let began = Instant::now();
    let mut status = None;
    let mut done = false;
    while !(done && status.is_some()) {
        if began.elapsed() >= PROBE_TIME || cancel.check().is_err() {
            retire(child, permit);
            return None;
        }
        if !done {
            match output.read(&mut chunk) {
                Ok(0) => done = true,
                Ok(count) if bytes.len() + count <= OUTPUT_LIMIT => bytes.extend(&chunk[..count]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                _ => {
                    retire(child, permit);
                    return None;
                }
            }
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(result) => status = result,
                Err(_) => {
                    retire(child, permit);
                    return None;
                }
            }
        }
        if !(done && status.is_some()) {
            thread::sleep(Duration::from_millis(4));
        }
    }
    status?.success().then_some(bytes)
}

pub fn photo_worker() -> io::Result<()> {
    let input = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    let metadata = input.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    restrict_photo()?;
    let photo = jwm_content_metadata::inspect_image(&input, metadata.len())?;
    serde_json::to_writer(io::stdout().lock(), &photo).map_err(io::Error::other)
}

// Only the already-open descriptors and anonymous memory are needed in the
// photo decoder. Audit the syscall architecture before applying the allowlist.
fn restrict_photo() -> io::Result<()> {
    let architecture = match std::env::consts::ARCH {
        "x86_64" => 0xc000_003e,
        "aarch64" => 0xc000_00b7,
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    let ld = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let eq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let mut filters = vec![
        stmt(ld, 4),
        libc::sock_filter {
            code: eq,
            jt: 1,
            jf: 0,
            k: architecture,
        },
        stmt(ret, libc::SECCOMP_RET_KILL_PROCESS),
        stmt(ld, 0),
    ];
    for call in [
        libc::SYS_read,
        libc::SYS_readv,
        libc::SYS_write,
        libc::SYS_writev,
        libc::SYS_lseek,
        libc::SYS_close,
        libc::SYS_mmap,
        libc::SYS_mremap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_brk,
        libc::SYS_madvise,
        libc::SYS_futex,
        libc::SYS_getrandom,
        libc::SYS_gettid,
        libc::SYS_getpid,
        libc::SYS_clock_gettime,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ] {
        filters.push(libc::sock_filter {
            code: eq,
            jt: 0,
            jf: 1,
            k: call as u32,
        });
        filters.push(stmt(ret, libc::SECCOMP_RET_ALLOW));
    }
    filters.push(stmt(ret, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32));
    let program = libc::sock_fprog {
        len: filters.len() as u16,
        filter: filters.as_mut_ptr(),
    };
    let result = unsafe {
        if libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, 0_u32) == -1
            || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
        {
            return Err(io::Error::last_os_error());
        }
        libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program)
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

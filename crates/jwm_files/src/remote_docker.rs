//! Docker filesystem access through an explicit or inherited CLI context.

use crate::remote_download::{Target, staged_file};
use crate::remote_location::{
    DockerLocation, RemoteEntry, RemoteEntryKind, valid_container, valid_docker_context,
};
use crate::{
    remote_copy::{Input, RelayWriter},
    remote_rename::{self, Outcome},
    remote_shell::{DECODE_PATH, ENTER_DIRECTORY, encoded_path},
    remote_transfer::Progress,
    remote_upload::{SelectedSource, Source},
};
use gtk4::{gio, prelude::*};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    num::NonZeroU64,
    os::{fd::AsRawFd, unix::ffi::OsStringExt},
    process::{Child, ChildStdin, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LIST_LIMIT: usize = 16 * 1024 * 1024;
const LIST_TOO_LARGE: &str = "Docker 目录列表过大";
const MTIME_LIMIT: usize = 32;
const WITNESS_LIMIT: usize = 76;
const METADATA_LIMIT: usize = MTIME_LIMIT + 1 + WITNESS_LIMIT;
// Each original row has at least a kind, a name byte, and three delimiters.
const LIST_WIRE_LIMIT: usize = LIST_LIMIT + LIST_LIMIT / 5 * (METADATA_LIMIT + 1);
const INVALID_LIST: &str = "Docker 目录返回了无效的列表";
const PREVIEW_LIMIT: usize = jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT + 1;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const READ_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_LIMIT: usize = 4096;
const UPLOAD_TRAILER: &str = "jwm-files-upload-ready";
const PUBLISHED: &[u8] = b"published\n";
const UPLOAD_CONFLICT: &[u8] = b"conflict\n";
const UPLOAD_CONFLICT_MESSAGE: &str = "同名文件或文件夹已存在，未覆盖";
const CREATED: &[u8] = b"created\n";
const REJECTED: &[u8] = b"rejected\n";
const LENGTH_DIGITS: usize = 20;
const READ_VERIFIED: &[u8] = b"verified\n";

const LIST_SCRIPT: &str = r#"
cd -P "$path" || exit 1
if [ ! -r . ] || [ ! -x . ]; then
    printf '%s\n' 'Directory cannot be enumerated' >&2
    exit 1
fi
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then
    if [ "$2" = witnessed ]; then
        exec find . -maxdepth 1 -mindepth 1 \
            \( -type f -printf '%y\0%s\0%T@;%D:%i:%C@\0%f\0' \) -o \
            -printf '%y\0%s\0%T@\0%f\0'
    fi
    exec find . -maxdepth 1 -mindepth 1 -printf '%y\0%s\0%T@\0%f\0'
fi
for entry in ./.[!.]* ./..?* ./*; do
    if [ -L "$entry" ]; then
        kind=l
    elif [ -d "$entry" ]; then
        kind=d
    elif [ -f "$entry" ]; then
        kind=f
    elif [ -e "$entry" ]; then
        kind=o
    else
        continue
    fi
    size=
    modified=
    fields=$(stat -c '%s:%Y' "$entry" 2>/dev/null) || fields=
    case "$fields" in
        *:*)
            if [ "$kind" = f ]; then
                size=${fields%%:*}
            fi
            modified=${fields#*:}
            ;;
        *)
            if [ "$kind" = f ]; then
                size=$(stat -c %s "$entry" 2>/dev/null) || size=
            fi
            ;;
    esac
    printf '%s\000%s\000%s\000%s\000' "$kind" "$size" "$modified" "${entry#./}" || exit 1
done
"#;

const READER_LAUNCH: &str = r#"
# Start a child of this shell so it is not already a process-group leader.
set +m
setsid sh -c "$2" jwm-reader "$path" "$3" "$4" "$5" "$$"
exit "$?"
"#;

const READER_SCRIPT: &str = include_str!("remote_docker_reader.sh");

const VIM_SCRIPT: &str = r#"
if ! command -v vim >/dev/null 2>&1; then
    printf '%s\n' 'Vim is unavailable in this container.' >&2
    exit 1
fi
name=${path##*/}
parent=${path%/*}
if [ -z "$name" ] || ! cd -P "${parent:-/}"; then
    printf '%s\n' 'The remote directory changed. Refresh Files before opening Vim.' >&2
    exit 1
fi
# One no-follow lookup obtains type and file metadata together. The same
# GNU find format is used for the witnessed listing and for this comparison.
observed=$(LC_ALL=C find "./$name" -maxdepth 0 -type f -printf '%D:%i:%C@') || exit 1
if [ "$observed" != "$2" ]; then
    printf '%s\n' 'The selected file changed. Refresh Files before opening Vim.' >&2
    exit 1
fi
exec vim -- "./$name"
"#;

const UPLOAD_SCRIPT: &str = r#"
reject() {
    printf 'rejected\n'
    exit 1
}
parent=${path%/*}
name=${path##*/}
[ -n "$name" ] || reject
cd -P "${parent:-/}" || reject
if [ -e "./$name" ] || [ -L "./$name" ]; then
    printf 'conflict\n'
    exit 1
fi
umask 077
stage=$(mktemp -d ./.jwm-files-upload.XXXXXXXXXX) || reject
trap 'rm -f -- "$stage/payload"; rmdir -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
cat > "$stage/payload" || reject
if [ "$(wc -c < "$stage/payload")" -ne "$3" ] ||
    [ "$(tail -c "${#4}" "$stage/payload")" != "$4" ]; then
    printf '%s\n' 'The upload ended before commit' >&2
    reject
fi
truncate -s "$2" "$stage/payload" || reject
if ! ln -T -- "$stage/payload" "./$name"; then
    if { [ -e "./$name" ] || [ -L "./$name" ]; } &&
        [ ! "$stage/payload" -ef "./$name" ]; then
        reject
    fi
    exit 1
fi
printf 'published\n'
"#;

const MKDIR_SCRIPT: &str = r#"
if mkdir -- "$path"; then
    printf 'created\n'
else
    printf 'rejected\n'
    exit 1
fi
"#;

const RENAME_LAUNCH: &str = r#"
if ! command -v python3 >/dev/null 2>&1; then
    printf '%s\n' 'Python 3 is unavailable in this container' >&2
    printf 'rejected:unsupported\n'
    exit 1
fi
exec python3 -I -c "$@"
"#;

fn exec(location: &DockerLocation, script: &str, interactive: bool) -> Result<Command, String> {
    let flags: &[&str] = if interactive { &["--interactive"] } else { &[] };
    // Docker serializes argv as JSON, so the script receives the native path
    // encoded as ASCII. Existing scripted I/O runs in the C locale.
    let mut command = container_shell(location, flags)?;
    command
        .arg(format!("export LC_ALL=C\n{DECODE_PATH}{script}"))
        .arg("jwm-files")
        .arg(encoded_path(&location.path)?);
    Ok(command)
}

pub(super) fn terminal_command(location: &DockerLocation) -> Result<Command, String> {
    let mut command = container_shell(location, &["--interactive", "--tty"])?;
    command
        .arg(format!("{DECODE_PATH}{ENTER_DIRECTORY}"))
        .arg("jwm-files")
        .arg(encoded_path(&location.path)?);
    Ok(command)
}

pub(super) fn vim_command(
    location: &DockerLocation,
    witness: FileWitness,
) -> Result<Command, String> {
    if !full_container_id(&location.container) || location.path.file_name().is_none() {
        return Err("无法确认要在 Vim 中打开的容器文件。".into());
    }
    let mut command = container_shell(location, &["--interactive", "--tty"])?;
    command
        .arg(format!("{DECODE_PATH}{VIM_SCRIPT}"))
        .arg("jwm-files")
        .arg(encoded_path(&location.path)?)
        .arg(witness.encoded());
    Ok(command)
}

fn reader_args(
    command: &mut Command,
    script: &str,
    limit: Option<usize>,
    open_timeout: Duration,
    transfer_timeout: Duration,
) {
    command
        .arg(script)
        .arg(limit.map_or_else(|| "-".to_owned(), |limit| limit.to_string()))
        .arg(open_timeout.as_secs().to_string())
        .arg(transfer_timeout.as_secs().to_string());
}

fn reader_command(
    location: &DockerLocation,
    limit: Option<usize>,
    timeout: Duration,
) -> Result<Command, String> {
    let mut command = exec(location, READER_LAUNCH, false)?;
    reader_args(
        &mut command,
        READER_SCRIPT,
        limit,
        READ_OPEN_TIMEOUT,
        timeout,
    );
    Ok(command)
}

fn container_shell(location: &DockerLocation, flags: &[&str]) -> Result<Command, String> {
    if !valid_container(&location.container) {
        return Err("容器名称或 ID 无效".into());
    }
    let mut command = docker_command(location.context.as_deref())?;
    command.arg("exec").args(flags);
    command.args(["--workdir", "/", "--", &location.container, "sh", "-c"]);
    Ok(command)
}

fn docker_command(context: Option<&str>) -> Result<Command, String> {
    let mut command = Command::new("docker");
    if let Some(context) = context {
        if !valid_docker_context(context) {
            return Err("Docker 上下文名称无效".into());
        }
        command.args(["--context", context]);
        // Docker synthesizes its "default" endpoint from these variables even
        // with an explicit --context. Keep named context settings in DOCKER_CONFIG.
        for variable in [
            "DOCKER_HOST",
            "DOCKER_CONTEXT",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ] {
            command.env_remove(variable);
        }
    }
    Ok(command)
}

struct Upload<'a> {
    source: &'a mut dyn Input,
    progress: Progress,
    remaining: u64,
    buffer: [u8; 32 * 1024],
    position: usize,
    length: usize,
    trailer: bool,
}

impl<'a> Upload<'a> {
    fn new(source: &'a mut dyn Input, length: u64, progress: Progress) -> Self {
        Self {
            remaining: length,
            source,
            progress,
            buffer: [0; 32 * 1024],
            position: 0,
            length: 0,
            trailer: false,
        }
    }

    fn trailer_sent(&self) -> bool {
        self.trailer && self.position == self.length
    }

    fn send(&mut self, stdin: &mut ChildStdin, cancel: &gio::Cancellable) -> Result<bool, String> {
        if self.position == self.length {
            self.position = 0;
            let limit = self.remaining.min(self.buffer.len() as u64) as usize;
            if limit == 0 {
                if self.source.read(&mut self.buffer[..1], cancel)? != 0 {
                    return Err("上传期间源文件大小发生变化".into());
                }
                self.source.verify(cancel)?;
                self.progress.confirming();
                self.length = UPLOAD_TRAILER.len();
                self.buffer[..self.length].copy_from_slice(UPLOAD_TRAILER.as_bytes());
                self.trailer = true;
            } else {
                self.length = self.source.read(&mut self.buffer[..limit], cancel)?;
                if self.length == 0 || self.length > limit {
                    return Err("上传期间源文件大小发生变化".into());
                }
                self.remaining -= self.length as u64;
            }
        }
        if cancel.is_cancelled() {
            return Err("Docker 操作已取消".into());
        }
        match stdin.write(&self.buffer[self.position..self.length]) {
            Ok(0) => Err("无法向 Docker 写入上传数据".into()),
            Ok(written) => {
                if !self.trailer {
                    self.progress.advance(written as u64);
                }
                self.position += written;
                if self.trailer_sent() {
                    self.progress.publication_possible(true);
                }
                Ok(self.trailer_sent())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(format!("无法向 Docker 写入上传数据：{error}")),
        }
    }
}

fn nonblocking(stdin: &ChildStdin) -> io::Result<()> {
    let fd = stdin.as_raw_fd();
    // SAFETY: stdin owns the descriptor throughout both fcntl calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct RunningChild(Child);

impl RunningChild {
    fn spawn(
        mut command: Command,
        interactive: bool,
        cancel: &gio::Cancellable,
    ) -> Result<Self, String> {
        if cancel.is_cancelled() {
            return Err("Docker 操作已取消".into());
        }
        command
            .stdin(if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(Self)
            .map_err(|error| format!("无法启动 Docker 命令：{error}"))
    }
}

impl Drop for RunningChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn run(
    command: Command,
    cancel: &gio::Cancellable,
    timeout: Duration,
    output: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let child = RunningChild::spawn(command, false, cancel)?;
    run_pipes(child, cancel, timeout, None, output)
}

// Poll all active pipes on the worker so backpressure on Docker's stdin does
// not block cancellation or prevent draining its stdout and stderr.
fn run_pipes(
    mut child: RunningChild,
    cancel: &gio::Cancellable,
    timeout: Duration,
    mut upload: Option<&mut Upload<'_>>,
    mut output: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut stdout = child.0.stdout.take().expect("stdout pipe");
    let mut stderr = child.0.stderr.take().expect("stderr pipe");
    let mut stdin = child.0.stdin.take();
    if let Some(stdin) = &stdin {
        nonblocking(stdin).map_err(|error| error.to_string())?;
    }
    let mut descriptors = [
        libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stderr.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLOUT,
            revents: 0,
        },
    ];
    let mut pipes = [&mut stdout as &mut dyn Read, &mut stderr as &mut dyn Read];
    let mut error_output = Vec::new();
    let mut buffer = [0; 32 * 1024];
    let deadline = Instant::now() + timeout;
    let mut abort = None::<(String, Instant)>;
    loop {
        let now = Instant::now();
        if let Some((error, cleanup_deadline)) = &abort {
            if now >= *cleanup_deadline {
                return Err(error.clone());
            }
        } else if cancel.is_cancelled() || now >= deadline {
            let error = if cancel.is_cancelled() {
                "Docker 操作已取消"
            } else {
                "Docker 命令超时"
            };
            if upload.is_none() {
                return Err(error.into());
            }
            // EOF lets the remote script remove its private stage. A stalled
            // Docker context may never deliver EOF, so still reap the CLI
            // after a bounded grace period.
            stdin.take();
            descriptors[2].fd = -1;
            abort = Some((error.into(), now + CLEANUP_TIMEOUT));
        }
        if descriptors.iter().all(|descriptor| descriptor.fd == -1)
            && let Some(status) = child.0.try_wait().map_err(|error| error.to_string())?
        {
            if let Some((error, _)) = abort {
                return Err(error);
            }
            if status.success() {
                return Ok(());
            }
            let details = String::from_utf8_lossy(&error_output);
            return Err(format!(
                "Docker 命令失败（{status}）{}",
                if details.trim().is_empty() {
                    String::new()
                } else {
                    format!("：{}", details.trim())
                }
            ));
        }
        // SAFETY: descriptors contains live pipe descriptors, or -1, which
        // poll ignores. The buffer is valid for all of those records.
        let ready = unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, 50) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
        for (index, (descriptor, pipe)) in descriptors.iter_mut().zip(&mut pipes).enumerate() {
            if descriptor.revents == 0 {
                continue;
            }
            match pipe.read(&mut buffer) {
                Ok(0) => descriptor.fd = -1,
                Ok(count) if index == 0 => output(&buffer[..count])?,
                Ok(count) => error_output
                    .extend_from_slice(&buffer[..count.min(STDERR_LIMIT - error_output.len())]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
        let stdin_events = descriptors[2].revents;
        if stdin_events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            stdin.take();
            descriptors[2].fd = -1;
        } else if stdin_events & libc::POLLOUT != 0 {
            let result = upload
                .as_mut()
                .expect("upload pipe is active")
                .send(stdin.as_mut().expect("stdin pipe is active"), cancel);
            if !matches!(result, Ok(false)) {
                stdin.take();
                descriptors[2].fd = -1;
            }
            if let Err(error) = result {
                abort = Some((error, Instant::now() + CLEANUP_TIMEOUT));
            }
        }
    }
}

fn record_receipt(receipt: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
    if receipt.len() + bytes.len() > PUBLISHED.len() {
        return Err("Docker 返回了无效的操作回执".into());
    }
    receipt.extend_from_slice(bytes);
    Ok(())
}

async fn worker<T: Send + 'static>(
    cancel: &gio::Cancellable,
    work: impl FnOnce(&gio::Cancellable) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = futures_channel::oneshot::channel();
    let cancel = cancel.clone();
    std::thread::Builder::new()
        .name("jwm-files-docker".into())
        .spawn(move || {
            let _ = send.send(work(&cancel));
        })
        .map_err(|error| error.to_string())?;
    receive.await.map_err(|error| error.to_string())?
}

fn capture(command: Command, cancel: &gio::Cancellable) -> Result<Vec<u8>, String> {
    capture_bounded(command, cancel, LIST_LIMIT, LIST_TOO_LARGE)
}

fn capture_bounded(
    command: Command,
    cancel: &gio::Cancellable,
    limit: usize,
    overflow: &str,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    run(command, cancel, COMMAND_TIMEOUT, |chunk| {
        if chunk.len() > limit - bytes.len() {
            return Err(overflow.into());
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(bytes)
}

pub(super) async fn read_preview(
    location: &DockerLocation,
    byte_limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    if byte_limit > PREVIEW_LIMIT {
        return Err("Docker 预览请求超出字节限制".into());
    }
    let command = reader_command(location, Some(byte_limit), COMMAND_TIMEOUT)?;
    worker(cancel, move |cancel| {
        preview_from(command, byte_limit, cancel)
    })
    .await
}

fn preview_from(
    command: Command,
    byte_limit: usize,
    cancel: &gio::Cancellable,
) -> Result<Vec<u8>, String> {
    let mut preview = Vec::new();
    read_framed(
        command,
        ReadMode::Preview(byte_limit),
        cancel,
        COMMAND_TIMEOUT,
        |frame| {
            if let ReadFrame::Bytes(bytes) = frame {
                preview.extend_from_slice(bytes);
            }
            Ok(())
        },
    )?;
    Ok(preview)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileWitness {
    device: u64,
    inode: NonZeroU64,
    changed_seconds: i64,
    changed_nanos: u32,
}

impl FileWitness {
    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        fn digits(text: &str) -> bool {
            !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
        }

        fn decimal(text: &str) -> bool {
            digits(text) && (text.len() == 1 || !text.starts_with('0'))
        }

        if bytes.len() > WITNESS_LIMIT {
            return None;
        }
        let text = std::str::from_utf8(bytes).ok()?;
        let (device, rest) = text.split_once(':')?;
        let (inode, changed) = rest.split_once(':')?;
        let (seconds, fraction) = changed.split_once('.')?;
        // GNU find renders nine nanosecond digits followed by a zero.
        let nanos = fraction.strip_suffix('0')?;
        if !decimal(device)
            || !decimal(inode)
            || !decimal(seconds.strip_prefix('-').unwrap_or(seconds))
            || seconds == "-0"
            || nanos.len() != 9
            || !digits(nanos)
        {
            return None;
        }
        Some(Self {
            device: device.parse().ok()?,
            inode: inode.parse().ok()?,
            changed_seconds: seconds.parse().ok()?,
            changed_nanos: nanos.parse().ok()?,
        })
    }

    pub(super) fn encoded(self) -> String {
        format!(
            "{}:{}:{}.{:09}0",
            self.device, self.inode, self.changed_seconds, self.changed_nanos
        )
    }
}

pub(super) struct DockerListing {
    pub(super) entries: Vec<RemoteEntry>,
    pub(super) container: Option<String>,
    pub(super) witnesses: Vec<Option<FileWitness>>,
}

#[derive(Default)]
struct Listing {
    fields: [Vec<u8>; 4],
    field: usize,
    original_bytes: usize,
    wire_bytes: usize,
    entries: Vec<RemoteEntry>,
    witnesses: Vec<Option<FileWitness>>,
}

impl Listing {
    fn append(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.wire_bytes += bytes.len();
        if self.wire_bytes > LIST_WIRE_LIMIT {
            return Err(LIST_TOO_LARGE.into());
        }
        for fragment in bytes.split_inclusive(|byte| *byte == 0) {
            let (data, done) = match fragment.strip_suffix(&[0]) {
                Some(data) => (data, true),
                None => (fragment, false),
            };
            let field = &mut self.fields[self.field];
            if self.field == 2 {
                // Keep raw names and the existing original-row budget separate
                // from the optional bounded metadata. One extra byte detects overflow.
                let available = METADATA_LIMIT + 1 - field.len();
                field.extend_from_slice(&data[..data.len().min(available)]);
            } else {
                self.original_bytes += fragment.len();
                if self.original_bytes > LIST_LIMIT {
                    return Err(LIST_TOO_LARGE.into());
                }
                field.extend_from_slice(data);
            }
            if done {
                self.field += 1;
                if self.field == self.fields.len() {
                    let name = std::mem::take(&mut self.fields[3]);
                    let metadata = self.fields[2].as_slice();
                    let (mtime, witness) = match metadata.iter().position(|&byte| byte == b';') {
                        Some(split) if metadata.len() <= METADATA_LIMIT => (
                            &metadata[..split],
                            FileWitness::parse(&metadata[split + 1..]),
                        ),
                        _ => (metadata, None),
                    };
                    let entry = listing_entry(&self.fields[0], &self.fields[1], mtime, name)?;
                    let witness = witness.filter(|_| entry.kind == RemoteEntryKind::File);
                    if witness.is_some() && self.witnesses.is_empty() {
                        self.witnesses.resize(self.entries.len(), None);
                    }
                    if witness.is_some() || !self.witnesses.is_empty() {
                        self.witnesses.push(witness);
                    }
                    self.entries.push(entry);
                    self.fields[..3].iter_mut().for_each(Vec::clear);
                    self.field = 0;
                }
            }
        }
        Ok(())
    }

    fn finish(self, container: Option<String>) -> Result<DockerListing, String> {
        if self.field != 0 || !self.fields[0].is_empty() {
            return Err(INVALID_LIST.into());
        }
        let witnesses = if container.is_some() {
            self.witnesses
        } else {
            Vec::new()
        };
        Ok(DockerListing {
            entries: self.entries,
            container,
            witnesses,
        })
    }
}

fn listing_entry(
    kind: &[u8],
    size: &[u8],
    mtime: &[u8],
    name: Vec<u8>,
) -> Result<RemoteEntry, String> {
    if matches!(name.as_slice(), b"" | b"." | b"..") || name.contains(&b'/') {
        return Err(INVALID_LIST.into());
    }
    let kind = match kind {
        b"d" => RemoteEntryKind::Directory,
        b"f" => RemoteEntryKind::File,
        b"l" => RemoteEntryKind::Symlink,
        [b'b' | b'c' | b'D' | b'o' | b'p' | b's' | b'?'] => RemoteEntryKind::Other,
        _ => return Err(INVALID_LIST.into()),
    };
    let size = if matches!(kind, RemoteEntryKind::File) && !size.is_empty() {
        Some(
            std::str::from_utf8(size)
                .ok()
                .and_then(|value| value.parse().ok())
                .ok_or(INVALID_LIST)?,
        )
    } else {
        None
    };
    Ok(RemoteEntry {
        name: OsString::from_vec(name),
        kind,
        size,
        modified: parse_modified(mtime),
    })
}

fn parse_modified(bytes: &[u8]) -> Option<SystemTime> {
    if bytes.len() > MTIME_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let (seconds, fraction) = text.split_once('.').unwrap_or((text, ""));
    let seconds = seconds.parse::<i64>().ok()?;
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let precision = fraction.len().min(9);
    let nanos = fraction
        .bytes()
        .take(precision)
        .fold(0u32, |nanos, digit| nanos * 10 + u32::from(digit - b'0'))
        * 10u32.pow((9 - precision) as u32);
    // GNU find prints the signed whole seconds and then the nonnegative
    // timespec nanoseconds, even for dates before the Unix epoch.
    if seconds < 0 {
        let before = Duration::from_secs(seconds.unsigned_abs())
            .checked_sub(Duration::from_nanos(u64::from(nanos)))?;
        UNIX_EPOCH.checked_sub(before)
    } else {
        UNIX_EPOCH.checked_add(Duration::new(seconds as u64, nanos))
    }
}

pub(super) async fn list(
    location: &DockerLocation,
    cancel: &gio::Cancellable,
) -> Result<DockerListing, String> {
    let location = location.clone();
    worker(cancel, move |cancel| {
        let container = resolve_container(&location, cancel);
        let mut pinned = location;
        if let Some(id) = &container {
            pinned.container.clone_from(id);
        }
        let mut command = exec(&pinned, LIST_SCRIPT, false)?;
        command.arg(if container.is_some() {
            "witnessed"
        } else {
            "ordinary"
        });
        let mut listing = Listing::default();
        run(command, cancel, COMMAND_TIMEOUT, |bytes| {
            listing.append(bytes)
        })?;
        listing.finish(container)
    })
    .await
}

fn full_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn resolve_container(location: &DockerLocation, cancel: &gio::Cancellable) -> Option<String> {
    if full_container_id(&location.container) {
        return Some(location.container.clone());
    }
    let mut command = docker_command(location.context.as_deref()).ok()?;
    command.args([
        "container",
        "inspect",
        "--format",
        "{{.Id}}",
        "--",
        &location.container,
    ]);
    let mut output = Vec::new();
    run(command, cancel, Duration::from_secs(5), |bytes| {
        if output.len() + bytes.len() > 65 {
            return Err("Docker returned an invalid container ID".into());
        }
        output.extend_from_slice(bytes);
        Ok(())
    })
    .ok()?;
    let id = std::str::from_utf8(&output).ok()?.strip_suffix('\n')?;
    full_container_id(id).then(|| id.to_owned())
}

fn names(bytes: &[u8], valid: impl Fn(&str) -> bool, invalid: &str) -> Result<Vec<String>, String> {
    let output = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let mut names: Vec<_> = output.lines().collect();
    if names.iter().any(|name| !valid(name)) {
        return Err(invalid.into());
    }
    names.sort_unstable();
    names.dedup();
    Ok(names.into_iter().map(str::to_owned).collect())
}

pub(super) async fn contexts(cancel: &gio::Cancellable) -> Result<Vec<String>, String> {
    // Context discovery is local configuration and does not require a daemon.
    let mut command = docker_command(Some("default"))?;
    command.args(["context", "ls", "--format", "{{.Name}}"]);
    worker(cancel, move |cancel| {
        names(
            &capture(command, cancel)?,
            valid_docker_context,
            "Docker 返回了无效的上下文名称",
        )
    })
    .await
}

pub(super) async fn containers(
    context: Option<&str>,
    cancel: &gio::Cancellable,
) -> Result<Vec<String>, String> {
    let mut command = docker_command(context)?;
    command.args(["ps", "--format", "{{.Names}}"]);
    worker(cancel, move |cancel| {
        names(
            &capture(command, cancel)?,
            valid_container,
            "Docker 返回了无效的容器名",
        )
    })
    .await
}

fn download_to(
    command: Command,
    destination: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let (stage, mut file) = staged_file(destination)?;
    let mut transferred = 0;
    read_framed(
        command,
        ReadMode::Download,
        cancel,
        TRANSFER_TIMEOUT,
        |frame| {
            match frame {
                ReadFrame::Length(length) => {
                    destination.check_length(length)?;
                    progress.set_total(length);
                    progress.transferring();
                }
                ReadFrame::Bytes(bytes) => {
                    let written = transferred + bytes.len() as u64;
                    destination.check_length(written)?;
                    file.write_all(bytes).map_err(|error| error.to_string())?;
                    transferred = written;
                    progress.advance(bytes.len() as u64);
                }
            }
            Ok(())
        },
    )?;
    progress.set_total(transferred);
    stage.publish(&file, cancel, progress)
}

pub(super) async fn download(
    location: &DockerLocation,
    destination: &Target,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let command = reader_command(location, None, TRANSFER_TIMEOUT)?;
    let destination = destination.clone();
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        download_to(command, &destination, cancel, &progress)
    })
    .await
}

pub(super) fn copy_source(
    location: &DockerLocation,
    writer: &mut RelayWriter,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let command = reader_command(location, None, TRANSFER_TIMEOUT)?;
    read_framed(
        command,
        ReadMode::Copy,
        cancel,
        TRANSFER_TIMEOUT,
        |frame| match frame {
            ReadFrame::Length(length) => writer.begin(length),
            ReadFrame::Bytes(bytes) => writer.write(bytes),
        },
    )
}

enum ReadFrame<'a> {
    Length(u64),
    Bytes(&'a [u8]),
}

#[derive(Clone, Copy)]
enum ReadMode {
    Preview(usize),
    Download,
    Copy,
}

enum ReadBody {
    Exact(u64),
    Virtual { remaining: u64, tail: Vec<u8> },
}

impl ReadMode {
    fn body(self, length: u64) -> ReadBody {
        match (self, length) {
            (Self::Preview(limit), 0) => ReadBody::Virtual {
                remaining: limit as u64,
                tail: Vec::new(),
            },
            (Self::Download, 0) => ReadBody::Virtual {
                remaining: u64::MAX,
                tail: Vec::new(),
            },
            (Self::Preview(limit), length) => ReadBody::Exact(length.min(limit as u64)),
            (_, length) => ReadBody::Exact(length),
        }
    }
}

fn read_framed(
    command: Command,
    mode: ReadMode,
    cancel: &gio::Cancellable,
    timeout: Duration,
    mut consume: impl FnMut(ReadFrame<'_>) -> Result<(), String>,
) -> Result<(), String> {
    let invalid_header = || "Docker 返回了无效的源文件大小".to_owned();
    let changed_length = || "读取期间 Docker 源文件大小发生变化".to_owned();
    let missing_receipt = || "Docker 没有返回完整的读取回执".to_owned();
    let mut header = Vec::with_capacity(LENGTH_DIGITS);
    let mut body = None;
    let mut receipt = 0;
    run(command, cancel, timeout, |mut bytes| {
        if body.is_none() {
            let newline = bytes.iter().position(|byte| *byte == b'\n');
            let digits = &bytes[..newline.unwrap_or(bytes.len())];
            if digits.len() > LENGTH_DIGITS - header.len() || !digits.iter().all(u8::is_ascii_digit)
            {
                return Err(invalid_header());
            }
            header.extend_from_slice(digits);
            let Some(newline) = newline else {
                return Ok(());
            };
            let length = std::str::from_utf8(&header)
                .ok()
                .and_then(|digits| digits.parse::<u64>().ok())
                .ok_or_else(invalid_header)?;
            consume(ReadFrame::Length(length))?;
            body = Some(mode.body(length));
            bytes = &bytes[newline + 1..];
        }
        let remaining = match body.as_mut().expect("source length initialized") {
            ReadBody::Exact(remaining) => remaining,
            ReadBody::Virtual { remaining, tail } => {
                // Procfs can report zero despite supplying bytes. Retain only
                // the possible end receipt when passing its data downstream.
                tail.extend_from_slice(bytes);
                let count = tail.len().saturating_sub(READ_VERIFIED.len());
                *remaining = remaining
                    .checked_sub(count as u64)
                    .ok_or_else(changed_length)?;
                if count != 0 {
                    consume(ReadFrame::Bytes(&tail[..count]))?;
                    tail.drain(..count);
                }
                return Ok(());
            }
        };
        let body_bytes = (*remaining).min(bytes.len() as u64) as usize;
        if body_bytes != 0 {
            consume(ReadFrame::Bytes(&bytes[..body_bytes]))?;
            *remaining -= body_bytes as u64;
        }
        let footer = &bytes[body_bytes..];
        if !READ_VERIFIED[receipt..].starts_with(footer) {
            return Err("Docker 返回了无效的读取回执".into());
        }
        receipt += footer.len();
        Ok(())
    })?;
    match body {
        Some(ReadBody::Exact(0)) if receipt == READ_VERIFIED.len() => Ok(()),
        Some(ReadBody::Exact(0)) => Err(missing_receipt()),
        Some(ReadBody::Exact(_)) => Err(changed_length()),
        Some(ReadBody::Virtual { tail, .. }) if tail == READ_VERIFIED => Ok(()),
        Some(ReadBody::Virtual { .. }) => Err(missing_receipt()),
        None => Err(invalid_header()),
    }
}

fn upload_from(
    mut command: Command,
    source: &mut dyn Input,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let length = source.length();
    let total = length
        .checked_add(UPLOAD_TRAILER.len() as u64)
        .filter(|total| *total <= i64::MAX as u64)
        .ok_or_else(|| "文件超出 Docker 上传支持的大小".to_owned())?;
    command.args([length.to_string(), total.to_string(), UPLOAD_TRAILER.into()]);
    progress.set_total(length);

    let child = RunningChild::spawn(command, true, cancel)?;
    progress.transferring();
    let mut upload = Upload::new(source, length, progress.clone());
    let mut receipt = Vec::new();
    let status = run_pipes(
        child,
        cancel,
        TRANSFER_TIMEOUT,
        Some(&mut upload),
        |output| record_receipt(&mut receipt, output),
    );
    if upload.trailer_sent() && receipt == PUBLISHED {
        return Ok(());
    }
    // This receipt is emitted only before writing a staging file. Do not
    // infer a conflict from CLI diagnostics or an uncertain commit outcome.
    if receipt == UPLOAD_CONFLICT {
        progress.rejected_during_preparation();
        return Err(UPLOAD_CONFLICT_MESSAGE.into());
    }
    if receipt == REJECTED {
        progress.publication_possible(false);
        return Err(status.err().unwrap_or_else(|| "容器拒绝了上传".into()));
    }
    let error = status
        .err()
        .unwrap_or_else(|| "Docker 没有返回上传回执".into());
    if upload.trailer_sent() {
        Err(format!(
            "无法确认 Docker 上传是否已提交，请刷新目录：{error}"
        ))
    } else {
        Err(error)
    }
}

pub(super) async fn upload(
    source: &SelectedSource,
    target: &DockerLocation,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let command = exec(target, UPLOAD_SCRIPT, true)?;
    let source = source.clone();
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        upload_from(command, &mut Source::open(&source)?, cancel, &progress)
    })
    .await
}

pub(super) async fn upload_stream(
    mut input: Box<dyn Input>,
    target: &DockerLocation,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let command = exec(target, UPLOAD_SCRIPT, true)?;
    let progress = progress.clone();
    worker(cancel, move |cancel| {
        upload_from(command, input.as_mut(), cancel, &progress)
    })
    .await
}

pub(super) async fn make_directory(
    target: &DockerLocation,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let command = exec(target, MKDIR_SCRIPT, false)?;
    worker(cancel, move |cancel| mkdir(command, cancel)).await
}

pub(super) async fn rename(
    source: &DockerLocation,
    target: &DockerLocation,
    expected: &RemoteEntry,
    cancel: &gio::Cancellable,
) -> Outcome {
    let command = match rename_command(source, target, expected) {
        Ok(command) => command,
        Err(error) => return Outcome::Rejected(error),
    };
    worker(cancel, move |cancel| Ok(rename_on_worker(command, cancel)))
        .await
        .unwrap_or_else(Outcome::Uncertain)
}

fn rename_command(
    source: &DockerLocation,
    target: &DockerLocation,
    expected: &RemoteEntry,
) -> Result<Command, String> {
    if source.context != target.context || source.container != target.container {
        return Err("Docker 重命名要求原项目和目标位于同一个上下文及容器。".into());
    }
    let args = remote_rename::arguments(&source.path, &target.path, expected)?;
    let mut command = container_shell(source, &[])?;
    command
        .args([RENAME_LAUNCH, "jwm-files", remote_rename::SCRIPT])
        .args(args);
    Ok(command)
}

fn rename_on_worker(command: Command, cancel: &gio::Cancellable) -> Outcome {
    let child = match RunningChild::spawn(command, false, cancel) {
        Ok(child) => child,
        Err(error) => return Outcome::Rejected(error),
    };
    let mut receipt = Vec::new();
    let status = run_pipes(child, cancel, COMMAND_TIMEOUT, None, |chunk| {
        if chunk.len() > remote_rename::RECEIPT_LIMIT - receipt.len() {
            receipt.clear();
            return Err("Docker 返回了无效的重命名回执".into());
        }
        receipt.extend_from_slice(chunk);
        Ok(())
    });
    remote_rename::interpret(&receipt, status.err())
}

fn mkdir(command: Command, cancel: &gio::Cancellable) -> Result<(), String> {
    let child = RunningChild::spawn(command, false, cancel)?;
    // mkdir can publish as soon as the command starts. A later cancellation
    // cannot reverse that publication, so only the receipt deadline applies.
    let mut receipt = Vec::new();
    let status = run_pipes(
        child,
        &gio::Cancellable::new(),
        COMMAND_TIMEOUT,
        None,
        |output| record_receipt(&mut receipt, output),
    );
    match receipt.as_slice() {
        CREATED => Ok(()),
        REJECTED => Err(status.err().unwrap_or_else(|| "容器拒绝了创建目录".into())),
        _ => {
            let error = status
                .err()
                .unwrap_or_else(|| "Docker 没有返回创建目录回执".into());
            Err(format!(
                "无法确认 Docker 目录是否已创建，请刷新目录：{error}"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, symlink},
        path::{Path, PathBuf},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "jwm-files-docker-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn docker_commands_put_explicit_context_ahead_of_subcommands() {
        let mut location = DockerLocation {
            context: Some("stage+east".into()),
            container: "build-agent".into(),
            path: "/work".into(),
        };
        let command = exec(&location, LIST_SCRIPT, false).unwrap();
        assert_eq!(
            command.get_args().take(8).collect::<Vec<_>>(),
            [
                "--context",
                "stage+east",
                "exec",
                "--workdir",
                "/",
                "--",
                "build-agent",
                "sh",
            ]
        );
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "DOCKER_HOST" && value.is_none())
        );
        assert!(command.get_envs().all(|(name, _)| name != "DOCKER_CONFIG"));
        location.context = None;
        let inherited = exec(&location, UPLOAD_SCRIPT, true).unwrap();
        assert_eq!(
            inherited.get_args().take(2).collect::<Vec<_>>(),
            ["exec", "--interactive"]
        );
        assert_eq!(inherited.get_envs().count(), 0);
        assert!(docker_command(Some("--host=wrong")).is_err());
    }

    #[test]
    fn docker_terminal_passes_context_container_and_native_path_as_data() {
        let location = DockerLocation {
            context: Some("stage+east".into()),
            container: "build-agent".into(),
            path: PathBuf::from(OsString::from_vec(b"/work tree/'\x80\n".to_vec())),
        };
        let command = terminal_command(&location).unwrap();
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args[..10],
            [
                "--context",
                "stage+east",
                "exec",
                "--interactive",
                "--tty",
                "--workdir",
                "/",
                "--",
                "build-agent",
                "sh"
            ]
        );
        assert_eq!(args[10], "-c");
        assert_eq!(args[11], format!("{DECODE_PATH}{ENTER_DIRECTORY}").as_str());
        assert_eq!(args[12], "jwm-files");
        assert_eq!(args[13], encoded_path(&location.path).unwrap().as_str());
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "DOCKER_HOST" && value.is_none())
        );
    }

    #[test]
    fn vim_handoff_refuses_same_name_replacement_and_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let parent = fixture.0.join("work tree");
        fs::create_dir(&parent).unwrap();
        let file = parent.join(OsString::from_vec(b"-literal '$(false)\xff\n".to_vec()));
        fs::write(&file, b"old").unwrap();
        let stamp = fs::metadata(&file).unwrap().modified().unwrap();
        let mut listing = shell_script(LIST_SCRIPT, &parent);
        listing.arg("witnessed");
        let output = listing.output().unwrap();
        assert!(output.status.success());
        let mut listed = Listing::default();
        listed.append(&output.stdout).unwrap();
        let container = "a".repeat(64);
        let listed = listed.finish(Some(container.clone())).unwrap();
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(Some(listed.entries[0].name.as_os_str()), file.file_name());
        let witness = listed.witnesses[0].unwrap();

        let vim = fixture.0.join("vim");
        fs::write(&vim, b"#!/bin/sh\nprintf '%s\\0' \"$PWD\" \"$@\"\n").unwrap();
        fs::set_permissions(vim, fs::Permissions::from_mode(0o755)).unwrap();
        let location = DockerLocation {
            context: Some("stage+east".into()),
            container,
            path: file.clone(),
        };
        let command = vim_command(&location, witness).unwrap();
        let start = || {
            Command::new("/bin/sh")
                .args(
                    command
                        .get_args()
                        .skip_while(|argument| *argument != "sh")
                        .skip(1),
                )
                .env(
                    "PATH",
                    std::env::join_paths([
                        fixture.0.as_path(),
                        Path::new("/usr/bin"),
                        Path::new("/bin"),
                    ])
                    .unwrap(),
                )
                .output()
                .unwrap()
        };
        let opened = start();
        assert!(opened.status.success(), "{:?}", opened.stderr);
        assert_eq!(
            opened.stdout,
            [
                parent.as_os_str().as_encoded_bytes(),
                b"\0--\0./",
                file.file_name().unwrap().as_encoded_bytes(),
                b"\0"
            ]
            .concat()
        );

        let replacement = parent.join("replacement");
        fs::write(&replacement, b"new").unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        fs::rename(replacement, &file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), stamp);
        let refused = start();
        assert!(!refused.status.success() && refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("selected file changed"));
        assert_eq!(fs::read(&file).unwrap(), b"new");

        let alias = parent.join("alias");
        fs::rename(&file, &alias).unwrap();
        symlink(alias, file).unwrap();
        let refused_link = start();
        assert!(!refused_link.status.success() && refused_link.stdout.is_empty());
    }

    fn listed(path: &Path, kind: RemoteEntryKind, size: Option<u64>) -> RemoteEntry {
        RemoteEntry {
            name: path.file_name().unwrap().to_owned(),
            kind,
            size,
            modified: None,
        }
    }

    fn local_rename(source: &Path, target: &Path, entry: &RemoteEntry) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", RENAME_LAUNCH, "jwm-files", remote_rename::SCRIPT])
            .args(remote_rename::arguments(source, target, entry).unwrap());
        command
    }

    #[test]
    fn rename_preserves_native_names_symlinks_and_existing_targets() {
        let fixture = Fixture::new();
        let source = fixture
            .0
            .join(OsString::from_vec(b"-source %\xff\n".to_vec()));
        let target = fixture
            .0
            .join(OsString::from_vec(b"-target '$(literal)\x80\n".to_vec()));
        fs::write(&source, b"payload").unwrap();
        let entry = listed(&source, RemoteEntryKind::File, Some(7));
        let cancel = gio::Cancellable::new();
        assert_eq!(
            rename_on_worker(local_rename(&source, &target, &entry), &cancel),
            Outcome::Renamed
        );
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"payload");

        let link = fixture.0.join("dangling-link");
        symlink("missing", &link).unwrap();
        let entry = listed(&link, RemoteEntryKind::Symlink, None);
        assert!(matches!(
            rename_on_worker(local_rename(&link, &target, &entry), &cancel),
            Outcome::Rejected(_)
        ));
        assert_eq!(fs::read(&target).unwrap(), b"payload");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("missing"));
        let renamed = fixture.0.join("renamed-link");
        assert_eq!(
            rename_on_worker(local_rename(&link, &renamed, &entry), &cancel),
            Outcome::Renamed
        );
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read_link(&renamed).unwrap(), Path::new("missing"));
    }

    #[test]
    fn rename_rejects_changed_metadata_and_missing_capability() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::write(&source, b"different bytes").unwrap();
        let old_size = listed(&source, RemoteEntryKind::File, Some(6));
        let wrong_kind = listed(&source, RemoteEntryKind::Directory, None);
        let cancel = gio::Cancellable::new();
        for entry in [old_size, wrong_kind] {
            let result = rename_on_worker(local_rename(&source, &target, &entry), &cancel);
            assert!(matches!(result, Outcome::Rejected(message) if message.contains("已变化")));
        }

        let entry = listed(&source, RemoteEntryKind::File, Some(15));
        let mut command = local_rename(&source, &target, &entry);
        command.env("PATH", fixture.0.join("missing-bin"));
        let result = rename_on_worker(command, &cancel);
        assert!(matches!(result, Outcome::Rejected(message) if message.contains("Python 3")));
        assert_eq!(fs::read(source).unwrap(), b"different bytes");
        assert!(!target.exists());
    }

    #[test]
    fn rename_checks_namespace_witness_without_following_its_name() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        let token_path = fixture.0.join("token");
        let witness = fixture.0.join("witness");
        let token = b"receipt\0\xff";
        fs::write(&source, b"payload").unwrap();
        fs::write(&token_path, token).unwrap();
        symlink(&token_path, &witness).unwrap();
        let entry = listed(&source, RemoteEntryKind::File, Some(7));
        let cancel = gio::Cancellable::new();
        let invoke = |bytes: &[u8]| {
            let mut command = local_rename(&source, &target, &entry);
            command.args([remote_rename::hex(b"witness"), remote_rename::hex(bytes)]);
            rename_on_worker(command, &cancel)
        };
        assert!(matches!(invoke(token), Outcome::Rejected(_)));
        assert!(!target.exists());
        fs::remove_file(&witness).unwrap();
        fs::write(&witness, token).unwrap();
        assert!(matches!(invoke(b"incorrect"), Outcome::Rejected(_)));
        assert!(!target.exists());
        assert_eq!(invoke(token), Outcome::Renamed);
        assert_eq!(fs::read(&witness).unwrap(), token);
        assert_eq!(fs::read(&target).unwrap(), b"payload");
    }

    #[test]
    fn rename_rejects_context_changes_and_discarded_receipts_are_uncertain() {
        let fixture = Fixture::new();
        let source = DockerLocation {
            context: Some("west".into()),
            container: "box".into(),
            path: "/folder/source".into(),
        };
        let mut target = DockerLocation {
            context: Some("east".into()),
            container: "box".into(),
            path: "/folder/target".into(),
        };
        let entry = listed(&source.path, RemoteEntryKind::File, None);
        assert!(rename_command(&source, &target, &entry).is_err());
        target.context = source.context.clone();
        target.container = "other".into();
        assert!(rename_command(&source, &target, &entry).is_err());

        let cancel = gio::Cancellable::new();
        let command = || {
            let mut command = Command::new("sh");
            command
                .args(["-c", r#"touch "$1"; exec sleep 10"#, "jwm-test"])
                .arg(fixture.0.join("started"));
            command
        };
        cancel.cancel();
        assert!(matches!(
            rename_on_worker(command(), &cancel),
            Outcome::Rejected(_)
        ));
        assert!(!fixture.0.join("started").exists());

        let cancel = gio::Cancellable::new();
        let stop = cancel.clone();
        let entered = fixture.0.join("started");
        let canceller = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !entered.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.cancel();
        });
        assert!(matches!(
            rename_on_worker(command(), &cancel),
            Outcome::Uncertain(_)
        ));
        canceller.join().unwrap();
        assert!(fixture.0.join("started").exists());
    }

    #[test]
    fn context_discovery_accepts_only_valid_unique_profile_names() {
        let parse = |bytes: &[u8]| names(bytes, valid_docker_context, "invalid context");
        assert_eq!(
            parse(b"stage+east\ndefault\nname_3\nstage+east\n").unwrap(),
            ["default", "name_3", "stage+east"]
        );
        assert!(parse(b"default\nunsafe@context\n").is_err());
    }

    fn shell_script(script: &str, path: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                &format!("export LC_ALL=C\n{DECODE_PATH}{script}"),
                "jwm-files",
            ])
            .arg(encoded_path(path).unwrap());
        command
    }

    fn shell_reader(path: &Path, limit: Option<usize>) -> Command {
        let mut command = shell_script(READER_LAUNCH, path);
        reader_args(
            &mut command,
            READER_SCRIPT,
            limit,
            READ_OPEN_TIMEOUT,
            COMMAND_TIMEOUT,
        );
        command
    }

    fn open_source(path: &Path) -> Source {
        Source::open(&SelectedSource::new(path.to_owned())).unwrap()
    }

    fn parse_listing(bytes: &[u8]) -> Result<Vec<RemoteEntry>, String> {
        let mut listing = Listing::default();
        for chunk in bytes.chunks(3) {
            listing.append(chunk)?;
        }
        Ok(listing.finish(None)?.entries)
    }

    #[test]
    fn listing_keeps_linux_names_and_never_evaluates_them() {
        let fixture = Fixture::new();
        let raw_directory = OsString::from_vec(b"quote-'; $(unwanted)-\xff\n".to_vec());
        let directory = fixture.0.join(raw_directory);
        fs::create_dir(&directory).unwrap();
        let raw_file = OsString::from_vec(b"-dash\n-\xff".to_vec());
        let file = directory.join(&raw_file);
        fs::write(&file, b"test").unwrap();
        let modified = UNIX_EPOCH - Duration::from_millis(1250);
        fs::File::open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        fs::create_dir(directory.join("..dots")).unwrap();
        symlink("nowhere", directory.join(".link")).unwrap();

        let cancel = gio::Cancellable::new();
        let fallback = format!("find() {{ return 1; }}\n{LIST_SCRIPT}");
        for (script, expected_modified) in [
            (LIST_SCRIPT, modified),
            (fallback.as_str(), UNIX_EPOCH - Duration::from_secs(2)),
        ] {
            let command = shell_script(script, &directory);
            let entries = parse_listing(&capture(command, &cancel).unwrap()).unwrap();
            assert_eq!(entries.len(), 3);
            assert!(entries.contains(&RemoteEntry {
                name: raw_file.clone(),
                kind: RemoteEntryKind::File,
                size: Some(4),
                modified: Some(expected_modified),
            }));
            for (name, kind) in [
                ("..dots", RemoteEntryKind::Directory),
                (".link", RemoteEntryKind::Symlink),
            ] {
                let entry = entries.iter().find(|entry| entry.name == name).unwrap();
                assert_eq!(entry.kind, kind);
                assert_eq!(entry.size, None);
                assert!(entry.modified.is_some());
            }
        }
    }

    #[test]
    fn malformed_or_partial_docker_records_fail() {
        for bytes in [
            b"f\x001\0\0missing-end".as_slice(),
            b"f\x001\0\0name\0l\0",
            b"f\0invalid\0\0name\0",
            b"d\0\0\0..\0",
            b"d\0\0\0a/b\0",
            b"X\0\0\0name\0",
        ] {
            assert!(parse_listing(bytes).is_err(), "{bytes:?}");
        }
        assert!(parse_listing(&[]).unwrap().is_empty());
    }

    #[test]
    fn listing_preserves_epoch_and_subseconds_when_reported() {
        let rows = parse_listing(b"f\x001\0-1.9999999990\0before\0d\0\x000\0epoch\0").unwrap();
        assert_eq!(rows[0].modified, Some(UNIX_EPOCH - Duration::from_nanos(1)));
        assert_eq!(rows[1].modified, Some(UNIX_EPOCH));
        let rows =
            parse_listing(b"d\0\x002.034\0after\0d\0\0invalid\0unknown\0d\0\0\0missing\0").unwrap();
        assert_eq!(
            rows[0].modified,
            Some(UNIX_EPOCH + Duration::from_millis(2034))
        );
        assert_eq!(rows[1].modified, None);
        assert_eq!(rows[2].modified, None);
        assert!(parse_modified(b"18446744073709551615.2").is_none());
    }

    #[test]
    fn timestamp_overhead_does_not_consume_the_original_listing_budget() {
        let mut listing = Listing {
            original_bytes: LIST_LIMIT - 5,
            ..Listing::default()
        };
        listing.append(b"d\0\0-1.5\0n\0").unwrap();
        assert_eq!(listing.original_bytes, LIST_LIMIT);
        assert_eq!(
            listing.entries[0].modified,
            Some(UNIX_EPOCH - Duration::from_millis(500))
        );
        assert_eq!(listing.append(b"d\0\0\0x\0").unwrap_err(), LIST_TOO_LARGE);

        let mut listing = Listing::default();
        listing.append(b"d\0\0").unwrap();
        listing.append(&[b'1'; MTIME_LIMIT + 100]).unwrap();
        assert_eq!(listing.fields[2].len(), METADATA_LIMIT + 1);
        listing.append(b"\0x\0").unwrap();
        assert_eq!(listing.finish(None).unwrap().entries[0].modified, None);
    }

    #[test]
    fn preview_reads_exact_native_prefix_and_refuses_links_and_overflow() {
        let fixture = Fixture::new();
        let source = fixture
            .0
            .join(OsString::from_vec(b"-preview-'\xff\n".to_vec()));
        let bytes = (0..=255).collect::<Vec<u8>>().repeat(513);
        fs::write(&source, &bytes).unwrap();
        let link = fixture.0.join("link");
        symlink(&source, &link).unwrap();
        let cancel = gio::Cancellable::new();
        let preview =
            |path: &Path, limit| preview_from(shell_reader(path, Some(limit)), limit, &cancel);

        let limit = 64 * 1024 + 1;
        assert_eq!(preview(&source, limit).unwrap(), bytes[..limit]);
        assert_eq!(preview(&source, bytes.len() + 1).unwrap(), bytes);
        assert!(preview(&source, 0).unwrap().is_empty());
        assert!(preview(&link, limit).is_err());
        assert!(preview(&fixture.0, limit).is_err());

        let mut overproduces = Command::new("sh");
        overproduces.args(["-c", "printf '4\ntoo-much'"]);
        assert!(preview_from(overproduces, 2, &cancel).is_err());
        cancel.cancel();
        assert!(preview(&source, limit).is_err());
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 2);
    }

    #[test]
    fn reader_frames_literal_names_and_refuses_non_regular_entries() {
        let fixture = Fixture::new();
        let source = fixture
            .0
            .join(OsString::from_vec(b"-source %\xff\n".to_vec()));
        let link = fixture.0.join("link");
        fs::write(&source, b"content\0\xff").unwrap();
        symlink(&source, &link).unwrap();
        let cancel = gio::Cancellable::new();
        let copy = |path: &Path| capture(shell_reader(path, None), &cancel);
        assert_eq!(copy(&source).unwrap(), b"9\ncontent\0\xffverified\n");
        assert!(copy(&link).is_err());
        assert!(copy(&fixture.0).is_err());
        fs::write(&source, b"").unwrap();
        assert_eq!(copy(&source).unwrap(), b"0\nverified\n");
    }

    #[test]
    fn preview_and_download_keep_zero_stat_size_proc_files_readable() {
        let path = Path::new("/proc/version");
        let expected = fs::read(path).unwrap();
        let cancel = gio::Cancellable::new();
        assert_eq!(
            preview_from(shell_reader(path, Some(8)), 8, &cancel).unwrap(),
            expected[..8]
        );
        let mut oversized = Command::new("sh");
        oversized.args(["-c", "printf '0\n012345678verified\n'"]);
        assert!(preview_from(oversized, 8, &cancel).is_err());

        let fixture = Fixture::new();
        let destination = fixture.0.join("version");
        let progress = Progress::new(None);
        download_to(
            shell_reader(path, None),
            &Target::new(destination.clone()),
            &cancel,
            &progress,
        )
        .unwrap();
        assert_eq!(fs::read(destination).unwrap(), expected);
        assert_eq!(
            progress.snapshot(),
            (expected.len() as u64, Some(expected.len() as u64))
        );
        assert!(
            read_framed(
                shell_reader(path, None),
                ReadMode::Copy,
                &cancel,
                COMMAND_TIMEOUT,
                |_| Ok(())
            )
            .is_err()
        );
    }

    #[test]
    fn reader_verifies_the_actual_file_before_and_after_reading() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let replacement = fixture.0.join("replacement");
        fs::write(&source, b"original").unwrap();
        fs::write(&replacement, b"replaced").unwrap();
        let cancel = gio::Cancellable::new();
        let swap_before_open = format!(
            r#"
stat() {{
    command stat "$@" || return
    if [ "$1" = -c ] && [ -f ./replacement ]; then
        mv -- ./replacement "$4"
    fi
}}
{READER_SCRIPT}
"#
        );
        let copy = |script: &str| {
            let mut bytes = Vec::new();
            let mut command = shell_script(READER_LAUNCH, &source);
            reader_args(
                &mut command,
                script,
                None,
                READ_OPEN_TIMEOUT,
                COMMAND_TIMEOUT,
            );
            let result = run(command, &cancel, COMMAND_TIMEOUT, |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            });
            (bytes, result.unwrap_err())
        };
        let (bytes, error) = copy(&swap_before_open);
        assert!(bytes.is_empty());
        assert!(error.contains("changed before"), "{error}");

        let mutate_after_read = format!(
            r#"
cat() {{
    command cat "$@" || return
    printf modified > "$file"
}}
{READER_SCRIPT}
"#
        );
        let (bytes, error) = copy(&mutate_after_read);
        assert_eq!(bytes, b"8\nreplaced");
        assert!(error.contains("changed during"), "{error}");
    }

    #[test]
    fn reader_stops_a_fifo_substituted_after_the_regular_file_check() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::write(&source, b"regular").unwrap();
        let replace_with_fifo = format!(
            r#"
printf '%s\n' "$$" > "${{1%/*}}/reader-pid"
stat() {{
    command stat "$@" || return
    if [ "$1" = -c ] && [ ! -p "$4" ]; then
        rm -- "$4" && mkfifo -- "$4"
    fi
}}
{READER_SCRIPT}
"#
        );
        let mut command = shell_script(READER_LAUNCH, &source);
        reader_args(
            &mut command,
            &replace_with_fifo,
            None,
            Duration::from_secs(1),
            COMMAND_TIMEOUT,
        );
        let start = Instant::now();
        let mut emitted_bytes = false;
        let result = run(
            command,
            &gio::Cancellable::new(),
            Duration::from_secs(5),
            |_| {
                emitted_bytes = true;
                Ok(())
            },
        );
        let error = result.unwrap_err();
        assert!(error.contains("Timed out opening"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!emitted_bytes);
        assert!(fs::symlink_metadata(&source).unwrap().file_type().is_fifo());
        let session = fs::read_to_string(fixture.0.join("reader-pid")).unwrap();
        assert!(!Path::new("/proc").join(session.trim()).exists());
    }

    #[test]
    fn local_process_pipes_respect_failure_and_timeout() {
        let cancel = gio::Cancellable::new();
        let mut command = Command::new("sh");
        command.args(["-c", "printf partial; printf failed >&2; exit 3"]);
        let error = capture(command, &cancel).unwrap_err();
        assert!(error.contains("failed"), "{error}");

        let mut command = Command::new("sleep");
        command.arg("10");
        let start = Instant::now();
        let error = run(command, &cancel, Duration::from_millis(100), |_| Ok(())).unwrap_err();
        assert!(error.contains("超时"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(3));

        let trigger = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            trigger.cancel();
        });
        let mut command = Command::new("sleep");
        command.arg("10");
        let error = capture(command, &cancel).unwrap_err();
        canceller.join().unwrap();
        assert!(error.contains("取消"), "{error}");
    }

    #[test]
    fn download_only_publishes_successful_bytes_and_keeps_existing_files() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::write(&source, b"bytes\0\xff").unwrap();
        let destination = fixture.0.join("destination");
        let target = Target::new(destination.clone());
        let cancel = gio::Cancellable::new();
        let progress = Progress::new(Some(999));
        download_to(shell_reader(&source, None), &target, &cancel, &progress).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"bytes\0\xff");
        assert_eq!(progress.snapshot(), (7, Some(7)));

        let bounded = fixture.0.join("bounded");
        let target_with_limit = Target::new(bounded.clone()).with_limit(6);
        let progress = Progress::new(None);
        assert!(
            download_to(
                shell_reader(&source, None),
                &target_with_limit,
                &cancel,
                &progress
            )
            .unwrap_err()
            .contains("大小上限")
        );
        assert_eq!(progress.snapshot(), (0, None));
        let mut virtual_file = Command::new("sh");
        virtual_file.args(["-c", "printf '0\n0123456verified\n'"]);
        assert!(
            download_to(virtual_file, &target_with_limit, &cancel, &progress)
                .unwrap_err()
                .contains("大小上限")
        );
        assert!(!bounded.exists());

        fs::write(&source, b"replacement").unwrap();
        let conflict = Progress::new(None);
        let result = download_to(shell_reader(&source, None), &target, &cancel, &conflict);
        assert!(result.is_err());
        assert_eq!(conflict.snapshot(), (0, None));
        assert_eq!(fs::read(&destination).unwrap(), b"bytes\0\xff");

        let destination = fixture.0.join("missing");
        let mut command = Command::new("sh");
        command.args(["-c", "printf '8\npartial'; exit 1"]);
        let partial = Progress::new(None);
        assert!(
            download_to(
                command,
                &Target::new(destination.clone()),
                &cancel,
                &partial
            )
            .is_err()
        );
        assert_eq!(partial.snapshot(), (7, Some(8)));
        assert!(!destination.exists());

        let mut command = Command::new("sh");
        command.args(["-c", "printf '7\npartial'"]);
        let error = download_to(
            command,
            &Target::new(destination.clone()),
            &cancel,
            &partial,
        )
        .unwrap_err();
        assert!(error.contains("完整的读取回执"), "{error}");
        assert!(!destination.exists());
    }

    #[test]
    fn download_does_not_start_when_the_observed_destination_has_changed() {
        let fixture = Fixture::new();
        let selected = fixture.0.join("selected");
        let moved = fixture.0.join("moved");
        fs::create_dir(&selected).unwrap();
        let identity = jwm_file_core::DirectoryHandle::open(&selected)
            .unwrap()
            .identity();
        let target = Target::observed(selected.join("file"), identity);
        fs::rename(&selected, &moved).unwrap();
        fs::create_dir(&selected).unwrap();

        let mut command = Command::new("sh");
        let started = fixture.0.join("started");
        command
            .args(["-c", ": > \"$1\"; printf unintended", "jwm-test"])
            .arg(&started);
        let result = download_to(
            command,
            &target,
            &gio::Cancellable::new(),
            &Progress::new(None),
        );
        assert!(result.is_err());
        assert!(!started.exists());
        assert!(fs::read_dir(&selected).unwrap().next().is_none());
        assert!(fs::read_dir(&moved).unwrap().next().is_none());
    }

    #[test]
    fn upload_publishes_literal_regular_files_and_keeps_existing_destinations() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let raw = OsString::from_vec(b"-raw-\xff\n".to_vec());
        let destination = fixture.0.join(raw);
        let cancel = gio::Cancellable::new();
        let upload = |destination: &Path, progress: &Progress| {
            upload_from(
                shell_script(UPLOAD_SCRIPT, destination),
                &mut open_source(&source),
                &cancel,
                progress,
            )
        };
        fs::write(&source, b"test\0\xff").unwrap();
        let progress = Progress::new(Some(999));
        upload(&destination, &progress).unwrap();
        assert_eq!(progress.snapshot(), (6, Some(6)));
        assert_eq!(fs::read(&destination).unwrap(), b"test\0\xff");

        fs::write(&source, b"").unwrap();
        let empty = fixture.0.join("empty");
        let progress = Progress::new(None);
        upload(&empty, &progress).unwrap();
        assert_eq!(progress.snapshot(), (0, Some(0)));
        assert_eq!(fs::read(&empty).unwrap(), b"");
        let progress = Progress::new(None);
        assert_eq!(
            upload(&destination, &progress).unwrap_err(),
            UPLOAD_CONFLICT_MESSAGE
        );
        assert_eq!(progress.snapshot(), (0, Some(0)));
        assert_eq!(fs::read(&destination).unwrap(), b"test\0\xff");

        let directory = fixture.0.join("directory");
        fs::create_dir(&directory).unwrap();
        let link = fixture.0.join("link");
        symlink(&directory, &link).unwrap();
        assert!(upload(&directory, &Progress::new(None)).is_err());
        assert!(upload(&link, &Progress::new(None)).is_err());
        assert_eq!(fs::read_link(&link).unwrap(), directory);
        assert!(fs::read_dir(&directory).unwrap().next().is_none());
    }

    #[test]
    fn concurrent_uploads_publish_once_and_do_not_cross_target_directory() {
        let fixture = Fixture::new();
        let directory = fixture.0.join("remote");
        fs::create_dir(&directory).unwrap();
        let destination = directory.join("same");
        let first = fixture.0.join("first");
        let second = fixture.0.join("second");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let barrier = std::sync::Barrier::new(2);
        let upload = |source: &Path| {
            let command = shell_script(UPLOAD_SCRIPT, &destination);
            let mut source = open_source(source);
            barrier.wait();
            upload_from(
                command,
                &mut source,
                &gio::Cancellable::new(),
                &Progress::new(None),
            )
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| upload(&first));
            let second = upload(&second);
            (first.join().unwrap(), second)
        });
        assert_ne!(first.is_ok(), second.is_ok());
        let winner = if first.is_ok() {
            b"first".as_slice()
        } else {
            b"second"
        };
        assert_eq!(fs::read(&destination).unwrap(), winner);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
    }

    #[test]
    fn upload_cancellation_cleans_stage_without_a_commit_trailer() {
        let fixture = Fixture::new();
        let directory = fixture.0.join("remote");
        fs::create_dir(&directory).unwrap();
        let destination = directory.join("cancelled");
        let source = fixture.0.join("source");
        fs::write(&source, vec![b'x'; 4 * 1024 * 1024]).unwrap();
        let slow_script = format!("cat() {{ sleep 0.5; command cat; }}\n{UPLOAD_SCRIPT}");
        let start = Instant::now();
        let cancel = gio::Cancellable::new();
        let stop = cancel.clone();
        let remote = directory.clone();
        let canceller = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while fs::read_dir(&remote).unwrap().next().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.cancel();
        });
        let progress = Progress::new(None);
        let result = upload_from(
            shell_script(&slow_script, &destination),
            &mut open_source(&source),
            &cancel,
            &progress,
        );
        canceller.join().unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("取消"), "{error}");
        let (transferred, total) = progress.snapshot();
        assert_eq!(total, Some(4 * 1024 * 1024));
        assert!(transferred < total.unwrap());
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(fs::read_dir(&directory).unwrap().next().is_none());
    }

    #[test]
    fn upload_rejects_a_changed_source_and_reports_a_lost_publication_receipt() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let destination = fixture.0.join("destination");
        let cancel = gio::Cancellable::new();
        fs::write(&source, b"initial").unwrap();
        let mut input = open_source(&source);
        fs::write(&source, format!("initial{UPLOAD_TRAILER}")).unwrap();
        assert!(
            upload_from(
                shell_script(UPLOAD_SCRIPT, &destination),
                &mut input,
                &cancel,
                &Progress::new(None)
            )
            .is_err()
        );
        assert!(!destination.exists());

        let missing_receipt = UPLOAD_SCRIPT.replace("printf 'published\\n'", "exit 9");
        let progress = Progress::new(None);
        let result = upload_from(
            shell_script(&missing_receipt, &destination),
            &mut open_source(&source),
            &cancel,
            &progress,
        );
        let error = result.unwrap_err();
        assert!(error.contains("无法确认"), "{error}");
        assert!(matches!(
            progress.finish(Err(error), &cancel),
            crate::remote_transfer::Outcome::Uncertain(_)
        ));
        assert_eq!(fs::read(&destination).unwrap(), fs::read(&source).unwrap());

        let collision = fixture.0.join("collision");
        let late_collision =
            UPLOAD_SCRIPT.replace("if ! ln -T", "printf 'existing' > \"./$name\"\nif ! ln -T");
        let progress = Progress::new(None);
        let result = upload_from(
            shell_script(&late_collision, &collision),
            &mut open_source(&source),
            &cancel,
            &progress,
        );
        let error = result.unwrap_err();
        assert!(!error.contains("无法确认"), "{error}");
        assert_ne!(error, UPLOAD_CONFLICT_MESSAGE);
        assert!(matches!(
            progress.finish(Err(error), &cancel),
            crate::remote_transfer::Outcome::Failed(_, _)
        ));
        assert_eq!(fs::read(&collision).unwrap(), b"existing");

        let cli_failure = shell_script(
            "printf '%s\\n' 'The upload destination already exists' >&2; exit 1",
            &collision,
        );
        let error = upload_from(
            cli_failure,
            &mut open_source(&source),
            &cancel,
            &Progress::new(None),
        )
        .unwrap_err();
        assert_ne!(error, UPLOAD_CONFLICT_MESSAGE);
        assert!(error.contains("Docker 命令失败"), "{error}");
    }

    #[test]
    fn stream_upload_needs_source_verification_after_the_last_byte() {
        struct FailedReceipt(io::Cursor<&'static [u8]>);

        impl Input for FailedReceipt {
            fn length(&self) -> u64 {
                self.0.get_ref().len() as u64
            }

            fn read(&mut self, buffer: &mut [u8], _: &gio::Cancellable) -> Result<usize, String> {
                self.0.read(buffer).map_err(|error| error.to_string())
            }

            fn verify(&mut self, _: &gio::Cancellable) -> Result<(), String> {
                Err("source verification failed".into())
            }
        }

        let fixture = Fixture::new();
        let destination = fixture.0.join("destination");
        for bytes in [b"complete payload".as_slice(), b""] {
            let progress = Progress::new(None);
            let result = upload_from(
                shell_script(UPLOAD_SCRIPT, &destination),
                &mut FailedReceipt(io::Cursor::new(bytes)),
                &gio::Cancellable::new(),
                &progress,
            );
            assert_eq!(result.unwrap_err(), "source verification failed");
            let length = bytes.len() as u64;
            assert_eq!(progress.snapshot(), (length, Some(length)));
            assert!(fs::read_dir(&fixture.0).unwrap().next().is_none());
        }
    }

    #[test]
    fn make_directory_keeps_exact_names_and_does_not_replace_or_enter_existing_paths() {
        let fixture = Fixture::new();
        let raw = OsString::from_vec(b"-directory-\xff\n".to_vec());
        let directory = fixture.0.join(raw);
        let cancel = gio::Cancellable::new();
        let create = |path: &Path| mkdir(shell_script(MKDIR_SCRIPT, path), &cancel);
        create(&directory).unwrap();
        assert!(directory.is_dir());
        assert!(!create(&directory).unwrap_err().contains("无法确认"));
        let link = fixture.0.join("link");
        symlink(&directory, &link).unwrap();
        assert!(create(&link).is_err());
        assert_eq!(fs::read_link(&link).unwrap(), directory);
        assert!(fs::read_dir(&directory).unwrap().next().is_none());
    }

    #[test]
    fn mkdir_distinguishes_cancellation_before_dispatch_and_lost_receipts() {
        let fixture = Fixture::new();
        let destination = fixture.0.join("cancelled");
        let cancel = gio::Cancellable::new();
        cancel.cancel();
        let error = mkdir(shell_script(MKDIR_SCRIPT, &destination), &cancel).unwrap_err();
        assert!(error.contains("取消"), "{error}");
        assert!(!destination.exists());

        let destination = fixture.0.join("created");
        let dispatched = fixture.0.join("created.started");
        let cancel = gio::Cancellable::new();
        let stop = cancel.clone();
        let canceller = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !dispatched.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.cancel();
        });
        let slow_mkdir = format!(
            "mkdir() {{ : > \"$path.started\"; sleep 0.25; command mkdir \"$@\"; }}\n{MKDIR_SCRIPT}"
        );
        mkdir(shell_script(&slow_mkdir, &destination), &cancel).unwrap();
        canceller.join().unwrap();
        assert!(cancel.is_cancelled() && destination.is_dir());

        let destination = fixture.0.join("no-receipt");
        let missing = shell_script("mkdir -- \"$path\" && exit 9", &destination);
        let error = mkdir(missing, &gio::Cancellable::new()).unwrap_err();
        assert!(error.contains("无法确认"), "{error}");
        assert!(destination.is_dir());
    }
}

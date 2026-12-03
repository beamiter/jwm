//! Docker filesystem access through the context selected by the Docker CLI.

use crate::remote_download::staged_file;
use crate::remote_location::{DockerLocation, RemoteEntry, RemoteEntryKind, valid_container};
use gtk4::{gio, prelude::*};
use std::{
    ffi::OsString,
    fmt::Write as _,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const LIST_LIMIT: usize = 16 * 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const STDERR_LIMIT: usize = 4096;

// Docker serializes argv as JSON. Encode the path before crossing that boundary
// so native bytes survive. The dot prevents command substitution from removing
// trailing newlines in a path. All scripts receive the path by argument.
const DECODE_PATH: &str = r#"
export LC_ALL=C
path=$(printf '%b.' "$1") || exit 1
path=${path%.}
"#;

const LIST_SCRIPT: &str = r#"
cd -P "$path" || exit 1
if [ ! -r . ] || [ ! -x . ]; then
    printf '%s\n' 'Directory cannot be enumerated' >&2
    exit 1
fi
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then
    exec find . -maxdepth 1 -mindepth 1 -printf '%y\0%s\0%f\0'
fi
for entry in ./.[!.]* ./..?* ./*; do
    size=
    if [ -L "$entry" ]; then
        kind=l
    elif [ -d "$entry" ]; then
        kind=d
    elif [ -f "$entry" ]; then
        kind=f
        size=$(stat -c %s "$entry" 2>/dev/null) || size=
    elif [ -e "$entry" ]; then
        kind=o
    else
        continue
    fi
    printf '%s\000%s\000%s\000' "$kind" "$size" "${entry#./}" || exit 1
done
"#;

const DOWNLOAD_SCRIPT: &str = r#"
if [ -L "$path" ] || [ ! -f "$path" ]; then
    printf '%s\n' 'Only regular files can be downloaded' >&2
    exit 1
fi
exec cat "$path"
"#;

fn shell_path(path: &Path) -> Result<String, String> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || bytes.contains(&0) {
        return Err("容器路径必须为绝对路径".into());
    }
    let mut encoded = String::with_capacity(bytes.len() * 5);
    for byte in bytes {
        let _ = write!(encoded, "\\0{byte:03o}");
    }
    Ok(encoded)
}

fn exec(location: &DockerLocation, script: &str) -> Result<Command, String> {
    if !valid_container(&location.container) {
        return Err("容器名称或 ID 无效".into());
    }
    let mut command = Command::new("docker");
    command
        .args([
            "exec",
            "--workdir",
            "/",
            "--",
            &location.container,
            "sh",
            "-c",
        ])
        .arg(format!("{DECODE_PATH}{script}"))
        .arg("jwm-files")
        .arg(shell_path(&location.path)?);
    Ok(command)
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// Both pipes are drained together. A bounded buffer limits listing memory, and
// synchronous readiness waits run on a short-lived worker, never on GTK.
fn run(
    mut command: Command,
    cancel: &gio::Cancellable,
    timeout: Duration,
    mut output: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let check_cancel = || {
        if cancel.is_cancelled() {
            Err("Docker 操作已取消".to_owned())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let mut child = RunningChild(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("无法启动 Docker 命令：{error}"))?,
    );
    let mut stdout = child.0.stdout.take().expect("stdout pipe");
    let mut stderr = child.0.stderr.take().expect("stderr pipe");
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
    ];
    let mut pipes = [&mut stdout as &mut dyn Read, &mut stderr as &mut dyn Read];
    let mut error_output = Vec::new();
    let mut buffer = [0; 32 * 1024];
    let deadline = Instant::now() + timeout;
    loop {
        check_cancel()?;
        if Instant::now() >= deadline {
            return Err("Docker 命令超时".into());
        }
        if descriptors.iter().all(|descriptor| descriptor.fd == -1)
            && let Some(status) = child.0.try_wait().map_err(|error| error.to_string())?
        {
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
        // SAFETY: descriptors contains valid pipe descriptors owned by stdout
        // and stderr, or -1, which poll ignores. It is valid for both records.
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
    }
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
    let mut bytes = Vec::new();
    run(command, cancel, COMMAND_TIMEOUT, |chunk| {
        if bytes.len() + chunk.len() > LIST_LIMIT {
            return Err("Docker 目录列表过大".into());
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(bytes)
}

fn parse_listing(bytes: &[u8]) -> Result<Vec<RemoteEntry>, String> {
    let invalid = || "Docker 目录返回了无效的列表".to_owned();
    let mut entries = Vec::new();
    let mut fields = bytes.split_inclusive(|byte| *byte == 0);
    while let Some(kind) = fields.next() {
        if entries.len() >= 100_000 {
            return Err("Docker 目录列表过大".into());
        }
        let size = fields
            .next()
            .and_then(|part| part.strip_suffix(&[0]))
            .ok_or_else(invalid)?;
        let name = fields
            .next()
            .and_then(|part| part.strip_suffix(&[0]))
            .ok_or_else(invalid)?;
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(invalid());
        }
        let kind = match kind {
            b"d\0" => RemoteEntryKind::Directory,
            b"f\0" => RemoteEntryKind::File,
            b"l\0" => RemoteEntryKind::Symlink,
            [b'b' | b'c' | b'D' | b'o' | b'p' | b's' | b'?', 0] => RemoteEntryKind::Other,
            _ => return Err(invalid()),
        };
        let size = if matches!(kind, RemoteEntryKind::File) && !size.is_empty() {
            Some(
                std::str::from_utf8(size)
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(invalid)?,
            )
        } else {
            None
        };
        entries.push(RemoteEntry {
            name: OsString::from_vec(name.to_vec()),
            kind,
            size,
        });
    }
    Ok(entries)
}

pub(super) async fn list(
    location: &DockerLocation,
    cancel: &gio::Cancellable,
) -> Result<Vec<RemoteEntry>, String> {
    let command = exec(location, LIST_SCRIPT)?;
    worker(cancel, move |cancel| {
        parse_listing(&capture(command, cancel)?)
    })
    .await
}

pub(super) async fn containers(cancel: &gio::Cancellable) -> Result<Vec<String>, String> {
    let mut command = Command::new("docker");
    command.args(["ps", "--format", "{{.Names}}"]);
    worker(cancel, move |cancel| {
        let bytes = capture(command, cancel)?;
        let names = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
        let mut containers: Vec<_> = names.lines().map(str::to_owned).collect();
        if containers.iter().any(|name| !valid_container(name)) {
            return Err("Docker 返回了无效的容器名".into());
        }
        containers.sort_unstable();
        containers.dedup();
        Ok(containers)
    })
    .await
}

fn download_to(
    command: Command,
    destination: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let (stage, mut file) = staged_file(destination)?;
    run(command, cancel, DOWNLOAD_TIMEOUT, |bytes| {
        file.write_all(bytes).map_err(|error| error.to_string())
    })?;
    stage.publish(&file, cancel)
}

pub(super) async fn download(
    location: &DockerLocation,
    destination: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let command = exec(location, DOWNLOAD_SCRIPT)?;
    let destination = destination.to_owned();
    worker(cancel, move |cancel| {
        download_to(command, &destination, cancel)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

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

    fn shell_script(script: &str, path: &Path) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", &format!("{DECODE_PATH}{script}"), "jwm-files"])
            .arg(shell_path(path).unwrap());
        command
    }

    #[test]
    fn listing_keeps_linux_names_and_never_evaluates_them() {
        let fixture = Fixture::new();
        let raw_directory = OsString::from_vec(b"quote-'; $(unwanted)-\xff\n".to_vec());
        let directory = fixture.0.join(raw_directory);
        fs::create_dir(&directory).unwrap();
        let raw_file = OsString::from_vec(b"-dash\n-\xff".to_vec());
        fs::write(directory.join(&raw_file), b"test").unwrap();
        fs::create_dir(directory.join("..dots")).unwrap();
        symlink("nowhere", directory.join(".link")).unwrap();

        let cancel = gio::Cancellable::new();
        let fallback = format!("find() {{ return 1; }}\n{LIST_SCRIPT}");
        for script in [LIST_SCRIPT, &fallback] {
            let command = shell_script(script, &directory);
            let entries = parse_listing(&capture(command, &cancel).unwrap()).unwrap();
            assert_eq!(entries.len(), 3);
            assert!(entries.contains(&RemoteEntry {
                name: raw_file.clone(),
                kind: RemoteEntryKind::File,
                size: Some(4),
            }));
            assert!(entries.contains(&RemoteEntry {
                name: "..dots".into(),
                kind: RemoteEntryKind::Directory,
                size: None,
            }));
            assert!(entries.contains(&RemoteEntry {
                name: ".link".into(),
                kind: RemoteEntryKind::Symlink,
                size: None,
            }));
        }
    }

    #[test]
    fn malformed_or_partial_docker_records_fail() {
        for bytes in [
            b"f\x001\0missing-end".as_slice(),
            b"f\x001\0name\0l\0",
            b"f\0invalid\0name\0",
            b"d\0\0..\0",
            b"d\0\0a/b\0",
            b"X\0\0name\0",
        ] {
            assert!(parse_listing(bytes).is_err(), "{bytes:?}");
        }
        assert!(parse_listing(&[]).unwrap().is_empty());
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
        let cancel = gio::Cancellable::new();
        download_to(
            shell_script(DOWNLOAD_SCRIPT, &source),
            &destination,
            &cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"bytes\0\xff");

        fs::write(&source, b"replacement").unwrap();
        let result = download_to(
            shell_script(DOWNLOAD_SCRIPT, &source),
            &destination,
            &cancel,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"bytes\0\xff");

        let destination = fixture.0.join("missing");
        let mut command = Command::new("sh");
        command.args(["-c", "printf partial; exit 1"]);
        assert!(download_to(command, &destination, &cancel).is_err());
        assert!(!destination.exists());
    }
}

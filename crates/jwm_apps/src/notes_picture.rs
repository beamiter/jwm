//! The active Notes window owns the private reply endpoint and destination.
//! Picture observes the region but never opens or writes the Notes draft.

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    image_workspace::{PictureDraft, PreparedPictureNote},
    store::Store,
};
use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{net::UnixDatagram, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::picture_capture::{MAX_REPLY, parse_reply, version_text};

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

struct ScopedChild(Child);
impl Drop for ScopedChild {
    fn drop(&mut self) {
        // Reap only the private Picture instance started by this request.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

// Only called for an explicit picker confirmation; no background scanning or
// implicit registration. The sole match must be a previously recorded revision.
pub(super) fn capture(
    source_path: &Path,
    draft: &str,
    caret: usize,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let cancel = Cancellation::default();
    let active = || {
        if cancelled.load(Ordering::Relaxed) {
            Err("Picture 区域请求已取消。".to_owned())
        } else {
            Ok(())
        }
    };
    let mut id = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut id))
        .map_err(text)?;
    let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    active()?;
    let mut store = Store::existing_from_environment()
        .map_err(text)?
        .ok_or("请先在 JWM Files 知识库中收录图片。")?;
    let draft = PictureDraft {
        text: draft,
        cursor: caret,
        anchor: caret,
    };
    let request =
        PreparedPictureNote::prepare(&store, source_path, draft, &id, &cancel).map_err(text)?;
    let witness = request.source_version_key();
    let version = version_text(witness);
    let (receive, reply) = UnixDatagram::pair().map_err(text)?;
    receive.set_nonblocking(true).map_err(text)?;
    let player = std::env::current_exe()
        .ok()
        .and_then(|executable| Some(executable.parent()?.join("jwm-image-viewer")))
        .filter(|sibling| sibling.is_file())
        .or_else(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("jwm-image-viewer"))
                .find(|candidate| candidate.is_file())
        })
        .ok_or("找不到 JWM Picture。")?;
    let reply_fd = reply.as_raw_fd();
    let mut command = Command::new(player);
    command
        .arg("--knowledge-capture")
        .arg(reply_fd.to_string())
        .arg(&version)
        .arg("--")
        .arg(request.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // In the child only, expose the selected descriptor across exec.
    // Parent-owned descriptors remain close-on-exec on every other spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(reply_fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    active()?;
    let mut child = ScopedChild(command.spawn().map_err(text)?);
    drop(reply);
    let deadline = Instant::now() + Duration::from_secs(10 * 60);
    let mut buffer = [0; MAX_REPLY + 1];
    let (frame, selection) = loop {
        active()?;
        match receive.recv(&mut buffer) {
            Ok(count) => break parse_reply(&buffer[..count], witness)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(text(error)),
        }
        if Instant::now() >= deadline {
            return Err("选择 Picture 区域超时，原笔记未修改。".into());
        }
        if child.0.try_wait().map_err(text)?.is_some() {
            // The child may have sent and then exited between recv and try_wait.
            break match receive.recv(&mut buffer) {
                Ok(count) => parse_reply(&buffer[..count], witness)?,
                _ => return Err("未收到 Picture 区域，原笔记未修改。".into()),
            };
        }
        thread::sleep(Duration::from_millis(50));
    };
    active()?;
    let jwm_markdown::references::ExcerptDraftEdit::Insert {
        at,
        text: insertion,
    } = request
        .commit(&mut store, draft, witness, frame, selection, &cancel)
        .map_err(text)?
    else {
        return Err("Picture 插入点已改变。".into());
    };
    if at != caret {
        return Err("Picture 插入点已改变。".into());
    }
    // Picture closes on send; allow ordinary shutdown.
    let shutdown = Instant::now() + Duration::from_millis(800);
    while Instant::now() < shutdown && matches!(child.0.try_wait(), Ok(None)) {
        thread::sleep(Duration::from_millis(20));
    }
    Ok(insertion)
}

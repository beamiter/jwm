//! The active Notes window owns the private reply endpoint and destination.
//! Video observes the interval but never opens or writes the Notes draft.

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    media_anchors::MediaAnchor,
    media_workspace::{PlaybackRangeCapture, capture_playback_range, prepare_registered_capture},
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

const MAX_REPLY: usize = 2048;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn parse_reply(bytes: &[u8], expected: &str) -> Result<MediaAnchor, String> {
    if bytes.len() > MAX_REPLY {
        return Err("Video 返回的片段数据过大。".into());
    }
    let reply: serde_json::Value = serde_json::from_slice(bytes).map_err(text)?;
    if !reply.as_object().is_some_and(|fields| fields.len() == 3)
        || reply["protocol"].as_u64() != Some(1)
        || reply["source_version"].as_str() != Some(expected)
    {
        return Err("Video 返回的片段版本与本次选择不匹配。".into());
    }
    let anchor: MediaAnchor = serde_json::from_value(reply["anchor"].clone()).map_err(text)?;
    if !anchor.is_valid() || !anchor.plays_in_video() || anchor.selection().end_ns().is_none() {
        return Err("请在 Video 中标记完整 A–B 片段。".into());
    }
    Ok(anchor)
}

struct ScopedChild(Child);
impl Drop for ScopedChild {
    fn drop(&mut self) {
        // Reap only the private Video instance started by this request.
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
            Err("Video 片段请求已取消。".to_owned())
        } else {
            Ok(())
        }
    };
    let mut id = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut id))
        .map_err(text)?;
    let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    let planned = jwm_markdown::references::plan_excerpt_draft_edit(draft, caret, caret, &id)
        .map_err(|_| "此插入点无法保留原有 Markdown 引用，请换到普通文本段落。")?;
    let jwm_markdown::references::ExcerptDraftEdit::Insert {
        at,
        text: insertion,
    } = planned
    else {
        return Err("片段编号已存在，笔记未改变。".into());
    };
    if at != caret {
        return Err("片段插入位置失效。".into());
    }
    active()?;
    let mut store = Store::existing_from_environment()
        .map_err(text)?
        .ok_or("请先在 JWM Files 知识库中收录视频。")?;
    let (scope, source) = prepare_registered_capture(&store, source_path, &cancel).map_err(text)?;
    let input = source.playback_input(&store, &cancel).map_err(text)?;
    let witness = source.playback_version_key();
    let version: String = witness.iter().map(|byte| format!("{byte:02x}")).collect();
    let (receive, reply) = UnixDatagram::pair().map_err(text)?;
    receive.set_nonblocking(true).map_err(text)?;
    let player = std::env::current_exe()
        .ok()
        .and_then(|executable| Some(executable.parent()?.join("jwm-video")))
        .filter(|sibling| sibling.is_file())
        .or_else(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("jwm-video"))
                .find(|candidate| candidate.is_file())
        })
        .ok_or("找不到 JWM Video。")?;
    let input_fd = input.as_raw_fd();
    let reply_fd = reply.as_raw_fd();
    let mut command = Command::new(player);
    command
        .arg("--knowledge-capture")
        .arg(reply_fd.to_string())
        .arg(input_fd.to_string())
        .arg(&version)
        .arg("--")
        .arg(source.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // In the child only, expose the two selected descriptors across exec.
    // Parent-owned descriptors remain close-on-exec on every other spawn.
    unsafe {
        command.pre_exec(move || {
            for descriptor in [input_fd, reply_fd] {
                if libc::fcntl(descriptor, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    active()?;
    let mut child = ScopedChild(command.spawn().map_err(text)?);
    drop(reply);
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(10 * 60);
    let mut buffer = [0; MAX_REPLY + 1];
    let anchor = loop {
        active()?;
        match receive.recv(&mut buffer) {
            Ok(count) => break parse_reply(&buffer[..count], &version)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(text(error)),
        }
        if Instant::now() >= deadline {
            return Err("选择 Video 片段超时，原笔记未修改。".into());
        }
        if child.0.try_wait().map_err(text)?.is_some() {
            // The child may have sent and then exited between recv and try_wait.
            break match receive.recv(&mut buffer) {
                Ok(count) => parse_reply(&buffer[..count], &version)?,
                _ => return Err("未收到 Video 片段，原笔记未修改。".into()),
            };
        }
        thread::sleep(Duration::from_millis(50));
    };
    active()?;
    capture_playback_range(
        &mut store,
        scope,
        &source,
        PlaybackRangeCapture {
            request_id: &id,
            source_version: witness,
            anchor,
            comment: "",
        },
        &cancel,
    )
    .map_err(text)?;
    // Video closes on send; give it a short chance to finish normal shutdown.
    let shutdown = Instant::now() + Duration::from_millis(800);
    while Instant::now() < shutdown && matches!(child.0.try_wait(), Ok(None)) {
        thread::sleep(Duration::from_millis(20));
    }
    Ok(insertion)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_knowledge::media_anchors::{MediaSelection, MediaTimeline, MediaTracks};

    #[test]
    fn capture_reply_rejects_wrong_media_and_unrelated_formats() {
        let expected = "ab".repeat(56);
        let anchor = MediaAnchor::capture(
            MediaTimeline::new(4_000_000_000, 2, 2).unwrap(),
            MediaSelection::Range {
                start_ns: 1_200_000_000,
                end_ns: 2_200_000_000,
            },
            MediaTracks {
                audio: Some(1),
                subtitles: Some(1),
            },
        )
        .unwrap();
        let packet = |anchor, version: &str| {
            serde_json::to_vec(&serde_json::json!({
                "protocol": 1, "source_version": version, "anchor": anchor,
            }))
            .unwrap()
        };
        let video = anchor.for_video().unwrap();
        assert_eq!(parse_reply(&packet(video, &expected), &expected), Ok(video));
        assert!(parse_reply(&packet(anchor, &expected), &expected).is_err());
        assert!(parse_reply(&packet(video, &"cd".repeat(56)), &expected).is_err());
        assert!(parse_reply(&vec![b' '; MAX_REPLY + 1], &expected).is_err());
    }
}

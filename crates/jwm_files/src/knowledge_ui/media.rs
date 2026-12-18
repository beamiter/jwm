//! Playback and precise time captures from a verified local media revision.

use super::{Job, SavedExcerpt, View, display_path, error_text, unavailable};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    anchors::AnchorUnavailable,
    markdown,
    media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
    media_workspace::{self, MediaCapture, MediaWorkspaceError, OpenMedia, ReopenedMediaExcerpt},
    store::{MediaExcerpt, SpaceId, Store},
};
use std::{
    cell::RefCell,
    ffi::OsString,
    fmt::Write as _,
    fs::File,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

const SECOND: u64 = 1_000_000_000;
const MAX_TRACK_CHOICES: u32 = 128;

struct Display {
    source: OpenMedia,
    timeline: MediaTimeline,
}

pub(super) struct Pane {
    start: gtk::Entry,
    end: gtk::Entry,
    mark_start: gtk::Button,
    mark_end: gtk::Button,
    audio: gtk::ComboBoxText,
    subtitles: gtk::ComboBoxText,
    duration: gtk::Label,
    play: gtk::Button,
    inline_play: gtk::Button,
    reload: gtk::Button,
    inline_box: gtk::Box,
    video: gtk::Video,
    controls: gtk::MediaControls,
    inline_status: gtk::Label,
    inline_stream: RefCell<Option<super::media_stream::Stream>>,
    display: RefCell<Option<Display>>,
}

impl Pane {
    pub(super) fn new(stack: &gtk::Stack) -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-media");
        let inline_play = gtk::Button::with_label("内嵌播放");
        inline_play.set_widget_name("jwm-knowledge-media-inline-play");
        inline_play.add_css_class("suggested-action");
        inline_play.set_tooltip_text(Some("在知识库阅读器内直接播放媒体并实时截取时间戳"));
        let play = gtk::Button::with_label("在播放器中打开");
        play.set_widget_name("jwm-knowledge-media-play");
        let reload = gtk::Button::with_label("重新读取媒体");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.append(&inline_play);
        actions.append(&play);
        actions.append(&reload);
        page.append(&actions);

        let inline_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        inline_box.set_visible(false);
        inline_box.set_vexpand(true);
        let video = gtk::Video::builder()
            .autoplay(false)
            .loop_(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        video.set_widget_name("jwm-knowledge-media-inline-video");
        let controls = gtk::MediaControls::new(None::<&gtk::MediaStream>);
        controls.set_hexpand(true);
        let inline_status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        inline_status.add_css_class("dim-label");
        inline_box.append(&video);
        inline_box.append(&controls);
        inline_box.append(&inline_status);
        page.append(&inline_box);

        let duration = gtk::Label::new(None);
        duration.set_xalign(0.0);
        page.append(&duration);
        let times = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let entry = |name, hint| {
            let entry = gtk::Entry::builder()
                .placeholder_text(hint)
                .max_length(26)
                .build();
            entry.set_widget_name(name);
            entry.set_width_chars(12);
            times.append(&entry);
            entry
        };
        let start = entry("jwm-knowledge-media-start", "起点（秒）");
        let mark_start = gtk::Button::with_label("取当前为起点");
        mark_start.set_widget_name("jwm-knowledge-media-mark-start");
        mark_start.set_visible(false);
        times.append(&mark_start);
        let end = entry("jwm-knowledge-media-end", "终点（可选）");
        let mark_end = gtk::Button::with_label("取当前为终点");
        mark_end.set_widget_name("jwm-knowledge-media-mark-end");
        mark_end.set_visible(false);
        times.append(&mark_end);
        page.append(&times);
        let tracks = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let audio = gtk::ComboBoxText::new();
        audio.set_widget_name("jwm-knowledge-media-audio");
        let subtitles = gtk::ComboBoxText::new();
        subtitles.set_widget_name("jwm-knowledge-media-subtitles");
        tracks.append(&audio);
        tracks.append(&subtitles);
        page.append(&tracks);
        stack.add_named(&page, Some("media"));
        Self {
            start,
            end,
            mark_start,
            mark_end,
            audio,
            subtitles,
            duration,
            play,
            inline_play,
            reload,
            inline_box,
            video,
            controls,
            inline_status,
            inline_stream: RefCell::new(None),
            display: RefCell::new(None),
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        for entry in [&self.start, &self.end] {
            let weak = Rc::downgrade(view);
            entry.connect_changed(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.sync_controls();
                }
            });
        }
        for tracks in [&self.audio, &self.subtitles] {
            let weak = Rc::downgrade(view);
            tracks.connect_changed(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.sync_controls();
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.inline_play.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.media.toggle_inline_playback();
            }
        });
        let weak = Rc::downgrade(view);
        self.mark_start.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.media.capture_inline_position(true);
            }
        });
        let weak = Rc::downgrade(view);
        self.mark_end.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.media.capture_inline_position(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.play.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.play_media();
            }
        });
        let weak = Rc::downgrade(view);
        self.reload.connect_clicked(move |_| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| view.pending.borrow().is_none())
                && let Some(state) = view.current().filter(|_| view.is_media())
            {
                view.open_document(state.document, state.query.submitted);
            }
        });
    }

    pub(super) fn clear(&self) {
        self.stop_inline_playback();
        self.display.take();
        self.start.set_text("");
        self.end.set_text("");
        self.duration.set_text("");
        self.audio.remove_all();
        self.subtitles.remove_all();
    }

    fn stop_inline_playback(&self) {
        if let Some(stream) = self.inline_stream.take() {
            stream.set_playing(false);
        }
        self.video.set_media_stream(None::<&gtk::MediaStream>);
        self.controls.set_media_stream(None::<&gtk::MediaStream>);
        self.inline_box.set_visible(false);
        self.mark_start.set_visible(false);
        self.mark_end.set_visible(false);
        self.inline_play.set_label("内嵌播放");
        self.inline_status.set_text("");
    }

    fn toggle_inline_playback(&self) {
        if let Some(stream) = self.inline_stream.borrow().as_ref() {
            let playing = stream.is_playing();
            stream.set_playing(!playing);
            self.inline_play.set_label(if playing {
                "继续内嵌播放"
            } else {
                "暂停内嵌播放"
            });
            return;
        }
        let path = match self.display.borrow().as_ref() {
            Some(display) => display.source.path().to_path_buf(),
            None => return,
        };
        let uri = gio::File::for_path(&path).uri();
        match super::media_stream::Stream::for_uri(uri.as_str()) {
            Ok(stream) => {
                self.video.set_media_stream(Some(&stream));
                self.controls.set_media_stream(Some(&stream));
                self.inline_box.set_visible(true);
                self.mark_start.set_visible(true);
                self.mark_end.set_visible(true);
                if let Some(start_ns) = nanoseconds(&self.start.text()) {
                    stream.seek((start_ns / 1_000) as i64);
                }
                stream.set_playing(true);
                self.inline_play.set_label("暂停内嵌播放");
                self.inline_status
                    .set_text("已启用阅读器内嵌播放，可随时点击「取当前为起点/终点」。");
                self.inline_stream.replace(Some(stream));
            }
            Err(error) => {
                self.inline_box.set_visible(true);
                self.inline_status.set_text(&format!(
                    "内嵌解码不可用（{error}），请点击「在播放器中打开」。"
                ));
            }
        }
    }

    fn capture_inline_position(&self, is_start: bool) {
        let Some(stream) = self.inline_stream.borrow().as_ref().cloned() else {
            return;
        };
        let micros = stream.timestamp().max(0) as u64;
        let formatted = seconds(micros.saturating_mul(1_000));
        if is_start {
            self.start.set_text(&formatted);
        } else {
            self.end.set_text(&formatted);
        }
    }

    fn show(&self, source: OpenMedia, timeline: MediaTimeline, anchor: Option<MediaAnchor>) {
        self.display.replace(Some(Display { source, timeline }));
        self.duration
            .set_text(&format!("时长 {} 秒", seconds(timeline.duration_ns())));
        let tracks = anchor.map(MediaAnchor::tracks).unwrap_or_default();
        fill_tracks(&self.audio, timeline.audio_tracks(), "音轨", tracks.audio);
        fill_tracks(
            &self.subtitles,
            timeline.subtitle_tracks(),
            "字幕",
            tracks.subtitles,
        );
        let selection = anchor.map(MediaAnchor::selection);
        self.start.set_text(
            &selection
                .map(|selection| seconds(selection.start_ns()))
                .unwrap_or_default(),
        );
        self.end.set_text(
            &selection
                .and_then(MediaSelection::end_ns)
                .map(seconds)
                .unwrap_or_default(),
        );
    }

    pub(super) fn displays_document(&self, id: &str) -> bool {
        self.display
            .borrow()
            .as_ref()
            .is_some_and(|display| display.source.document_id() == id)
    }

    pub(super) fn sync_controls(&self, ready: bool) {
        let enabled = ready && self.display.borrow().is_some();
        self.start.set_sensitive(enabled);
        self.end.set_sensitive(enabled);
        self.mark_start.set_sensitive(enabled);
        self.mark_end.set_sensitive(enabled);
        self.play.set_sensitive(enabled);
        self.inline_play.set_sensitive(enabled);
        self.reload.set_sensitive(ready);
        self.audio.set_sensitive(enabled);
        self.subtitles.set_sensitive(enabled);
    }

    pub(super) fn selected(&self) -> Option<MediaAnchor> {
        let start = nanoseconds(&self.start.text())?;
        let end = self.end.text();
        let selection = if end.trim().is_empty() {
            MediaSelection::Point { at_ns: start }
        } else {
            MediaSelection::Range {
                start_ns: start,
                end_ns: nanoseconds(&end)?,
            }
        };
        let timeline = self.display.borrow().as_ref()?.timeline;
        let tracks = MediaTracks {
            audio: self.audio.active().and_then(|index| index.checked_sub(1)),
            subtitles: self
                .subtitles
                .active()
                .and_then(|index| index.checked_sub(1)),
        };
        MediaAnchor::capture(timeline, selection, tracks)
    }
}

impl View {
    pub(super) fn open_media_document(
        self: &Rc<Self>,
        space: SpaceId,
        document: String,
        path: &Path,
        restore_search: bool,
    ) {
        self.reader_stack.set_visible_child_name("media");
        self.title.set_text(&display_path(path));
        let Some(hold) = self.hold(path) else {
            self.sync_controls();
            return;
        };
        self.status.set_text("正在核对媒体来源与时间轴…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| {
                let excerpts = store.media_excerpts(space, &document).map_err(error_text)?;
                let opened = media_workspace::open_media(&mut store, space, &document, &cancel)
                    .map_err(error)
                    .and_then(|source| {
                        let timeline = Invocation::new(&store, &source, None, true, &cancel)?
                            .inspect(&cancel)?;
                        Ok((source, timeline))
                    });
                Ok((excerpts, opened))
            },
            move |view, (excerpts, opened)| {
                view.show_media_excerpts(excerpts);
                match opened {
                    Ok((source, timeline)) => {
                        view.media.show(source, timeline, None);
                        view.status.set_text("");
                    }
                    Err(message) => view.status.set_text(&message),
                }
                if restore_search
                    && let Some(state) = view.current().filter(|state| state.query.submitted)
                {
                    view.search_documents(state);
                }
            },
        );
    }

    fn play_media(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(source) = self
            .media
            .display
            .borrow()
            .as_ref()
            .map(|display| display.source.clone())
        else {
            return;
        };
        let Some(hold) = self.hold(source.path()) else {
            return;
        };
        let anchor = self.media.selected();
        self.run(
            Job::Read,
            Some(hold),
            move |store, cancel| Invocation::new(&store, &source, anchor, false, &cancel),
            |view, invocation| view.start_media_player(invocation),
        );
    }

    pub(super) fn capture_media(self: &Rc<Self>, space: SpaceId) {
        let Some(anchor) = self.media.selected() else {
            return;
        };
        let Some(source) = self
            .media
            .display
            .borrow()
            .as_ref()
            .map(|display| display.source.clone())
        else {
            return;
        };
        let Some(hold) = self.hold(source.path()) else {
            return;
        };
        let Ok(request_id) = markdown::new_id() else {
            self.status.set_text("无法生成摘录编号。");
            return;
        };
        let comment = self.comment.text().to_string();
        let original_comment = comment.clone();
        self.run(
            Job::Write,
            Some(hold),
            move |mut store, cancel| {
                media_workspace::capture_selection(
                    &mut store,
                    space,
                    &source,
                    MediaCapture {
                        request_id: &request_id,
                        timeline: anchor.timeline(),
                        selection: anchor.selection(),
                        tracks: anchor.tracks(),
                        comment: &comment,
                    },
                    &cancel,
                )
                .map_err(error)?;
                store
                    .media_excerpts(space, source.document_id())
                    .map_err(error_text)
            },
            move |view, excerpts| {
                if view.comment.text().as_str() == original_comment {
                    view.comment.set_text("");
                }
                view.show_media_excerpts(excerpts);
                view.status.set_text("媒体摘录已保存。");
            },
        );
    }

    fn show_media_excerpts(&self, excerpts: Vec<MediaExcerpt>) {
        self.show_saved_excerpts(excerpts.into_iter().map(SavedExcerpt::Media).collect());
    }

    pub(super) fn reopen_media(self: &Rc<Self>, excerpt: MediaExcerpt) {
        let Some((space, document)) = self
            .current()
            .and_then(|state| state.space.zip(state.document))
        else {
            return;
        };
        let Some(hold) = self.hold_document(&document) else {
            return;
        };
        self.run(
            Job::Read,
            Some(hold),
            move |store, cancel| reopen(&store, space, &excerpt, &cancel),
            |view, reopened| view.display_reopened_media(reopened),
        );
    }

    pub(super) fn display_reopened_media(self: &Rc<Self>, reopened: Reopened) {
        self.reader_stack.set_visible_child_name("media");
        self.media.clear();
        self.comment.set_text("");
        match reopened {
            Reopened::Ready {
                source,
                anchor,
                invocation,
            } => {
                self.title.set_text(&display_path(source.path()));
                self.media.show(*source, anchor.timeline(), Some(anchor));
                self.start_media_player(invocation);
            }
            Reopened::Unavailable(message) => self.status.set_text(&message),
        }
    }

    fn start_media_player(self: &Rc<Self>, invocation: Invocation) {
        match invocation.play() {
            Ok(child) => {
                self.status.set_text("已启动媒体播放器。");
                let epoch = self.epoch.get();
                let view = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    if child.wait_check_future().await.is_err()
                        && let Some(view) = view.upgrade().filter(|view| view.epoch.get() == epoch)
                    {
                        view.status.set_text("播放器无法打开已核对的媒体来源。");
                    }
                });
            }
            Err(message) => self.status.set_text(&message),
        }
    }
}

pub(super) enum Reopened {
    Ready {
        source: Box<OpenMedia>,
        anchor: MediaAnchor,
        invocation: Invocation,
    },
    Unavailable(String),
}

impl Reopened {
    pub(super) fn source(&self) -> Option<&OpenMedia> {
        match self {
            Self::Ready { source, .. } => Some(source),
            Self::Unavailable(_) => None,
        }
    }
}

pub(super) fn reopen(
    store: &Store,
    space: SpaceId,
    excerpt: &MediaExcerpt,
    cancel: &Cancellation,
) -> Result<Reopened, String> {
    match media_workspace::reopen_excerpt(store, space, excerpt, cancel).map_err(error)? {
        ReopenedMediaExcerpt::Exact { source, anchor } => {
            let invocation = Invocation::new(store, &source, Some(anchor), false, cancel)?;
            Ok(Reopened::Ready {
                source,
                anchor,
                invocation,
            })
        }
        ReopenedMediaExcerpt::VersionChanged => Ok(Reopened::Unavailable(
            "媒体版本已变化。请重新读取后保存新摘录。".into(),
        )),
        ReopenedMediaExcerpt::Unavailable(reason) => Ok(Reopened::Unavailable(
            unavailable(AnchorUnavailable::Source(reason)).into(),
        )),
        ReopenedMediaExcerpt::InvalidAnchor => {
            Ok(Reopened::Unavailable("无法核对原媒体的时间轴。".into()))
        }
    }
}

pub(super) struct Invocation {
    input: File,
    program: PathBuf,
    arguments: Vec<OsString>,
}

fn player_for_request(anchor: Option<MediaAnchor>, inspect: bool) -> &'static str {
    if !inspect && anchor.is_some_and(MediaAnchor::plays_in_video) {
        "jwm-video"
    } else {
        "jwm-player"
    }
}

impl Invocation {
    fn new(
        store: &Store,
        source: &OpenMedia,
        anchor: Option<MediaAnchor>,
        inspect: bool,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        let binary = player_for_request(anchor, inspect);
        let program = std::env::current_exe()
            .ok()
            .and_then(|executable| Some(executable.parent()?.join(binary)))
            .filter(|sibling| sibling.is_file())
            .or_else(|| glib::find_program_in_path(binary))
            .ok_or(if binary == "jwm-video" {
                "找不到 JWM Video，无法恢复已保存的音轨及字幕。"
            } else {
                "找不到 JWM 播放器。"
            })?;
        let input = source.playback_input(store, cancel).map_err(error)?;
        let version = source.playback_version_key();
        let mut witness = String::with_capacity(version.len() * 2);
        for byte in version {
            write!(witness, "{byte:02x}").unwrap();
        }
        let option = if inspect {
            "--inspect-knowledge-media"
        } else {
            "--knowledge-media"
        };
        let mut arguments = vec![option.into(), "3".into(), witness.into()];
        if let Some(anchor) = anchor {
            arguments.push(serde_json::to_string(&anchor).map_err(error_text)?.into());
        }
        arguments.push("--".into());
        arguments.push(source.path().as_os_str().to_owned());
        Ok(Self {
            input,
            program,
            arguments,
        })
    }

    fn play(mut self) -> Result<gio::Subprocess, String> {
        let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_SILENCE);
        let target = self.input.try_clone().map_err(error_text)?;
        self.arguments[1] = target.as_raw_fd().to_string().into();
        launcher.take_fd(self.input.into(), &target);
        let arguments = std::iter::once(self.program.as_os_str())
            .chain(self.arguments.iter().map(OsString::as_os_str))
            .collect::<Vec<_>>();
        launcher.spawn(&arguments).map_err(error_text)
    }

    fn inspect(self, cancel: &Cancellation) -> Result<MediaTimeline, String> {
        let descriptor = self.input.as_raw_fd();
        let mut arguments = self.arguments;
        arguments[1] = descriptor.to_string().into();
        let mut command = Command::new(self.program);
        command
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(move || {
                if libc::setpgid(0, 0) < 0 || libc::fcntl(descriptor, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(error_text)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if cancel.check().is_err() || Instant::now() >= deadline {
                stop_inspector(&mut child);
                return Err("无法在时限内核对媒体时间轴。".into());
            }
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Err("播放器无法核对这个媒体时间轴。".into()),
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    stop_inspector(&mut child);
                    return Err(error_text(error));
                }
            }
        }
        let mut response = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(4096)
            .read_to_end(&mut response)
            .map_err(error_text)?;
        let timeline: MediaTimeline = serde_json::from_slice(&response).map_err(error_text)?;
        MediaTimeline::new(
            timeline.duration_ns(),
            timeline.audio_tracks(),
            timeline.subtitle_tracks(),
        )
        .ok_or_else(|| "播放器返回了无效的媒体时间轴。".into())
    }
}

fn stop_inspector(child: &mut std::process::Child) {
    // The launcher gave this child a private process group with its decoder.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
}

pub(super) fn error(failure: MediaWorkspaceError) -> String {
    match failure {
        MediaWorkspaceError::Unavailable(reason) => {
            unavailable(AnchorUnavailable::Source(reason)).into()
        }
        failure => error_text(failure),
    }
}

pub(super) fn describe(anchor: MediaAnchor) -> String {
    let selection = anchor.selection();
    let start = seconds(selection.start_ns());
    let mut result = match selection.end_ns() {
        Some(end) => format!("媒体 {start}–{} 秒", seconds(end)),
        None => format!("媒体 {start} 秒"),
    };
    let tracks = anchor.tracks();
    if let Some(audio) = tracks.audio {
        write!(result, " · 音轨 {}", audio + 1).unwrap();
    }
    if let Some(subtitle) = tracks.subtitles {
        write!(result, " · 字幕 {}", subtitle + 1).unwrap();
    }
    result
}

fn fill_tracks(control: &gtk::ComboBoxText, count: u32, kind: &str, position: Option<u32>) {
    let count = count.min(MAX_TRACK_CHOICES);
    control.remove_all();
    control.set_visible(count > 0);
    control.append_text(&format!("默认{kind}"));
    for track in 1..=count {
        control.append_text(&format!("{kind} {track}"));
    }
    control.set_active(Some(
        position
            .filter(|index| *index < count)
            .map_or(0, |index| index + 1),
    ));
}

fn seconds(time: u64) -> String {
    let whole = time / SECOND;
    let fraction = time % SECOND;
    if fraction == 0 {
        return whole.to_string();
    }
    format!("{whole}.{fraction:09}")
        .trim_end_matches('0')
        .to_owned()
}

fn nanoseconds(text: &str) -> Option<u64> {
    let text = text.trim();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 9
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().ok()?
    };
    let mut time = whole.checked_mul(SECOND)?;
    if !fraction.is_empty() {
        let scale = 10_u64.pow(9 - fraction.len() as u32);
        time = time.checked_add(fraction.parse::<u64>().ok()? * scale)?;
    }
    Some(time)
}

#[cfg(test)]
mod tests {
    use super::{
        MediaAnchor, MediaSelection, MediaTimeline, MediaTracks, nanoseconds, player_for_request,
        seconds,
    };

    #[test]
    fn only_video_range_citations_launch_video_and_inspection_stays_on_bridge() {
        let legacy = MediaAnchor::capture(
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
        let video = legacy.for_video().unwrap();
        assert_eq!(player_for_request(None, false), "jwm-player");
        assert_eq!(player_for_request(Some(legacy), false), "jwm-player");
        assert_eq!(player_for_request(Some(video), false), "jwm-video");
        assert_eq!(player_for_request(Some(video), true), "jwm-player");
    }

    #[test]
    fn converts_decimal_media_times_without_rounding_or_overflow() {
        assert_eq!(nanoseconds(" 123.000000001 "), Some(123_000_000_001));
        assert_eq!(nanoseconds(".125"), Some(125_000_000));
        assert_eq!(nanoseconds("0"), Some(0));
        assert_eq!(seconds(123_000_000_001), "123.000000001");
        assert_eq!(seconds(125_000_000), "0.125");
        for invalid in [
            "",
            ".",
            "-1",
            "12.0000000001",
            "1e6",
            "18446744073.709551616",
        ] {
            assert_eq!(nanoseconds(invalid), None, "{invalid}");
        }
    }
}

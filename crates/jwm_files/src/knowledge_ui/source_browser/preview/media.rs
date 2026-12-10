//! Inline playback of a verified, pinned local media descriptor.
use crate::knowledge_ui::{
    media_compat::{self, Input, OutputKind, Prepared},
    media_stream::Stream,
    source_browser::catalog::SourceFile,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::PreviewVersion;
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    fs::File,
    os::fd::AsRawFd,
    rc::Rc,
};

struct Original {
    input: File,
    file: SourceFile,
    space: SpaceId,
    version: PreviewVersion,
    video: bool,
}
struct Active {
    stream: Stream,
    _input: File,
    _compat: Option<Prepared>,
}
struct Resume {
    position: i64,
    sought: bool,
    playing: bool,
}

pub(super) struct Pane {
    page: gtk::Box,
    video: gtk::Video,
    audio: gtk::Image,
    controls: gtk::MediaControls,
    play: gtk::Button,
    status: gtk::Label,
    rate: gtk::ComboBoxText,
    retry: gtk::Button,
    system_open: gtk::Button,
    active: RefCell<Option<Active>>,
    original: RefCell<Option<Original>>,
    review: Rc<crate::knowledge_ui::media_review::Pane>,
    pending: RefCell<Option<gio::Cancellable>>,
    epoch: Cell<u64>,
    attempted: Cell<bool>,
    requested_play: Cell<bool>,
    last_position: Cell<i64>,
    resume: RefCell<Option<Resume>>,
    resume_timer: RefCell<Option<glib::SourceId>>,
    changed: RefCell<Vec<Box<dyn Fn()>>>,
}
impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_widget_name("jwm-knowledge-source-preview-media");
        page.set_vexpand(true);
        let video = gtk::Video::builder()
            .autoplay(false)
            .loop_(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        video.set_widget_name("jwm-knowledge-source-preview-video");
        let audio = gtk::Image::from_icon_name("audio-x-generic-symbolic");
        audio.set_widget_name("jwm-knowledge-source-preview-audio");
        audio.set_pixel_size(96);
        audio.set_vexpand(true);
        audio.set_margin_top(24);
        audio.set_margin_bottom(24);
        audio.set_visible(false);
        let play = gtk::Button::with_label("播放");
        play.set_widget_name("jwm-knowledge-source-preview-media-play");
        play.set_halign(gtk::Align::Start);
        play.set_sensitive(false);
        let controls = gtk::MediaControls::new(None::<&gtk::MediaStream>);
        controls.set_widget_name("jwm-knowledge-source-preview-media-controls");
        controls.set_hexpand(true);
        let status = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        status.set_widget_name("jwm-knowledge-source-preview-media-status");
        status.add_css_class("dim-label");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let rate = crate::knowledge_ui::media_stream::rate_selector("jwm-knowledge-media-rate");
        actions.append(&play);
        actions.append(&rate);
        actions.append(&status);
        page.append(&actions);
        let fallback = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let retry = gtk::Button::with_label("重试兼容播放");
        retry.set_widget_name("jwm-knowledge-source-media-compat-retry");
        retry.set_visible(false);
        let system_open = gtk::Button::with_label("用系统播放器打开");
        system_open.set_widget_name("jwm-knowledge-source-media-system-open");
        system_open.set_visible(false);
        fallback.append(&retry);
        fallback.append(&system_open);
        page.append(&fallback);
        page.append(&video);
        page.append(&audio);
        page.append(&controls);
        let review = crate::knowledge_ui::media_review::Pane::new();
        page.append(review.widget());
        let pane = Rc::new(Self {
            page,
            video,
            audio,
            controls,
            play,
            status,
            rate,
            retry,
            system_open,
            active: RefCell::default(),
            original: RefCell::default(),
            review,
            pending: RefCell::default(),
            epoch: Cell::default(),
            attempted: Cell::default(),
            requested_play: Cell::default(),
            last_position: Cell::default(),
            resume: RefCell::default(),
            resume_timer: RefCell::default(),
            changed: RefCell::default(),
        });
        let weak = Rc::downgrade(&pane);
        pane.play.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                if let Some(s) = p.current() {
                    let play = !s.is_playing();
                    p.requested_play.set(play);
                    if let Some(resume) = p.resume.borrow_mut().as_mut() {
                        resume.playing = play;
                    }
                    if play {
                        s.play();
                    } else {
                        s.pause();
                    }
                }
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.rate.connect_changed(move |choice| {
            if let Some(p) = weak.upgrade() {
                if let Some(s) = p.current() {
                    if let Some(rate) = choice.active_id().and_then(|r| r.parse().ok()) {
                        if let Err(e) = s.set_rate(rate) {
                            p.status.set_text(&e);
                        }
                    }
                }
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.retry.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.compatibility(true);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.system_open.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.open_system();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.page.connect_unmap(move |_| {
            if let Some(p) = weak.upgrade() {
                p.pause();
                p.resume.take();
                if let Some(timer) = p.resume_timer.take() {
                    timer.remove();
                }
                if let Some(cancel) = p.pending.take() {
                    cancel.cancel();
                    p.epoch.set(p.epoch.get().wrapping_add(1));
                    p.failure("兼容转换已取消，可重新尝试。");
                }
            }
        });
        pane
    }
    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn connect_replaced(&self, changed: impl Fn() + 'static) {
        self.changed.borrow_mut().push(Box::new(changed));
    }
    fn notify_replaced(&self) {
        for callback in self.changed.borrow().iter() {
            callback();
        }
    }
    fn current(&self) -> Option<Stream> {
        self.active.borrow().as_ref().map(|a| a.stream.clone())
    }
    pub(super) fn show(
        self: &Rc<Self>,
        input: File,
        video: bool,
        space: SpaceId,
        file: SourceFile,
        version: PreviewVersion,
    ) {
        self.clear();
        self.video.set_visible(video);
        self.audio.set_visible(!video);
        self.status.set_text("正在加载音视频…");
        let decoder = input.try_clone();
        self.original.replace(Some(Original {
            input,
            file,
            space,
            version,
            video,
        }));
        match decoder.and_then(|input| {
            Ok((
                Stream::for_uri(
                    gio::File::for_path(format!("/proc/self/fd/{}", input.as_raw_fd()))
                        .uri()
                        .as_str(),
                )
                .map_err(std::io::Error::other)?,
                input,
            ))
        }) {
            Ok((stream, input)) => self.attach(stream, input, None, false),
            Err(error) => {
                self.status.set_text(&error.to_string());
                self.compatibility(false);
            }
        }
    }
    fn attach(
        self: &Rc<Self>,
        stream: Stream,
        input: File,
        prepared: Option<Prepared>,
        preserve_review: bool,
    ) {
        if let Some(old) = self.active.take() {
            old.stream.clear();
        }
        let weak = Rc::downgrade(self);
        stream.connect_notify_local(None, move |stream, property| {
            if let Some(p) = weak.upgrade() {
                if p.current().as_ref() == Some(stream) {
                    p.update(stream, property.name());
                }
            }
        });
        let _ = stream.set_rate(
            self.rate
                .active_id()
                .and_then(|r| r.parse().ok())
                .unwrap_or(1.0),
        );
        self.active.replace(Some(Active {
            stream: stream.clone(),
            _input: input,
            _compat: prepared,
        }));
        self.video.set_media_stream(Some(&stream));
        self.controls.set_media_stream(Some(&stream));
        // GtkVideo applies its own loop property when attaching a stream;
        // restore the user's review settings after that attachment.
        if preserve_review {
            self.review.replace_stream(&stream);
        } else {
            self.review.set_stream(Some(&stream));
        }
        self.update(&stream, "prepared");
        if preserve_review {
            self.restore_position();
        }
        self.notify_replaced();
    }
    fn update(self: &Rc<Self>, stream: &Stream, property: &str) {
        if property == "playback-rate" {
            self.rate.set_active_id(Some(&stream.rate().to_string()));
            return;
        }
        if stream.error().is_some() {
            if !self.attempted.get() {
                self.compatibility(false);
            } else if self.pending.borrow().is_none() {
                self.failure("当前内置播放器无法解码此媒体，可重试兼容转换或使用系统播放器。");
            }
            return;
        }
        if self.pending.borrow().is_some() {
            return;
        }
        if stream.is_prepared() && self.resume.borrow().is_none() {
            self.last_position.set(stream.timestamp().max(0));
        }
        if property == "playing" {
            self.requested_play.set(stream.is_playing());
            if stream.is_playing() {
                if let Some(resume) = self.resume.borrow_mut().as_mut() {
                    resume.playing = true;
                }
            }
        }
        update_status(
            stream,
            &self.status,
            &self.video,
            &self.audio,
            &self.controls,
            &self.play,
        );
    }
    fn restore_position(self: &Rc<Self>) {
        if let Some(timer) = self.resume_timer.take() {
            timer.remove();
        }
        let weak = Rc::downgrade(self);
        let epoch = self.epoch.get();
        let started = std::time::Instant::now();
        let timer = glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            let Some(pane) = weak.upgrade().filter(|p| p.epoch.get() == epoch) else {
                return glib::ControlFlow::Break;
            };
            let Some(stream) = pane.current() else {
                pane.resume_timer.take();
                return glib::ControlFlow::Break;
            };
            if pane.resume.borrow().is_none() || stream.error().is_some() {
                pane.resume_timer.take();
                return glib::ControlFlow::Break;
            }
            if started.elapsed() > std::time::Duration::from_secs(8) {
                pane.resume.take();
                pane.resume_timer.take();
                pane.failure("兼容视频已生成，但无法恢复播放位置。可重试或使用系统播放器。");
                return glib::ControlFlow::Break;
            }
            if !stream.is_prepared() {
                return glib::ControlFlow::Continue;
            }
            let mut seek = None;
            let mut play = None;
            {
                let mut state = pane.resume.borrow_mut();
                let resume = state.as_mut().expect("checked resume");
                if !resume.sought && resume.position > 0 && stream.is_seekable() {
                    resume.position = resume
                        .position
                        .min(stream.duration().saturating_sub(1).max(0));
                    resume.sought = true;
                    seek = Some(resume.position);
                } else if !stream.is_seeking()
                    && (!resume.sought || stream.timestamp().abs_diff(resume.position) < 200_000)
                {
                    play = Some(resume.playing);
                    state.take();
                }
            }
            if let Some(position) = seek {
                stream.seek(position);
                return glib::ControlFlow::Continue;
            }
            if let Some(playing) = play {
                pane.requested_play.set(playing);
                pane.last_position.set(stream.timestamp());
                pane.resume_timer.take();
                if playing {
                    stream.play();
                } else {
                    stream.pause();
                }
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        self.resume_timer.replace(Some(timer));
    }

    fn failure(&self, error: &str) {
        self.controls.set_sensitive(false);
        self.play.set_sensitive(false);
        self.retry.set_visible(self.original.borrow().is_some());
        self.system_open
            .set_visible(self.original.borrow().is_some());
        self.retry.set_sensitive(true);
        self.status.set_text(error);
    }
    fn compatibility(self: &Rc<Self>, manual: bool) {
        if self.pending.borrow().is_some() || (!manual && self.attempted.replace(true)) {
            return;
        }
        self.attempted.set(true);
        let source = self.original.borrow();
        let Some(source) = source.as_ref() else {
            return;
        };
        let (input, space, file, version, kind) = match source.input.try_clone() {
            Ok(input) => (
                input,
                source.space,
                source.file.clone(),
                source.version,
                if source.video {
                    OutputKind::Video
                } else {
                    OutputKind::Audio
                },
            ),
            Err(e) => {
                self.failure(&e.to_string());
                return;
            }
        };
        let hold = match crate::device_release::hold_transfer(&[&file.full]) {
            Ok(h) => h,
            Err(e) => {
                self.failure(e);
                return;
            }
        };
        let position = self
            .current()
            .map(|s| {
                if s.error().is_some() {
                    self.last_position.get()
                } else {
                    s.timestamp()
                }
            })
            .unwrap_or(self.last_position.get());
        let playing = self.requested_play.get();
        self.resume.replace(Some(Resume {
            position,
            sought: false,
            playing,
        }));
        self.review.suspend();
        if let Some(stream) = self.current() {
            stream.pause();
        }
        self.status
            .set_text("当前编码无法直接解码，正在准备兼容播放…");
        self.play.set_sensitive(false);
        self.controls.set_sensitive(false);
        self.retry.set_visible(false);
        self.system_open.set_visible(false);
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let name = file.full.clone();
            let verify = file.clone();
            let checked = gio::spawn_blocking(move || {
                super::verify_original(space, &verify)?;
                if PreviewVersion::from(&input.metadata().map_err(|e| e.to_string())?) != version {
                    return Err("媒体文件已改变，请刷新后重新选择。".to_owned());
                }
                Ok(input)
            })
            .await;
            let result = match checked {
                Ok(Ok(input)) if !cancel.is_cancelled() => {
                    media_compat::prepare(Input::Local { input, name }, kind, &cancel).await
                }
                Ok(Err(e)) => Err(e),
                Err(_) => Err("无法核对媒体文件。".into()),
                _ => Err("兼容转换已取消。".into()),
            };
            let result = match result {
                Ok(prepared) => {
                    let check = file.clone();
                    let verified =
                        gio::spawn_blocking(move || super::verify_original(space, &check)).await;
                    match verified {
                        Ok(Ok(())) => Ok(prepared),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err("无法重新核对媒体来源。".into()),
                    }
                }
                Err(e) => Err(e),
            };
            let Some(p) = weak
                .upgrade()
                .filter(|p| p.epoch.get() == epoch && !cancel.is_cancelled())
            else {
                return;
            };
            p.pending.take();
            match result {
                Ok(prepared) => {
                    let original = p.original.borrow();
                    let valid = original.as_ref().is_some_and(|o| {
                        o.version == version
                            && o.input
                                .metadata()
                                .ok()
                                .is_some_and(|m| PreviewVersion::from(&m) == version)
                    });
                    drop(original);
                    if !valid {
                        p.failure("原媒体文件在转换期间改变。请刷新来源。");
                        return;
                    }
                    let output = prepared.open().and_then(|input| {
                        let uri =
                            gio::File::for_path(format!("/proc/self/fd/{}", input.as_raw_fd()))
                                .uri();
                        Stream::for_uri(&uri).map(|stream| (stream, input))
                    });
                    match output {
                        Ok((stream, input)) => p.attach(stream, input, Some(prepared), true),
                        Err(e) => p.failure(&format!("无法加载兼容媒体。{e}")),
                    }
                }
                Err(e) => p.failure(&format!("兼容播放失败。{e}")),
            }
        });
    }
    fn open_system(self: &Rc<Self>) {
        let source = self.original.borrow();
        let Some(source) = source.as_ref() else {
            return;
        };
        let (space, file) = (source.space, source.file.clone());
        let epoch = self.epoch.get();
        let weak = Rc::downgrade(self);
        let hold = match crate::device_release::hold_transfer(&[&file.full]) {
            Ok(h) => h,
            Err(e) => {
                self.status.set_text(e);
                return;
            }
        };
        glib::spawn_future_local(async move {
            let _hold = hold;
            let uri = gio::File::for_path(&file.full).uri();
            let checked = gio::spawn_blocking(move || super::verify_original(space, &file)).await;
            let Some(p) = weak.upgrade().filter(|p| p.epoch.get() == epoch) else {
                return;
            };
            match checked {
                Ok(Ok(())) => {
                    if let Err(e) = gio::AppInfo::launch_default_for_uri_future(
                        &uri,
                        None::<&gio::AppLaunchContext>,
                    )
                    .await
                    {
                        p.status.set_text(&format!("无法用系统播放器打开。{e}"));
                    }
                }
                Ok(Err(e)) => p.status.set_text(&e),
                Err(_) => p.status.set_text("无法核对原文件。"),
            }
        });
    }
    pub(super) fn pause(&self) {
        self.requested_play.set(false);
        if let Some(resume) = self.resume.borrow_mut().as_mut() {
            resume.playing = false;
        }
        if let Some(stream) = self.current() {
            stream.pause();
        }
    }
    pub(super) fn stream(&self) -> Option<gtk::MediaStream> {
        self.controls.media_stream()
    }
    pub(super) fn clear(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
        self.resume.take();
        if let Some(timer) = self.resume_timer.take() {
            timer.remove();
        }
        self.review.clear();
        self.controls.set_media_stream(None::<&gtk::MediaStream>);
        self.video.set_media_stream(None::<&gtk::MediaStream>);
        if let Some(active) = self.active.take() {
            active.stream.clear();
        }
        self.original.take();
        self.attempted.set(false);
        self.requested_play.set(false);
        self.last_position.set(0);
        self.retry.set_visible(false);
        self.system_open.set_visible(false);
        self.controls.set_sensitive(false);
        self.play.set_sensitive(false);
        self.play.set_label("播放");
        self.status.set_text("");
        self.audio.set_visible(false);
        self.video.set_visible(true);
    }
}
impl Drop for Pane {
    fn drop(&mut self) {
        self.clear();
    }
}

fn update_status(
    stream: &Stream,
    status: &gtk::Label,
    video: &gtk::Video,
    audio: &gtk::Image,
    controls: &gtk::MediaControls,
    play: &gtk::Button,
) {
    if let Some(error) = stream.error() {
        controls.set_sensitive(false);
        play.set_sensitive(false);
        status.set_text(&format!("无法播放此媒体：{error}"));
        return;
    }
    let ready = stream.is_prepared();
    controls.set_sensitive(ready);
    // GTK's GStreamer backend can defer preparation until the first play call.
    play.set_sensitive(stream.error().is_none());
    play.set_label(if stream.is_playing() {
        "暂停"
    } else {
        "播放"
    });
    if !ready {
        status.set_text(if stream.is_playing() {
            "正在加载音视频…"
        } else {
            "点击播放以预览音视频。"
        });
        return;
    }
    video.set_visible(stream.has_video());
    audio.set_visible(!stream.has_video());
    let state = if stream.is_ended() {
        "播放结束"
    } else if stream.is_playing() {
        "正在播放"
    } else if stream.timestamp() > 0 {
        "已暂停"
    } else {
        "已就绪，点击播放"
    };
    let seconds = stream.duration().max(0) / 1_000_000;
    let duration = if seconds >= 3_600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    };
    status.set_text(&format!("{state} · {duration}"));
}

#[cfg(test)]
mod tests;

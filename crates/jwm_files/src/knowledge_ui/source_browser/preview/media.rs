//! Inline playback of a verified, pinned local media descriptor.

use crate::knowledge_ui::media_stream::Stream;
use gtk4::{self as gtk, gio, prelude::*};
use std::{cell::RefCell, fs::File, os::fd::AsRawFd, rc::Rc};

struct Active {
    stream: Stream,
    // Keep the descriptor named by the /proc URI open until the decoder closes.
    _input: File,
}

pub(super) struct Pane {
    page: gtk::Box,
    video: gtk::Video,
    audio: gtk::Image,
    controls: gtk::MediaControls,
    play: gtk::Button,
    status: gtk::Label,
    rate: gtk::ComboBoxText,
    active: Rc<RefCell<Option<Active>>>,
    review: Rc<crate::knowledge_ui::media_review::Pane>,
}

impl Pane {
    pub(super) fn new() -> Self {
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
        page.append(&video);
        page.append(&audio);
        page.append(&controls);
        let review = crate::knowledge_ui::media_review::Pane::new();
        page.append(review.widget());
        let active: Rc<RefCell<Option<Active>>> = Rc::new(RefCell::new(None));
        let weak = Rc::downgrade(&active);
        play.connect_clicked(move |_| {
            if let Some(active) = weak.upgrade()
                && let Some(active) = active.borrow().as_ref()
            {
                if active.stream.is_playing() {
                    active.stream.pause();
                } else {
                    active.stream.play();
                }
            }
        });
        let weak = Rc::downgrade(&active);
        let weak_status = status.downgrade();
        rate.connect_changed(move |choice| {
            if let Some(active) = weak.upgrade()
                && let Some(active) = active.borrow().as_ref()
                && let Some(rate) = choice.active_id().and_then(|rate| rate.parse().ok())
                && let Err(error) = active.stream.set_rate(rate)
                && let Some(status) = weak_status.upgrade()
            {
                choice.set_active_id(Some(&active.stream.rate().to_string()));
                status.set_text(&error);
            }
        });
        let weak = Rc::downgrade(&active);
        page.connect_unmap(move |_| {
            if let Some(active) = weak.upgrade()
                && let Some(active) = active.borrow().as_ref()
            {
                active.stream.pause();
            }
        });
        Self {
            page,
            video,
            audio,
            controls,
            play,
            status,
            rate,
            active,
            review,
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn show(&self, input: File, video_hint: bool) {
        self.clear();
        self.status.set_text("正在加载音视频…");
        self.video.set_visible(video_hint);
        self.audio.set_visible(!video_hint);
        let file = gio::File::for_path(format!("/proc/self/fd/{}", input.as_raw_fd()));
        let stream = match Stream::for_uri(file.uri().as_str()) {
            Ok(stream) => stream,
            Err(error) => {
                self.status.set_text(&error);
                return;
            }
        };
        stream.set_loop(false);
        let weak_status = self.status.downgrade();
        let weak_video = self.video.downgrade();
        let weak_audio = self.audio.downgrade();
        let weak_controls = self.controls.downgrade();
        let weak_play = self.play.downgrade();
        let weak_rate = self.rate.downgrade();
        stream.connect_notify_local(None, move |stream, property| {
            if property.name() == "playback-rate" {
                if let Some(rate) = weak_rate.upgrade() {
                    rate.set_active_id(Some(&stream.rate().to_string()));
                }
                return;
            }
            if !matches!(
                property.name(),
                "prepared" | "error" | "duration" | "playing" | "ended" | "has-video"
            ) {
                return;
            }
            let (Some(status), Some(video), Some(audio), Some(controls), Some(play)) = (
                weak_status.upgrade(),
                weak_video.upgrade(),
                weak_audio.upgrade(),
                weak_controls.upgrade(),
                weak_play.upgrade(),
            ) else {
                return;
            };
            if controls.media_stream().as_ref() != Some(stream.upcast_ref::<gtk::MediaStream>()) {
                return;
            }
            update_status(stream, &status, &video, &audio, &controls, &play);
        });
        let _ = stream.set_rate(
            self.rate
                .active_id()
                .and_then(|rate| rate.parse().ok())
                .unwrap_or(1.0),
        );
        self.active.replace(Some(Active {
            stream: stream.clone(),
            _input: input,
        }));
        self.review.set_stream(Some(&stream));
        self.video.set_media_stream(Some(&stream));
        self.controls.set_media_stream(Some(&stream));
        update_status(
            &stream,
            &self.status,
            &self.video,
            &self.audio,
            &self.controls,
            &self.play,
        );
    }

    pub(super) fn pause(&self) {
        if let Some(active) = self.active.borrow().as_ref() {
            active.stream.pause();
        }
    }

    pub(super) fn stream(&self) -> Option<gtk::MediaStream> {
        self.controls.media_stream()
    }

    pub(super) fn clear(&self) {
        self.review.clear();
        self.pause();
        self.controls.set_media_stream(None::<&gtk::MediaStream>);
        self.video.set_media_stream(None::<&gtk::MediaStream>);
        if let Some(active) = self.active.take() {
            active.stream.clear();
        }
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

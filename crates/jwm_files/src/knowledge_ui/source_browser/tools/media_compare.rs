//! Shared playback, time alignment and frame capture for two preview streams.

use super::Slot;
use gtk4::{self as gtk, gdk, glib, graphene, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const STEP: i64 = 40_000;
const ALIGN_TOLERANCE: i64 = 80_000;

struct Watched {
    stream: gtk::MediaStream,
    handlers: Vec<glib::SignalHandlerId>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        for id in self.handlers.drain(..) {
            self.stream.disconnect(id);
        }
    }
}

pub(in crate::knowledge_ui) struct Controls {
    row: gtk::Box,
    sources: [Box<dyn Fn() -> Option<gtk::MediaStream>>; 2],
    streams: RefCell<[Option<Watched>; 2]>,
    play: gtk::Button,
    restart: gtk::Button,
    previous: gtk::Button,
    next: gtk::Button,
    lock: gtk::CheckButton,
    scale: gtk::Scale,
    capture: gtk::Button,
    status: gtk::Label,
    rate: gtk::ComboBoxText,
    open: Cell<bool>,
    visible: Cell<bool>,
    updating: Cell<bool>,
    mirrored: [Cell<Option<(i64, Instant)>>; 2],
    seeking_from: [Cell<Option<i64>>; 2],
    last_position: [Cell<i64>; 2],
    pending_seek: RefCell<Option<glib::SourceId>>,
}

impl Controls {
    pub(super) fn new(left: &Rc<Slot>, right: &Rc<Slot>) -> Rc<Self> {
        let sources = [left, right].map(|slot| {
            let weak = Rc::downgrade(slot);
            Box::new(move || weak.upgrade().and_then(|slot| slot.preview.media_stream()))
                as Box<dyn Fn() -> Option<gtk::MediaStream>>
        });
        let controls = Self::from_sources(sources);
        for slot in [left, right] {
            let weak = Rc::downgrade(&controls);
            slot.changed.replace(Some(Box::new(move || {
                if let Some(controls) = weak.upgrade() {
                    controls.refresh_streams();
                }
            })));
        }
        controls
    }

    pub(in crate::knowledge_ui) fn from_sources(
        sources: [Box<dyn Fn() -> Option<gtk::MediaStream>>; 2],
    ) -> Rc<Self> {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
        row.set_widget_name("jwm-knowledge-compare-media-controls");
        row.set_margin_start(8);
        row.set_margin_end(8);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let play = button("同步播放", "jwm-knowledge-compare-sync-play");
        let restart = button("从头同步播放", "jwm-knowledge-compare-restart");
        let previous = button("−40 毫秒", "jwm-knowledge-compare-step-back");
        let next = button("+40 毫秒", "jwm-knowledge-compare-step-forward");
        let lock = gtk::CheckButton::with_label("双端时间锁定");
        lock.set_widget_name("jwm-knowledge-compare-time-lock");
        lock.set_active(true);
        let capture = button("保存对比截图…", "jwm-knowledge-compare-capture");
        for control in [&play, &restart, &previous, &next, &capture] {
            actions.append(control);
        }
        actions.append(&lock);
        let rate = crate::knowledge_ui::media_stream::rate_selector("jwm-knowledge-compare-rate");
        actions.append(&rate);
        row.append(&actions);
        let timeline = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.05);
        scale.set_widget_name("jwm-knowledge-compare-timeline");
        scale.set_draw_value(false);
        scale.set_hexpand(true);
        crate::browser_chrome::accessible_text(&scale, "同步时间轴（秒）", None);
        let status = gtk::Label::new(None);
        status.add_css_class("dim-label");
        timeline.append(&scale);
        timeline.append(&status);
        row.append(&timeline);
        let controls = Rc::new(Self {
            row,
            sources,
            streams: RefCell::default(),
            play,
            restart,
            previous,
            next,
            lock,
            scale,
            capture,
            status,
            rate,
            open: Cell::new(true),
            visible: Cell::new(true),
            updating: Cell::default(),
            mirrored: [Cell::new(None), Cell::new(None)],
            seeking_from: [Cell::new(None), Cell::new(None)],
            last_position: [Cell::new(0), Cell::new(0)],
            pending_seek: RefCell::default(),
        });
        controls.bind();
        controls.refresh_streams();
        controls
    }

    pub(in crate::knowledge_ui) fn widget(&self) -> &gtk::Box {
        &self.row
    }

    pub(in crate::knowledge_ui) fn close(&self) {
        self.open.set(false);
        self.cancel_seek();
        self.streams.take();
    }

    pub(in crate::knowledge_ui) fn set_visible(&self, visible: bool) {
        self.visible.set(visible);
        if !visible {
            self.cancel_seek();
            if let Some([left, right]) = self.pair() {
                left.pause();
                right.pause();
            }
        }
        self.update();
    }

    fn pair(&self) -> Option<[gtk::MediaStream; 2]> {
        let streams = self.streams.borrow();
        Some([
            streams[0].as_ref()?.stream.clone(),
            streams[1].as_ref()?.stream.clone(),
        ])
    }

    pub(in crate::knowledge_ui) fn refresh_streams(self: &Rc<Self>) {
        if !self.open.get() {
            return;
        }
        for (side, source) in self.sources.iter().enumerate() {
            let next = source();
            if self.streams.borrow()[side]
                .as_ref()
                .map(|item| &item.stream)
                == next.as_ref()
            {
                continue;
            }
            self.cancel_seek();
            self.streams.borrow_mut()[side].take();
            self.mirrored[side].set(None);
            self.seeking_from[side].set(None);
            if let Some(stream) = next {
                if let Some(rate) = self.rate.active_id().and_then(|rate| rate.parse().ok())
                    && let Err(error) = crate::knowledge_ui::media_stream::set_rate(&stream, rate)
                {
                    self.status.set_text(&error);
                }
                self.last_position[side].set(stream.timestamp());
                let weak = Rc::downgrade(self);
                let handler = stream.connect_notify_local(None, move |stream, property| {
                    let Some(controls) = weak.upgrade() else {
                        return;
                    };
                    if !controls.open.get() {
                        return;
                    }
                    match property.name() {
                        "seeking" if stream.is_seeking() => {
                            controls.seeking_from[side].set(Some(stream.timestamp()));
                        }
                        "seeking" | "timestamp" => controls.observe_position(side, stream),
                        "prepared" | "duration" | "seekable" | "playing" | "error"
                        | "has-video" => controls.update(),
                        _ => {}
                    }
                });
                self.streams.borrow_mut()[side] = Some(Watched {
                    stream,
                    handlers: vec![handler],
                });
            }
        }
        self.update();
        if self.visible.get()
            && self.lock.is_active()
            && let Some([left, right]) = self.pair()
            && left.is_playing()
            && right.is_playing()
            && !left.is_seeking()
            && !right.is_seeking()
            && left.timestamp().abs_diff(right.timestamp()) > 200_000
        {
            self.seek_one(1, &right, left.timestamp().min(right.duration()));
        }
    }

    fn update(&self) {
        let streams = self
            .pair()
            .filter(|_| self.visible.get() && self.open.get());
        self.row.set_visible(streams.is_some());
        let Some([left, right]) = streams else { return };
        let duration = left.duration().min(right.duration());
        let seekable = duration > 0 && left.is_seekable() && right.is_seekable();
        self.play
            .set_sensitive(left.error().is_none() && right.error().is_none());
        self.play
            .set_label(if left.is_playing() && right.is_playing() {
                "同步暂停"
            } else {
                "同步播放"
            });
        for button in [&self.previous, &self.next, &self.restart] {
            button.set_sensitive(seekable);
        }
        self.scale.set_sensitive(seekable);
        self.capture.set_sensitive(
            left.has_video() && right.has_video() && left.is_prepared() && right.is_prepared(),
        );
        let actual = left.timestamp().max(0).min(duration.max(0));
        self.status.set_text(&format!(
            "左 {} · 右 {}",
            clock(left.timestamp()),
            clock(right.timestamp())
        ));
        if seekable
            && self.pending_seek.borrow().is_none()
            && !left.is_seeking()
            && !right.is_seeking()
        {
            self.updating.set(true);
            self.scale.set_range(0.0, seconds(duration));
            self.scale.set_value(seconds(actual));
            self.updating.set(false);
        }
    }

    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.rate.connect_changed(move |choice| {
            let Some(controls) = weak.upgrade() else {
                return;
            };
            let Some(pair) = controls.pair() else { return };
            let Some(rate) = choice.active_id().and_then(|rate| rate.parse().ok()) else {
                return;
            };
            for stream in pair {
                if let Err(error) = crate::knowledge_ui::media_stream::set_rate(&stream, rate) {
                    controls.status.set_text(&error);
                    break;
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.play.connect_clicked(move |_| {
            let Some(controls) = weak.upgrade() else {
                return;
            };
            let Some([left, right]) = controls.pair() else {
                return;
            };
            if left.is_playing() && right.is_playing() {
                left.pause();
                right.pause();
            } else {
                if controls.lock.is_active() {
                    controls.seek_one(1, &right, left.timestamp());
                }
                left.play();
                right.play();
            }
        });
        let weak = Rc::downgrade(self);
        self.restart.connect_clicked(move |_| {
            let Some(controls) = weak.upgrade() else {
                return;
            };
            if let Some([left, right]) = controls.pair() {
                controls.seek_pair(0);
                left.play();
                right.play();
            }
        });
        for (button, offset) in [(&self.previous, -STEP), (&self.next, STEP)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                let Some(controls) = weak.upgrade() else {
                    return;
                };
                if let Some([left, right]) = controls.pair() {
                    left.pause();
                    right.pause();
                    controls.seek_pair(left.timestamp().saturating_add(offset));
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.scale.connect_value_changed(move |scale| {
            let Some(controls) = weak.upgrade().filter(|controls| !controls.updating.get()) else {
                return;
            };
            controls.cancel_seek();
            let timestamp = (scale.value() * 1_000_000.0).round() as i64;
            let weak = Rc::downgrade(&controls);
            let timer = glib::timeout_add_local_once(Duration::from_millis(90), move || {
                if let Some(controls) = weak.upgrade() {
                    controls.pending_seek.take();
                    controls.seek_pair(timestamp);
                }
            });
            controls.pending_seek.replace(Some(timer));
        });
        let weak = Rc::downgrade(self);
        self.capture.connect_clicked(move |_| {
            if let Some(controls) = weak.upgrade() {
                controls.capture();
            }
        });
    }

    fn cancel_seek(&self) {
        if let Some(source) = self.pending_seek.take() {
            source.remove();
        }
    }

    fn seek_pair(&self, timestamp: i64) {
        self.cancel_seek();
        if let Some([left, right]) = self.pair() {
            self.seek_one(0, &left, timestamp);
            self.seek_one(1, &right, timestamp);
        }
    }

    fn seek_one(&self, side: usize, stream: &gtk::MediaStream, timestamp: i64) {
        if !stream.is_seekable() || stream.duration() <= 0 {
            return;
        }
        let target = timestamp.clamp(0, stream.duration());
        if stream.timestamp() == target {
            return;
        }
        self.mirrored[side].set(Some((target, Instant::now())));
        stream.seek(target);
    }

    fn observe_position(&self, side: usize, stream: &gtk::MediaStream) {
        let timestamp = stream.timestamp();
        let previous = self.last_position[side].replace(timestamp);
        // GStreamer can deliver seek completion before its timestamp changes.
        // Wait for the post-seek position rather than aligning to the old time.
        if stream.is_seeking() {
            return;
        }
        if let Some((target, issued)) = self.mirrored[side].get() {
            if timestamp.abs_diff(target) <= ALIGN_TOLERANCE as u64
                || issued.elapsed() > Duration::from_secs(1)
            {
                self.mirrored[side].set(None);
                self.seeking_from[side].set(None);
            }
            self.update();
            return;
        }
        let changed_after_seek = self.seeking_from[side]
            .get()
            .is_some_and(|before| before != timestamp);
        let jump_while_paused =
            !stream.is_playing() && previous.abs_diff(timestamp) > ALIGN_TOLERANCE as u64;
        if changed_after_seek || jump_while_paused {
            self.seeking_from[side].set(None);
        }
        if (changed_after_seek || jump_while_paused)
            && self.lock.is_active()
            && self.visible.get()
            && let Some(pair) = self.pair()
        {
            let other = 1 - side;
            let stream = &pair[other];
            let target = timestamp.clamp(0, stream.duration().max(0));
            if !stream.is_seeking() && stream.timestamp().abs_diff(target) > ALIGN_TOLERANCE as u64
            {
                self.seek_one(other, stream, target);
            }
        }
        self.update();
    }

    pub(in crate::knowledge_ui) fn frame_texture(
        renderer: &gtk::gsk::Renderer,
        left: &gdk::Paintable,
        right: &gdk::Paintable,
    ) -> Option<gdk::Texture> {
        let size = |image: &gdk::Paintable| {
            let (w, h) = (
                f64::from(image.intrinsic_width()),
                f64::from(image.intrinsic_height()),
            );
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            let ratio = (960.0 / w).min(720.0 / h).min(1.0);
            Some(((w * ratio).round().max(1.0), (h * ratio).round().max(1.0)))
        };
        let (lw, lh) = size(left)?;
        let (rw, rh) = size(right)?;
        let gap = 8.0;
        let bounds = graphene::Rect::new(0.0, 0.0, (lw + rw + gap) as f32, lh.max(rh) as f32);
        let snapshot = gtk::Snapshot::new();
        snapshot.append_color(&gdk::RGBA::BLACK, &bounds);
        left.snapshot(&snapshot, lw, lh);
        snapshot.translate(&graphene::Point::new((lw + gap) as f32, 0.0));
        right.snapshot(&snapshot, rw, rh);
        Some(renderer.render_texture(&snapshot.to_node()?, Some(&bounds)))
    }

    fn capture(&self) {
        let Some([left, right]) = self.pair() else {
            return;
        };
        let Some(parent) = self.row.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let Some(renderer) = parent.renderer() else {
            return;
        };
        let Some(texture) =
            Self::frame_texture(&renderer, &left.current_image(), &right.current_image())
        else {
            self.status.set_text("等待两边解码出可用的视频帧。");
            return;
        };
        let dialog = gtk::FileChooserNative::builder()
            .title("保存左右视频对比截图")
            .action(gtk::FileChooserAction::Save)
            .transient_for(&parent)
            .modal(true)
            .accept_label("保存")
            .cancel_label("取消")
            .build();
        dialog.set_current_name(&format!(
            "compare-{:.2}s-{:.2}s.png",
            seconds(left.timestamp()),
            seconds(right.timestamp())
        ));
        let status = self.status.downgrade();
        dialog.connect_response(move |dialog, response| {
            let path = dialog.file().and_then(|file| file.path());
            dialog.destroy();
            if response != gtk::ResponseType::Accept {
                return;
            }
            let result = path
                .ok_or("请选择本地 PNG 路径。".to_owned())
                .and_then(|path| texture.save_to_png(path).map_err(|error| error.to_string()));
            if let Some(status) = status.upgrade() {
                match result {
                    Ok(()) => status.set_text("已保存左右视频对比截图。"),
                    Err(error) => status.set_text(&format!("无法保存截图。{error}")),
                }
            }
        });
        dialog.show();
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.close();
    }
}

fn button(label: &str, name: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_widget_name(name);
    button
}

fn seconds(timestamp: i64) -> f64 {
    timestamp.max(0) as f64 / 1_000_000.0
}
fn clock(timestamp: i64) -> String {
    let seconds = seconds(timestamp);
    format!("{:02}:{:05.2}", (seconds / 60.0) as i64, seconds % 60.0)
}

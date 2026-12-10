//! Review controls for the actual decoded media stream; no guessed frame rate.
use super::media_stream::Stream;
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
pub(super) struct Pane {
    page: gtk::Box,
    steps: Vec<(gtk::Button, i64)>,
    whole: gtk::ToggleButton,
    a: gtk::Button,
    b: gtk::Button,
    ab: gtk::ToggleButton,
    copy: gtk::Button,
    status: gtk::Label,
    stream: RefCell<Option<Stream>>,
    start: Cell<Option<i64>>,
    end: Cell<Option<i64>>,
    timer: RefCell<Option<glib::SourceId>>,
    last_seek: Cell<Option<std::time::Instant>>,
}
impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-media-review");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let whole = gtk::ToggleButton::with_label("整段循环");
        whole.set_widget_name("jwm-media-review-loop");
        let a = gtk::Button::with_label("设 A");
        a.set_widget_name("jwm-media-review-a");
        a.set_tooltip_text(Some("将当前位置设为循环起点"));
        let b = gtk::Button::with_label("设 B");
        b.set_widget_name("jwm-media-review-b");
        b.set_tooltip_text(Some("将当前位置设为循环终点"));
        let ab = gtk::ToggleButton::with_label("A–B 循环");
        ab.set_widget_name("jwm-media-review-ab");
        let copy = gtk::Button::with_label("复制当前帧 PNG");
        copy.set_widget_name("jwm-media-review-copy");
        for button in [
            whole.clone().upcast::<gtk::Widget>(),
            a.clone().upcast(),
            b.clone().upcast(),
            ab.clone().upcast(),
            copy.clone().upcast(),
        ] {
            actions.append(&button);
        }
        page.append(&actions);
        let frame_actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let caption = gtk::Label::new(Some("按帧间隔跳转"));
        frame_actions.append(&caption);
        let mut steps = Vec::new();
        for delta in [-5i64, -1, 1, 5] {
            let button = gtk::Button::with_label(&format!("{delta:+}"));
            button.set_widget_name(&format!("jwm-media-review-step-{delta}"));
            button.set_tooltip_text(Some("按解码帧率的标称间隔暂停跳转；可变帧率不保证逐帧。"));
            frame_actions.append(&button);
            steps.push((button, delta));
        }
        page.append(&frame_actions);
        let status = gtk::Label::new(None);
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_widget_name("jwm-media-review-status");
        page.append(&status);
        let pane = Rc::new(Self {
            page,
            steps,
            whole,
            a,
            b,
            ab,
            copy,
            status,
            stream: RefCell::default(),
            start: Cell::new(None),
            end: Cell::new(None),
            timer: RefCell::default(),
            last_seek: Cell::new(None),
        });
        for (button, delta) in &pane.steps {
            let weak = Rc::downgrade(&pane);
            let delta = *delta;
            button.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.step(delta);
                }
            });
        }
        for (button, is_a) in [(&pane.a, true), (&pane.b, false)] {
            let weak = Rc::downgrade(&pane);
            button.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.mark(is_a);
                }
            });
        }
        let weak = Rc::downgrade(&pane);
        pane.whole.connect_toggled(move |button| {
            if let Some(p) = weak.upgrade() {
                if button.is_active() {
                    p.ab.set_active(false);
                }
                if let Some(stream) = p.stream.borrow().as_ref() {
                    stream.set_loop(button.is_active());
                }
                p.last_seek.set(None);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.ab.connect_toggled(move |button| {
            if let Some(p) = weak.upgrade() {
                if button.is_active() {
                    if p.range().is_none() {
                        button.set_active(false);
                        p.status.set_text("先设 A，再在更后的位置设 B。");
                    } else {
                        p.whole.set_active(false);
                    }
                }
                p.last_seek.set(None);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.copy.connect_clicked(move |button| {
            if let Some(p) = weak.upgrade() {
                let texture = p
                    .stream
                    .borrow()
                    .as_ref()
                    .and_then(|s| s.current_image().downcast::<gdk::Texture>().ok());
                if let Some(texture) = texture {
                    let png = gdk::pixbuf_get_from_texture(&texture)
                        .and_then(|pixbuf| pixbuf.save_to_bufferv("png", &[]).ok());
                    if let Some(png) = png {
                        let providers = [
                            gdk::ContentProvider::for_bytes(
                                "image/png",
                                &glib::Bytes::from_owned(png),
                            ),
                            gdk::ContentProvider::for_value(&texture.to_value()),
                        ];
                        if button
                            .clipboard()
                            .set_content(Some(&gdk::ContentProvider::new_union(&providers)))
                            .is_ok()
                        {
                            p.status.set_text("已复制当前解码帧 PNG（原始像素尺寸）。");
                        } else {
                            p.status.set_text("无法复制当前帧。");
                        }
                    } else {
                        p.status.set_text("无法编码当前帧 PNG。");
                    }
                } else {
                    p.status.set_text("尚无已解码的视频帧。")
                }
            }
        });
        pane.clear();
        pane
    }
    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn set_stream(self: &Rc<Self>, stream: Option<&Stream>) {
        self.clear();
        let Some(stream) = stream else { return };
        self.stream.replace(Some(stream.clone()));
        self.page.set_sensitive(true);
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(40), move || {
            let Some(p) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            p.tick();
            glib::ControlFlow::Continue
        });
        self.timer.replace(Some(timer));
        self.tick();
    }
    pub(super) fn clear(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        if let Some(stream) = self.stream.take() {
            stream.set_loop(false);
        }
        self.start.set(None);
        self.end.set(None);
        self.last_seek.set(None);
        self.whole.set_active(false);
        self.ab.set_active(false);
        self.page.set_sensitive(false);
        self.status.set_text("");
    }
    fn step(&self, delta: i64) {
        let active = self.stream.borrow();
        let Some(stream) = active
            .as_ref()
            .filter(|s| s.is_prepared() && s.is_seekable() && s.has_video() && !s.is_seeking())
        else {
            return;
        };
        let Some((pts, interval)) = stream.displayed_frame_timing() else {
            return;
        };
        self.ab.set_active(false);
        self.whole.set_active(false);
        stream.pause();
        let target = pts
            .saturating_add(interval.saturating_mul(delta))
            .clamp(0, stream.duration().saturating_sub(1).max(0));
        stream.seek(target);
        self.status.set_text(&format!(
            "按标称帧间隔 {:.3}ms 跳转 {delta:+}；可变帧率不保证逐帧。",
            interval as f64 / 1000.0
        ));
    }
    fn range(&self) -> Option<(i64, i64)> {
        let (a, b) = (self.start.get()?, self.end.get()?);
        (b > a + 1000).then_some((a, b))
    }
    fn mark(&self, a: bool) {
        let streams = self.stream.borrow();
        let Some(stream) = streams
            .as_ref()
            .filter(|s| s.is_prepared() && s.is_seekable())
        else {
            return;
        };
        let position = stream.timestamp().max(0);
        if a {
            self.start.set(Some(position));
            if self.end.get().is_some_and(|b| b <= position) {
                self.end.set(None);
                self.ab.set_active(false);
            }
        } else if self.start.get().is_some_and(|a| position > a + 1000) {
            self.end.set(Some(position));
        } else {
            self.status.set_text("B 必须位于 A 之后。");
            return;
        }
        self.status.set_text(&format!(
            "A: {} · B: {}",
            label(self.start.get()),
            label(self.end.get())
        ));
    }
    fn tick(&self) {
        let streams = self.stream.borrow();
        let Some(stream) = streams.as_ref() else {
            return;
        };
        let seekable = stream.is_prepared() && stream.is_seekable() && stream.error().is_none();
        for widget in [
            self.whole.clone().upcast::<gtk::Widget>(),
            self.a.clone().upcast(),
            self.b.clone().upcast(),
            self.ab.clone().upcast(),
        ] {
            widget.set_sensitive(seekable);
        }
        self.copy
            .set_sensitive(stream.current_image().is::<gdk::Texture>());
        for (button, _) in &self.steps {
            button.set_sensitive(
                seekable
                    && stream.has_video()
                    && !stream.is_seeking()
                    && stream.displayed_frame_timing().is_some(),
            );
        }
        if !seekable
            || self
                .last_seek
                .get()
                .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
        {
            return;
        }
        let target = if self.ab.is_active() {
            self.range().and_then(|(a, b)| {
                ((stream.is_playing() && stream.timestamp() >= b) || stream.is_ended()).then_some(a)
            })
        } else if self.whole.is_active() && stream.is_ended() {
            Some(0)
        } else {
            None
        };
        if let Some(target) = target {
            self.last_seek.set(Some(std::time::Instant::now()));
            stream.seek(target);
            stream.play();
        }
    }
}
impl Drop for Pane {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.get_mut().take() {
            stream.set_loop(false);
        }
        if let Some(timer) = self.timer.get_mut().take() {
            timer.remove();
        }
    }
}
fn label(time: Option<i64>) -> String {
    time.map(|t| format!("{:.3}s", t as f64 / 1_000_000.0))
        .unwrap_or_else(|| "未设置".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn until(check: impl Fn() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            if check() {
                return;
            }
            assert!(
                std::time::Instant::now() < end,
                "media review state did not settle"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    #[test]
    #[ignore = "requires native GTK display, GStreamer and FFmpeg"]
    fn native_review_ab_whole_loop_frame_png_and_cleanup() {
        gtk::init().unwrap();
        let directory =
            std::env::temp_dir().join(format!("jwm-media-review-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("review.mp4");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=96x64:r=25",
                "-t",
                "3",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&file)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stream = Stream::for_uri(gtk::gio::File::for_path(&file).uri().as_str()).unwrap();
        let pane = Pane::new();
        let window = gtk::Window::builder()
            .default_width(680)
            .default_height(380)
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let video = gtk::Video::builder()
            .media_stream(&stream)
            .autoplay(false)
            .vexpand(true)
            .build();
        body.append(&video);
        body.append(pane.widget());
        window.set_child(Some(&body));
        window.present();
        pane.set_stream(Some(&stream));
        until(|| stream.is_prepared() && pane.copy.is_sensitive());
        assert!(stream.is_seekable());
        stream.pause();
        stream.seek(400_000);
        until(|| {
            !stream.is_seeking()
                && stream
                    .displayed_frame_timing()
                    .is_some_and(|(pts, interval)| {
                        pts.abs_diff(400_000) < 1000 && interval == 40_000
                    })
        });
        for delta in [1i64, 5, -1, -5] {
            let before = stream.displayed_frame_timing().unwrap().0;
            pane.steps
                .iter()
                .find(|(_, count)| *count == delta)
                .unwrap()
                .0
                .emit_clicked();
            let expected = before + delta * 40_000;
            until(|| {
                !stream.is_seeking()
                    && stream
                        .displayed_frame_timing()
                        .is_some_and(|(pts, _)| pts.abs_diff(expected) < 1000)
            });
            assert!(!stream.is_playing());
            assert!(pane.status.text().contains("标称帧间隔"));
        }

        stream.seek(300_000);
        until(|| !stream.is_seeking() && stream.timestamp().abs_diff(300_000) < 70_000);
        pane.a.emit_clicked();
        stream.seek(1_000_000);
        until(|| !stream.is_seeking() && stream.timestamp().abs_diff(1_000_000) < 70_000);
        pane.b.emit_clicked();
        assert!(pane.range().is_some());
        pane.ab.set_active(true);
        stream.play();
        until(|| pane.last_seek.get().is_some() && stream.timestamp() < 800_000);
        assert!(pane.ab.is_active());
        stream.pause();
        pane.copy.emit_clicked();
        assert!(pane.status.text().contains("PNG"));
        let texture = glib::MainContext::default()
            .block_on(pane.copy.clipboard().read_texture_future())
            .unwrap()
            .unwrap();
        assert_eq!((texture.width(), texture.height()), (96, 64));
        assert!(
            pane.copy
                .clipboard()
                .formats()
                .contain_mime_type("image/png")
        );
        let (png, mime) = glib::MainContext::default()
            .block_on(
                pane.copy
                    .clipboard()
                    .read_future(&["image/png"], glib::Priority::DEFAULT),
            )
            .unwrap();
        assert_eq!(mime.as_str(), "image/png");
        let header = glib::MainContext::default()
            .block_on(png.read_bytes_future(24, glib::Priority::DEFAULT))
            .unwrap();
        assert_eq!(&header[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&header[16..24], &[0, 0, 0, 96, 0, 0, 0, 64]);
        pane.whole.set_active(true);
        assert!(!pane.ab.is_active());
        assert!(stream.is_loop());
        stream.seek(2_700_000);
        until(|| !stream.is_seeking() && stream.timestamp() > 2_500_000);
        stream.play();
        until(|| stream.timestamp() < 500_000 && stream.is_playing());
        pane.clear();
        assert!(!stream.is_loop());
        assert!(pane.timer.borrow().is_none());
        assert!(pane.start.get().is_none());
        assert!(!pane.page.is_sensitive());
        stream.pause();
        stream.clear();
        window.close();
        let _ = std::fs::remove_dir_all(directory);
    }
}

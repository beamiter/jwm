//! Review controls for the actual decoded media stream; no guessed frame rate.
use super::media_stream::Stream;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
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
    save: gtk::Button,
    save_cancel: RefCell<Option<gio::Cancellable>>,
    status: gtk::Label,
    stream: RefCell<Option<Stream>>,
    start: Cell<Option<i64>>,
    end: Cell<Option<i64>>,
    timer: RefCell<Option<glib::SourceId>>,
    last_seek: Cell<Option<std::time::Instant>>,
    changing_whole: Cell<bool>,
}
impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-media-review");
        let actions = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(4)
            .row_spacing(4)
            .min_children_per_line(1)
            .max_children_per_line(6)
            .build();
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
        let save = gtk::Button::with_label("保存当前帧 PNG…");
        save.set_widget_name("jwm-media-review-save");
        for button in [
            whole.clone().upcast::<gtk::Widget>(),
            a.clone().upcast(),
            b.clone().upcast(),
            ab.clone().upcast(),
            copy.clone().upcast(),
            save.clone().upcast(),
        ] {
            actions.insert(&button, -1);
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
            save,
            save_cancel: RefCell::default(),
            status,
            stream: RefCell::default(),
            start: Cell::new(None),
            end: Cell::new(None),
            timer: RefCell::default(),
            last_seek: Cell::new(None),
            changing_whole: Cell::new(false),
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
                if !p.changing_whole.get() {
                    let mut window = p
                        .page
                        .root()
                        .and_then(|root| root.downcast::<gtk::Window>().ok());
                    while let Some(parent) = window {
                        if let Some(app) = parent.application() {
                            crate::view_preferences::remember_media_loop(&app, button.is_active());
                            break;
                        }
                        window = parent.transient_for();
                    }
                }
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
                        p.set_whole(false);
                    }
                }
                p.last_seek.set(None);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.copy.connect_clicked(move |button| {
            let Some(p) = weak.upgrade() else { return };
            match p.capture() {
                Ok((texture, png)) => {
                    let providers = [
                        gdk::ContentProvider::for_bytes("image/png", &glib::Bytes::from_owned(png)),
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
                }
                Err(error) => p.status.set_text(&error),
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.save.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.save_frame();
            }
        });
        pane.clear();
        pane
    }
    fn capture(&self) -> Result<(gdk::Texture, Vec<u8>), String> {
        let texture = self
            .stream
            .borrow()
            .as_ref()
            .and_then(|stream| stream.current_image().downcast::<gdk::Texture>().ok())
            .ok_or("尚无已解码的视频帧。")?;
        let png = gdk::pixbuf_get_from_texture(&texture)
            .ok_or("无法读取当前帧。")?
            .save_to_bufferv("png", &[])
            .map_err(|e| e.to_string())?;
        Ok((texture, png))
    }
    fn save_frame(self: &Rc<Self>) {
        let (_, png) = match self.capture() {
            Ok(frame) => frame,
            Err(error) => {
                self.status.set_text(&error);
                return;
            }
        };
        let Some(parent) = self
            .page
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok())
        else {
            return;
        };
        if let Some(cancel) = self.save_cancel.take() {
            cancel.cancel();
        }
        let cancel = gio::Cancellable::new();
        self.save_cancel.replace(Some(cancel.clone()));
        let dialog = gtk::FileChooserNative::builder()
            .title("保存当前帧 PNG（新文件）")
            .action(gtk::FileChooserAction::Save)
            .transient_for(&parent)
            .modal(true)
            .accept_label("保存")
            .cancel_label("取消")
            .build();
        dialog.set_current_name("video-frame.png");
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("PNG 图片"));
        filter.add_mime_type("image/png");
        filter.add_pattern("*.png");
        dialog.add_filter(&filter);
        let parent = parent.downgrade();
        let weak = Rc::downgrade(self);
        jwm_content_ui::forms::present_file_chooser(&dialog, move |file| {
            let (Some(path), Some(window)) = (file.and_then(|file| file.path()), parent.upgrade())
            else {
                cancel.cancel();
                return;
            };
            if cancel.is_cancelled() {
                return;
            }
            let close_cancel = cancel.clone();
            let handler = window.connect_unmap(move |_| close_cancel.cancel());
            glib::spawn_future_local(async move {
                let worker_cancel = cancel.clone();
                let result =
                    gio::spawn_blocking(move || save_png_new(&path, &png, &worker_cancel)).await;
                if let Some(parent) = parent.upgrade() {
                    parent.disconnect(handler);
                }
                if let Some(pane) = weak.upgrade().filter(|_| {
                    !cancel.is_cancelled()
                        && parent.upgrade().is_some_and(|window| window.is_visible())
                }) {
                    pane.status.set_text(&match result {
                        Ok(Ok(())) => "已保存当前帧 PNG。".to_owned(),
                        Ok(Err(error)) => format!("保存失败（不会覆盖已有文件）：{error}"),
                        Err(_) => "保存任务未完成。".to_owned(),
                    });
                }
            });
        });
    }
    fn set_whole(&self, active: bool) {
        let previous = self.changing_whole.replace(true);
        self.whole.set_active(active);
        self.changing_whole.set(previous);
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn set_stream(self: &Rc<Self>, stream: Option<&Stream>) {
        self.clear();
        let Some(stream) = stream else { return };
        self.stream.replace(Some(stream.clone()));
        let looping = crate::view_preferences::media_loop();
        self.set_whole(looping);
        stream.set_loop(looping);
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
    /// Pause review polling during a compatible-decoder swap, retaining marks.
    pub(super) fn suspend(&self) {
        if let Some(cancel) = self.save_cancel.take() {
            cancel.cancel();
        }
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        if let Some(stream) = self.stream.take() {
            stream.set_loop(false);
        }
        self.last_seek.set(None);
        self.page.set_sensitive(false);
    }
    /// Same source, new decoder: keep review marks while replacing actual stream.
    pub(super) fn replace_stream(self: &Rc<Self>, stream: &Stream) {
        let state = (
            self.start.get(),
            self.end.get(),
            self.whole.is_active(),
            self.ab.is_active(),
        );
        self.set_stream(Some(stream));
        self.start.set(state.0);
        self.end.set(state.1);
        self.set_whole(state.2);
        self.ab.set_active(state.3);
    }
    pub(super) fn clear(&self) {
        if let Some(cancel) = self.save_cancel.take() {
            cancel.cancel();
        }
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        if let Some(stream) = self.stream.take() {
            stream.set_loop(false);
        }
        self.start.set(None);
        self.end.set(None);
        self.last_seek.set(None);
        self.set_whole(false);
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
        self.set_whole(false);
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
        let has_frame = stream.current_image().is::<gdk::Texture>();
        self.copy.set_sensitive(has_frame);
        self.save.set_sensitive(has_frame);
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
        if let Some(cancel) = self.save_cancel.get_mut().take() {
            cancel.cancel();
        }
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

fn save_png_new(
    path: &std::path::Path,
    bytes: &[u8],
    cancel: &gio::Cancellable,
) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let check = || {
        if cancel.is_cancelled() {
            Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "已取消保存",
            ))
        } else {
            Ok(())
        }
    };
    check()?;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("请选择本地目录"))?;
    let temporary = parent.join(format!(
        ".jwm-frame-{}.tmp",
        jwm_knowledge::markdown::new_id().map_err(std::io::Error::other)?
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        check()?;
        std::fs::hard_link(&temporary, path)
    })();
    let _ = std::fs::remove_file(temporary);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_save_is_atomic_private_create_new_and_cancellable() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!(
            "jwm-frame-test-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("frame.png");
        let cancel = gio::Cancellable::new();
        save_png_new(&file, b"PNG fixture", &cancel).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_png_new(&file, b"replace", &cancel).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"PNG fixture");
        let link = root.join("link.png");
        symlink(&file, &link).unwrap();
        assert!(save_png_new(&link, b"replace", &cancel).is_err());
        cancel.cancel();
        assert!(save_png_new(&root.join("cancelled.png"), b"data", &cancel).is_err());
        assert!(!root.join("cancelled.png").exists());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }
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
        let saved = directory.join("saved-frame.png");
        let (_, png) = pane.capture().unwrap();
        save_png_new(&saved, &png, &gio::Cancellable::new()).unwrap();
        let saved_texture = gdk::Texture::from_file(&gio::File::for_path(&saved)).unwrap();
        assert_eq!((saved_texture.width(), saved_texture.height()), (96, 64));
        let chosen = directory.join("video frame.png");
        for response in [gtk::ResponseType::Cancel, gtk::ResponseType::Accept] {
            pane.save.emit_clicked();
            let chooser =
                crate::knowledge_ui::tests::save_dialog(&window, "video-frame.png", &chosen);
            chooser.response(response);
            until(|| !chooser.is_visible());
            if response == gtk::ResponseType::Cancel {
                assert!(!chosen.exists());
            }
        }
        until(|| chosen.exists());
        let frame = gdk::Texture::from_file(&gio::File::for_path(&chosen)).unwrap();
        assert_eq!((frame.width(), frame.height()), (96, 64));
        let marks = pane.range();
        pane.suspend();
        assert!(!stream.is_loop());
        assert_eq!(pane.range(), marks);
        pane.replace_stream(&stream);
        assert!(stream.is_loop());
        assert_eq!(pane.range(), marks);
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

#[cfg(test)]
mod loop_tests;

//! Bounded, in-memory preview of a regular file in a remote tab.

use crate::{
    preview_ui::image_format, remote_docker, remote_download_ui::DownloadSource,
    remote_location::RemoteLocation, remote_ssh,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, IMAGE_PREVIEW_BYTE_LIMIT, PreviewError, PreviewFormat, PreviewSize,
    SizedImagePreview, TEXT_PREVIEW_LIMIT, TextPreview, decode_preview_image, decode_preview_text,
};
use std::path::Path;

pub(super) struct Preview {
    window: glib::WeakRef<gtk::Window>,
    cancel: gio::Cancellable,
}

impl Preview {
    pub(super) fn open(
        parent: &gtk::ApplicationWindow,
        source: DownloadSource,
        download: impl Fn() + 'static,
    ) -> Self {
        let (location, name, size) = source;
        let format = image_format(Path::new(&name));
        let uri = location.uri();
        let name = jwm_file_core::display_native_name(&name);
        let window = gtk::Window::builder()
            .title("JWM Files · 远程预览")
            .transient_for(parent)
            .destroy_with_parent(true)
            .default_width(720)
            .default_height(480)
            .build();
        window.set_application(parent.application().as_ref());
        window.set_widget_name("jwm-files-remote-preview");
        crate::browser_chrome::style(&window);
        window.add_css_class("jwm-preview-window");

        let heading = gtk::Label::builder()
            .label(&name)
            .selectable(true)
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .tooltip_text(&name)
            .build();
        heading.add_css_class("heading");
        heading.set_widget_name("jwm-files-remote-preview-name");
        let address = gtk::Label::builder()
            .label(&uri)
            .selectable(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .tooltip_text(&uri)
            .build();
        address.add_css_class("dim-label");
        address.set_widget_name("jwm-files-remote-preview-uri");

        let download_button = gtk::Button::with_label("下载…");
        download_button.set_widget_name("jwm-files-remote-preview-download");
        download_button.connect_clicked({
            let window = window.downgrade();
            move |_| {
                if let Some(window) = window.upgrade() {
                    window.close();
                }
                download();
            }
        });
        let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        title_row.append(&heading);
        title_row.append(&download_button);
        let header = gtk::Box::new(gtk::Orientation::Vertical, 6);
        header.add_css_class("jwm-preview-header");
        header.append(&title_row);
        header.append(&address);

        let status = gtk::Label::builder()
            .label("正在读取远程文件…")
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .hexpand(true)
            .xalign(0.0)
            .build();
        status.add_css_class("jwm-preview-notice");
        status.set_widget_name("jwm-files-remote-preview-status");
        let loading = gtk::Spinner::new();
        loading.start();
        let feedback = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        feedback.append(&loading);
        feedback.append(&status);
        header.append(&feedback);

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .vexpand(true)
            .focusable(true)
            .build();
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
        layout.append(&header);
        layout.append(&body);
        window.set_child(Some(&layout));
        bind_close_keys(&window);

        let cancel = gio::Cancellable::new();
        window.connect_close_request({
            let cancel = cancel.clone();
            move |_| {
                cancel.cancel();
                glib::Propagation::Proceed
            }
        });
        window.connect_destroy({
            let cancel = cancel.clone();
            move |_| cancel.cancel()
        });
        window.present();
        body.grab_focus();

        glib::spawn_future_local({
            let cancel = cancel.clone();
            let (window, body, status, loading) = (
                window.downgrade(),
                body.downgrade(),
                status.downgrade(),
                loading.downgrade(),
            );
            async move {
                let result = read(location, &uri, format, size, &cancel).await;
                if cancel.is_cancelled()
                    || !window.upgrade().is_some_and(|window| window.is_visible())
                {
                    return;
                }
                if let (Some(body), Some(status), Some(loading)) =
                    (body.upgrade(), status.upgrade(), loading.upgrade())
                {
                    loading.stop();
                    loading.set_visible(false);
                    let message = match result {
                        Ok(content) => render(&body, content),
                        Err(error) => error,
                    };
                    status.set_text(&message);
                    status.set_tooltip_text(Some(&message));
                }
            }
        });
        Self {
            window: window.downgrade(),
            cancel,
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if !self.cancel.is_cancelled() {
            self.cancel.cancel();
            if let Some(window) = self.window.upgrade() {
                window.destroy();
            }
        }
    }
}

fn bind_close_keys(window: &gtk::Window) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if !matches!(key, gdk::Key::Escape | gdk::Key::space)
            || modifiers.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::SHIFT_MASK,
            )
        {
            return glib::Propagation::Proceed;
        }
        let Some(window) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let keep_focus = gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
            focus.is::<gtk::Editable>()
                || focus
                    .downcast_ref::<gtk::TextView>()
                    .is_some_and(|view| view.is_editable())
                || key == gdk::Key::space && focus.is::<gtk::Button>()
        });
        if keep_focus {
            return glib::Propagation::Proceed;
        }
        window.close();
        glib::Propagation::Stop
    });
    window.add_controller(keys);
}

enum Content {
    Text(TextPreview),
    Image(PreviewFormat, SizedImagePreview),
}

async fn read(
    location: RemoteLocation,
    uri: &str,
    format: Option<PreviewFormat>,
    size: Option<u64>,
    cancel: &gio::Cancellable,
) -> Result<Content, String> {
    let limit = if format.is_some() {
        if size.is_some_and(|bytes| bytes > IMAGE_PREVIEW_BYTE_LIMIT as u64) {
            return Err(decode_error(PreviewError::ImageLimit));
        }
        IMAGE_PREVIEW_BYTE_LIMIT
    } else {
        TEXT_PREVIEW_LIMIT
    };
    let bytes = match &location {
        RemoteLocation::Sftp { .. } => remote_ssh::read_preview(uri, limit + 1, cancel).await,
        RemoteLocation::Docker(location) => {
            remote_docker::read_preview(location, limit + 1, cancel).await
        }
    }
    .map_err(|error| format!("无法读取远程文件：{error}"))?;
    let cancellation = crate::local_cancellation::LocalCancellation::new(cancel);
    let decode_cancel = cancellation.token();
    let decoded = gio::spawn_blocking(move || decode(bytes, format, &decode_cancel)).await;
    decoded.map_err(|_| "无法解码远程预览。".to_owned())?
}

fn decode(
    bytes: Vec<u8>,
    format: Option<PreviewFormat>,
    cancel: &Cancellation,
) -> Result<Content, String> {
    cancel
        .check()
        .map_err(|_| decode_error(PreviewError::Cancelled))?;
    match format {
        Some(format) => decode_preview_image(
            &bytes,
            format,
            PreviewSize::Fit {
                width: 960,
                height: 640,
            },
            cancel,
        )
        .map(|image| Content::Image(format, image)),
        None => decode_preview_text(bytes).map(Content::Text),
    }
    .map_err(decode_error)
}

fn decode_error(error: PreviewError) -> String {
    match error {
        PreviewError::NotText => "此文件格式暂不支持远程预览。".into(),
        PreviewError::ImageLimit => "图片超过远程预览的大小或尺寸上限。".into(),
        _ => format!("无法显示远程预览：{error}"),
    }
}

fn render(body: &gtk::Box, content: Content) -> String {
    match content {
        Content::Text(preview) => {
            let text = gtk::TextView::builder()
                .editable(false)
                .cursor_visible(false)
                .monospace(true)
                // Remote logs or generated text can use the entire prefix on
                // one line. Keep wraps off and let the scroller handle width.
                .wrap_mode(gtk::WrapMode::None)
                .left_margin(12)
                .right_margin(12)
                .top_margin(8)
                .bottom_margin(8)
                .build();
            text.set_widget_name("jwm-files-remote-preview-text");
            let wrap_mode = crate::preview_ui::automatic_wrap(&preview.text);
            text.buffer().set_text(&preview.text);
            let scroll = gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&text)
                .build();
            let wrap = gtk::ToggleButton::with_label("自动换行");
            wrap.set_widget_name("jwm-files-remote-preview-wrap");
            wrap.set_tooltip_text(Some("切换远程预览文本的自动换行，不改变文件"));
            wrap.set_halign(gtk::Align::Start);
            wrap.set_margin_start(12);
            wrap.set_margin_top(6);
            let (text, scroller) = (text.downgrade(), scroll.downgrade());
            wrap.connect_toggled(move |button| {
                let (Some(text), Some(scroller)) = (text.upgrade(), scroller.upgrade()) else {
                    return;
                };
                let (mode, horizontal) = if button.is_active() {
                    (wrap_mode, gtk::PolicyType::Never)
                } else {
                    (gtk::WrapMode::None, gtk::PolicyType::Automatic)
                };
                text.set_wrap_mode(mode);
                scroller.set_policy(horizontal, gtk::PolicyType::Automatic);
            });
            body.append(&wrap);
            body.append(&scroll);
            if preview.truncated {
                "大文件，仅显示开头（最多 128 KiB）。".into()
            } else {
                "纯文本预览".into()
            }
        }
        Content::Image(format, preview) => {
            let format = match format {
                PreviewFormat::Png => "PNG",
                PreviewFormat::Jpeg => "JPEG",
            };
            let description = format!(
                "{format} 图片 · {} × {}",
                preview.source_width, preview.source_height
            );
            let image = preview.image;
            let bytes = glib::Bytes::from_owned(image.rgba);
            let texture = gdk::MemoryTexture::new(
                image.width as i32,
                image.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                image.width as usize * 4,
            );
            let picture = gtk::Picture::builder()
                .paintable(&texture)
                .can_shrink(true)
                .vexpand(true)
                .build();
            picture.set_widget_name("jwm-files-remote-preview-picture");
            picture.set_alternative_text(Some(&description));
            body.append(&picture);
            description
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_controls(body: &gtk::Box) -> (gtk::ToggleButton, gtk::TextView) {
        let wrap = body
            .first_child()
            .and_downcast::<gtk::ToggleButton>()
            .unwrap();
        let text = wrap
            .next_sibling()
            .and_downcast::<gtk::ScrolledWindow>()
            .unwrap()
            .child()
            .and_downcast::<gtk::TextView>()
            .unwrap();
        (wrap, text)
    }

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn native_remote_generated_line_respects_manual_wrap() {
        gtk::init().unwrap();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let content = "x".repeat(TEXT_PREVIEW_LIMIT);
        render(
            &body,
            Content::Text(TextPreview {
                text: content.clone(),
                truncated: false,
            }),
        );
        let (wrap, text) = text_controls(&body);
        assert_eq!(text.wrap_mode(), gtk::WrapMode::None);
        wrap.set_active(true);
        assert_eq!(text.wrap_mode(), gtk::WrapMode::Char);
        wrap.set_active(false);
        assert_eq!(text.wrap_mode(), gtk::WrapMode::None);
        let buffer = text.buffer();
        assert_eq!(
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), true),
            content
        );
    }

    #[test]
    #[ignore = "requires a private X11 display and xdotool"]
    fn native_remote_text_preview_can_wrap_without_changing_content() {
        gtk::init().unwrap();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let content = "超长的远程日志行：".repeat(400);
        assert_eq!(
            render(
                &body,
                Content::Text(TextPreview {
                    text: content.clone(),
                    truncated: true,
                }),
            ),
            "大文件，仅显示开头（最多 128 KiB）。"
        );
        let (wrap, text) = text_controls(&body);
        let window = gtk::Window::builder()
            .title("JWM remote preview wrap fixture")
            .default_width(420)
            .default_height(320)
            .child(&body)
            .build();
        bind_close_keys(&window);
        window.present();
        let wait = |condition: &dyn Fn() -> bool| {
            let ctx = glib::MainContext::default();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                while ctx.iteration(false) {}
                if condition() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "remote preview keyboard state"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        wait(&|| wrap.is_mapped());
        let xdo = |args: &[&str]| {
            let output = std::process::Command::new("timeout")
                .args(["5s", "xdotool"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let xid = xdo(&[
            "search",
            "--onlyvisible",
            "--name",
            "^JWM remote preview wrap fixture$",
        ]);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        assert!(wrap.grab_focus());
        wait(&|| wrap.has_focus());
        assert!(!wrap.is_active());
        assert_eq!(text.wrap_mode(), gtk::WrapMode::None);

        for (active, mode) in [
            (true, gtk::WrapMode::WordChar),
            (false, gtk::WrapMode::None),
        ] {
            xdo(&["key", "--clearmodifiers", "space"]);
            wait(&|| wrap.is_active() == active && text.wrap_mode() == mode);
            assert!(window.is_visible() && !text.is_editable());
            let buffer = text.buffer();
            let (start, end) = buffer.bounds();
            assert_eq!(buffer.text(&start, &end, true).as_str(), content);
        }
        window.close();
        println!(
            "GTK4 X11 remote preview: native Space toggled wrap without closing or changing text"
        );
    }
}
